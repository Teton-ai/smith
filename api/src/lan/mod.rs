pub mod route;

use anyhow::Result;
use models::system::Network;
use serde_json::Value;
use smith::utils::schema::{LanPeer, LanProbe};
use sqlx::types::Uuid;
use sqlx::types::ipnetwork::IpNetwork;
use sqlx::{Acquire, PgConnection, PgPool};
use std::collections::HashSet;
use std::net::IpAddr;
use std::time::Duration;
use tokio::time::MissedTickBehavior;
use tracing::{error, info};

/// Replaces the device's interface addresses with the ones in its latest `system_info`.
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

            interfaces.push(name.clone());
            addresses.push(address);
            mac_addresses.push(Some(item.mac_address.clone()).filter(|mac| is_mac(mac)));
            gateway_ips.push(gateway.map(IpNetwork::from));
            gateway_macs.push(gateway.and(gateway_mac).map(str::to_string));
        }
    }

    let mut tx = conn.begin().await?;
    let before: HashSet<(Option<String>, Option<String>)> = sqlx::query!(
        r#"DELETE FROM device_interface_address WHERE device_id = $1
           RETURNING gateway_mac::text, network(address)::text AS network"#,
        device_id
    )
    .fetch_all(&mut *tx)
    .await?
    .into_iter()
    .map(|row| (row.gateway_mac, row.network))
    .collect();
    let after = sqlx::query!(
        r#"INSERT INTO device_interface_address
               (device_id, interface, address, mac_address, gateway_ip, gateway_mac)
           SELECT $1, UNNEST($2::text[]), UNNEST($3::inet[]), UNNEST($4::text[])::macaddr,
                  UNNEST($5::inet[]), UNNEST($6::text[])::macaddr
           ON CONFLICT DO NOTHING
           RETURNING gateway_mac::text, network(address)::text AS network"#,
        device_id,
        &interfaces,
        &addresses,
        &mac_addresses as &[Option<String>],
        &gateway_ips as &[Option<IpNetwork>],
        &gateway_macs as &[Option<String>],
    )
    .fetch_all(&mut *tx)
    .await?;

    // Only joining a LAN needs a probe; leaving one or a new address on the same
    // LAN doesn't change who the device can reach.
    let joined_lan = after
        .into_iter()
        .any(|row| row.gateway_mac.is_some() && !before.contains(&(row.gateway_mac, row.network)));
    if joined_lan {
        sqlx::query!(
            "INSERT INTO lan_probe_pending (device_id) VALUES ($1) ON CONFLICT DO NOTHING",
            device_id
        )
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;

    Ok(())
}

