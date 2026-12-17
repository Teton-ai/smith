use crate::State;
use crate::device::route::DEVICES_TAG;
use crate::handlers::AuthedDevice;
use crate::watchdog::{Incident, NewIncident, list_incidents, save_incident};
use axum::extract::Path;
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

/// What plex's watchdog saw before each automatic reboot of the device, newest
/// first. At most 50.
#[utoipa::path(
    get,
    path = "/devices/{device_id}/watchdog-incidents",
    params(
        ("device_id" = i32, Path),
    ),
    responses(
        (status = 200, description = "The device's watchdog incidents", body = Vec<Incident>),
        (status = 500, description = "Failed to retrieve watchdog incidents"),
    ),
    security(
        ("auth_token" = [])
    ),
    tag = DEVICES_TAG
)]
pub async fn get_incidents_for_device(
    Path(device_id): Path<i32>,
    Extension(state): Extension<State>,
) -> Result<Json<Vec<Incident>>, StatusCode> {
    list_incidents(&state.pg_pool, device_id)
        .await
        .map(Json)
        .map_err(|err| {
            error!(device_id, "Failed to get watchdog incidents: {err:?}");
            StatusCode::INTERNAL_SERVER_ERROR
        })
}
