use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use tower::ServiceExt;

async fn body_text(response: axum::response::Response) -> String {
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    String::from_utf8_lossy(&bytes).into_owned()
}

#[tokio::test]
async fn custom_oauth_callback_route_is_wired() {
    let pool = crate::common::setup_test_db().await.unwrap();
    pool.execute_sql(
        r#"CREATE TABLE "social_login_key" (
            name TEXT PRIMARY KEY,
            enable_social_login INTEGER NOT NULL DEFAULT 0,
            client_id TEXT,
            client_secret TEXT,
            authorize_url TEXT,
            access_token_url TEXT,
            redirect_url TEXT,
            custom_base_url INTEGER NOT NULL DEFAULT 0,
            base_url TEXT,
            sign_ups TEXT,
            user_id_property TEXT
        )"#,
        vec![],
    )
    .await
    .unwrap();
    let state = crate::common::build_app_state(pool);
    let app = http::router::create_router().with_state(state);

    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/method/frappe.integrations.oauth2_logins.custom/kr_education")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    assert!(body_text(res).await.contains("Missing 'code' parameter"));

    // code present, structured state with an empty token is rejected as expired.
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/method/frappe.integrations.oauth2_logins.custom/kr_education?code=x&state=eyJ0b2tlbiI6IiJ9")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::EXPECTATION_FAILED);

    // code and state present but no such Social Login Key -> 404 from our handler, not the router.
    let res = app
        .oneshot(
            Request::builder()
                .uri("/api/method/frappe.integrations.oauth2_logins.custom/kr_education?code=x&state=abc123")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
    assert!(body_text(res).await.contains("kr_education"));
}
