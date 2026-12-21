pub mod round;
pub mod route;

use anyhow::Result;
use models::system::Network;
use serde_json::Value;
use sqlx::types::ipnetwork::IpNetwork;
use sqlx::{Acquire, PgConnection};
use std::net::IpAddr;

/// Replaces the device's interface addresses with the ones in its latest `system_info`, and
/// moves the device to the LAN of its default route.
/// Devices on older smithd versions report no prefixes, so they simply end up with no rows.
/// Inside an open transaction this is a savepoint, so a failure rolls back only these rows.
pub async fn record_interface_addresses(
    conn: &mut PgConnection,
    device_id: i32,
    system_info: &Value,
) -> Result<()> {
    let Some(network) = system_info.get("network") else {
        return Ok(());
    };
    let network: Network = serde_json::from_value(network.clone())?;

    let mut interfaces = Vec::new();
    let mut addresses = Vec::new();
    let mut mac_addresses = Vec::new();
    let mut gateway_ips = Vec::new();
    let mut gateway_macs = Vec::new();
    let mut routes = Vec::new();

    for (name, item) in &network.interfaces {
        let gateway_ip = item
            .gateway
            .as_ref()
            .and_then(|gateway| gateway.ip.parse::<IpAddr>().ok());
        let gateway_mac = item
            .gateway
            .as_ref()
            .and_then(|gateway| gateway.mac_address.as_deref())
            .filter(|mac| is_mac(mac));

        for address in &item.addresses {
            let Ok(address) = address.parse::<IpNetwork>() else {
                continue;
            };
            let ip = address.ip();
            if ip.is_loopback() || is_link_local(ip) {
                continue;
            }
            // A gateway only defines the LAN of the address whose subnet contains it.
            let gateway = gateway_ip.filter(|gateway| address.contains(*gateway));

            // One route per interface, even with several addresses in the gateway's subnet.
            if let Some(gateway) = gateway
                && !routes
                    .iter()
                    .any(|route: &DefaultRoute| route.interface == *name)
            {
                routes.push(DefaultRoute {
                    interface: name.clone(),
                    address,
                    gateway_ip: gateway,
                    gateway_mac: gateway_mac.map(str::to_string),
                    metric: item.gateway.as_ref().and_then(|gateway| gateway.metric),
                });
            }

            interfaces.push(name.clone());
            addresses.push(address);
            mac_addresses.push(Some(item.mac_address.clone()).filter(|mac| is_mac(mac)));
            gateway_ips.push(gateway.map(IpNetwork::from));
            gateway_macs.push(gateway.and(gateway_mac).map(str::to_string));
        }
    }

    let mut tx = conn.begin().await?;
    sqlx::query!(
        "DELETE FROM device_interface_address WHERE device_id = $1",
        device_id
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query!(
        r#"INSERT INTO device_interface_address
               (device_id, interface, address, mac_address, gateway_ip, gateway_mac)
           SELECT $1, UNNEST($2::text[]), UNNEST($3::inet[]), UNNEST($4::text[])::macaddr,
                  UNNEST($5::inet[]), UNNEST($6::text[])::macaddr
           ON CONFLICT DO NOTHING"#,
        device_id,
        &interfaces,
        &addresses,
        &mac_addresses as &[Option<String>],
        &gateway_ips as &[Option<IpNetwork>],
        &gateway_macs as &[Option<String>],
    )
    .execute(&mut *tx)
    .await?;
    record_lan_member(&mut tx, device_id, pick_default_route(routes)).await?;
    tx.commit().await?;

    Ok(())
}

#[derive(Debug)]
struct DefaultRoute {
    interface: String,
    address: IpNetwork,
    gateway_ip: IpAddr,
    /// Read from the ARP cache, so it can be missing.
    gateway_mac: Option<String>,
    metric: Option<u32>,
}

/// The route with the lowest metric, or `None` when it's unclear which one the kernel uses
/// (older smithd reports no metrics, or two routes tie) or the winner's LAN is unknown
/// (no gateway MAC). Falling back to another route would put the device on the wrong LAN.
fn pick_default_route(mut routes: Vec<DefaultRoute>) -> Option<DefaultRoute> {
    if routes.len() > 1 && routes.iter().any(|route| route.metric.is_none()) {
        return None;
    }
    routes.sort_by_key(|route| route.metric);
    let mut routes = routes.into_iter();
    let best = routes.next()?;
    if routes.next().is_some_and(|next| next.metric == best.metric) {
        return None;
    }
    best.gateway_mac.is_some().then_some(best)
}

async fn record_lan_member(
    conn: &mut PgConnection,
    device_id: i32,
    route: Option<DefaultRoute>,
) -> Result<()> {
    let Some(route) = route else {
        sqlx::query!("DELETE FROM lan_member WHERE device_id = $1", device_id)
            .execute(&mut *conn)
            .await?;
        return round::forget_other_lans(conn, device_id, None).await;
    };

    let network = IpNetwork::new(route.address.network(), route.address.prefix())?;
    let lan_id = sqlx::query_scalar!(
        r#"WITH lan AS (
               INSERT INTO lan (gateway_mac, network, gateway_ip)
               VALUES ($2::text::macaddr, $3, $4)
               ON CONFLICT (gateway_mac, network) DO UPDATE SET gateway_ip = EXCLUDED.gateway_ip
               RETURNING id
           )
           INSERT INTO lan_member (device_id, lan_id, interface, address)
           SELECT $1, id, $5, $6 FROM lan
           ON CONFLICT (device_id) DO UPDATE SET
               lan_id = EXCLUDED.lan_id,
               interface = EXCLUDED.interface,
               address = EXCLUDED.address,
               joined_at = CASE WHEN lan_member.lan_id = EXCLUDED.lan_id
                                THEN lan_member.joined_at ELSE NOW() END
           RETURNING lan_id"#,
        device_id,
        route.gateway_mac,
        network,
        IpNetwork::from(route.gateway_ip),
        route.interface,
        route.address,
    )
    .fetch_one(&mut *conn)
    .await?;

    round::forget_other_lans(conn, device_id, Some(lan_id)).await
}

