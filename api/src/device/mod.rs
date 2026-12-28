use crate::config::Config;
use crate::slack::send_slack_notification;
use models::release::Release;
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{Value, json};
use smith::utils::schema::{DeviceRegistration, DeviceRegistrationResponse};
use sqlx::types::chrono::{DateTime, Utc};
use sqlx::types::{Json as SqlxJson, chrono, ipnetwork};
use sqlx::{PgConnection, PgPool};
use std::collections::HashMap;
use std::net::IpAddr;
use std::time::Duration;
use thiserror::Error;
use tracing::{debug, error, info, warn};
use uuid::Uuid;

pub mod route;
pub mod settings;

/// The device id to look up when `identifier` is one; otherwise it is a serial number.
/// Serials can be all digits too, so anything that doesn't fit an id must stay a serial,
/// including forms `parse` would accept such as `+5` or long runs of leading zeros.
pub(crate) fn as_device_id(identifier: &str) -> Option<i32> {
    let looks_like_id = identifier.len() <= 10 && identifier.bytes().all(|b| b.is_ascii_digit());
    looks_like_id.then(|| identifier.parse().ok()).flatten()
}

#[cfg(test)]
mod as_device_id_tests {
    use super::as_device_id;

    #[test]
    fn only_digits_that_fit_an_id_are_ids() {
        assert_eq!(as_device_id("6571"), Some(6571));
        assert_eq!(as_device_id("2147483647"), Some(i32::MAX));

        for serial in [
            "2147483648",
            "3765007587",
            "000000000012",
            "+5",
            "-5",
            "",
            "serial-1",
        ] {
            assert_eq!(as_device_id(serial), None, "{serial}");
        }
    }
}

// TODO: Change this, this needs to be device and the other is PublicDevice, API type
#[derive(Debug, Serialize, utoipa::ToSchema, Clone)]
pub struct RawDevice {
    pub id: i32,
    pub serial_number: String,
    #[schema(value_type = HashMap<String, String>)]
    pub labels: SqlxJson<HashMap<String, String>>,
    pub last_ping: Option<DateTime<Utc>>,
    pub wifi_mac: Option<String>,
    pub modified_on: DateTime<Utc>,
    pub created_on: DateTime<Utc>,
    pub note: Option<String>,
    pub approved: bool,
    #[serde(serialize_with = "serialize_token_presence")]
    pub token: Option<String>,
    pub release_id: Option<i32>,
    pub target_release_id: Option<i32>,
    pub target_release_id_set_at: Option<DateTime<Utc>>,
    pub target_release_eligible_at: Option<DateTime<Utc>>,
    pub system_info: Option<serde_json::Value>,
    pub network_id: Option<i32>,
    pub current_network_id: Option<i32>,
    pub modem_id: Option<i32>,
    pub archived: bool,
    pub ip_address_id: Option<i64>,
    pub intent_version: i32,
    pub observed_intent_version: Option<i32>,
    pub network_conditions: Option<serde_json::Value>,
}

fn serialize_token_presence<S>(token: &Option<String>, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    match token {
        Some(_) => serializer.serialize_str("[REDACTED]"),
        None => serializer.serialize_none(),
    }
}

#[derive(Deserialize, Debug)]
struct IpApiResponse {
    status: String,
    country: Option<String>,
    #[serde(rename = "countryCode")]
    country_code: Option<String>,
    region: Option<String>,
    city: Option<String>,
    isp: Option<String>,
    lat: Option<f64>,
    lon: Option<f64>,
    proxy: Option<bool>,
    hosting: Option<bool>,
    continent: Option<String>,
    #[serde(rename = "continentCode")]
    continent_code: Option<String>,
}

#[derive(Debug, Deserialize, Serialize, utoipa::ToSchema)]
pub struct UpdateDeviceRelease {
    pub target_release_id: i32,
}

#[derive(Debug, Deserialize, Serialize, utoipa::ToSchema)]
pub struct ApproveDeviceBody {
    /// Assign this release on approval. If omitted, a device that does not
    /// follow latest and has no target defaults to its reported release,
    /// as soon as that release is known.
    pub target_release_id: Option<i32>,
}

#[derive(Debug, Deserialize, Serialize, utoipa::ToSchema)]
pub struct UpdateDevicesRelease {
    pub target_release_id: i32,
    pub devices: Vec<i32>,
    /// Move every device at once instead of staggering selections above the
    /// bulk threshold. Emergency use only: a site whose devices all download
    /// together can lose connectivity.
    #[serde(default)]
    pub all_at_once: bool,
}

