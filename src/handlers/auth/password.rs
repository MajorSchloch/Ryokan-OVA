use axum::{
    Extension, Form, Router,
    extract::State,
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::post,
};
use axum_htmx::HxRequest;
use serde::Deserialize;

use super::{AuthenticatedSession, LOGIN_WINDOW, LoginCheck, login_attempt, login_clear};
use crate::AppState;
use crate::handlers::{responses::htmx_aware_redirect, settings::account_error};
use crate::models::{
    log::LogCategory,
    user::{self, PasswordChange},
};
use crate::services::logger;

#[derive(Deserialize)]
struct ChangePasswordForm {
    current_password: String,
    new_password: String,
    confirm_password: String,
}

pub fn routes() -> Router<AppState> {
    Router::new().route("/settings/password", post(change_password))
}

async fn change_password(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthenticatedSession>,
    HxRequest(is_htmx): HxRequest,
    headers: HeaderMap,
    Form(form): Form<ChangePasswordForm>,
) -> Response {
    let error = if form.new_password != form.confirm_password {
        Some("The new passwords do not match.".into())
    } else {
        super::new_password_error(&form.new_password)
    };
    if let Some(error) = error {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            account_error(&state, error).await,
        )
            .into_response();
    }

    let buckets = [format!("password-change:{}", auth.user_id)];
    if login_attempt(&buckets) != [LoginCheck::Allow] {
        let message = "Too many attempts. Wait one minute and try again.";
        return (
            StatusCode::TOO_MANY_REQUESTS,
            [(header::RETRY_AFTER, LOGIN_WINDOW.as_secs().to_string())],
            account_error(&state, message.into()).await,
        )
            .into_response();
    }

    match user::change_password(
        &state.db,
        auth.user_id,
        &auth.token,
        &form.current_password,
        &form.new_password,
    )
    .await
    {
        Ok(PasswordChange::Changed { session_token }) => {
            login_clear(&buckets[0]);
            logger::info(&state.db, LogCategory::Auth, "Account password changed", "").await;
            let mut response = htmx_aware_redirect(
                is_htmx,
                "/settings?tab=account&msg=Password+changed.+Other+sessions+were+signed+out.",
            );
            let cookie = super::set_session_cookie(&session_token, &headers);
            response.headers_mut().insert(
                header::SET_COOKIE,
                HeaderValue::from_str(&cookie).expect("session cookie is ASCII"),
            );
            response
        }
        Ok(PasswordChange::IncorrectPassword) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            account_error(&state, "The current password is incorrect.".into()).await,
        )
            .into_response(),
        Ok(PasswordChange::SessionChanged) => htmx_aware_redirect(is_htmx, "/login"),
        Err(error) => {
            tracing::error!(%error, "Could not change password");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                account_error(&state, "Could not change the password. Try again.".into()).await,
            )
                .into_response()
        }
    }
}
