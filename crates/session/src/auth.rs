use crate::session::{Session, SessionStore};
use argon2::{Argon2, PasswordHash, PasswordVerifier};
use error::{Result, RuntimeError};
use orm::DatabasePool;

#[derive(Debug, Clone)]
pub struct AuthService {
    store: SessionStore,
}

impl AuthService {
    pub fn new(store: SessionStore) -> Self {
        Self { store }
    }

    pub async fn login(
        &self,
        pool: &DatabasePool,
        username: &str,
        password: &str,
        site: &str,
    ) -> Result<Session> {
        self.login_with_metadata(
            pool,
            username,
            password,
            site,
            crate::session::SessionMetadata::default(),
        )
        .await
    }

    pub async fn login_with_metadata(
        &self,
        pool: &DatabasePool,
        username: &str,
        password: &str,
        site: &str,
        metadata: crate::session::SessionMetadata,
    ) -> Result<Session> {
        let (canonical_user, hash) = self.find_user_credentials(pool, username).await?;
        if !self.verify_password(password, &hash).await? {
            return Err(RuntimeError::Auth("invalid password".into()));
        }
        // Account containment: never mint a session for a disabled account.
        // The same check is enforced again in `SessionStore::create` so every
        // login path (password, OAuth, Python shim) is covered.
        if !user_is_enabled(pool, &canonical_user).await? {
            return Err(RuntimeError::Auth("invalid login".into()));
        }
        // Create the session under the canonical User name, not the raw login
        // string: users may log in with their email while their User document
        // (and therefore has_role.parent) is keyed by a different name.
        self.store
            .create_with_metadata(pool, canonical_user, site.into(), metadata)
            .await
    }

    pub async fn logout(&self, pool: &DatabasePool, session_id: &str) -> Result<()> {
        self.store.delete(pool, session_id).await
    }

    /// Look up a user's password hash by username (`name`) or email.
    /// Public so non-HTTP shells (e.g. the Tauri desktop app) can verify
    /// credentials without creating an HTTP session record.
    pub async fn get_password_hash(&self, pool: &DatabasePool, username: &str) -> Result<String> {
        self.find_user_credentials(pool, username)
            .await
            .map(|(_, hash)| hash)
    }

    /// Find a user by login string (`name` or email) and return their
    /// canonical User document name together with the stored password hash.
    async fn find_user_credentials(
        &self,
        pool: &DatabasePool,
        username: &str,
    ) -> Result<(String, String)> {
        // Try to read from __auth table by username, falling back to email.
        for filter_col in ["name", "email"] {
            let rows = pool
                .execute_sql(
                    &format!(
                        r#"SELECT u.name AS user_name, a.password FROM "__auth" a
                       JOIN "user" u ON u.name = a.name
                       WHERE u.{} = ? AND a.doctype = 'User' AND a.fieldname = 'password'"#,
                        filter_col
                    ),
                    vec![serde_json::Value::String(username.into())],
                )
                .await?;

            if let Some(row) = rows.into_iter().next() {
                let hash = row
                    .get("password")
                    .and_then(|v| v.as_str())
                    .map(String::from);
                let name = row
                    .get("user_name")
                    .and_then(|v| v.as_str())
                    .map(String::from);
                if let (Some(name), Some(hash)) = (name, hash) {
                    return Ok((name, hash));
                }
            }
        }

        Err(RuntimeError::Auth("user not found".into()))
    }

    pub async fn verify_password(&self, password: &str, hash: &str) -> Result<bool> {
        if hash.starts_with("$argon2") {
            let parsed_hash = PasswordHash::new(hash)
                .map_err(|e| RuntimeError::Auth(format!("invalid hash: {}", e)))?;
            let argon2 = Argon2::default();
            return Ok(argon2
                .verify_password(password.as_bytes(), &parsed_hash)
                .is_ok());
        }

        if hash.starts_with("$pbkdf2-sha256$") {
            return Ok(verify_pbkdf2_sha256(password, hash));
        }

        Err(RuntimeError::Auth("unsupported password hash".into()))
    }

    pub async fn verify_totp(&self, secret: &str, token: &str) -> Result<bool> {
        use totp_rs::{Algorithm, Secret, TOTP};
        let secret_bytes = Secret::Raw(secret.as_bytes().to_vec())
            .to_bytes()
            .map_err(|e| RuntimeError::Auth(format!("totp secret error: {}", e)))?;
        let totp = TOTP::new(Algorithm::SHA1, 6, 1, 30, secret_bytes)
            .map_err(|e| RuntimeError::Auth(format!("totp init error: {}", e)))?;
        Ok(totp.check_current(token).unwrap_or(false))
    }
}