fn is_link_local(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => ip.is_link_local(),
        IpAddr::V6(ip) => ip.is_unicast_link_local(),
    }
}

/// Guards the `::macaddr` casts so one odd value can't fail the whole insert.
fn is_mac(value: &str) -> bool {
    let parts: Vec<&str> = value.split(':').collect();
    parts.len() == 6
        && parts
            .iter()
            .all(|part| part.len() == 2 && part.chars().all(|c| c.is_ascii_hexdigit()))
        && value != "00:00:00:00:00:00"
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use sqlx::PgPool;

    fn interface(address: &str, gateway: &str, mac: &str, metric: Option<u32>) -> Value {
        json!({
            "ips": [], "mac_address": "Unknown", "addresses": [address],
            "gateway": { "ip": gateway, "mac_address": mac, "metric": metric },
        })
    }

    async fn member(pool: &PgPool, device_id: i32) -> anyhow::Result<Option<(String, String)>> {
        Ok(sqlx::query_as(
            "SELECT lan.network::text, m.joined_at::text FROM lan_member m
             JOIN lan ON lan.id = m.lan_id WHERE m.device_id = $1",
        )
        .bind(device_id)
        .fetch_optional(pool)
        .await?)
    }

    #[sqlx::test]
    #[ignore = "needs the compose Postgres; run with --test-threads=1"]
    async fn device_is_on_the_lan_of_its_default_route(pool: PgPool) -> anyhow::Result<()> {
        let device_id: i32 =
            sqlx::query_scalar("INSERT INTO device (serial_number) VALUES ('s') RETURNING id")
                .fetch_one(&pool)
                .await?;
        let wifi = interface(
            "192.168.1.23/24",
            "192.168.1.1",
            "aa:bb:cc:dd:ee:01",
            Some(600),
        );
        let eth = interface("10.0.0.5/24", "10.0.0.1", "aa:bb:cc:dd:ee:02", Some(100));
        let record = |interfaces: Value| {
            let pool = pool.clone();
            async move {
                let mut conn = pool.acquire().await?;
                let info = json!({ "network": { "interfaces": interfaces } });
                record_interface_addresses(&mut conn, device_id, &info).await
            }
        };

        record(json!({ "wlan0": wifi })).await?;
        let (network, joined) = member(&pool, device_id).await?.unwrap_or_default();
        assert_eq!(network, "192.168.1.0/24");

        record(json!({ "wlan0": wifi, "eth0": eth })).await?;
        let (network, moved) = member(&pool, device_id).await?.unwrap_or_default();
        assert_eq!(network, "10.0.0.0/24");
        assert_ne!(moved, joined);

        record(json!({ "wlan0": wifi, "eth0": eth })).await?;
        assert_eq!(member(&pool, device_id).await?.unwrap_or_default().1, moved);

        // The main route without a gateway MAC doesn't fall back to the backup's LAN.
        let eth_no_mac = interface("10.0.0.5/24", "10.0.0.1", "", Some(100));
        record(json!({ "wlan0": wifi, "eth0": eth_no_mac })).await?;
        assert_eq!(member(&pool, device_id).await?, None);

        // Without metrics (older smithd) two gateways leave the default route unknown.
        let wifi = interface("192.168.1.23/24", "192.168.1.1", "aa:bb:cc:dd:ee:01", None);
        let eth = interface("10.0.0.5/24", "10.0.0.1", "aa:bb:cc:dd:ee:02", None);
        record(json!({ "wlan0": wifi, "eth0": eth })).await?;
        assert_eq!(member(&pool, device_id).await?, None);
        let lans: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM lan")
            .fetch_one(&pool)
            .await?;
        assert_eq!(lans, 2);

        Ok(())
    }
}
