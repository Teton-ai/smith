use crate::State;
use crate::handlers::AuthedDevice;
use crate::middlewares::authorization;
use crate::user::CurrentUser;
use axum::extract::{Path, Query};
use axum::http::StatusCode;
use axum::{Extension, Json};
use models::lan::{
    Lan, LanDevice, LanListResponse, LanRoundStarted, LanSummary, LanSummaryListResponse,
};
use serde::Deserialize;
use smith::utils::schema::LanProbeReport;
use sqlx::types::ipnetwork::IpNetwork;
use tracing::error;
use utoipa::IntoParams;

const LAN_TAG: &str = "lan";

#[utoipa::path(
    get,
    path = "/devices/{serial_number}/lans",
    description = "The local network the device is on, with the other devices on it, as a list \
                   of at most one LAN. A device's LAN is the one of its default route: devices \
                   whose default gateway has the same MAC address and whose address is in the \
                   same subnet share a LAN. Requires smithd to report interface prefixes and \
                   gateways; devices on older versions are not listed, nor are devices with \
                   several gateways until smithd reports route metrics.",
    params(
        ("serial_number" = String, Path),
    ),
    responses(
        (status = 200, description = "LANs with their devices", body = LanListResponse),
        (status = 403, description = "Forbidden"),
        (status = 500, description = "Failed to retrieve LANs", body = String),
    ),
    security(
        ("auth_token" = [])
    ),
    tag = LAN_TAG
)]
pub async fn get_lans_for_device(
    Path(serial_number): Path<String>,
    Extension(state): Extension<State>,
    Extension(current_user): Extension<CurrentUser>,
) -> Result<Json<LanListResponse>, StatusCode> {
    if !authorization::check(current_user, "devices", "read") {
        return Err(StatusCode::FORBIDDEN);
    }

    let rows = sqlx::query!(
        r#"
        SELECT
            lan.id AS lan_id,
            lan.status,
            lan.gateway_mac::text AS "gateway_mac!",
            lan.network::text AS "network!",
            host(lan.gateway_ip) AS "gateway_ip!",
            m.interface,
            host(m.address) AS "address!",
            d.id,
            d.serial_number,
            d.last_ping,
            d.last_ping > NOW() - INTERVAL '3 minutes' AS "online!",
            host(ip.ip_address) AS public_ip,
            ip.name AS public_ip_name
        FROM lan_member own
        JOIN device own_device ON own_device.id = own.device_id
        JOIN lan ON lan.id = own.lan_id
        JOIN lan_member m ON m.lan_id = lan.id
        JOIN device d ON d.id = m.device_id
        LEFT JOIN ip_address ip ON ip.id = d.ip_address_id
        WHERE own_device.serial_number = $1
          AND NOT d.archived
        ORDER BY d.serial_number
        "#,
        serial_number
    )
    .fetch_all(&state.pg_pool)
    .await
    .map_err(|err| {
        error!("Failed to get LANs: {err}");
        StatusCode::INTERNAL_SERVER_ERROR
    })?;

    // A device is on at most one LAN, so every row belongs to the same one.
    let mut lans: Vec<Lan> = Vec::new();
    for row in rows {
        let key = format!("{}|{}", row.gateway_mac, row.network);
        let device = LanDevice {
            id: row.id,
            serial_number: row.serial_number,
            interface: row.interface,
            address: row.address,
            public_ip: row.public_ip,
            public_ip_name: row.public_ip_name,
            last_seen: row.last_ping,
            online: row.online,
        };
        match lans.last_mut() {
            Some(lan) if lan.key == key => lan.devices.push(device),
            _ => lans.push(Lan {
                id: row.lan_id,
                key,
                status: row.status,
                network: row.network,
                gateway_ip: row.gateway_ip,
                gateway_mac: row.gateway_mac,
                devices: vec![device],
            }),
        }
    }

    Ok(Json(LanListResponse { lans }))
}