/// Interpret a stored Frappe `enabled` value.
///
/// Missing, null and empty values are treated as disabled so that every
/// "user is missing or not explicitly enabled" case fails closed.
pub fn is_enabled_value(value: Option<&serde_json::Value>) -> bool {
    match value {
        Some(serde_json::Value::Bool(enabled)) => *enabled,
        Some(serde_json::Value::Number(number)) => number.as_i64().map(|n| n != 0).unwrap_or(false),
        Some(serde_json::Value::String(text)) => matches!(
            text.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ),
        _ => false,
    }
}

/// True only when the User document exists and carries a truthy `enabled`.
///
/// This is the single account-state gate used by login, session creation and
/// request authentication. A deleted (missing) user is therefore inactive,
/// which is what invalidates retained `sid` cookies after account deletion.
pub async fn user_is_enabled(pool: &DatabasePool, username: &str) -> Result<bool> {
    if username.trim().is_empty() {
        return Ok(false);
    }

    // Match the same name-or-email resolution `find_user_credentials` uses:
    // custom User documents may be named by UUID while the login string is the
    // email address.
    let by_name = pool
        .execute_sql(
            r#"SELECT enabled FROM "user" WHERE name = ? LIMIT 1"#,
            vec![serde_json::Value::String(username.to_string())],
        )
        .await?;
    if let Some(row) = by_name.first() {
        return Ok(is_enabled_value(row.get("enabled")));
    }

    let by_email = pool
        .execute_sql(
            r#"SELECT enabled FROM "user" WHERE email = ? LIMIT 1"#,
            vec![serde_json::Value::String(username.to_string())],
        )
        .await?;
    if let Some(row) = by_email.first() {
        return Ok(is_enabled_value(row.get("enabled")));
    }

    Ok(false)
}

fn verify_pbkdf2_sha256(password: &str, hash: &str) -> bool {
    // passlib format: $pbkdf2-sha256$<rounds>$<salt_ab64>$<hash_ab64>
    let parts: Vec<&str> = hash.split('$').collect();
    if parts.len() != 5 || parts[1] != "pbkdf2-sha256" {
        return false;
    }
    let rounds: u32 = match parts[2].parse() {
        Ok(r) => r,
        Err(_) => return false,
    };
    let salt = match ab64_decode(parts[3]) {
        Ok(s) => s,
        Err(_) => return false,
    };

    use pbkdf2::pbkdf2_hmac_array;
    use sha2::Sha256;

    let computed = pbkdf2_hmac_array::<Sha256, 32>(password.as_bytes(), &salt, rounds);
    let expected = match ab64_decode(parts[4]) {
        Ok(e) => e,
        Err(_) => return false,
    };

    computed.as_slice() == expected.as_slice()
}

fn ab64_decode(input: &str) -> std::result::Result<Vec<u8>, base64::DecodeError> {
    // passlib's "ab64" uses '.' instead of '+' and omits padding.
    let normalized = input.replace('.', "+");
    let padded = match normalized.len() % 4 {
        0 => normalized,
        2 => normalized + "==",
        3 => normalized + "=",
        _ => normalized, // invalid length, let base64 fail
    };
    base64::Engine::decode(&base64::engine::general_purpose::STANDARD, padded)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_verify_pbkdf2_sha256() {
        // passlib pbkdf2_sha256 hash of "test-password"
        let hash = "$pbkdf2-sha256$29000$K8XYu1fKmbO29v7fG8O4dw$0ftJMwuU.DfgHUNRu5xXqQhBgFioIIq3bx0nmXhl7l0";
        assert!(verify_pbkdf2_sha256("test-password", hash));
        assert!(!verify_pbkdf2_sha256("wrong-password", hash));
    }

    #[tokio::test]
    async fn test_verify_argon2() {
        let auth = AuthService::new(SessionStore::new());
        // argon2 hash of "admin"
        let hash = "$argon2id$v=19$m=19456,t=2,p=1$UEWqTMicBrdEJXqPMhP4oA$bR1RecCR37Rw+Spup2ULPNKAZ7H6vZTX4VeqNAfvdkY";
        assert!(auth.verify_password("admin", hash).await.unwrap());
        assert!(!auth.verify_password("wrong", hash).await.unwrap());
    }
}
