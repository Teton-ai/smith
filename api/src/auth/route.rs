use crate::State;
use crate::auth::device_jwt::reject_jwts_issued_until;
use crate::handlers::OpaqueAuthedDevice;
use axum::http::StatusCode;
use axum::http::header::CACHE_CONTROL;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use tracing::error;

const AUTH_TAG: &str = "auth";

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct DeviceTokenForVerification {
    pub token: String,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct DeviceAuthResponse {
    pub serial_number: String,
    pub authorized: bool,
}

#[utoipa::path(
    post,
    path = "/auth/token",
    responses(
        (status = StatusCode::OK, description = "Return found device auth", body = DeviceAuthResponse),
        (status = StatusCode::UNAUTHORIZED, description = "Failed to verify token"),
        (status = StatusCode::INTERNAL_SERVER_ERROR, description = "Failed to retrieve device auth"),
    ),
    security(
        ("auth_token" = [])
    ),
    tag = AUTH_TAG
)]
#[deprecated(since = "0.2.66", note = "Since /device have been released")]
pub async fn verify_token(
    Extension(state): Extension<State>,
    Json(body): Json<DeviceTokenForVerification>,
) -> axum::response::Result<Json<DeviceAuthResponse>, StatusCode> {
    let device = sqlx::query!(
        "SELECT serial_number, approved FROM device WHERE token IS NOT NULL AND token = $1",
        body.token
    )
    .fetch_optional(&state.pg_pool)
    .await
    .map_err(|err| {
        error!("Failed to get device {err}");
        StatusCode::INTERNAL_SERVER_ERROR
    })?
    .ok_or(StatusCode::UNAUTHORIZED)?;

    Ok(Json(DeviceAuthResponse {
        serial_number: device.serial_number,
        authorized: device.approved,
    }))
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct DeviceSessionResponse {
    /// Signed JWT to use as the bearer for subsequent requests.
    pub token: String,
    /// Lifetime in seconds. Clients should refresh well before this elapses.
    pub expires_in: u64,
    pub token_type: &'static str,
}

#[utoipa::path(
    get,
    path = "/auth/session",
    responses(
        (status = StatusCode::OK, description = "Mint a short-lived device JWT", body = DeviceSessionResponse),
        (status = StatusCode::UNAUTHORIZED, description = "Bearer is not the opaque token of an approved, unarchived device (JWTs are refused)"),
        (status = StatusCode::INTERNAL_SERVER_ERROR, description = "Failed to mint JWT"),
    ),
    security(
        ("device_token" = [])
    ),
    tag = AUTH_TAG
)]
pub async fn session(
    Extension(state): Extension<State>,
    OpaqueAuthedDevice(device): OpaqueAuthedDevice,
) -> Result<Json<DeviceSessionResponse>, StatusCode> {
    let token = state
        .device_jwt_signer
        .mint(device.id, &device.serial_number)
        .map_err(|err| {
            error!(
                "Failed to mint device JWT for device {}: {err:?}",
                device.id
            );
            StatusCode::INTERNAL_SERVER_ERROR
        })?;

    Ok(Json(DeviceSessionResponse {
        token,
        expires_in: state.device_jwt_signer.ttl_seconds(),
        token_type: "Bearer",
    }))
}

/// Extra time a revocation stays listed after every JWT minted before it should
/// have expired, to cover verifiers that allow clock leeway.
const REVOCATION_GRACE_SECONDS: u64 = 300;

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct DeviceRevocation {
    pub device_id: i32,
    /// Reject the device's JWTs with an `iat` up to this time. Slightly later
    /// than the revocation, so compare against it as is.
    pub reject_jwts_issued_until: DateTime<Utc>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct DeviceRevocations {
    pub revocations: Vec<DeviceRevocation>,
}

#[utoipa::path(
    get,
    path = "/auth/revocations",
    responses(
        (status = StatusCode::OK, description = "Devices revoked or archived recently enough that a JWT minted before may not have expired", body = DeviceRevocations),
        (status = StatusCode::INTERNAL_SERVER_ERROR, description = "Failed to retrieve revocations"),
    ),
    security(
        ("auth_token" = [])
    ),
    tag = AUTH_TAG
)]
pub async fn revocations(
    Extension(state): Extension<State>,
) -> Result<Json<DeviceRevocations>, StatusCode> {
    let window_seconds = state.device_jwt_signer.ttl_seconds() + REVOCATION_GRACE_SECONDS;
    let revocations = recent_revocations(&state.pg_pool, window_seconds)
        .await
        .map_err(|err| {
            error!("Failed to get device revocations: {err:?}");
            StatusCode::INTERNAL_SERVER_ERROR
        })?;
    Ok(Json(DeviceRevocations { revocations }))
}

pub(crate) async fn recent_revocations(
    pool: &PgPool,
    window_seconds: u64,
) -> sqlx::Result<Vec<DeviceRevocation>> {
    let devices = sqlx::query!(
        r#"
        SELECT id, jwts_invalidated_at AS "jwts_invalidated_at!"
        FROM device
        WHERE jwts_invalidated_at > NOW() - make_interval(secs => $1)
        "#,
        window_seconds as f64
    )
    .fetch_all(pool)
    .await?;
    Ok(devices
        .into_iter()
        .map(|device| DeviceRevocation {
            device_id: device.id,
            reject_jwts_issued_until: reject_jwts_issued_until(device.jwts_invalidated_at),
        })
        .collect())
}

/// `/.well-known/jwks.json` — public Ed25519 verification key for device JWTs.
/// Consumed by the TS api (and any other verifier) for offline signature checks.
pub async fn jwks_well_known(Extension(state): Extension<State>) -> Response {
    let body = state.device_jwt_signer.jwks();
    ([(CACHE_CONTROL, "public, max-age=3600")], Json(body)).into_response()
}