#[utoipa::path(
    get,
    path = "/lans",
    description = "Every local network in the fleet with how many devices are on it, largest \
                   first. LANs without devices are left out. LANs are defined the same way as for \
                   `/devices/{serial_number}/lans`; fetch a LAN's devices with `/lans/devices`.",
    responses(
        (status = 200, description = "LANs without their devices", body = LanSummaryListResponse),
        (status = 403, description = "Forbidden"),
        (status = 500, description = "Failed to retrieve LANs", body = String),
    ),
    security(
        ("auth_token" = [])
    ),
    tag = LAN_TAG
)]
pub async fn get_lans(
    Extension(state): Extension<State>,
    Extension(current_user): Extension<CurrentUser>,
) -> Result<Json<LanSummaryListResponse>, StatusCode> {
    if !authorization::check(current_user, "devices", "read") {
        return Err(StatusCode::FORBIDDEN);
    }

    let rows = sqlx::query!(
        r#"
        WITH counts AS (
            SELECT
                m.lan_id,
                COUNT(*) AS device_count,
                COUNT(*) FILTER (WHERE d.last_ping > NOW() - INTERVAL '3 minutes')
                    AS online_count,
                MIN(d.ip_address_id) AS ip_address_id
            FROM lan_member m
            JOIN device d ON d.id = m.device_id
            WHERE NOT d.archived
            GROUP BY m.lan_id
        )
        SELECT
            lan.id AS lan_id,
            lan.status,
            lan.gateway_mac::text AS "gateway_mac!",
            lan.network::text AS "network!",
            host(lan.gateway_ip) AS "gateway_ip!",
            counts.device_count AS "device_count!",
            counts.online_count AS "online_count!",
            host(ip.ip_address) AS public_ip,
            ip.name AS public_ip_name
        FROM counts
        JOIN lan ON lan.id = counts.lan_id
        LEFT JOIN ip_address ip ON ip.id = counts.ip_address_id
        ORDER BY counts.device_count DESC, 2, 1
        "#
    )
    .fetch_all(&state.pg_pool)
    .await
    .map_err(|err| {
        error!("Failed to get LANs: {err}");
        StatusCode::INTERNAL_SERVER_ERROR
    })?;

    let lans = rows
        .into_iter()
        .map(|row| LanSummary {
            id: row.lan_id,
            key: format!("{}|{}", row.gateway_mac, row.network),
            status: row.status,
            network: row.network,
            gateway_ip: row.gateway_ip,
            gateway_mac: row.gateway_mac,
            device_count: row.device_count,
            online_count: row.online_count,
            public_ip: row.public_ip,
            public_ip_name: row.public_ip_name,
        })
        .collect();

    Ok(Json(LanSummaryListResponse { lans }))
}

#[derive(Deserialize, Debug, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct LanQuery {
    /// MAC address of the LAN's gateway.
    gateway_mac: String,
    /// Subnet in CIDR notation, e.g. `192.168.1.0/24`.
    network: String,
}

#[utoipa::path(
    get,
    path = "/lans/devices",
    description = "One LAN, identified by its gateway MAC and subnet, with all its devices.",
    params(LanQuery),
    responses(
        (status = 200, description = "The LAN with its devices", body = Lan),
        (status = 400, description = "Invalid gateway MAC or network"),
        (status = 403, description = "Forbidden"),
        (status = 404, description = "No devices on this LAN"),
        (status = 500, description = "Failed to retrieve the LAN", body = String),
    ),
    security(
        ("auth_token" = [])
    ),
    tag = LAN_TAG
)]
pub async fn get_lan(
    Query(query): Query<LanQuery>,
    Extension(state): Extension<State>,
    Extension(current_user): Extension<CurrentUser>,
) -> Result<Json<Lan>, StatusCode> {
    if !authorization::check(current_user, "devices", "read") {
        return Err(StatusCode::FORBIDDEN);
    }

    // Validated here so a bad value is a 400 rather than a failed `::cidr`/`::macaddr` cast.
    // `cidr` also rejects host bits, so the address must be the network's own.
    let is_network = query
        .network
        .parse::<IpNetwork>()
        .is_ok_and(|net| net.network() == net.ip());
    if !super::is_mac(&query.gateway_mac) || !is_network {
        return Err(StatusCode::BAD_REQUEST);
    }

    let rows = sqlx::query!(
        r#"
        SELECT
            lan.id AS lan_id,
            lan.status,
            lan.gateway_mac::text AS "gateway_mac!",
            lan.network::text AS "network!",
            host(lan.gateway_ip) AS "gateway_ip!",
            m.interface,
            host(m.address) AS "address!",
            d.id,
            d.serial_number,
            d.last_ping,
            d.last_ping > NOW() - INTERVAL '3 minutes' AS "online!",
            host(ip.ip_address) AS public_ip,
            ip.name AS public_ip_name
        FROM lan
        JOIN lan_member m ON m.lan_id = lan.id
        JOIN device d ON d.id = m.device_id
        LEFT JOIN ip_address ip ON ip.id = d.ip_address_id
        WHERE lan.gateway_mac = $1::text::macaddr
          AND lan.network = $2::text::cidr
          AND NOT d.archived
        ORDER BY d.serial_number
        "#,
        query.gateway_mac,
        query.network,
    )
    .fetch_all(&state.pg_pool)
    .await
    .map_err(|err| {
        error!("Failed to get LAN: {err}");
        StatusCode::INTERNAL_SERVER_ERROR
    })?;

    let mut lan: Option<Lan> = None;
    for row in rows {
        let device = LanDevice {
            id: row.id,
            serial_number: row.serial_number,
            interface: row.interface,
            address: row.address,
            public_ip: row.public_ip,
            public_ip_name: row.public_ip_name,
            last_seen: row.last_ping,
            online: row.online,
        };
        match lan.as_mut() {
            Some(lan) => lan.devices.push(device),
            None => {
                lan = Some(Lan {
                    id: row.lan_id,
                    key: format!("{}|{}", row.gateway_mac, row.network),
                    status: row.status,
                    network: row.network,
                    gateway_ip: row.gateway_ip,
                    gateway_mac: row.gateway_mac,
                    devices: vec![device],
                })
            }
        }
    }

    lan.map(Json).ok_or(StatusCode::NOT_FOUND)
}

