use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
};
use tower::ServiceExt;

use crate::models::{session, user};
use crate::test_support::{build_test_app_state, handler_router, in_memory_pool};

const ORIGINAL: &str = "initial-password";
const REPLACEMENT: &str = "replacement-password";
const VALID_FORM: &str = "current_password=initial-password&new_password=replacement-password&confirm_password=replacement-password";
const WRONG_PASSWORD_FORM: &str = "current_password=incorrect-password&new_password=replacement-password&confirm_password=replacement-password";

fn change_request(cookie: Option<&str>, origin: &str, form: impl Into<Body>) -> Request<Body> {
    let mut request = Request::post("/settings/password")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(header::HOST, "ryokan.local")
        .header(header::ORIGIN, origin);
    if let Some(cookie) = cookie {
        request = request.header(header::COOKIE, format!("session={cookie}"));
    }
    request.body(form.into()).unwrap()
}

#[tokio::test]
async fn change_password_keeps_the_account_and_rotates_its_sessions() {
    let db = in_memory_pool().await;
    let user_id = user::create_user(&db, "admin", ORIGINAL).await.unwrap();
    let current = session::create_session(&db, user_id).await.unwrap();
    let other = session::create_session(&db, user_id).await.unwrap();
    let second_user = user::create_user(&db, "second", "second-account-password")
        .await
        .unwrap();
    let unrelated = session::create_session(&db, second_user).await.unwrap();
    let app = handler_router(build_test_app_state(db.clone(), None));

    let response = app
        .clone()
        .oneshot(change_request(
            Some(&current),
            "http://ryokan.local",
            VALID_FORM,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let location = response.headers()[header::LOCATION].to_str().unwrap();
    assert!(location.starts_with("/settings?tab=account&msg="));
    let cookie = response.headers()[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap();
    let rotated = cookie.strip_prefix("session=").unwrap();
    assert_ne!(rotated, current);
    assert_eq!(
        session::validate_session(&db, rotated).await.unwrap(),
        Some(user_id)
    );
    assert_eq!(
        session::validate_session(&db, &current).await.unwrap(),
        None
    );
    assert_eq!(session::validate_session(&db, &other).await.unwrap(), None);
    assert_eq!(
        session::validate_session(&db, &unrelated).await.unwrap(),
        Some(second_user)
    );

    assert!(
        user::verify_user(&db, "admin", ORIGINAL)
            .await
            .unwrap()
            .is_none()
    );
    let changed = user::verify_user(&db, "admin", REPLACEMENT)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(changed.id, user_id);

    let page = app
        .oneshot(
            Request::get(location)
                .header(header::COOKIE, cookie)
                .header("sec-fetch-site", "same-origin")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(page.status(), StatusCode::OK);
    let body = to_bytes(page.into_body(), 2_000_000).await.unwrap();
    let html = std::str::from_utf8(&body).unwrap();
    assert!(html.contains("Password changed. Other sessions were signed out."));
    assert!(html.contains("autocomplete=\"current-password\""));
    assert!(html.contains("autocomplete=\"new-password\""));
}

#[tokio::test]
async fn password_change_rejects_invalid_and_cross_origin_requests() {
    let db = in_memory_pool().await;
    let user_id = user::create_user(&db, "admin", ORIGINAL).await.unwrap();
    // The rate limiter is process-wide, including across test databases.
    let user_id =
        sqlx::query_scalar::<_, i64>("UPDATE users SET id = 902 WHERE id = ? RETURNING id")
            .bind(user_id)
            .fetch_one(&db)
            .await
            .unwrap();
    let current = session::create_session(&db, user_id).await.unwrap();
    let app = handler_router(build_test_app_state(db.clone(), None));

    for (cookie, origin, expected) in [
        (None, "http://ryokan.local", StatusCode::SEE_OTHER),
        (
            Some(current.as_str()),
            "https://foreign.example",
            StatusCode::FORBIDDEN,
        ),
    ] {
        let response = app
            .clone()
            .oneshot(change_request(cookie, origin, VALID_FORM))
            .await
            .unwrap();
        assert_eq!(response.status(), expected);
    }

    let too_long = "é".repeat(37);
    for (form, message) in [
        ("current_password=initial-password&new_password=replacement-password&confirm_password=different-password".into(), "The new passwords do not match."),
        ("current_password=initial-password&new_password=short&confirm_password=short".into(), "Use a password of at least 8 characters."),
        (format!("current_password=initial-password&new_password={too_long}&confirm_password={too_long}"), "Use a password of at most 72 bytes."),
        (WRONG_PASSWORD_FORM.into(), "The current password is incorrect."),
    ] {
        let response = app.clone().oneshot(change_request(Some(&current), "http://ryokan.local", form)).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let body = to_bytes(response.into_body(), 2_000_000).await.unwrap();
        let html = std::str::from_utf8(&body).unwrap();
        assert!(html.contains(message));
        assert!(!html.contains(ORIGINAL) && !html.contains(REPLACEMENT) && !html.contains("incorrect-password"));
    }
    for _ in 1..crate::handlers::auth::LOGIN_MAX_FAILURES {
        let response = app
            .clone()
            .oneshot(change_request(
                Some(&current),
                "http://ryokan.local",
                WRONG_PASSWORD_FORM,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    }
    let throttled = app
        .oneshot(change_request(
            Some(&current),
            "http://ryokan.local",
            VALID_FORM,
        ))
        .await
        .unwrap();
    assert_eq!(throttled.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(throttled.headers()[header::RETRY_AFTER], "60");
    assert_eq!(
        session::validate_session(&db, &current).await.unwrap(),
        Some(user_id)
    );
    assert!(
        user::verify_user(&db, "admin", ORIGINAL)
            .await
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn stale_login_cannot_issue_a_session_after_a_password_change() {
    let db = in_memory_pool().await;
    let id = user::create_user(&db, "admin", ORIGINAL).await.unwrap();
    let session = session::create_session(&db, id).await.unwrap();
    let already_verified = user::verify_user(&db, "admin", ORIGINAL)
        .await
        .unwrap()
        .unwrap();

    assert!(matches!(
        user::change_password(&db, id, &session, ORIGINAL, REPLACEMENT)
            .await
            .unwrap(),
        user::PasswordChange::Changed { .. }
    ));
    assert!(
        session::create_verified_session(&db, &already_verified)
            .await
            .unwrap()
            .is_none()
    );

    assert!(matches!(
        user::change_password(&db, id, &session, REPLACEMENT, ORIGINAL)
            .await
            .unwrap(),
        user::PasswordChange::SessionChanged
    ));
    let newly_verified = user::verify_user(&db, "admin", REPLACEMENT)
        .await
        .unwrap()
        .unwrap();
    assert!(
        session::create_verified_session(&db, &newly_verified)
            .await
            .unwrap()
            .is_some()
    );
}
