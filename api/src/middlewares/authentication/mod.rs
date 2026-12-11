mod audience;
use crate::holder::Holder;
use crate::middlewares::authorization::{AccountsConfig, AuthorizationConfig};
use crate::{State, user::CurrentUser};
use audience::Audience;
use axum::{
    Extension,
    extract::Request,
    http::{HeaderMap, StatusCode},
    middleware::Next,
    response::Response,
};
use reqwest::Url;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use std::time::Duration;
use tracing::{error, info};

#[derive(Debug, Serialize, Deserialize)]
struct Claims {
    aud: Audience,
    exp: u64,
    iat: u64,
    iss: String,
    sub: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Auth0UserInfo {
    pub sub: String,
    pub name: Option<String>,
    pub email: Option<String>,
    pub picture: Option<String>,
    pub email_verified: Option<bool>,
}

pub async fn check(
    Extension(state): Extension<State>,
    headers: HeaderMap,
    // you can also add more extractors here but the last
    // extractor must implement `FromRequest` which
    // `Request` does
    mut request: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    let (current_user, holder) =
        authenticate(&state, bearer_token(&headers), &state.config.auth0_audience).await?;

    request.extensions_mut().insert(current_user);
    request.extensions_mut().insert(holder);

    let response = next.run(request).await;
    Ok(response)
}

pub fn bearer_token(headers: &HeaderMap) -> &str {
    headers
        .get("Authorization")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .unwrap_or_default()
}

/// Validates an Auth0 access token and resolves the caller, creating their user
/// row on first sight.
pub async fn authenticate(
    state: &State,
    token: &str,
    audience: &str,
) -> Result<(CurrentUser, Holder), StatusCode> {
    let claims = state
        .jwks_client
        .decode::<Claims>(token, &[audience])
        .await
        .map_err(|_| StatusCode::UNAUTHORIZED)?;

    let pool = state.pg_pool.clone();

    let authorization = state.authorization.clone();

    // Check if user exists and has email populated
    let existing_user = match CurrentUser::lookup(&pool, &claims.sub).await {
        Ok((user_id, has_email)) => Some((user_id, has_email)),
        Err(sqlx::Error::RowNotFound) => None,
        Err(_) => return Err(StatusCode::INTERNAL_SERVER_ERROR),
    };

    // M2M tokens have sub claim ending with "@clients" - they can't call /userinfo
    let is_m2m_token = claims.sub.ends_with("@clients");

    // Resolved once, up front, from config rather than the request: a caller
    // whose sub isn't a known holder (any user token, or an unrecognized M2M
    // client) gets None, not an error - the ledger endpoints are the only
    // callers that care, and they turn None into their own 403.
    let holder = Holder(state.config.known_holders.get(&claims.sub).cloned());

    let needs_userinfo = !is_m2m_token
        && existing_user
            .map(|(_, has_email)| !has_email)
            .unwrap_or(true);

    // Fetch userinfo from Auth0 if user is new or missing email
    let userinfo = if needs_userinfo {
        Some(fetch_userinfo(&state.config.auth0_issuer, token).await?)
    } else {
        None
    };

    // Create or update user as needed
    let user_id = match existing_user {
        Some((user_id, has_email)) => {
            // User exists, update email if missing and we have it
            if !has_email
                && let Some(ref info) = userinfo
                && let Some(ref email) = info.email
            {
                info!("Updating email for user_id={}", user_id);
                CurrentUser::update_email(&pool, user_id, email)
                    .await
                    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
                // Email just became known, so the accounts file can now match it.
                apply_file_role(&pool, &authorization, &state.accounts, user_id, email).await;
            }
            user_id
        }
        None => {
            info!("Creating user for sub={}", claims.sub);
            let email = userinfo.as_ref().and_then(|info| info.email.clone());
            let user_id = CurrentUser::create(&pool, &claims.sub, userinfo)
                .await
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
            if let Some(email) = email {
                apply_file_role(&pool, &authorization, &state.accounts, user_id, &email).await;
            }
            user_id
        }
    };

    let mut current_user = CurrentUser::build(&pool, &authorization, user_id)
        .await
        .map_err(|_| StatusCode::UNAUTHORIZED)?;

    // Machine clients (CI) have no email to match the accounts file on, so
    // their role is looked up by token subject on every request.
    if is_m2m_token && let Some(role) = state.accounts.machine_client_role(&claims.sub) {
        current_user.grant_role(&authorization, role);
    }

    Ok((current_user, holder))
}

async fn fetch_userinfo(auth0_issuer: &str, token: &str) -> Result<Auth0UserInfo, StatusCode> {
    let issuer = Url::parse(auth0_issuer).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let userinfo_url = issuer
        .join("userinfo")
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let client_http = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    client_http
        .get(userinfo_url)
        .bearer_auth(token)
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(|_| StatusCode::UNAUTHORIZED)?
        .json()
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

/// Applies the user's accounts-file role on login, logging instead of failing on
/// error: the grant is a convenience (the authoritative reconcile runs at
/// startup), so a transient database hiccup must not deny an otherwise valid
/// login.
async fn apply_file_role(
    pool: &PgPool,
    authorization: &AuthorizationConfig,
    accounts: &AccountsConfig,
    user_id: i32,
    email: &str,
) {
    if let Err(e) =
        CurrentUser::apply_file_role(pool, authorization, accounts, user_id, email).await
    {
        error!("failed to apply accounts-file role for user_id={user_id}: {e}");
    }
}