#[utoipa::path(
    post,
    path = "/lans/{lan_id}/rounds",
    description = "Starts a reachability round on the LAN: its online devices listen and probe \
                   a few of their peers (every peer when the LAN is mixed) and the results set \
                   the LAN's status. Takes about five minutes. Devices need a smithd version \
                   that probes.",
    params(
        ("lan_id" = i32, Path),
    ),
    responses(
        (status = 201, description = "Round started", body = LanRoundStarted),
        (status = 403, description = "Forbidden"),
        (status = 404, description = "No such LAN"),
        (status = 409, description = "A round is already running on this LAN"),
        (status = 422, description = "Fewer than two devices can take part"),
        (status = 500, description = "Failed to start the round", body = String),
    ),
    security(
        ("auth_token" = [])
    ),
    tag = LAN_TAG
)]
pub async fn start_round(
    Path(lan_id): Path<i32>,
    Extension(state): Extension<State>,
    Extension(current_user): Extension<CurrentUser>,
) -> Result<(StatusCode, Json<LanRoundStarted>), StatusCode> {
    if !authorization::check(current_user, "devices", "write") {
        return Err(StatusCode::FORBIDDEN);
    }

    match super::round::start(&state.pg_pool, lan_id).await {
        Ok(super::round::Started::Round { id, devices }) => {
            Ok((StatusCode::CREATED, Json(LanRoundStarted { id, devices })))
        }
        Ok(super::round::Started::NoLan) => Err(StatusCode::NOT_FOUND),
        Ok(super::round::Started::AlreadyRunning) => Err(StatusCode::CONFLICT),
        Ok(super::round::Started::TooFewDevices) => Err(StatusCode::UNPROCESSABLE_ENTITY),
        Err(err) => {
            error!("Failed to start LAN round: {err:?}");
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

#[utoipa::path(
    post,
    path = "/smith/lan/probes",
    responses(
        (status = 204, description = "Results stored"),
        (status = 409, description = "The round ended or the device isn't in it"),
        (status = 500, description = "Results not stored; send them again"),
    ),
    security(
        ("device_token" = [])
    ),
)]
pub async fn report_probes(
    device: AuthedDevice,
    Extension(state): Extension<State>,
    Json(report): Json<LanProbeReport>,
) -> StatusCode {
    match super::round::report(&state.pg_pool, device.id, &report).await {
        Ok(true) => StatusCode::NO_CONTENT,
        Ok(false) => StatusCode::CONFLICT,
        Err(err) => {
            error!(device_id = device.id, "Failed to store LAN probes: {err:?}");
            StatusCode::INTERNAL_SERVER_ERROR
        }
    }
}
