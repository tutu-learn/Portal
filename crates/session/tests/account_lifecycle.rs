//! Regression tests for account containment: disabled/deleted users must not
//! be able to mint or keep a session.

use orm::DatabasePool;
use session::{is_enabled_value, session_ref, user_is_enabled, AuthService, SessionStore};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_DB: AtomicU64 = AtomicU64::new(0);

async fn test_pool() -> (DatabasePool, PathBuf) {
    let path = std::env::temp_dir().join(format!(
        "anri_session_lifecycle_{}_{}.db",
        std::process::id(),
        NEXT_DB.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_file(&path);
    let pool = DatabasePool::connect_sqlite(path.to_str().unwrap())
        .await
        .unwrap();

    pool.execute_sql(
        r#"CREATE TABLE "user" (
            name TEXT PRIMARY KEY,
            email TEXT,
            enabled INTEGER
        )"#,
        vec![],
    )
    .await
    .unwrap();
    pool.execute_sql(
        r#"CREATE TABLE "__auth" (
            name TEXT,
            doctype TEXT,
            fieldname TEXT,
            password TEXT
        )"#,
        vec![],
    )
    .await
    .unwrap();
    pool.execute_sql(
        r#"CREATE TABLE "__kiff_sessions" (
            id TEXT PRIMARY KEY,
            user TEXT NOT NULL,
            site TEXT NOT NULL,
            created_at TEXT NOT NULL,
            expires_at TEXT NOT NULL,
            data TEXT NOT NULL DEFAULT '{}'
        )"#,
        vec![],
    )
    .await
    .unwrap();
    pool.execute_sql(
        r#"CREATE TABLE "tabSessions" (
            sid TEXT PRIMARY KEY,
            user TEXT NOT NULL,
            sessiondata TEXT NOT NULL DEFAULT '{}',
            ip TEXT,
            last_updated TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
            ipaddress TEXT,
            lastupdate TEXT,
            status TEXT NOT NULL DEFAULT 'Active',
            creation TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
        )"#,
        vec![],
    )
    .await
    .unwrap();

    (pool, path)
}

async fn insert_user(pool: &DatabasePool, enabled: i64) {
    // argon2id hash of "admin" (same fixture used by the auth unit tests).
    const HASH: &str = "$argon2id$v=19$m=19456,t=2,p=1$UEWqTMicBrdEJXqPMhP4oA$bR1RecCR37Rw+Spup2ULPNKAZ7H6vZTX4VeqNAfvdkY";
    pool.execute_sql(
        r#"INSERT INTO "user" (name, email, enabled) VALUES (?, ?, ?)"#,
        vec![
            serde_json::Value::String("user@example.com".into()),
            serde_json::Value::String("user@example.com".into()),
            serde_json::Value::Number(enabled.into()),
        ],
    )
    .await
    .unwrap();
    pool.execute_sql(
        r#"INSERT INTO "__auth" (name, doctype, fieldname, password) VALUES (?, 'User', 'password', ?)"#,
        vec![
            serde_json::Value::String("user@example.com".into()),
            serde_json::Value::String(HASH.into()),
        ],
    )
    .await
    .unwrap();
}

#[test]
fn enabled_value_fails_closed() {
    assert!(is_enabled_value(Some(&serde_json::json!(1))));
    assert!(is_enabled_value(Some(&serde_json::json!("true"))));
    assert!(!is_enabled_value(Some(&serde_json::json!(0))));
    assert!(!is_enabled_value(Some(&serde_json::json!("0"))));
    assert!(!is_enabled_value(Some(&serde_json::Value::Null)));
    assert!(!is_enabled_value(None));
}

#[tokio::test]
async fn user_state_resolves_by_email_for_uuid_named_users() {
    let (pool, path) = test_pool().await;
    pool.execute_sql(
        r#"INSERT INTO "user" (name, email, enabled) VALUES (?, ?, 0)"#,
        vec![
            serde_json::Value::String("ec82678b-8508-4da2-8402-0442bbaeeaed".into()),
            serde_json::Value::String("pentest@example.invalid".into()),
        ],
    )
    .await
    .unwrap();

    assert!(!user_is_enabled(&pool, "pentest@example.invalid")
        .await
        .unwrap());

    let _ = std::fs::remove_file(path);
}

#[tokio::test]
async fn disabled_user_cannot_log_in_or_keep_a_session() {
    let (pool, path) = test_pool().await;
    insert_user(&pool, 1).await;

    let auth = AuthService::new(SessionStore::new());
    let existing = auth
        .login(&pool, "user@example.com", "admin", "localhost")
        .await
        .unwrap();

    let store = SessionStore::new();
    assert_eq!(
        store
            .list_user_sessions(&pool, "user@example.com")
            .await
            .unwrap()
            .len(),
        1
    );

    // Disable the account, then prove both login and the retained sid fail.
    pool.execute_sql(
        r#"UPDATE "user" SET enabled = 0 WHERE name = ?"#,
        vec![serde_json::Value::String("user@example.com".into())],
    )
    .await
    .unwrap();

    assert!(!user_is_enabled(&pool, "user@example.com").await.unwrap());
    assert!(auth
        .login(&pool, "user@example.com", "admin", "localhost")
        .await
        .is_err());
    assert!(SessionStore::new()
        .create(&pool, "user@example.com".into(), "localhost".into())
        .await
        .is_err());

    SessionStore::new()
        .delete_user_sessions(&pool, "user@example.com")
        .await
        .unwrap();
    assert!(SessionStore::new()
        .get(&pool, &existing.id)
        .await
        .unwrap()
        .is_none());
    assert!(store
        .list_user_sessions(&pool, "user@example.com")
        .await
        .unwrap()
        .is_empty());
    let mirror = pool
        .execute_sql(
            r#"SELECT sid FROM "tabSessions" WHERE user = ?"#,
            vec![serde_json::Value::String("user@example.com".into())],
        )
        .await
        .unwrap();
    assert!(mirror.is_empty());

    let _ = std::fs::remove_file(path);
}

