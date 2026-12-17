use crate::State;
use crate::handlers::AuthedDevice;
use crate::watchdog::{NewIncident, save_incident};
use axum::http::StatusCode;
use axum::{Extension, Json};
use tracing::{error, info};

/// Longest rule name we take, plex names rules after their file.
const MAX_RULE_LEN: usize = 128;

/// Stores what plex's watchdog saw before it rebooted the device. Plex posts
/// it on the next boot and retries until it gets a 2xx, so a repeat is a 200.
#[utoipa::path(
    post,
    path = "/smith/watchdog/incidents",
    request_body = NewIncident,
    responses(
        (status = 200, description = "Incident stored, or already stored"),
        (status = 400, description = "Rule name empty or too long"),
        (status = 401, description = "Unknown device token"),
        (status = 500, description = "Failed to store the incident")
    ),
    security(
        ("device_token" = [])
    ),
)]
pub async fn post_incident(
    device: AuthedDevice,
    Extension(state): Extension<State>,
    Json(incident): Json<NewIncident>,
) -> StatusCode {
    if incident.rule.is_empty() || incident.rule.len() > MAX_RULE_LEN {
        return StatusCode::BAD_REQUEST;
    }
    match save_incident(&state.pg_pool, device.id, &incident).await {
        Ok(true) => {
            info!(device_id = device.id, rule = %incident.rule, id = %incident.id, "Watchdog incident stored");
            StatusCode::OK
        }
        Ok(false) => StatusCode::OK,
        Err(err) => {
            error!(device_id = device.id, id = %incident.id, "Failed to store watchdog incident: {err:?}");
            StatusCode::INTERNAL_SERVER_ERROR
        }
    }
}