#[derive(Debug, Deserialize, Serialize, utoipa::ToSchema)]
pub struct FollowLatestRequest {
    pub follow_latest: bool,
    /// Explicit device ids. Mutually exclusive with `labels`.
    pub devices: Option<Vec<i32>>,
    /// Label selectors as `key=value`. A device must carry *every* label listed
    /// to match. Mutually exclusive with `devices`.
    pub labels: Option<Vec<String>>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct FollowLatestUpdated {
    pub devices_updated: i64,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct Variable {
    pub id: i32,
    pub device: i32,
    pub name: String,
    pub value: String,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct NewVariable {
    pub name: String,
    pub value: String,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct Note {
    pub note: Option<String>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct DeviceLedgerItem {
    pub id: i32,
    pub timestamp: Option<chrono::DateTime<chrono::Utc>>,
    pub class: Option<String>,
    pub text: Option<String>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct DeviceLedgerItemPaginated {
    pub ledger: Vec<DeviceLedgerItem>,
    pub next: Option<String>,
    pub previous: Option<String>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct DeviceRelease {
    pub previous_release: Option<Release>,
    pub release: Option<Release>,
    pub target_release: Option<Release>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct DeviceHealth {
    pub id: i32,
    pub serial_number: String,
    pub last_ping: Option<chrono::DateTime<chrono::Utc>>,
    pub is_healthy: Option<bool>,
}

/// One recorded gap in a service's availability. `ended_at` is null while the
/// outage is still open.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct ServiceOutage {
    pub service_name: String,
    pub started_at: DateTime<Utc>,
    pub ended_at: Option<DateTime<Utc>>,
}

/// Availability of a device's services over a time window.
///
/// The outages are returned as intervals rather than a per-bucket up/down
/// series: the client draws the bands directly, so the payload stays a handful
/// of rows instead of one per service per bucket.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct DeviceUptime {
    pub from: DateTime<Utc>,
    pub to: DateTime<Utc>,
    /// Every service to draw a lane for, including ones that never went down.
    pub services: Vec<String>,
    /// Outages overlapping the window, clipped to it by the caller when drawing.
    pub outages: Vec<ServiceOutage>,
    /// When reachability history begins for this device: the later of its
    /// registration and the moment the API started recording outages. Null when
    /// the device has never checked in, in which case nothing in the window is
    /// known. Time before this is unobserved, not uptime.
    pub observed_from: Option<DateTime<Utc>>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct LabelWithValues {
    pub key: String,
    pub values: Vec<String>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct ConfiguredNetwork {
    pub network_id: i32,
    pub profile_name: String,
    pub ssid: Option<String>,
    pub name: String,
    pub password: Option<String>,
    pub security_type: Option<String>,
    pub is_network_hidden: bool,
    /// Full credential envelope; `password` above only mirrors its `psk` key.
    pub credentials: Value,
    /// EAP username, set only for enterprise profiles.
    pub identity: Option<Value>,
    pub is_active: bool,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct WifiScanResult {
    pub ssid: Option<String>,
    pub bssid: String,
    pub signal: Option<i32>,
    pub rate: Option<i32>,
    pub security: Option<String>,
    pub channel: Option<i32>,
    pub band: Option<String>,
    pub scanned_at: DateTime<Utc>,
}

#[derive(Debug, Serialize, sqlx::FromRow, utoipa::ToSchema)]
pub struct DeviceNetworkIntent {
    pub id: i32,
    pub device_id: i32,
    pub network_id: i32,
    pub ssid: Option<String>,
    pub name: String,
    pub network_type: String,
    pub security_type: Option<String>,
    pub is_network_hidden: bool,
    /// Full credential envelope from the network's `credentials` column.
    pub credentials: Value,
    /// EAP username, set only for enterprise profiles.
    pub identity: Option<Value>,
    pub priority: i32,
    pub managed_by: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct CreateIntentRequest {
    pub network_id: i32,
    pub managed_by: String,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct PatchIntentRequest {
    pub priority: Option<i32>,
    pub managed_by: Option<String>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct ApplyIntentResponse {
    pub bundle_uuid: Uuid,
    pub command_id: i32,
}

async fn update_ip_geolocation(
    ip_address: IpAddr,
    ip_id: i64,
    api_key: &str,
    pool: &PgPool,
) -> anyhow::Result<()> {
    // Build URL with HTTPS and field filtering
    let fields =
        "status,continent,continentCode,country,countryCode,region,city,lat,lon,isp,proxy,hosting";
    let url = format!(
        "https://pro.ip-api.com/json/{}?key={}&fields={}",
        ip_address, api_key, fields
    );

    // Build client with sensible timeouts
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(30))
        .build()?;

    // Simple retry logic with exponential backoff
    let mut retry_count = 0;
    const MAX_RETRIES: u32 = 3;
    const BASE_DELAY_MS: u64 = 500;

    loop {
        match client.get(&url).send().await {
            Ok(response) => {
                // Check HTTP status before parsing JSON
                if let Err(e) = response.error_for_status_ref() {
                    error!(
                        "IP-API returned HTTP error for {} (attempt {}): {}",
                        ip_address,
                        retry_count + 1,
                        e
                    );

                    if retry_count < MAX_RETRIES {
                        retry_count += 1;
                        let delay = Duration::from_millis(BASE_DELAY_MS * (1 << (retry_count - 1)));
                        tokio::time::sleep(delay).await;
                        continue;
                    } else {
                        return Err(anyhow::anyhow!(
                            "IP-API HTTP error after {} retries: {}",
                            MAX_RETRIES,
                            e
                        ));
                    }
                }

                // Parse JSON response
                match response.json::<IpApiResponse>().await {
                    Ok(api_response) => {
                        if api_response.status == "success" {
                            // Update the database with geolocation data using sqlx::query for POINT support
                            let query = r#"
                                UPDATE ip_address
                                SET
                                    continent = $2,
                                    continent_code = $3,
                                    country_code = $4,
                                    country = $5,
                                    region = $6,
                                    city = $7,
                                    isp = $8,
                                    coordinates = CASE
                                        WHEN $9::float8 IS NOT NULL AND $10::float8 IS NOT NULL
                                        THEN point($9, $10)
                                        ELSE NULL
                                    END,
                                    proxy = $11,
                                    hosting = $12,
                                    updated_at = NOW()
                                WHERE id = $1
                            "#;

                            sqlx::query(query)
                                .bind(ip_id)
                                .bind(&api_response.continent)
                                .bind(&api_response.continent_code)
                                .bind(&api_response.country_code)
                                .bind(&api_response.country)
                                .bind(&api_response.region)
                                .bind(&api_response.city)
                                .bind(&api_response.isp)
                                .bind(api_response.lon)
                                .bind(api_response.lat)
                                .bind(api_response.proxy)
                                .bind(api_response.hosting)
                                .execute(pool)
                                .await?;

                            debug!("Updated geolocation for IP {} (ID: {})", ip_address, ip_id);
                            return Ok(());
                        } else {
                            warn!(
                                "IP-API returned error status for {}: {}",
                                ip_address, api_response.status
                            );
                            return Ok(()); // Don't retry on API-level errors (e.g., invalid IP, quota exceeded)
                        }
                    }
                    Err(e) => {
                        warn!(
                            "Failed to parse IP-API JSON response for {} (attempt {}): {}",
                            ip_address,
                            retry_count + 1,
                            e
                        );

                        if retry_count < MAX_RETRIES {
                            retry_count += 1;
                            let delay =
                                Duration::from_millis(BASE_DELAY_MS * (1 << (retry_count - 1)));
                            tokio::time::sleep(delay).await;
                            continue;
                        } else {
                            return Err(anyhow::anyhow!(
                                "Failed to parse IP-API response after {} retries: {}",
                                MAX_RETRIES,
                                e
                            ));
                        }
                    }
                }
            }
            Err(e) => {
                warn!(
                    "Network error calling IP-API for {} (attempt {}): {}",
                    ip_address,
                    retry_count + 1,
                    e
                );

                if retry_count < MAX_RETRIES {
                    retry_count += 1;
                    let delay = Duration::from_millis(BASE_DELAY_MS * (1 << (retry_count - 1)));
                    tokio::time::sleep(delay).await;
                    continue;
                } else {
                    return Err(anyhow::anyhow!(
                        "Network error calling IP-API after {} retries: {}",
                        MAX_RETRIES,
                        e
                    ));
                }
            }
        }
    }
}

pub async fn register_device(
    payload: DeviceRegistration,
    pool: &PgPool,
    config: &Config,
) -> anyhow::Result<DeviceRegistrationResponse, RegistrationError> {
    let mut tx = pool.begin().await?;

    let serial_sanitized = payload
        .serial_number
        .trim()
        .trim_matches(char::is_whitespace)
        .trim_matches(char::from(0));

    let query = r#"
            WITH existing_device AS (
                SELECT id, serial_number, token, approved, false AS was_inserted
                FROM device
                WHERE serial_number = $1
            ),
            insert_if_missing AS (
                INSERT INTO device (serial_number, token)
                SELECT $1, NULL
                WHERE NOT EXISTS (SELECT 1 FROM existing_device)
                RETURNING id, serial_number, token, NULL::boolean AS approved, true AS was_inserted
            )
            SELECT id, serial_number, token, approved, was_inserted
            FROM existing_device
            UNION ALL
            SELECT id, serial_number, token, approved, was_inserted
            FROM insert_if_missing;
        "#;

    #[derive(sqlx::FromRow)]
    struct DeviceRow {
        id: i32,
        serial_number: String,
        token: Option<String>,
        approved: Option<bool>,
        was_inserted: bool,
    }

    let result: DeviceRow = sqlx::query_as::<_, DeviceRow>(query)
        .bind(serial_sanitized)
        .fetch_one(&mut *tx)
        .await?;

    if result.was_inserted {
        sqlx::query!(
            "INSERT INTO ledger (device_id, class, text) VALUES ($1, $2, $3);",
            result.id,
            "registration",
            format!("Registered {}", result.serial_number)
        )
        .execute(&mut *tx)
        .await
        .map_err(|err| {
            error!("Failed to log registration to ledger {err}");
            RegistrationError::FailedToLogInLedger
        })?;

        if let Some(slack_hook_url) = &config.slack_hook_url {
            let message = json!({
                "blocks": [
                    {
                        "type": "section",
                        "text": {
                            "type": "mrkdwn",
                            "text": format!(
                                "New device *{}* has registered via the API. Welcome to the fleet! :tada: :hardware:",
                                result.serial_number,
                            )
                        }
                    },
                ]
            });
            send_slack_notification(slack_hook_url, message).await;
        }
    }

    if result.approved == Some(true) {
        match result.token {
            Some(_) => {
                tx.rollback().await?;
                info!(
                    "Device {} is already registered, and has a token",
                    result.serial_number
                );
                return Err(RegistrationError::NotNullTokenError);
            }
            None => {
                let update_query = r#"
                    UPDATE device
                    SET token = gen_random_uuid()::text
                    WHERE serial_number = $1
                    RETURNING token;
                    "#;

                let updated_result: (String,) = sqlx::query_as(update_query)
                    .bind(serial_sanitized)
                    .fetch_one(&mut *tx)
                    .await?;

                let result_vars: Value = sqlx::query_scalar!(
                    "SELECT variables FROM variable_preset WHERE title = 'DEFAULT'"
                )
                .fetch_one(&mut *tx)
                .await
                .map_err(|err| {
                    error!("Failed to fetch variables preset {err}");
                    RegistrationError::DatabaseError(err)
                })?;

                for (name, value) in result_vars
                    .as_array()
                    .expect("error: failed to get variable as array")
                    .iter()
                    .map(|json_value| {
                        (
                            json_value
                                .get("name")
                                .and_then(|n| n.as_str())
                                .expect("error: failed to access name as string"),
                            json_value
                                .get("value")
                                .and_then(|v| v.as_str())
                                .expect("error: failed to access value as string"),
                        )
                    })
                {
                    sqlx::query!(
                        r#"INSERT INTO variable (name, value, device)
                            VALUES ($1, $2, $3)
                            ON CONFLICT (device, name)
                            DO UPDATE SET value = EXCLUDED.value"#,
                        name,
                        value,
                        result.id,
                    )
                    .execute(&mut *tx)
                    .await
                    .map_err(|err| {
                        error!("Failed to insert variable for device {err}");
                        RegistrationError::DatabaseError(err)
                    })?;
                }

                tx.commit().await?;
                return Ok(DeviceRegistrationResponse {
                    token: updated_result.0,
                });
            }
        }
    }

    tx.commit().await?;
    Err(RegistrationError::NotApprovedDevice)
}

/// A device pings `/smith/home` every 20s when idle (`smithd/src/postman/mod.rs`),
/// so this tolerates several consecutive misses before calling it down. Outages
/// shorter than this are deliberately not recorded.
const DOWNTIME_STALE_AFTER_SECS: f64 = 90.0;

/// Detection latency does not affect the recorded outage, because `started_at`
/// is backdated to the last successful ping. Only alerting freshness suffers,
/// so the sweep can be infrequent.
const DOWNTIME_SWEEP_INTERVAL_SECS: u64 = 300;

/// After a restart every device looks stale until it pings again. Wait out
/// several ping cycles before concluding anything.
const DOWNTIME_STARTUP_GRACE_SECS: u64 = 120;

/// If more than this fraction of the observable fleet looks stale at once, the
/// API or its network was down rather than the devices. Skipping the sweep is
/// far better than writing one bogus outage per device on every deploy.
const DOWNTIME_MASS_STALE_RATIO: f64 = 0.5;

/// Below this fleet size the ratio check is meaningless — one dev device being
/// switched off would trip it — so it only applies above this many devices.
const DOWNTIME_MASS_STALE_MIN_FLEET: i64 = 10;

/// Downtime is only meaningful from the moment the API began observing it.
/// A device last seen before that was never witnessed up, so claiming an
/// outage for it would be fabrication. This migration's own `installed_on` is
/// exactly that moment, which beats a config knob that can be set wrong and a
/// startup timestamp that would drift on every restart.
pub(crate) const DOWNTIME_EPOCH_MIGRATION_VERSION: i64 = 20260727000000;

/// Device reachability is stored as an outage of smithd itself, which is a real
/// systemd unit (`smithd/debian/smithd.service`), so one table and one set of
/// queries cover both reachability and per-service health.
///
/// These rows are owned exclusively by the sweeper below. smithd cannot report
/// its own death, so its state is the only one inferred from silence rather than
/// read from a device report — see `save_service_statuses`, which refuses to
/// write this name for exactly that reason.
pub const SMITHD_SERVICE_NAME: &str = "smithd";

/// Opens an outage row for every non-archived device that has gone silent and
/// does not already have one open. `started_at` is backdated to the device's
/// last ping so a coarse sweep interval still yields accurate history.
///
/// Safe to run alongside device pings and from several API replicas; see
/// `open_outages_for_stale_devices`. Each sweep also closes any open outage a
/// pinging device was left with, see `close_phantom_downtime`.
pub async fn open_downtime_for_silent_devices(pool: &PgPool) -> anyhow::Result<SweepOutcome> {
    let healed = close_phantom_downtime(pool).await?;

    let counts = sqlx::query!(
        r#"
        SELECT
            COUNT(*) FILTER (
                WHERE d.last_ping IS NOT NULL AND d.last_ping >= m.installed_on
            ) AS "observable!",
            COUNT(*) FILTER (
                WHERE d.last_ping IS NOT NULL
                  AND d.last_ping >= m.installed_on
                  AND d.last_ping < NOW() - make_interval(secs => $2::double precision)
            ) AS "stale!"
        FROM device d
        CROSS JOIN (
            SELECT installed_on FROM _sqlx_migrations WHERE version = $1
        ) m
        WHERE d.archived = false
        "#,
        DOWNTIME_EPOCH_MIGRATION_VERSION,
        DOWNTIME_STALE_AFTER_SECS,
    )
    .fetch_one(pool)
    .await?;

    if counts.observable >= DOWNTIME_MASS_STALE_MIN_FLEET {
        let stale_ratio = counts.stale as f64 / counts.observable as f64;
        if stale_ratio > DOWNTIME_MASS_STALE_RATIO {
            error!(
                stale = counts.stale,
                observable = counts.observable,
                "Skipping downtime sweep: {:.0}% of the fleet is stale at once, which means the API or its network was down, not the devices",
                stale_ratio * 100.0
            );
            return Ok(SweepOutcome { healed, opened: 0 });
        }
    }

    let mut conn = pool.acquire().await?;
    let opened = open_outages_for_stale_devices(&mut conn).await?;
    Ok(SweepOutcome { healed, opened })
}

/// What one sweep did, so the logs can tell routine openings from repairs.
#[derive(Debug)]
pub struct SweepOutcome {
    pub healed: u64,
    pub opened: u64,
}

/// The ping path closes its own outage, so any hit here is a race
/// `open_outages_for_stale_devices` missed or a cause not found yet: logged as an
/// error, not repaired quietly. `ended_at` is the sweep time, not the real recovery.
async fn close_phantom_downtime(pool: &PgPool) -> anyhow::Result<u64> {
    let healed = sqlx::query!(
        r#"
        UPDATE device_service_outage o SET ended_at = NOW()
        FROM device d
        WHERE o.device_id = d.id
          AND o.service_name = $1
          AND o.ended_at IS NULL
          AND d.archived = false
          AND d.last_ping >= NOW() - make_interval(secs => $2::double precision)
          AND d.last_ping > o.started_at
        RETURNING o.id, o.device_id, o.started_at
        "#,
        SMITHD_SERVICE_NAME,
        DOWNTIME_STALE_AFTER_SECS,
    )
    .fetch_all(pool)
    .await?;

    for outage in &healed {
        error!(
            device_id = outage.device_id,
            outage_id = outage.id,
            started_at = %outage.started_at,
            "Closed an open smithd outage on a device that is pinging"
        );
    }

    Ok(healed.len() as u64)
}

/// Locks each stale device row before inserting: a ping that lands after this
/// statement's snapshot makes Postgres re-check `last_ping` on the locked row, so
/// the device is skipped. The unique index on open rows cannot catch this, because
/// the ping closes only the rows it can see and a sweeper with an older snapshot
/// then opens another. `SKIP LOCKED` leaves a device that is mid-ping to the next
/// sweep.
///
/// Takes a bare connection so a test can keep the transaction open; the sweeper
/// runs it autocommit on a pooled connection.
async fn open_outages_for_stale_devices(conn: &mut PgConnection) -> anyhow::Result<u64> {
    let opened = sqlx::query!(
        r#"
        WITH stale AS (
            SELECT d.id, d.last_ping
            FROM device d
            CROSS JOIN (
                SELECT installed_on FROM _sqlx_migrations WHERE version = $1
            ) m
            WHERE d.archived = false
              AND d.last_ping IS NOT NULL
              AND d.last_ping >= m.installed_on
              AND d.last_ping < NOW() - make_interval(secs => $2::double precision)
              AND NOT EXISTS (
                  SELECT 1 FROM device_service_outage o
                  WHERE o.device_id = d.id
                    AND o.service_name = $3
                    AND o.ended_at IS NULL
              )
            FOR UPDATE OF d SKIP LOCKED
        )
        INSERT INTO device_service_outage (device_id, service_name, started_at)
        SELECT id, $3, last_ping FROM stale
        ON CONFLICT DO NOTHING
        "#,
        DOWNTIME_EPOCH_MIGRATION_VERSION,
        DOWNTIME_STALE_AFTER_SECS,
        SMITHD_SERVICE_NAME,
    )
    .execute(conn)
    .await?
    .rows_affected();

    Ok(opened)
}

/// Runs the downtime sweep on its own task so it never sits in the path of a
/// device's `/smith/home` request or its command fetch.
pub fn spawn_downtime_sweeper(pool: PgPool) {
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(DOWNTIME_STARTUP_GRACE_SECS)).await;

        let mut ticker = tokio::time::interval(Duration::from_secs(DOWNTIME_SWEEP_INTERVAL_SECS));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            ticker.tick().await;
            match open_downtime_for_silent_devices(&pool).await {
                Ok(SweepOutcome {
                    healed: 0,
                    opened: 0,
                }) => debug!("Downtime sweep found no newly silent devices"),
                Ok(SweepOutcome { healed, opened }) => {
                    info!(
                        "Downtime sweep opened {opened} outage(s), closed {healed} phantom outage(s)"
                    )
                }
                Err(err) => error!("Downtime sweep failed: {err:?}"),
            }
        }
    });
}

/// Reconciles the outage a device just recovered from, given the ping timestamp
/// it replaced.
///
/// Runs inside the caller's transaction on purpose: the `UPDATE device` that
/// produced `previous_last_ping` holds a row lock on that device, which
/// serializes concurrent pings for the same device and keeps the one-open-row
/// invariant intact without any extra locking.
async fn close_open_downtime(
    device_id: i32,
    previous_last_ping: DateTime<Utc>,
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
) -> anyhow::Result<()> {
    let closed = sqlx::query!(
        "UPDATE device_service_outage SET ended_at = NOW()
         WHERE device_id = $1 AND service_name = $2 AND ended_at IS NULL",
        device_id,
        SMITHD_SERVICE_NAME,
    )
    .execute(&mut **tx)
    .await?
    .rows_affected();

    if closed == 0 {
        // The device recovered before any sweep noticed it was gone, so record
        // the already-finished outage rather than losing it entirely — but only
        // from the observation epoch onwards, on the same terms as the sweeper.
        // A ping that replaces a pre-epoch one closes a gap nobody witnessed.
        sqlx::query!(
            "INSERT INTO device_service_outage (device_id, service_name, started_at, ended_at)
             SELECT $1, $2, $3, NOW()
             WHERE $3 >= (SELECT installed_on FROM _sqlx_migrations WHERE version = $4)",
            device_id,
            SMITHD_SERVICE_NAME,
            previous_last_ping,
            DOWNTIME_EPOCH_MIGRATION_VERSION,
        )
        .execute(&mut **tx)
        .await?;
    }

    Ok(())
}

async fn resolve_ip_id(ip: IpAddr, pool: &PgPool) -> Result<(i64, bool), sqlx::Error> {
    let ip_network: ipnetwork::IpNetwork = ip.into();

    // SELECT first to avoid burning an IDENTITY sequence value on every ping —
    // ON CONFLICT DO NOTHING still advances the sequence on conflict.
    let existing = sqlx::query!(
        r#"
            SELECT id,
                   CASE
                       WHEN updated_at < NOW() - INTERVAL '24 hours' THEN true
                       ELSE false
                   END as needs_update
            FROM ip_address
            WHERE ip_address = $1
        "#,
        ip_network
    )
    .fetch_optional(pool)
    .await?;

    match existing {
        Some(record) => Ok((record.id, record.needs_update.unwrap_or(false))),
        None => {
            let inserted = sqlx::query!(
                "INSERT INTO ip_address (ip_address, created_at) VALUES ($1, NOW()) ON CONFLICT (ip_address) DO NOTHING RETURNING id",
                ip_network
            )
            .fetch_optional(pool)
            .await?;
            match inserted {
                Some(record) => Ok((record.id, true)),
                None => {
                    // Concurrent insert won the race; fetch the now-existing row.
                    let row = sqlx::query!(
                        "SELECT id FROM ip_address WHERE ip_address = $1",
                        ip_network
                    )
                    .fetch_one(pool)
                    .await?;
                    Ok((row.id, true))
                }
            }
        }
    }
}

async fn update_device_ping_with_ip(
    device_id: i32,
    ip_id: i64,
    pool: &PgPool,
) -> anyhow::Result<()> {
    // Fast path for non-stale pings: one autocommit UPDATE without BEGIN/COMMIT.
    // Stale devices match 0 rows here so last_ping is never updated without
    // atomically closing/recording the outage in the fallback transaction.
    // This commit does not wait for the WAL flush: the write holds a /home
    // permit, so slow flushes would shed check-ins, and a ping lost in a
    // database crash is replaced by the next poll.
    let updated = sqlx::query!(
        r#"
        UPDATE device SET last_ping = NOW(), ip_address_id = $2
        WHERE id = $1
          AND NOT COALESCE(last_ping < NOW() - make_interval(secs => $3::double precision), FALSE)
        RETURNING set_config('synchronous_commit', 'off', true)
        "#,
        device_id,
        ip_id,
        DOWNTIME_STALE_AFTER_SECS,
    )
    .fetch_optional(pool)
    .await?;
    if updated.is_some() {
        return Ok(());
    }

    let mut tx = pool.begin().await?;
    let ping = sqlx::query!(
        r#"
        WITH prev AS (
            SELECT id, last_ping FROM device WHERE id = $1 FOR NO KEY UPDATE
        )
        UPDATE device d SET last_ping = NOW(), ip_address_id = $2
        FROM prev
        WHERE d.id = prev.id
        RETURNING
            prev.last_ping AS previous_last_ping,
            (prev.last_ping < NOW() - make_interval(secs => $3::double precision)) AS was_stale
        "#,
        device_id,
        ip_id,
        DOWNTIME_STALE_AFTER_SECS,
    )
    .fetch_optional(&mut *tx)
    .await?;

    if let Some(ping) = ping
        && ping.was_stale.unwrap_or(false)
        && let Some(previous) = ping.previous_last_ping
    {
        close_open_downtime(device_id, previous, &mut tx).await?;
    }

    tx.commit().await?;
    Ok(())
}

fn is_foreign_key_violation(err: &anyhow::Error) -> bool {
    matches!(
        err.downcast_ref::<sqlx::Error>(),
        Some(sqlx::Error::Database(db_err)) if db_err.code().as_deref() == Some("23503")
    )
}

async fn record_device_ping_ip(
    device_id: i32,
    ip: IpAddr,
    pool: &PgPool,
    cache: Option<&crate::smith::HomeCache>,
) -> anyhow::Result<(i64, bool)> {
    // Resolve and commit the ip_address row before caching or opening the
    // device transaction so HomeCache never holds an uncommitted id.
    let (mut ip_id, mut should_update_geolocation, from_cache) =
        if let Some(cached_id) = cache.and_then(|c| c.get_ip_id(ip)) {
            (cached_id, false, true)
        } else {
            let (id, needs_geo) = resolve_ip_id(ip, pool).await?;
            if let Some(cache) = cache {
                cache.insert_ip_id(ip, id);
            }
            (id, needs_geo, false)
        };

    if let Err(err) = update_device_ping_with_ip(device_id, ip_id, pool).await {
        if from_cache && is_foreign_key_violation(&err) {
            if let Some(cache) = cache {
                cache.invalidate_ip_id(ip);
            }
            let (fresh_id, needs_geo) = resolve_ip_id(ip, pool).await?;
            if let Some(cache) = cache {
                cache.insert_ip_id(ip, fresh_id);
            }
            ip_id = fresh_id;
            should_update_geolocation = needs_geo;
            update_device_ping_with_ip(device_id, ip_id, pool).await?;
        } else {
            return Err(err);
        }
    }

    Ok((ip_id, should_update_geolocation))
}

pub async fn save_last_ping_with_ip(
    device_id: i32,
    ip_address: Option<IpAddr>,
    pool: &PgPool,
    config: &Config,
    cache: Option<&crate::smith::HomeCache>,
) -> anyhow::Result<()> {
    match ip_address {
        Some(ip) => {
            let (ip_id, should_update_geolocation) =
                record_device_ping_ip(device_id, ip, pool, cache).await?;

            // If geolocation data needs updating and API key is available, spawn a background task
            if should_update_geolocation {
                if let Some(api_key) = &config.ip_api_key {
                    let pool_clone = pool.clone();
                    let api_key_clone = api_key.clone();
                    tokio::spawn(async move {
                        if let Err(e) =
                            update_ip_geolocation(ip, ip_id, &api_key_clone, &pool_clone).await
                        {
                            error!("Failed to update geolocation for IP {}: {}", ip, e);
                        }
                    });
                } else {
                    debug!(
                        "IP-API key not configured, skipping geolocation update for IP {}",
                        ip
                    );
                }
            }
        }
        None => record_ping_without_ip(device_id, pool).await?,
    }
    Ok(())
}

/// Split out of `save_last_ping_with_ip` so tests can drive the real ping path
/// without building a `Config`, which only the IP branch reads.
async fn record_ping_without_ip(device_id: i32, pool: &PgPool) -> anyhow::Result<()> {
    let updated = sqlx::query!(
        r#"
        UPDATE device SET last_ping = NOW()
        WHERE id = $1
          AND NOT COALESCE(last_ping < NOW() - make_interval(secs => $2::double precision), FALSE)
        "#,
        device_id,
        DOWNTIME_STALE_AFTER_SECS,
    )
    .execute(pool)
    .await?;
    if updated.rows_affected() > 0 {
        return Ok(());
    }

    let mut tx = pool.begin().await?;
    let ping = sqlx::query!(
        r#"
        WITH prev AS (
            SELECT id, last_ping FROM device WHERE id = $1 FOR NO KEY UPDATE
        )
        UPDATE device d SET last_ping = NOW()
        FROM prev
        WHERE d.id = prev.id
        RETURNING
            prev.last_ping AS previous_last_ping,
            (prev.last_ping < NOW() - make_interval(secs => $2::double precision)) AS was_stale
        "#,
        device_id,
        DOWNTIME_STALE_AFTER_SECS,
    )
    .fetch_optional(&mut *tx)
    .await?;

    if let Some(ping) = ping
        && ping.was_stale.unwrap_or(false)
        && let Some(previous) = ping.previous_last_ping
    {
        close_open_downtime(device_id, previous, &mut tx).await?;
    }

    tx.commit().await?;
    Ok(())
}

/// Floor of the per-IP download limit when the IP has no override.
pub const MIN_CONCURRENT_DOWNLOADS: i64 = 5;

/// Without an override, an IP downloads at most one stagger bucket's share of
/// its devices at once (5% with 20 buckets), and never fewer than the floor.
fn default_download_limit(active_devices: i64) -> i64 {
    let buckets = crate::deployment::STAGGER_MAX_BUCKETS as i64;
    MIN_CONCURRENT_DOWNLOADS.max((active_devices + buckets - 1) / buckets)
}

pub struct DevicePollState {
    pub release_id: Option<i32>,
    target_release_id: Option<i32>,
    target_release_id_set_at: Option<DateTime<Utc>>,
    target_release_eligible_at: Option<DateTime<Utc>>,
    download_slot_release_id: Option<i32>,
    download_slot_at: Option<DateTime<Utc>>,
    ip_address_id: Option<i64>,
    pub settings_version: i32,
    pub approved: bool,
    pub archived: bool,
    pub has_token: bool,
    now: DateTime<Utc>,
}

impl DevicePollState {
    /// A slot from an earlier assignment of the same release (retargeted away
    /// and back) was never checked against the IP's current holders.
    fn holds_slot_for(&self, target: i32) -> bool {
        self.download_slot_release_id == Some(target)
            && match (self.download_slot_at, self.target_release_id_set_at) {
                (Some(slot_at), Some(set_at)) => slot_at >= set_at,
                (Some(_), None) => true,
                (None, _) => false,
            }
    }

    pub fn is_active(&self) -> bool {
        self.approved && !self.archived && self.has_token
    }

    pub fn ip_address_id(&self) -> Option<i64> {
        self.ip_address_id
    }

    pub fn needs_auto_apply_settings(&self) -> bool {
        self.settings_version == 0 && !self.archived
    }

    /// Seconds since the device could first move to its target: when the target
    /// was set, or when its staggered bucket opened if that came later.
    fn seconds_since_eligible(&self) -> Option<f64> {
        let set_at = self.target_release_id_set_at?;
        let since = self
            .target_release_eligible_at
            .map_or(set_at, |eligible_at| eligible_at.max(set_at));
        Some(((self.now - since).num_milliseconds() as f64 / 1000.0).max(0.0))
    }
}

enum SlotCheck {
    Granted,
    /// The IP's slots are taken, or another poll on the IP is checking them.
    Waiting,
    Error,
}

impl SlotCheck {
    fn label(&self) -> &'static str {
        match self {
            SlotCheck::Granted => "granted",
            SlotCheck::Waiting => "waiting",
            SlotCheck::Error => "error",
        }
    }
}

#[derive(Debug, PartialEq)]
enum TargetDecision {
    Answer(Option<i32>),
    NeedsSlot {
        ip_address_id: i64,
        target: i32,
        current: i32,
    },
}

/// A target whose staggered bucket hasn't opened is answered with the current
/// release rather than nothing: smithd keeps its cached target when told
/// nothing. A holder is never told to give its target back, even when its
/// slot has stopped counting against the IP.
fn decide_target(row: &DevicePollState) -> TargetDecision {
    let (Some(target), Some(current)) = (row.target_release_id, row.release_id) else {
        return TargetDecision::Answer(row.target_release_id);
    };
    if target == current {
        return TargetDecision::Answer(Some(target));
    }
    if row
        .target_release_eligible_at
        .is_some_and(|at| at > row.now)
    {
        return TargetDecision::Answer(Some(current));
    }
    if row.holds_slot_for(target) {
        return TargetDecision::Answer(Some(target));
    }
    match row.ip_address_id {
        Some(ip_address_id) => TargetDecision::NeedsSlot {
            ip_address_id,
            target,
            current,
        },
        None => TargetDecision::Answer(Some(target)),
    }
}

/// Takes a download slot for `device_id` if its IP has one free. The IP row
/// lock serializes grants so concurrent polls cannot overshoot the limit.
async fn try_take_download_slot(
    pool: &PgPool,
    device_id: i32,
    ip_address_id: i64,
    target: i32,
) -> sqlx::Result<bool> {
    let mut tx = pool.begin().await?;
    // The pool's 10 s lock wait would hold the IP lock past smithd's /home
    // timeout and queue every other device on the IP behind it.
    sqlx::query(crate::home::RESULT_TX_TIMEOUTS)
        .execute(&mut *tx)
        .await?;
    // NO KEY: still serializes grants, but does not block the FK check of a
    // ping that moves a device onto this IP.
    let ip = sqlx::query!(
        "SELECT max_concurrent_downloads FROM ip_address WHERE id = $1 FOR NO KEY UPDATE",
        ip_address_id
    )
    .fetch_one(&mut *tx)
    .await?;

    // Offline and long-stuck holders stop blocking the site. A fresh grant
    // counts before its ping is saved: /home saves last_ping after answering.
    // Dead devices still assigned to the IP would inflate the default limit,
    // so only those seen in the last day size it.
    let counts = sqlx::query!(
        r#"SELECT
            COUNT(*) FILTER (
                WHERE id <> $2
                  AND download_slot_release_id = target_release_id
                  AND download_slot_at >= COALESCE(target_release_id_set_at, '-infinity')
                  AND release_id IS DISTINCT FROM target_release_id
                  AND (last_ping > NOW() - INTERVAL '5 minutes'
                       OR download_slot_at > NOW() - INTERVAL '5 minutes')
                  AND download_slot_at > NOW() - INTERVAL '2 hours'
            ) AS "holders!",
            COUNT(*) FILTER (WHERE last_ping > NOW() - INTERVAL '1 day') AS "active!"
        FROM device
        WHERE ip_address_id = $1 AND archived = false"#,
        ip_address_id,
        device_id
    )
    .fetch_one(&mut *tx)
    .await?;
    let limit = ip
        .max_concurrent_downloads
        .map_or_else(|| default_download_limit(counts.active), i64::from);

    let granted = counts.holders < limit;
    if granted {
        sqlx::query!(
            // Stamped after the IP lock wait, not at transaction start, so a
            // retarget that commits during the wait cannot make this slot stale.
            "UPDATE device SET download_slot_release_id = $2, download_slot_at = clock_timestamp()
             WHERE id = $1",
            device_id,
            target
        )
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(granted)
}

/// Loads the fields `/smith/home` needs from `device` in a single PK lookup so
/// active-device checks, settings auto-apply, target release selection, and
/// release-id persistence do not re-read the same row.
pub async fn load_device_poll_state(
    device_id: i32,
    pool: &PgPool,
) -> Result<Option<DevicePollState>, sqlx::Error> {
    sqlx::query_as!(
        DevicePollState,
        r#"SELECT release_id, target_release_id, target_release_id_set_at,
            target_release_eligible_at, download_slot_release_id, download_slot_at,
            ip_address_id, settings_version, approved, archived,
            (token IS NOT NULL) AS "has_token!", NOW() AS "now!"
        FROM device WHERE id = $1"#,
        device_id
    )
    .fetch_optional(pool)
    .await
}

/// Resolves the target release from an already-loaded `DevicePollState`.
pub async fn resolve_target_release(
    device_id: i32,
    row: &DevicePollState,
    pool: &PgPool,
    cache: Option<&crate::smith::HomeCache>,
) -> Option<i32> {
    match decide_target(row) {
        TargetDecision::Answer(answer) => answer,
        TargetDecision::NeedsSlot {
            ip_address_id,
            target,
            current,
        } => {
            let check = check_download_slot(device_id, ip_address_id, target, pool, cache).await;
            metrics::increment_counter!("smith_download_slot_checks_total", "outcome" => check.label());
            match check {
                SlotCheck::Granted => {
                    if let Some(waited) = row.seconds_since_eligible() {
                        metrics::histogram!("smith_download_slot_wait_seconds", waited);
                    }
                    Some(target)
                }
                SlotCheck::Waiting | SlotCheck::Error => Some(current),
            }
        }
    }
}

async fn check_download_slot(
    device_id: i32,
    ip_address_id: i64,
    target: i32,
    pool: &PgPool,
    cache: Option<&crate::smith::HomeCache>,
) -> SlotCheck {
    if cache.is_some_and(|c| c.is_download_slot_full(ip_address_id)) {
        return SlotCheck::Waiting;
    }
    let _slot_guard = match cache {
        Some(cache) => {
            let Some(guard) = cache.try_enter_download_slot_check(ip_address_id) else {
                return SlotCheck::Waiting;
            };
            if cache.is_download_slot_full(ip_address_id) {
                return SlotCheck::Waiting;
            }
            Some(guard)
        }
        None => None,
    };
    match try_take_download_slot(pool, device_id, ip_address_id, target).await {
        Ok(true) => SlotCheck::Granted,
        Ok(false) => {
            if let Some(cache) = cache {
                cache.mark_download_slot_full(ip_address_id);
            }
            SlotCheck::Waiting
        }
        Err(err) => {
            tracing::error!(device_id, "Failed to take a download slot: {err:?}");
            SlotCheck::Error
        }
    }
}

/// The release a polling device should be on. Never fails the poll: when a
/// slot cannot be decided the device is told to stay on its current release.
#[cfg(test)]
pub async fn get_target_release(device_id: i32, pool: &PgPool) -> Option<i32> {
    let row = load_device_poll_state(device_id, pool)
        .await
        .inspect_err(|err| tracing::error!(device_id, "Failed to load device poll state: {err:?}"))
        .ok()??;
    resolve_target_release(device_id, &row, pool, None).await
}

/// Complete approval's default target once the installed release is known.
/// Never replace an explicit target or opt a device out of fleet rollouts.
pub(super) async fn initialize_approved_target(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    device_id: i32,
) -> sqlx::Result<bool> {
    let result = sqlx::query!(
        "UPDATE device SET target_release_id = release_id,
            target_release_id_set_at = NOW(), target_release_eligible_at = NULL
         WHERE id = $1 AND approved AND NOT follow_latest
           AND target_release_id IS NULL AND release_id IS NOT NULL",
        device_id
    )
    .execute(&mut **tx)
    .await?;
    Ok(result.rows_affected() > 0)
}

pub async fn save_release_id(
    device_id: i32,
    release_id: Option<i32>,
    pool: &PgPool,
) -> anyhow::Result<()> {
    if let Some(new_release_id) = release_id {
        let mut tx = pool.begin().await?;

        let current = sqlx::query!("SELECT release_id FROM device WHERE id = $1", device_id)
            .fetch_one(&mut *tx)
            .await?;

        if current.release_id != Some(new_release_id) {
            sqlx::query!(
                "UPDATE device SET release_id = $1 WHERE id = $2",
                new_release_id,
                device_id,
            )
            .execute(&mut *tx)
            .await?;

            if let Some(previous_release_id) = current.release_id {
                sqlx::query!(
                    "
                        INSERT INTO device_release_upgrades
                        (device_id, previous_release_id, upgraded_release_id)
                        VALUES ($1, $2, $3)
                        ",
                    device_id,
                    previous_release_id,
                    new_release_id
                )
                .execute(&mut *tx)
                .await?;
            }

            initialize_approved_target(&mut tx, device_id).await?;
        }

        tx.commit().await?;
    }
    Ok(())
}

#[derive(Error, Debug)]
pub enum RegistrationError {
    #[error("Database error")]
    DatabaseError(#[from] sqlx::Error),
    #[error("Failed to update identifiers")]
    UpdateIdentifiersError(#[from] anyhow::Error),
    #[error("Token is not null")]
    NotNullTokenError,
    #[error("Device is not approved to get a token")]
    NotApprovedDevice,
    #[error("Failed to log in ledger")]
    FailedToLogInLedger,
}

/// Logs `synchronous_commit` as each later write to `table` commits: a deferred
/// trigger runs just before the commit, which is when Postgres reads the setting.
#[cfg(test)]
pub(crate) async fn record_commit_modes(pool: &PgPool, table: &str) -> anyhow::Result<()> {
    sqlx::raw_sql(&format!(
        "CREATE TABLE commit_mode (id SERIAL PRIMARY KEY, mode TEXT NOT NULL);
         CREATE FUNCTION log_commit_mode() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
             INSERT INTO commit_mode (mode) VALUES (current_setting('synchronous_commit'));
             RETURN NULL;
         END $$;
         CREATE CONSTRAINT TRIGGER log_commit_mode AFTER INSERT OR UPDATE ON {table}
         DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION log_commit_mode();"
    ))
    .execute(pool)
    .await?;
    Ok(())
}

#[cfg(test)]
pub(crate) async fn commit_modes(pool: &PgPool) -> anyhow::Result<Vec<String>> {
    Ok(
        sqlx::query_scalar("SELECT mode FROM commit_mode ORDER BY id")
            .fetch_all(pool)
            .await?,
    )
}

/// Run against the compose Postgres (it has pg_partman and allows CREATE DATABASE):
/// `DATABASE_URL=postgres://postgres:postgres@localhost:5432/postgres \
///  cargo test -p api downtime_tests -- --ignored --test-threads=1`.
/// Serial, because the migrations of several fresh test databases collide on
/// cluster-wide catalogs when run at once ("tuple concurrently updated").
#[cfg(test)]
mod downtime_tests {
    use super::*;

    /// A fresh test database installs every migration "now", which would put the
    /// observation epoch after any ping these tests can fabricate.
    async fn backdate_epoch(pool: &PgPool) -> anyhow::Result<()> {
        sqlx::query(
            "UPDATE _sqlx_migrations SET installed_on = NOW() - INTERVAL '1 day' WHERE version = $1",
        )
        .bind(DOWNTIME_EPOCH_MIGRATION_VERSION)
        .execute(pool)
        .await?;
        Ok(())
    }

    async fn insert_device(pool: &PgPool, serial: &str, ping_age_secs: f64) -> anyhow::Result<i32> {
        Ok(sqlx::query_scalar(
            "INSERT INTO device (serial_number, approved, last_ping)
             VALUES ($1, true, NOW() - make_interval(secs => $2)) RETURNING id",
        )
        .bind(serial)
        .bind(ping_age_secs)
        .fetch_one(pool)
        .await?)
    }

    async fn outages(
        pool: &PgPool,
        device_id: i32,
    ) -> anyhow::Result<Vec<(DateTime<Utc>, Option<DateTime<Utc>>)>> {
        Ok(sqlx::query_as(
            "SELECT started_at, ended_at FROM device_service_outage
             WHERE device_id = $1 AND service_name = $2 ORDER BY id",
        )
        .bind(device_id)
        .bind(SMITHD_SERVICE_NAME)
        .fetch_all(pool)
        .await?)
    }

    /// Waits until the spawned ping has finished or is parked on a row lock, so a
    /// test never commits the other side before the ping has had its chance to run.
    async fn settle(
        pool: &PgPool,
        ping: &tokio::task::JoinHandle<anyhow::Result<()>>,
    ) -> anyhow::Result<()> {
        for _ in 0..500 {
            if ping.is_finished() {
                return Ok(());
            }
            let blocked: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM pg_stat_activity
                 WHERE datname = current_database() AND wait_event_type = 'Lock'",
            )
            .fetch_one(pool)
            .await?;
            if blocked > 0 {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        anyhow::bail!("ping neither finished nor blocked within 5 s")
    }

    async fn last_ping(pool: &PgPool, device_id: i32) -> anyhow::Result<DateTime<Utc>> {
        Ok(
            sqlx::query_scalar("SELECT last_ping FROM device WHERE id = $1")
                .bind(device_id)
                .fetch_one(pool)
                .await?,
        )
    }

    #[sqlx::test]
    #[ignore = "needs the compose Postgres; run with --test-threads=1"]
    async fn sweeper_then_recovery_ping_leaves_one_closed_outage(
        pool: PgPool,
    ) -> anyhow::Result<()> {
        backdate_epoch(&pool).await?;
        let device_id = insert_device(&pool, "sweeper-vs-ping", 120.0).await?;

        let mut sweeper = pool.begin().await?;
        assert_eq!(open_outages_for_stale_devices(&mut sweeper).await?, 1);

        let ping = tokio::spawn({
            let pool = pool.clone();
            async move { record_ping_without_ip(device_id, &pool).await }
        });
        settle(&pool, &ping).await?;
        sweeper.commit().await?;
        ping.await??;

        let rows = outages(&pool, device_id).await?;
        assert_eq!(rows.len(), 1, "expected one outage row, got {rows:?}");
        assert!(rows[0].1.is_some(), "outage still open: {rows:?}");
        Ok(())
    }

    #[sqlx::test]
    #[ignore = "needs the compose Postgres; run with --test-threads=1"]
    async fn sweep_closes_open_outage_on_pinging_device(pool: PgPool) -> anyhow::Result<()> {
        backdate_epoch(&pool).await?;
        let pinging = insert_device(&pool, "pinging", 10.0).await?;
        let silent = insert_device(&pool, "silent", 120.0).await?;
        sqlx::query(
            "INSERT INTO device_service_outage (device_id, service_name, started_at)
             VALUES ($1, $2, NOW() - INTERVAL '1 hour')",
        )
        .bind(pinging)
        .bind(SMITHD_SERVICE_NAME)
        .execute(&pool)
        .await?;
        sqlx::query(
            "INSERT INTO device_service_outage (device_id, service_name, started_at)
             SELECT id, $2, last_ping FROM device WHERE id = $1",
        )
        .bind(silent)
        .bind(SMITHD_SERVICE_NAME)
        .execute(&pool)
        .await?;

        let outcome = open_downtime_for_silent_devices(&pool).await?;
        assert_eq!((outcome.healed, outcome.opened), (1, 0));

        let pinging_rows = outages(&pool, pinging).await?;
        assert_eq!(pinging_rows.len(), 1);
        assert!(pinging_rows[0].1.is_some(), "phantom left open");
        let silent_rows = outages(&pool, silent).await?;
        assert_eq!(silent_rows.len(), 1);
        assert!(silent_rows[0].1.is_none(), "real outage was closed");
        Ok(())
    }

    #[sqlx::test]
    #[ignore = "needs the compose Postgres; run with --test-threads=1"]
    async fn ping_in_flight_is_skipped_by_sweeper(pool: PgPool) -> anyhow::Result<()> {
        backdate_epoch(&pool).await?;
        let device_id = insert_device(&pool, "mid-ping", 120.0).await?;

        // A ping holds the device row from its UPDATE until it commits.
        let mut ping = pool.begin().await?;
        sqlx::query("SELECT id FROM device WHERE id = $1 FOR UPDATE")
            .bind(device_id)
            .execute(&mut *ping)
            .await?;

        let mut conn = pool.acquire().await?;
        assert_eq!(open_outages_for_stale_devices(&mut conn).await?, 0);
        ping.rollback().await?;
        assert_eq!(open_outages_for_stale_devices(&mut conn).await?, 1);
        Ok(())
    }

    #[sqlx::test]
    #[ignore = "needs the compose Postgres; run with --test-threads=1"]
    async fn concurrent_sweepers_open_one_outage(pool: PgPool) -> anyhow::Result<()> {
        backdate_epoch(&pool).await?;
        let device_id = insert_device(&pool, "two-sweepers", 120.0).await?;

        let mut first = pool.begin().await?;
        assert_eq!(open_outages_for_stale_devices(&mut first).await?, 1);
        let mut second = pool.acquire().await?;
        assert_eq!(open_outages_for_stale_devices(&mut second).await?, 0);
        first.commit().await?;

        let rows = outages(&pool, device_id).await?;
        assert_eq!(rows.len(), 1, "expected one outage row, got {rows:?}");
        assert!(rows[0].1.is_none());

        record_ping_without_ip(device_id, &pool).await?;
        let rows = outages(&pool, device_id).await?;
        assert_eq!(rows.len(), 1, "expected one outage row, got {rows:?}");
        assert!(rows[0].1.is_some(), "outage still open: {rows:?}");
        Ok(())
    }

    #[sqlx::test]
    #[ignore = "needs the compose Postgres; run with --test-threads=1"]
    async fn silent_device_gets_one_outage_and_ping_closes_it(pool: PgPool) -> anyhow::Result<()> {
        backdate_epoch(&pool).await?;
        let device_id = insert_device(&pool, "silent", 120.0).await?;
        let silent_since = last_ping(&pool, device_id).await?;

        let mut conn = pool.acquire().await?;
        assert_eq!(open_outages_for_stale_devices(&mut conn).await?, 1);
        assert_eq!(open_outages_for_stale_devices(&mut conn).await?, 0);
        assert_eq!(outages(&pool, device_id).await?, vec![(silent_since, None)]);

        record_ping_without_ip(device_id, &pool).await?;
        let rows = outages(&pool, device_id).await?;
        assert_eq!(rows.len(), 1, "expected one outage row, got {rows:?}");
        assert_eq!(rows[0].0, silent_since);
        assert!(rows[0].1.is_some(), "outage still open: {rows:?}");
        Ok(())
    }

    #[sqlx::test]
    #[ignore = "needs the compose Postgres; run with --test-threads=1"]
    async fn recovered_before_sweep_records_closed_outage(pool: PgPool) -> anyhow::Result<()> {
        backdate_epoch(&pool).await?;
        let device_id = insert_device(&pool, "quick-recovery", 120.0).await?;
        let silent_since = last_ping(&pool, device_id).await?;

        record_ping_without_ip(device_id, &pool).await?;
        let rows = outages(&pool, device_id).await?;
        assert_eq!(rows.len(), 1, "expected one outage row, got {rows:?}");
        assert_eq!(rows[0].0, silent_since);
        assert!(rows[0].1.is_some(), "outage still open: {rows:?}");
        Ok(())
    }

    #[sqlx::test]
    #[ignore = "needs the compose Postgres; run with --test-threads=1"]
    async fn ping_with_ip_fast_path_and_stale_recovery(pool: PgPool) -> anyhow::Result<()> {
        backdate_epoch(&pool).await?;
        let ip_a: i64 = sqlx::query_scalar(
            "INSERT INTO ip_address (ip_address) VALUES ('203.0.113.10') RETURNING id",
        )
        .fetch_one(&pool)
        .await?;
        let ip_b: i64 = sqlx::query_scalar(
            "INSERT INTO ip_address (ip_address) VALUES ('203.0.113.11') RETURNING id",
        )
        .fetch_one(&pool)
        .await?;

        // 1. Fresh device takes the autocommit fast path and opens no outage.
        let fresh_id = insert_device(&pool, "fresh-with-ip", 10.0).await?;
        update_device_ping_with_ip(fresh_id, ip_a, &pool).await?;
        let saved_ip: Option<i64> =
            sqlx::query_scalar("SELECT ip_address_id FROM device WHERE id = $1")
                .bind(fresh_id)
                .fetch_one(&pool)
                .await?;
        assert_eq!(saved_ip, Some(ip_a));
        assert!(outages(&pool, fresh_id).await?.is_empty());

        // 2. First-ever ping (NULL last_ping) also takes the fast path without opening an outage.
        let never_seen_id: i32 = sqlx::query_scalar(
            "INSERT INTO device (serial_number, last_ping) VALUES ('null-ping-ip', NULL) RETURNING id",
        )
        .fetch_one(&pool)
        .await?;
        update_device_ping_with_ip(never_seen_id, ip_a, &pool).await?;
        let (null_saved_ip, null_last_ping): (Option<i64>, Option<DateTime<Utc>>) =
            sqlx::query_as("SELECT ip_address_id, last_ping FROM device WHERE id = $1")
                .bind(never_seen_id)
                .fetch_one(&pool)
                .await?;
        assert_eq!(null_saved_ip, Some(ip_a));
        assert!(null_last_ping.is_some());
        assert!(outages(&pool, never_seen_id).await?.is_empty());

        // 3. Stale device falls back to the transaction path, updates IP, and closes one outage.
        let stale_id = insert_device(&pool, "stale-with-ip", 120.0).await?;
        let silent_since = last_ping(&pool, stale_id).await?;
        update_device_ping_with_ip(stale_id, ip_b, &pool).await?;
        let stale_saved_ip: Option<i64> =
            sqlx::query_scalar("SELECT ip_address_id FROM device WHERE id = $1")
                .bind(stale_id)
                .fetch_one(&pool)
                .await?;
        assert_eq!(stale_saved_ip, Some(ip_b));
        let rows = outages(&pool, stale_id).await?;
        assert_eq!(rows.len(), 1, "expected one outage row, got {rows:?}");
        assert_eq!(rows[0].0, silent_since);
        assert!(rows[0].1.is_some(), "outage still open: {rows:?}");
        Ok(())
    }

    #[sqlx::test]
    #[ignore = "needs the compose Postgres; run with --test-threads=1"]
    async fn only_the_ping_commit_skips_the_wal_flush(
        options: sqlx::postgres::PgPoolOptions,
        connect: sqlx::postgres::PgConnectOptions,
    ) -> anyhow::Result<()> {
        // One connection, so a setting that outlived the ping would show up below.
        let pool = options.max_connections(1).connect_with(connect).await?;
        backdate_epoch(&pool).await?;
        let ip: i64 = sqlx::query_scalar(
            "INSERT INTO ip_address (ip_address) VALUES ('203.0.113.12') RETURNING id",
        )
        .fetch_one(&pool)
        .await?;
        let fresh = insert_device(&pool, "async-ping", 10.0).await?;
        let stale = insert_device(&pool, "sync-recovery", 120.0).await?;
        record_commit_modes(&pool, "device").await?;

        update_device_ping_with_ip(fresh, ip, &pool).await?;
        update_device_ping_with_ip(stale, ip, &pool).await?;

        assert_eq!(commit_modes(&pool).await?, ["off", "on"]);
        Ok(())
    }

    #[sqlx::test]
    #[ignore = "needs the compose Postgres; run with --test-threads=1"]
    async fn sweeper_and_concurrent_stale_pings_with_ip_leave_one_closed_outage(
        pool: PgPool,
    ) -> anyhow::Result<()> {
        backdate_epoch(&pool).await?;
        let ip_id: i64 = sqlx::query_scalar(
            "INSERT INTO ip_address (ip_address) VALUES ('203.0.113.21') RETURNING id",
        )
        .fetch_one(&pool)
        .await?;

        // 1. Sweeper opens an outage in an open tx while update_device_ping_with_ip runs concurrently.
        let d_sweep = insert_device(&pool, "sweeper-vs-ping-ip", 120.0).await?;
        let mut sweeper = pool.begin().await?;
        assert_eq!(open_outages_for_stale_devices(&mut sweeper).await?, 1);
        let ping = tokio::spawn({
            let pool = pool.clone();
            async move { update_device_ping_with_ip(d_sweep, ip_id, &pool).await }
        });
        settle(&pool, &ping).await?;
        sweeper.commit().await?;
        ping.await??;
        let saved_ip: Option<i64> =
            sqlx::query_scalar("SELECT ip_address_id FROM device WHERE id = $1")
                .bind(d_sweep)
                .fetch_one(&pool)
                .await?;
        assert_eq!(saved_ip, Some(ip_id));
        let rows = outages(&pool, d_sweep).await?;
        assert_eq!(rows.len(), 1, "expected 1 outage row, got {rows:?}");
        assert!(rows[0].1.is_some(), "outage still open: {rows:?}");

        // 2. Two concurrent stale pings for the same device must record exactly one closed outage.
        let d_race = insert_device(&pool, "concurrent-stale-ping-ip", 120.0).await?;
        let (r1, r2) = tokio::join!(
            update_device_ping_with_ip(d_race, ip_id, &pool),
            update_device_ping_with_ip(d_race, ip_id, &pool),
        );
        r1?;
        r2?;
        let race_rows = outages(&pool, d_race).await?;
        assert_eq!(
            race_rows.len(),
            1,
            "concurrent stale pings should record 1 outage, got {race_rows:?}"
        );
        assert!(race_rows[0].1.is_some());

        // 3. Stale device with a stale/deleted cached ip_id recovers from FK 23503 on the fallback path.
        let d_fk = insert_device(&pool, "stale-fk-recovery", 120.0).await?;
        let cache = crate::smith::HomeCache::new();
        let ip = std::net::IpAddr::V4(std::net::Ipv4Addr::new(203, 0, 113, 99));
        cache.insert_ip_id(ip, 999_999);
        let (resolved_id, needs_geo) = record_device_ping_ip(d_fk, ip, &pool, Some(&cache)).await?;
        assert!(needs_geo);
        assert_ne!(resolved_id, 999_999);
        let fk_saved_ip: Option<i64> =
            sqlx::query_scalar("SELECT ip_address_id FROM device WHERE id = $1")
                .bind(d_fk)
                .fetch_one(&pool)
                .await?;
        assert_eq!(fk_saved_ip, Some(resolved_id));
        let fk_rows = outages(&pool, d_fk).await?;
        assert_eq!(
            fk_rows.len(),
            1,
            "expected 1 closed outage, got {fk_rows:?}"
        );
        assert!(fk_rows[0].1.is_some());
        Ok(())
    }
}

#[cfg(test)]
mod target_release_tests {
    use super::*;
    use crate::deployment::tests::{insert_devices, insert_releases};

    #[sqlx::test]
    #[ignore = "needs the compose Postgres; run with --test-threads=1"]
    async fn target_is_held_back_until_eligible(pool: PgPool) -> anyhow::Result<()> {
        let [current, target] = insert_releases(&pool).await?;
        let reported = insert_devices(&pool, 3, Some(current)).await?;
        let unreported = insert_devices(&pool, 1, None).await?;
        let (scheduled, eligible, immediate, unreported) =
            (reported[0], reported[1], reported[2], unreported[0]);

        sqlx::query(
            "UPDATE device SET target_release_id = $1,
                target_release_eligible_at = CASE
                    WHEN id IN ($2, $4) THEN NOW() + INTERVAL '10 minutes'
                    WHEN id = $3 THEN NOW() - INTERVAL '1 minute'
                END",
        )
        .bind(target)
        .bind(scheduled)
        .bind(eligible)
        .bind(unreported)
        .execute(&pool)
        .await?;

        assert_eq!(get_target_release(scheduled, &pool).await, Some(current));
        assert_eq!(get_target_release(eligible, &pool).await, Some(target));
        assert_eq!(get_target_release(immediate, &pool).await, Some(target));
        assert_eq!(
            get_target_release(unreported, &pool).await,
            Some(target),
            "nothing to stay on, so the bucket doesn't apply"
        );
        Ok(())
    }

    /// Devices on `current` targeting `target` with open buckets, all behind
    /// one IP and pinging now.
    struct Site {
        current: i32,
        target: i32,
        ip: i64,
        devices: Vec<i32>,
    }

    async fn site(pool: &PgPool, count: usize) -> anyhow::Result<Site> {
        let [current, target] = insert_releases(pool).await?;
        let devices = insert_devices(pool, count, Some(current)).await?;
        let ip: i64 = sqlx::query_scalar(
            "INSERT INTO ip_address (ip_address) VALUES ('203.0.113.7') RETURNING id",
        )
        .fetch_one(pool)
        .await?;
        sqlx::query(
            "UPDATE device SET target_release_id = $1, ip_address_id = $2,
                target_release_eligible_at = NOW() - INTERVAL '1 minute',
                last_ping = NOW()
             WHERE id = ANY($3)",
        )
        .bind(target)
        .bind(ip)
        .bind(&devices)
        .execute(pool)
        .await?;
        // Small sites would never fill the default limit; the default has its
        // own tests below.
        sqlx::query("UPDATE ip_address SET max_concurrent_downloads = 2 WHERE id = $1")
            .bind(ip)
            .execute(pool)
            .await?;
        Ok(Site {
            current,
            target,
            ip,
            devices,
        })
    }

    async fn poll_all(pool: &PgPool, devices: &[i32]) -> Vec<Option<i32>> {
        let mut answers = Vec::new();
        for device in devices {
            answers.push(get_target_release(*device, pool).await);
        }
        answers
    }

    fn three(devices: &[i32]) -> anyhow::Result<[i32; 3]> {
        Ok(devices.try_into()?)
    }

    #[sqlx::test]
    #[ignore = "needs the compose Postgres; run with --test-threads=1"]
    async fn only_the_limit_of_devices_per_ip_get_the_target(pool: PgPool) -> anyhow::Result<()> {
        let Site {
            current,
            target,
            devices,
            ..
        } = site(&pool, 5).await?;
        assert_eq!(
            poll_all(&pool, &devices).await,
            vec![
                Some(target),
                Some(target),
                Some(current),
                Some(current),
                Some(current)
            ]
        );
        Ok(())
    }

    #[sqlx::test]
    #[ignore = "needs the compose Postgres; run with --test-threads=1"]
    async fn finishing_a_download_frees_a_slot(pool: PgPool) -> anyhow::Result<()> {
        let Site {
            current,
            target,
            devices,
            ..
        } = site(&pool, 3).await?;
        let [first, _, third] = three(&devices)?;
        poll_all(&pool, &devices).await;
        assert_eq!(get_target_release(third, &pool).await, Some(current));

        sqlx::query("UPDATE device SET release_id = $1 WHERE id = $2")
            .bind(target)
            .bind(first)
            .execute(&pool)
            .await?;
        assert_eq!(get_target_release(third, &pool).await, Some(target));
        Ok(())
    }

    #[sqlx::test]
    #[ignore = "needs the compose Postgres; run with --test-threads=1"]
    async fn ip_override_changes_the_limit(pool: PgPool) -> anyhow::Result<()> {
        let Site {
            current,
            target,
            ip,
            devices,
            ..
        } = site(&pool, 3).await?;
        sqlx::query("UPDATE ip_address SET max_concurrent_downloads = 1 WHERE id = $1")
            .bind(ip)
            .execute(&pool)
            .await?;
        assert_eq!(
            poll_all(&pool, &devices).await,
            vec![Some(target), Some(current), Some(current)]
        );
        Ok(())
    }

    #[sqlx::test]
    #[ignore = "needs the compose Postgres; run with --test-threads=1"]
    async fn a_holder_keeps_its_target_when_the_ip_is_full(pool: PgPool) -> anyhow::Result<()> {
        let Site {
            target,
            ip,
            devices,
            ..
        } = site(&pool, 3).await?;
        let [first, second, _] = three(&devices)?;
        poll_all(&pool, &devices).await;
        sqlx::query("UPDATE ip_address SET max_concurrent_downloads = 1 WHERE id = $1")
            .bind(ip)
            .execute(&pool)
            .await?;
        for _ in 0..3 {
            assert_eq!(get_target_release(first, &pool).await, Some(target));
            assert_eq!(get_target_release(second, &pool).await, Some(target));
        }
        Ok(())
    }

    #[sqlx::test]
    #[ignore = "needs the compose Postgres; run with --test-threads=1"]
    async fn an_offline_holder_does_not_block_the_site(pool: PgPool) -> anyhow::Result<()> {
        let Site {
            current,
            target,
            devices,
            ..
        } = site(&pool, 3).await?;
        let [first, _, third] = three(&devices)?;
        poll_all(&pool, &devices).await;
        assert_eq!(get_target_release(third, &pool).await, Some(current));

        sqlx::query("UPDATE device SET last_ping = NOW() - INTERVAL '10 minutes' WHERE id = $1")
            .bind(first)
            .execute(&pool)
            .await?;
        assert_eq!(
            get_target_release(third, &pool).await,
            Some(current),
            "a fresh grant counts before its ping is saved"
        );

        sqlx::query(
            "UPDATE device SET download_slot_at = NOW() - INTERVAL '10 minutes' WHERE id = $1",
        )
        .bind(first)
        .execute(&pool)
        .await?;
        assert_eq!(get_target_release(third, &pool).await, Some(target));
        assert_eq!(
            get_target_release(first, &pool).await,
            Some(target),
            "the offline holder keeps its target"
        );
        Ok(())
    }

    #[sqlx::test]
    #[ignore = "needs the compose Postgres; run with --test-threads=1"]
    async fn a_retarget_invalidates_the_slot(pool: PgPool) -> anyhow::Result<()> {
        let Site {
            current,
            target,
            devices,
            ..
        } = site(&pool, 3).await?;
        let [first, second, third] = three(&devices)?;
        poll_all(&pool, &devices).await;
        sqlx::query("UPDATE device SET target_release_id = $1 WHERE id = ANY($2)")
            .bind(current)
            .bind(vec![first, second])
            .execute(&pool)
            .await?;
        // Targets are back on the current release, so those slots count for nothing.
        assert_eq!(get_target_release(third, &pool).await, Some(target));
        Ok(())
    }

    #[sqlx::test]
    #[ignore = "needs the compose Postgres; run with --test-threads=1"]
    async fn a_slot_from_an_earlier_assignment_does_not_count(pool: PgPool) -> anyhow::Result<()> {
        let Site {
            current,
            target,
            devices,
            ..
        } = site(&pool, 3).await?;
        let [first, _, third] = three(&devices)?;
        poll_all(&pool, &devices).await;

        // Away and back, as the retarget queries write it: the old slot still
        // names `target`, and the third device takes the freed capacity.
        let retarget = "UPDATE device SET target_release_id = $1, target_release_id_set_at = NOW(),
            target_release_eligible_at = NULL WHERE id = $2";
        sqlx::query(retarget)
            .bind(current)
            .bind(first)
            .execute(&pool)
            .await?;
        assert_eq!(get_target_release(third, &pool).await, Some(target));
        sqlx::query(retarget)
            .bind(target)
            .bind(first)
            .execute(&pool)
            .await?;

        assert_eq!(
            get_target_release(first, &pool).await,
            Some(current),
            "the IP is full, so the old slot must not let it through"
        );
        assert_eq!(
            crate::deployment::rollout_progress(target, &pool)
                .await?
                .waiting_for_slot,
            1,
            "progress counts it as waiting"
        );
        Ok(())
    }

    #[sqlx::test]
    #[ignore = "needs the compose Postgres; run with --test-threads=1"]
    async fn devices_without_an_ip_are_not_limited(pool: PgPool) -> anyhow::Result<()> {
        let Site {
            target, devices, ..
        } = site(&pool, 4).await?;
        sqlx::query("UPDATE device SET ip_address_id = NULL")
            .execute(&pool)
            .await?;
        assert_eq!(poll_all(&pool, &devices).await, vec![Some(target); 4]);
        Ok(())
    }

    #[sqlx::test]
    #[ignore = "needs the compose Postgres; run with --test-threads=1"]
    async fn concurrent_polls_never_exceed_the_limit(pool: PgPool) -> anyhow::Result<()> {
        let Site {
            target, devices, ..
        } = site(&pool, 10).await?;
        let answers = futures::future::join_all(
            devices
                .iter()
                .map(|device| get_target_release(*device, &pool)),
        )
        .await;
        assert_eq!(answers.iter().filter(|a| **a == Some(target)).count(), 2);
        Ok(())
    }

    #[test]
    fn default_limit_is_one_bucket_with_a_floor() {
        assert_eq!(default_download_limit(0), 5);
        assert_eq!(default_download_limit(100), 5);
        assert_eq!(default_download_limit(101), 6);
        assert_eq!(default_download_limit(168), 9);
    }

    /// Clears the override `site` sets, so the default applies.
    async fn use_default_limit(pool: &PgPool, ip: i64) -> anyhow::Result<()> {
        sqlx::query("UPDATE ip_address SET max_concurrent_downloads = NULL WHERE id = $1")
            .bind(ip)
            .execute(pool)
            .await?;
        Ok(())
    }

    fn granted(answers: &[Option<i32>], target: i32) -> usize {
        answers.iter().filter(|a| **a == Some(target)).count()
    }

    #[sqlx::test]
    #[ignore = "needs the compose Postgres; run with --test-threads=1"]
    async fn a_small_site_gets_the_floor(pool: PgPool) -> anyhow::Result<()> {
        let Site {
            target,
            ip,
            devices,
            ..
        } = site(&pool, 8).await?;
        use_default_limit(&pool, ip).await?;
        assert_eq!(granted(&poll_all(&pool, &devices).await, target), 5);
        Ok(())
    }

    #[sqlx::test]
    #[ignore = "needs the compose Postgres; run with --test-threads=1"]
    async fn a_big_site_gets_one_bucket_of_its_active_devices(pool: PgPool) -> anyhow::Result<()> {
        let Site {
            target,
            ip,
            devices,
            ..
        } = site(&pool, 130).await?;
        use_default_limit(&pool, ip).await?;
        // Counting either the stale or the archived devices gives 6 or 7.
        let (gone, active) = devices.split_at(30);
        sqlx::query("UPDATE device SET last_ping = NOW() - INTERVAL '2 days' WHERE id = ANY($1)")
            .bind(&gone[..20])
            .execute(&pool)
            .await?;
        sqlx::query("UPDATE device SET archived = true WHERE id = ANY($1)")
            .bind(&gone[20..])
            .execute(&pool)
            .await?;
        // 100 active devices: ceil(100 / 20) = 5, where 130 would give 7.
        assert_eq!(granted(&poll_all(&pool, active).await, target), 5);
        Ok(())
    }

    #[sqlx::test]
    #[ignore = "needs the compose Postgres; run with --test-threads=1"]
    async fn load_poll_state_reflects_settings_and_release(pool: PgPool) -> anyhow::Result<()> {
        let [current, target] = insert_releases(&pool).await?;
        let devices = insert_devices(&pool, 1, Some(current)).await?;
        let &[device_id] = devices.as_slice() else {
            anyhow::bail!("expected 1 inserted device");
        };

        sqlx::query("UPDATE device SET settings_version = 1, target_release_id = $1 WHERE id = $2")
            .bind(target)
            .bind(device_id)
            .execute(&pool)
            .await?;

        let state = load_device_poll_state(device_id, &pool)
            .await?
            .ok_or_else(|| anyhow::anyhow!("poll state missing"))?;
        assert_eq!(state.release_id, Some(current));
        assert!(!state.needs_auto_apply_settings());
        assert_eq!(
            resolve_target_release(device_id, &state, &pool, None).await,
            Some(target)
        );

        sqlx::query("UPDATE device SET settings_version = 0 WHERE id = $1")
            .bind(device_id)
            .execute(&pool)
            .await?;
        let state = load_device_poll_state(device_id, &pool)
            .await?
            .ok_or_else(|| anyhow::anyhow!("poll state missing"))?;
        assert!(state.needs_auto_apply_settings());
        Ok(())
    }

    #[sqlx::test]
    #[ignore = "needs the compose Postgres; run with --test-threads=1"]
    async fn save_last_ping_with_ip_recovers_from_stale_cached_ip_id(
        pool: PgPool,
    ) -> anyhow::Result<()> {
        let [current, _] = insert_releases(&pool).await?;
        let devices = insert_devices(&pool, 1, Some(current)).await?;
        let &[device_id] = devices.as_slice() else {
            anyhow::bail!("expected 1 inserted device");
        };
        let cache = crate::smith::HomeCache::new();
        let ip = std::net::IpAddr::V4(std::net::Ipv4Addr::new(203, 0, 113, 77));

        // Seed cache with a nonexistent ip_address.id to simulate a deleted row.
        cache.insert_ip_id(ip, 999_999);

        let (resolved_id, needs_geo) =
            record_device_ping_ip(device_id, ip, &pool, Some(&cache)).await?;
        assert!(needs_geo);
        assert_ne!(resolved_id, 999_999);

        let saved_ip_id: Option<i64> =
            sqlx::query_scalar("SELECT ip_address_id FROM device WHERE id = $1")
                .bind(device_id)
                .fetch_one(&pool)
                .await?;
        assert_eq!(saved_ip_id, Some(resolved_id));
        assert_eq!(cache.get_ip_id(ip), Some(resolved_id));
        Ok(())
    }

    #[sqlx::test]
    #[ignore = "needs the compose Postgres; run with --test-threads=1"]
    async fn home_cache_negative_caches_full_site_and_invalidation_opens_slot(
        pool: PgPool,
    ) -> anyhow::Result<()> {
        let Site {
            current,
            target,
            ip,
            devices,
        } = site(&pool, 4).await?;
        let cache = crate::smith::HomeCache::new();

        // First two devices take the 2 slots; the third sees the site full and sets the negative cache.
        for (idx, &dev) in devices[..3].iter().enumerate() {
            let state = load_device_poll_state(dev, &pool)
                .await?
                .ok_or_else(|| anyhow::anyhow!("poll state missing"))?;
            let ans = resolve_target_release(dev, &state, &pool, Some(&cache)).await;
            let expected = if idx < 2 { Some(target) } else { Some(current) };
            assert_eq!(ans, expected);
        }
        assert!(cache.is_download_slot_full(ip));

        // Even while cached full, an existing slot holder keeps its target via decide_target.
        let holder_state = load_device_poll_state(devices[0], &pool)
            .await?
            .ok_or_else(|| anyhow::anyhow!("poll state missing"))?;
        assert_eq!(
            resolve_target_release(devices[0], &holder_state, &pool, Some(&cache)).await,
            Some(target)
        );

        // Once holder finishes downloading and cache is invalidated (as /smith/home does), device 3 gets the slot.
        save_release_id(devices[0], Some(target), &pool).await?;
        cache.invalidate_download_slot_full(ip);
        assert!(!cache.is_download_slot_full(ip));

        let waiting_state = load_device_poll_state(devices[3], &pool)
            .await?
            .ok_or_else(|| anyhow::anyhow!("poll state missing"))?;
        assert_eq!(
            resolve_target_release(devices[3], &waiting_state, &pool, Some(&cache)).await,
            Some(target)
        );
        Ok(())
    }

    #[sqlx::test]
    #[ignore = "needs the compose Postgres; run with --test-threads=1"]
    async fn concurrent_polls_with_home_cache_never_exceed_limit(
        pool: PgPool,
    ) -> anyhow::Result<()> {
        let Site {
            target,
            ip,
            devices,
            ..
        } = site(&pool, 10).await?;
        let cache = crate::smith::HomeCache::new();

        let answers = futures::future::try_join_all(devices.iter().map(|&device| {
            let pool = pool.clone();
            let cache = &cache;
            async move {
                let state = load_device_poll_state(device, &pool)
                    .await?
                    .ok_or_else(|| anyhow::anyhow!("poll state missing for device {device}"))?;
                Ok::<_, anyhow::Error>(
                    resolve_target_release(device, &state, &pool, Some(cache)).await,
                )
            }
        }))
        .await?;
        let wave1 = granted(&answers, target);
        assert!((1..=2).contains(&wave1), "wave1 granted {wave1}");

        // Guard was released after concurrent wave; sequential follow-up fills to the exact cap of 2 and caches full.
        let mut wave2_answers = Vec::new();
        for &dev in &devices {
            let state = load_device_poll_state(dev, &pool)
                .await?
                .ok_or_else(|| anyhow::anyhow!("poll state missing"))?;
            wave2_answers.push(resolve_target_release(dev, &state, &pool, Some(&cache)).await);
        }
        assert_eq!(granted(&wave2_answers, target), 2);
        assert!(cache.is_download_slot_full(ip));
        Ok(())
    }

    #[sqlx::test]
    #[ignore = "needs the compose Postgres; run with --test-threads=1"]
    async fn poll_state_is_active_matches_approval_archival_and_token(
        pool: PgPool,
    ) -> anyhow::Result<()> {
        let active: i32 = sqlx::query_scalar(
            "INSERT INTO device (serial_number, approved, archived, token) VALUES ('act-1', true, false, 'tok-1') RETURNING id",
        )
        .fetch_one(&pool)
        .await?;
        let unapproved: i32 = sqlx::query_scalar(
            "INSERT INTO device (serial_number, approved, archived, token) VALUES ('act-2', false, false, 'tok-2') RETURNING id",
        )
        .fetch_one(&pool)
        .await?;
        let archived: i32 = sqlx::query_scalar(
            "INSERT INTO device (serial_number, approved, archived, token) VALUES ('act-3', true, true, 'tok-3') RETURNING id",
        )
        .fetch_one(&pool)
        .await?;
        let revoked: i32 = sqlx::query_scalar(
            "INSERT INTO device (serial_number, approved, archived, token) VALUES ('act-4', true, false, NULL) RETURNING id",
        )
        .fetch_one(&pool)
        .await?;

        assert!(
            load_device_poll_state(active, &pool)
                .await?
                .is_some_and(|s| s.is_active())
        );
        assert!(
            !load_device_poll_state(unapproved, &pool)
                .await?
                .is_some_and(|s| s.is_active())
        );
        assert!(
            !load_device_poll_state(archived, &pool)
                .await?
                .is_some_and(|s| s.is_active())
        );
        assert!(
            !load_device_poll_state(revoked, &pool)
                .await?
                .is_some_and(|s| s.is_active())
        );
        assert!(load_device_poll_state(999_999, &pool).await?.is_none());
        Ok(())
    }
}