#[tokio::test]
async fn deleted_user_cannot_log_in_and_sessions_are_revocable() {
    let (pool, path) = test_pool().await;
    insert_user(&pool, 1).await;

    let auth = AuthService::new(SessionStore::new());
    let existing = auth
        .login(&pool, "user@example.com", "admin", "localhost")
        .await
        .unwrap();

    pool.execute_sql(
        r#"DELETE FROM "user" WHERE name = ?"#,
        vec![serde_json::Value::String("user@example.com".into())],
    )
    .await
    .unwrap();

    assert!(!user_is_enabled(&pool, "user@example.com").await.unwrap());
    assert!(auth
        .login(&pool, "user@example.com", "admin", "localhost")
        .await
        .is_err());

    SessionStore::new()
        .delete_user_sessions(&pool, "user@example.com")
        .await
        .unwrap();
    assert!(SessionStore::new()
        .get(&pool, &existing.id)
        .await
        .unwrap()
        .is_none());

    let _ = std::fs::remove_file(path);
}

#[tokio::test]
async fn store_get_revokes_sessions_for_disabled_and_deleted_users() {
    let (pool, path) = test_pool().await;
    insert_user(&pool, 1).await;

    let auth = AuthService::new(SessionStore::new());
    let store = SessionStore::new();

    // Disabled account: reading the session must fail and purge every sid.
    let disabled_session = auth
        .login(&pool, "user@example.com", "admin", "localhost")
        .await
        .unwrap();
    pool.execute_sql(
        r#"UPDATE "user" SET enabled = 0 WHERE name = ?"#,
        vec![serde_json::Value::String("user@example.com".into())],
    )
    .await
    .unwrap();
    assert!(store
        .get(&pool, &disabled_session.id)
        .await
        .unwrap()
        .is_none());
    assert!(store
        .list_user_sessions(&pool, "user@example.com")
        .await
        .unwrap()
        .is_empty());

    // Deleted account: same guarantee without an explicit revoke call.
    pool.execute_sql(
        r#"UPDATE "user" SET enabled = 1 WHERE name = ?"#,
        vec![serde_json::Value::String("user@example.com".into())],
    )
    .await
    .unwrap();
    let deleted_session = auth
        .login(&pool, "user@example.com", "admin", "localhost")
        .await
        .unwrap();
    pool.execute_sql(
        r#"DELETE FROM "user" WHERE name = ?"#,
        vec![serde_json::Value::String("user@example.com".into())],
    )
    .await
    .unwrap();
    assert!(store
        .get(&pool, &deleted_session.id)
        .await
        .unwrap()
        .is_none());
    assert!(store
        .list_user_sessions(&pool, "user@example.com")
        .await
        .unwrap()
        .is_empty());
    let mirror = pool
        .execute_sql(
            r#"SELECT sid FROM "tabSessions" WHERE user = ?"#,
            vec![serde_json::Value::String("user@example.com".into())],
        )
        .await
        .unwrap();
    assert!(mirror.is_empty());

    let _ = std::fs::remove_file(path);
}

#[tokio::test]
async fn admin_refs_can_list_and_kill_individual_sessions() {
    let (pool, path) = test_pool().await;
    insert_user(&pool, 1).await;

    let auth = AuthService::new(SessionStore::new());
    let existing = auth
        .login(&pool, "user@example.com", "admin", "localhost")
        .await
        .unwrap();

    let store = SessionStore::new();
    let all = store.list_all_sessions(&pool).await.unwrap();
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].user, "user@example.com");

    let reference = session_ref(&existing.id);
    assert_ne!(reference, existing.id);
    assert!(store
        .delete_session_by_ref(&pool, &reference)
        .await
        .unwrap());
    assert!(store.get(&pool, &existing.id).await.unwrap().is_none());
    assert!(!store
        .delete_session_by_ref(&pool, &reference)
        .await
        .unwrap());

    let _ = std::fs::remove_file(path);
}

#[tokio::test]
async fn admin_can_kill_every_session() {
    let (pool, path) = test_pool().await;
    insert_user(&pool, 1).await;

    let auth = AuthService::new(SessionStore::new());
    let first = auth
        .login(&pool, "user@example.com", "admin", "localhost")
        .await
        .unwrap();
    let second = auth
        .login(&pool, "user@example.com", "admin", "localhost")
        .await
        .unwrap();

    let store = SessionStore::new();
    assert_eq!(store.list_all_sessions(&pool).await.unwrap().len(), 2);
    store.delete_all_sessions(&pool).await.unwrap();
    assert!(store.list_all_sessions(&pool).await.unwrap().is_empty());
    assert!(store.get(&pool, &first.id).await.unwrap().is_none());
    assert!(store.get(&pool, &second.id).await.unwrap().is_none());

    let _ = std::fs::remove_file(path);
}