/// Stores a device's LAN probe results over its earlier ones for the same peer
/// addresses. Inside an open transaction this is a savepoint, like above.
pub async fn save_probes(
    conn: &mut PgConnection,
    device_id: i32,
    run: Uuid,
    results: &[LanProbe],
) -> Result<()> {
    if results.is_empty() {
        return Ok(());
    }
    let serial_numbers: Vec<&str> = results.iter().map(|r| r.serial_number.as_str()).collect();
    let addresses: Vec<IpNetwork> = results.iter().map(|r| r.address.into()).collect();
    let reachable: Vec<Option<bool>> = results.iter().map(|r| r.outcome.reachable()).collect();
    let outcomes = results
        .iter()
        .map(|r| {
            serde_json::to_value(r.outcome)?
                .as_str()
                .map(str::to_string)
                .ok_or_else(|| anyhow::anyhow!("LAN probe outcome is not a name"))
        })
        .collect::<Result<Vec<String>>>()?;
    let rtts: Vec<Option<i32>> = results
        .iter()
        .map(|r| r.rtt_ms.map(|ms| i32::try_from(ms).unwrap_or(i32::MAX)))
        .collect();

    let mut tx = conn.begin().await?;
    // Runs can overlap and finish out of order; only the latest one counts.
    let current = sqlx::query_scalar!(
        r#"SELECT EXISTS (
               SELECT 1 FROM lan_probe_assignment WHERE device_id = $1 AND run = $2
           ) AS "current!""#,
        device_id,
        run
    )
    .fetch_one(&mut *tx)
    .await?;
    if !current {
        info!(device_id, %run, "Ignored LAN probe results from a superseded run");
        tx.rollback().await?;
        return Ok(());
    }
    // A probe covers all of a peer's addresses on the LAN, so addresses it no
    // longer has there (DHCP moved it) go rather than keep an old result.
    // Other LANs the two share aren't covered, so their results stay.
    sqlx::query!(
        r#"DELETE FROM lan_probe p
           USING device peer
           WHERE p.device_id = $1 AND p.peer_id = peer.id
             AND peer.serial_number = ANY($2::text[])
             AND EXISTS (
                 SELECT 1 FROM UNNEST($2::text[], $3::inet[]) AS r(serial_number, address)
                 WHERE r.serial_number = peer.serial_number AND p.network >>= r.address
             )
             AND NOT EXISTS (
                 SELECT 1 FROM UNNEST($2::text[], $3::inet[]) AS r(serial_number, address)
                 WHERE r.serial_number = peer.serial_number AND r.address = p.address
             )"#,
        device_id,
        &serial_numbers as &[&str],
        &addresses,
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query!(
        r#"INSERT INTO lan_probe
               (device_id, peer_id, address, reachable, outcome, rtt_ms, gateway_mac, network)
           SELECT DISTINCT ON (peer.id, r.address)
                  $1, peer.id, r.address, r.reachable, r.outcome, r.rtt_ms,
                  lan.gateway_mac, lan.network
           FROM UNNEST($2::text[], $3::inet[], $4::bool[], $5::text[], $6::int[])
                AS r(serial_number, address, reachable, outcome, rtt_ms)
           JOIN device peer ON peer.serial_number = r.serial_number
           LEFT JOIN LATERAL (
               SELECT dia.gateway_mac, network(dia.address) AS network
               FROM device_interface_address dia
               WHERE dia.device_id = $1 AND dia.gateway_mac IS NOT NULL
                 AND dia.address >>= r.address
               LIMIT 1
           ) lan ON true
           ON CONFLICT (device_id, peer_id, address) DO UPDATE SET
               reachable = EXCLUDED.reachable,
               outcome = EXCLUDED.outcome,
               rtt_ms = EXCLUDED.rtt_ms,
               gateway_mac = EXCLUDED.gateway_mac,
               network = EXCLUDED.network,
               checked_at = NOW()"#,
        device_id,
        &serial_numbers as &[&str],
        &addresses,
        &reachable as &[Option<bool>],
        &outcomes,
        &rtts as &[Option<i32>],
    )
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Queues every online device on a LAN (or only on the given one) for a probe.
/// Returns how many were queued.
pub async fn queue_probes(
    pool: &PgPool,
    gateway_mac: Option<&str>,
    network: Option<&str>,
) -> Result<u64> {
    let queued = sqlx::query!(
        r#"INSERT INTO lan_probe_pending (device_id)
           SELECT DISTINCT dia.device_id
           FROM device_interface_address dia
           JOIN device d ON d.id = dia.device_id
           WHERE dia.gateway_mac IS NOT NULL
             AND NOT d.archived
             AND d.last_ping > NOW() - INTERVAL '3 minutes'
             AND ($1::text IS NULL OR (dia.gateway_mac = $1::text::macaddr
                                       AND network(dia.address) = $2::text::cidr))
           ON CONFLICT DO NOTHING"#,
        gateway_mac,
        network,
    )
    .execute(pool)
    .await?
    .rows_affected();
    Ok(queued)
}

/// Peers each queued device probes on each of its LANs. They probe it back, so
/// every pair is checked both ways.
const PROBED_PEERS: i64 = 3;
const ASSIGN_INTERVAL: Duration = Duration::from_secs(30);

/// Takes the queued devices and hands them and their picked peers a probe run.
/// Returns how many devices were assigned one.
pub async fn assign_probes(pool: &PgPool) -> Result<usize> {
    let mut tx = pool.begin().await?;
    // SKIP LOCKED: each queued device is taken by one api replica only.
    let claimed: Vec<i32> = sqlx::query_scalar!(
        "DELETE FROM lan_probe_pending
         WHERE device_id IN (SELECT device_id FROM lan_probe_pending FOR UPDATE SKIP LOCKED)
         RETURNING device_id"
    )
    .fetch_all(&mut *tx)
    .await?;
    if claimed.is_empty() {
        tx.rollback().await?;
        return Ok(0);
    }

    let rows = sqlx::query!(
        r#"
        WITH lan AS (
            SELECT DISTINCT gateway_mac, network(address) AS network
            FROM device_interface_address
            WHERE device_id = ANY($1) AND gateway_mac IS NOT NULL
        ), member AS (
            SELECT dia.device_id, d.serial_number, lan.gateway_mac, lan.network, dia.address
            FROM lan
            JOIN device_interface_address dia
              ON dia.gateway_mac = lan.gateway_mac AND network(dia.address) = lan.network
            JOIN device d ON d.id = dia.device_id
            WHERE NOT d.archived AND d.last_ping > NOW() - INTERVAL '3 minutes'
        ), lan_device AS (
            SELECT DISTINCT device_id, serial_number, gateway_mac, network FROM member
        ), pick AS (
            SELECT me.device_id AS a, peer.device_id AS b, me.gateway_mac, me.network
            FROM lan_device me
            CROSS JOIN LATERAL (
                SELECT p.device_id FROM lan_device p
                WHERE p.gateway_mac = me.gateway_mac AND p.network = me.network
                  AND p.device_id <> me.device_id
                ORDER BY random()
                LIMIT $2
            ) peer
            WHERE me.device_id = ANY($1)
        ), edge AS (
            SELECT a AS prober, b AS target, gateway_mac, network FROM pick
            UNION
            SELECT b, a, gateway_mac, network FROM pick
        )
        SELECT edge.prober AS "prober!", m.serial_number AS "serial_number!",
               array_agg(m.address) AS "addresses!"
        FROM edge
        JOIN member m
          ON m.device_id = edge.target
         AND m.gateway_mac = edge.gateway_mac
         AND m.network = edge.network
        GROUP BY edge.prober, m.serial_number
        ORDER BY 1, 2
        "#,
        &claimed,
        PROBED_PEERS,
    )
    .fetch_all(&mut *tx)
    .await?;

    // Rows are ordered by prober, so each device's peers are a contiguous run.
    let mut assignments: Vec<(i32, Vec<LanPeer>)> = Vec::new();
    for row in rows {
        let peer = LanPeer {
            serial_number: row.serial_number,
            addresses: row.addresses.iter().map(IpNetwork::ip).collect(),
        };
        match assignments.last_mut() {
            Some((device_id, peers)) if *device_id == row.prober => peers.push(peer),
            _ => assignments.push((row.prober, vec![peer])),
        }
    }

    let device_ids: Vec<i32> = assignments.iter().map(|(id, _)| *id).collect();
    let peers = assignments
        .iter()
        .map(|(_, peers)| serde_json::to_value(peers))
        .collect::<Result<Vec<_>, _>>()?;
    sqlx::query!(
        "INSERT INTO lan_probe_assignment (device_id, run, peers, assigned_at)
         SELECT UNNEST($1::int[]), $2, UNNEST($3::jsonb[]), NOW()
         ON CONFLICT (device_id) DO UPDATE SET
             run = EXCLUDED.run, peers = EXCLUDED.peers, assigned_at = EXCLUDED.assigned_at",
        &device_ids,
        Uuid::new_v4(),
        &peers,
    )
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(device_ids.len())
}

/// Hands out probe runs on its own task, so a queued device gets one within
/// `ASSIGN_INTERVAL` without any request handler doing the work.
pub fn spawn_probe_assigner(pool: PgPool) {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(ASSIGN_INTERVAL);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            match assign_probes(&pool).await {
                Ok(0) => {}
                Ok(assigned) => info!("Assigned LAN probes to {assigned} device(s)"),
                Err(err) => error!("Failed to assign LAN probes: {err:?}"),
            }
        }
    });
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
    use smith::utils::schema::LanProbeOutcome;
    use sqlx::types::Json as SqlxJson;

    /// Devices by serial on the LAN behind `gateway_mac`, at `10.<subnet>.0.<n>/24`,
    /// online unless `seen` is older than 3 minutes.
    async fn on_lan(
        pool: &PgPool,
        gateway_mac: &str,
        subnet: u8,
        devices: &[(&str, &str)],
    ) -> anyhow::Result<Vec<i32>> {
        let mut ids = Vec::new();
        for (n, (serial, seen)) in devices.iter().enumerate() {
            let id: i32 = sqlx::query_scalar(&format!(
                "INSERT INTO device (serial_number, last_ping) VALUES ($1, NOW() - INTERVAL '{seen}') RETURNING id"
            ))
            .bind(serial)
            .fetch_one(pool)
            .await?;
            sqlx::query(
                "INSERT INTO device_interface_address (device_id, interface, address, gateway_ip, gateway_mac)
                 VALUES ($1, 'eth0', $2::inet, $3::inet, $4::macaddr)",
            )
            .bind(id)
            .bind(format!("10.{subnet}.0.{}/24", n + 10))
            .bind(format!("10.{subnet}.0.1"))
            .bind(gateway_mac)
            .execute(pool)
            .await?;
            ids.push(id);
        }
        Ok(ids)
    }

    async fn pending(pool: &PgPool) -> anyhow::Result<Vec<i32>> {
        Ok(
            sqlx::query_scalar("SELECT device_id FROM lan_probe_pending ORDER BY device_id")
                .fetch_all(pool)
                .await?,
        )
    }

    #[sqlx::test]
    #[ignore = "needs the compose Postgres; run with --test-threads=1"]
    async fn joining_a_lan_queues_a_probe_but_an_unchanged_lan_does_not(
        pool: PgPool,
    ) -> anyhow::Result<()> {
        let id: i32 =
            sqlx::query_scalar("INSERT INTO device (serial_number) VALUES ('a1') RETURNING id")
                .fetch_one(&pool)
                .await?;
        let system_info = |address: &str, gateway_mac: &str| {
            serde_json::json!({ "network": { "interfaces": { "wlan0": {
                "ips": [], "mac_address": "02:00:00:00:00:01", "addresses": [address],
                "gateway": { "ip": "10.0.0.1", "mac_address": gateway_mac },
            }}}})
        };
        let mut conn = pool.acquire().await?;

        record_interface_addresses(
            &mut conn,
            id,
            &system_info("10.0.0.10/24", "aa:aa:aa:aa:aa:01"),
        )
        .await?;
        assert_eq!(pending(&pool).await?, [id], "joined a LAN");

        sqlx::query("DELETE FROM lan_probe_pending")
            .execute(&pool)
            .await?;
        record_interface_addresses(
            &mut conn,
            id,
            &system_info("10.0.0.20/24", "aa:aa:aa:aa:aa:01"),
        )
        .await?;
        assert!(pending(&pool).await?.is_empty(), "new address, same LAN");

        record_interface_addresses(
            &mut conn,
            id,
            &system_info("10.0.0.20/24", "aa:aa:aa:aa:aa:02"),
        )
        .await?;
        assert_eq!(
            pending(&pool).await?,
            [id],
            "same subnet behind another gateway"
        );
        Ok(())
    }

    #[sqlx::test]
    #[ignore = "needs the compose Postgres; run with --test-threads=1"]
    async fn queued_devices_probe_online_peers_on_their_lan_and_are_probed_back(
        pool: PgPool,
    ) -> anyhow::Result<()> {
        let lan = on_lan(
            &pool,
            "aa:aa:aa:aa:aa:01",
            0,
            &[
                ("a1", "0 s"),
                ("a2", "0 s"),
                ("a3", "0 s"),
                ("a4", "0 s"),
                ("a5", "0 s"),
                ("offline", "1 hour"),
            ],
        )
        .await?;
        let alone = on_lan(&pool, "bb:bb:bb:bb:bb:01", 1, &[("alone", "0 s")]).await?;
        sqlx::query("INSERT INTO lan_probe_pending (device_id) VALUES ($1), ($2)")
            .bind(lan[0])
            .bind(alone[0])
            .execute(&pool)
            .await?;

        assert_eq!(
            assign_probes(&pool).await?,
            4,
            "a1 and the 3 peers it probes"
        );
        assert!(pending(&pool).await?.is_empty());

        let assigned: Vec<(i32, SqlxJson<Vec<LanPeer>>)> =
            sqlx::query_as("SELECT device_id, peers FROM lan_probe_assignment ORDER BY device_id")
                .fetch_all(&pool)
                .await?;
        let serial = |id: i32| {
            lan.iter()
                .position(|&d| d == id)
                .map(|n| format!("a{}", n + 1))
        };
        let (_, a1_peers) = assigned
            .iter()
            .find(|(id, _)| *id == lan[0])
            .ok_or_else(|| anyhow::anyhow!("a1 has no assignment"))?;
        assert_eq!(a1_peers.len(), 3);
        for peer in a1_peers.iter() {
            let n: u8 = peer.serial_number[1..].parse()?;
            assert!((2..=5).contains(&n), "{peer:?}");
            assert_eq!(peer.addresses, [IpAddr::from([10, 0, 0, n + 9])]);
        }
        for (id, peers) in assigned.iter().filter(|(id, _)| *id != lan[0]) {
            assert!(
                a1_peers
                    .iter()
                    .any(|p| Some(&p.serial_number) == serial(*id).as_ref()),
                "only a1's peers are assigned"
            );
            assert_eq!(
                peers.0,
                [LanPeer {
                    serial_number: "a1".to_owned(),
                    addresses: vec![IpAddr::from([10, 0, 0, 10])],
                }]
            );
        }

        let poll = crate::device::load_device_poll_state(lan[0], &pool).await?;
        assert!(
            poll.and_then(|p| p.lan_probe).is_some(),
            "handed out right away"
        );
        sqlx::query("UPDATE lan_probe_assignment SET assigned_at = NOW() - INTERVAL '2 minutes'")
            .execute(&pool)
            .await?;
        let poll = crate::device::load_device_poll_state(lan[0], &pool).await?;
        assert!(
            poll.and_then(|p| p.lan_probe).is_none(),
            "stops after the window"
        );
        Ok(())
    }

    #[sqlx::test]
    #[ignore = "needs the compose Postgres; run with --test-threads=1"]
    async fn probe_results_replace_earlier_ones_on_their_lan_from_the_latest_run(
        pool: PgPool,
    ) -> anyhow::Result<()> {
        let ids = on_lan(
            &pool,
            "aa:aa:aa:aa:aa:01",
            0,
            &[("a1", "0 s"), ("a2", "0 s")],
        )
        .await?;
        // Both are also on LAN B, at 10.1.0.10 and 10.1.0.11.
        for (n, id) in ids.iter().enumerate() {
            sqlx::query(
                "INSERT INTO device_interface_address (device_id, interface, address, gateway_ip, gateway_mac)
                 VALUES ($1, 'wlan0', $2::inet, '10.1.0.1', 'bb:bb:bb:bb:bb:01')",
            )
            .bind(id)
            .bind(format!("10.1.0.{}/24", n + 10))
            .execute(&pool)
            .await?;
        }
        let run = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO lan_probe_assignment (device_id, run, peers) VALUES ($1, $2, '[]')",
        )
        .bind(ids[0])
        .bind(run)
        .execute(&pool)
        .await?;
        let result = |address: [u8; 4], outcome, rtt_ms| LanProbe {
            serial_number: "a2".to_owned(),
            address: IpAddr::from(address),
            outcome,
            rtt_ms,
        };
        let mut conn = pool.acquire().await?;
        save_probes(
            &mut conn,
            ids[0],
            run,
            &[
                result([10, 0, 0, 11], LanProbeOutcome::Refused, Some(3)),
                result([10, 0, 0, 99], LanProbeOutcome::Connected, Some(2)),
                result([10, 1, 0, 11], LanProbeOutcome::Connected, Some(4)),
            ],
        )
        .await?;
        // On LAN A only: a2 no longer has .99 there, and LAN B isn't covered.
        save_probes(
            &mut conn,
            ids[0],
            run,
            &[result([10, 0, 0, 11], LanProbeOutcome::TimedOut, None)],
        )
        .await?;
        // A superseded run finishing late changes nothing.
        save_probes(
            &mut conn,
            ids[0],
            Uuid::new_v4(),
            &[result([10, 0, 0, 11], LanProbeOutcome::Connected, Some(1))],
        )
        .await?;

        type Row = (String, Option<bool>, String, Option<String>);
        let rows: Vec<Row> = sqlx::query_as(
            "SELECT host(address), reachable, outcome, gateway_mac::text FROM lan_probe ORDER BY address",
        )
        .fetch_all(&pool)
        .await?;
        assert_eq!(
            rows,
            [
                (
                    "10.0.0.11".to_owned(),
                    Some(false),
                    "TimedOut".to_owned(),
                    Some("aa:aa:aa:aa:aa:01".to_owned())
                ),
                (
                    "10.1.0.11".to_owned(),
                    Some(true),
                    "Connected".to_owned(),
                    Some("bb:bb:bb:bb:bb:01".to_owned())
                ),
            ]
        );
        Ok(())
    }
}
