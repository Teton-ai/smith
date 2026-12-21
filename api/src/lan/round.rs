//! LAN reachability rounds: devices on a LAN listen and probe each other at the same time,
//! and the round's results set the LAN's status. Devices get their round in the home
//! response and report to `/smith/lan/probes`; nothing goes through the command queue.

use anyhow::Result;
use rand::seq::IndexedRandom;
use smith::utils::schema::{LanPeer, LanProbeReport, LanRound};
use sqlx::types::ipnetwork::IpNetwork;
use sqlx::{PgConnection, PgPool};
use std::time::Duration;
use tokio::time::MissedTickBehavior;
use tracing::{error, info};

/// Peers each device probes, unless the LAN is mixed and every pair is probed.
const PEERS_PER_DEVICE: usize = 3;
/// Devices poll every 20 s when idle, so they all have the round well before probing.
const PROBE_AFTER: Duration = Duration::from_secs(60);
const LISTEN_UNTIL: Duration = Duration::from_secs(4 * 60);
/// Rounds whose devices haven't all reported by now end with what they have.
const ROUND_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const FINISH_INTERVAL: Duration = Duration::from_secs(30);
/// First smithd release that listens and probes.
const MIN_SMITHD_VERSION: (u64, u64, u64) = (0, 2, 253);

pub enum Started {
    Round { id: i32, devices: usize },
    NoLan,
    AlreadyRunning,
    TooFewDevices,
}

/// Starts a round with the LAN's online devices that run a smithd able to take part.
pub async fn start(pool: &PgPool, lan_id: i32) -> Result<Started> {
    let mut tx = pool.begin().await?;
    // No row lock: the running-round index already allows one round, and locking the LAN
    // here would take locks in the opposite order from `finish`.
    let Some(status) = sqlx::query_scalar!("SELECT status FROM lan WHERE id = $1", lan_id)
        .fetch_optional(&mut *tx)
        .await?
    else {
        return Ok(Started::NoLan);
    };

    let candidates = sqlx::query!(
        r#"SELECT m.device_id, m.address, d.system_info->'smith'->>'version' AS version
           FROM lan_member m
           JOIN device d ON d.id = m.device_id
           WHERE m.lan_id = $1
             AND d.approved AND NOT d.archived AND d.token IS NOT NULL
             AND d.last_ping > NOW() - INTERVAL '3 minutes'
           ORDER BY m.device_id"#,
        lan_id
    )
    .fetch_all(&mut *tx)
    .await?;
    let members: Vec<(i32, IpNetwork)> = candidates
        .into_iter()
        .filter(|row| row.version.as_deref().is_some_and(supports_rounds))
        .map(|row| (row.device_id, row.address))
        .collect();
    if members.len() < 2 {
        return Ok(Started::TooFewDevices);
    }

    let Some(round_id) = sqlx::query_scalar!(
        r#"INSERT INTO lan_round (lan_id) VALUES ($1)
           ON CONFLICT (lan_id) WHERE finished_at IS NULL DO NOTHING
           RETURNING id"#,
        lan_id
    )
    .fetch_optional(&mut *tx)
    .await?
    else {
        return Ok(Started::AlreadyRunning);
    };

    let ids: Vec<i32> = members.iter().map(|(id, _)| *id).collect();
    let peers = assign_peers(&ids, status == "mixed");
    for ((device_id, address), peers) in members.iter().zip(peers) {
        sqlx::query!(
            "INSERT INTO lan_round_member (round_id, device_id, address, peers)
             VALUES ($1, $2, $3, $4)",
            round_id,
            device_id,
            address,
            &peers
        )
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;

    info!(
        lan_id,
        round_id,
        devices = members.len(),
        "Started LAN round"
    );
    Ok(Started::Round {
        id: round_id,
        devices: members.len(),
    })
}

fn supports_rounds(version: &str) -> bool {
    let core = version.split(['-', '+']).next().unwrap_or_default();
    let mut parts = core.split('.').map(str::parse::<u64>);
    match (parts.next(), parts.next(), parts.next()) {
        (Some(Ok(major)), Some(Ok(minor)), Some(Ok(patch))) => {
            (major, minor, patch) >= MIN_SMITHD_VERSION
        }
        _ => false,
    }
}

/// Peers per device, in the order of `ids`. Every pair on a mixed LAN, so p2p has a full
/// map there; otherwise a few random peers, since an open or closed LAN behaves as a whole.
fn assign_peers(ids: &[i32], all_pairs: bool) -> Vec<Vec<i32>> {
    let mut rng = rand::rng();
    ids.iter()
        .map(|id| {
            let others: Vec<i32> = ids.iter().copied().filter(|other| other != id).collect();
            if all_pairs {
                others
            } else {
                others.sample(&mut rng, PEERS_PER_DEVICE).copied().collect()
            }
        })
        .collect()
}

/// The device's running round, for the home response, while its listening window is open.
pub async fn for_device(pool: &PgPool, device_id: i32) -> Result<Option<LanRound>> {
    let rows = sqlx::query!(
        r#"SELECT r.id,
                  me.address,
                  EXTRACT(EPOCH FROM NOW() - r.started_at)::float8 AS "elapsed!",
                  p.serial_number AS "peer_serial?",
                  pm.address AS "peer_address?"
           FROM lan_round_member me
           JOIN lan_round r ON r.id = me.round_id AND r.finished_at IS NULL
           -- Only the round of the device's current LAN, if it moved during another.
           JOIN lan_member cur ON cur.device_id = me.device_id AND cur.lan_id = r.lan_id
           LEFT JOIN lan_round_member pm
             ON pm.round_id = r.id AND pm.device_id = ANY(me.peers)
           LEFT JOIN device p ON p.id = pm.device_id
           WHERE me.device_id = $1"#,
        device_id
    )
    .fetch_all(pool)
    .await?;

    let Some(first) = rows.first() else {
        return Ok(None);
    };
    let elapsed = Duration::try_from_secs_f64(first.elapsed.max(0.0)).unwrap_or_default();
    let Some(listen_for) = LISTEN_UNTIL.checked_sub(elapsed) else {
        return Ok(None);
    };
    let probe_in = PROBE_AFTER.saturating_sub(elapsed);

    let id = first.id;
    let address = first.address.ip();
    let peers = rows
        .into_iter()
        .filter_map(|row| {
            Some(LanPeer {
                serial_number: row.peer_serial?,
                address: row.peer_address?.ip(),
            })
        })
        .collect();
    Ok(Some(LanRound {
        id,
        address,
        peers,
        probe_in_secs: probe_in.as_secs(),
        listen_for_secs: listen_for.as_secs(),
    }))
}

/// Stores a device's results. False when the round isn't running or the device isn't in
/// it, or left its LAN. Results about devices it wasn't asked to probe, or that say nothing about the
/// network, are dropped.
pub async fn report(pool: &PgPool, device_id: i32, report: &LanProbeReport) -> Result<bool> {
    let mut tx = pool.begin().await?;
    let Some(peers) = sqlx::query_scalar!(
        r#"SELECT me.peers
           FROM lan_round_member me
           JOIN lan_round r ON r.id = me.round_id
           JOIN lan_member cur ON cur.device_id = me.device_id AND cur.lan_id = r.lan_id
           WHERE me.round_id = $1 AND me.device_id = $2 AND r.finished_at IS NULL"#,
        report.round_id,
        device_id
    )
    .fetch_optional(&mut *tx)
    .await?
    else {
        return Ok(false);
    };

    let (serials, reachable): (Vec<String>, Vec<bool>) = report
        .results
        .iter()
        .filter_map(|result| Some((result.serial_number.clone(), result.outcome.reachable()?)))
        .unzip();
    sqlx::query!(
        r#"INSERT INTO lan_pair (from_device_id, to_device_id, round_id, reachable)
           SELECT DISTINCT ON (d.id) $1, d.id, $2, x.reachable
           FROM UNNEST($3::text[], $4::bool[]) AS x (serial_number, reachable)
           JOIN device d ON d.serial_number = x.serial_number
           WHERE d.id = ANY($5)
           ON CONFLICT (from_device_id, to_device_id) DO UPDATE SET
               round_id = EXCLUDED.round_id,
               reachable = EXCLUDED.reachable,
               probed_at = NOW()"#,
        device_id,
        report.round_id,
        &serials,
        &reachable,
        &peers
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query!(
        "UPDATE lan_round_member SET reported_at = NOW() WHERE round_id = $1 AND device_id = $2",
        report.round_id,
        device_id
    )
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(true)
}

/// Ends rounds where every device reported, or that ran out of time, and sets their LAN's
/// status from the round's results. A round with no usable result keeps the old status.
/// One statement, so several api instances can run it at once.
pub async fn finish(pool: &PgPool) -> Result<u64> {
    let finished = sqlx::query!(
        r#"WITH done AS (
               UPDATE lan_round r SET finished_at = NOW()
               WHERE finished_at IS NULL
                 AND (started_at < NOW() - make_interval(secs => $1)
                      OR NOT EXISTS (SELECT 1 FROM lan_round_member m
                                     WHERE m.round_id = r.id AND m.reported_at IS NULL))
               RETURNING id, lan_id
           ),
           outcome AS (
               SELECT done.lan_id, bool_and(p.reachable) AS all_ok, bool_or(p.reachable) AS any_ok
               FROM done
               JOIN lan_pair p ON p.round_id = done.id
               GROUP BY done.lan_id
           ),
           status AS (
               UPDATE lan SET status = CASE WHEN outcome.all_ok THEN 'open'
                                            WHEN NOT outcome.any_ok THEN 'closed'
                                            ELSE 'mixed' END
               FROM outcome
               WHERE lan.id = outcome.lan_id
           )
           SELECT COUNT(*) AS "count!" FROM done"#,
        ROUND_TIMEOUT.as_secs_f64()
    )
    .fetch_one(pool)
    .await?;
    Ok(u64::try_from(finished.count).unwrap_or_default())
}

pub fn spawn_finisher(pool: PgPool) {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(FINISH_INTERVAL);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            match finish(&pool).await {
                Ok(0) => {}
                Ok(finished) => info!("Finished {finished} LAN round(s)"),
                Err(err) => error!("Failed to finish LAN rounds: {err:?}"),
            }
        }
    });
}

/// Drops the device's pairs from any LAN other than `lan_id`, so a device that moved
/// doesn't keep answering for its old LAN.
pub async fn forget_other_lans(
    conn: &mut PgConnection,
    device_id: i32,
    lan_id: Option<i32>,
) -> Result<()> {
    sqlx::query!(
        "DELETE FROM lan_pair p
         USING lan_round r
         WHERE r.id = p.round_id
           AND (p.from_device_id = $1 OR p.to_device_id = $1)
           AND r.lan_id IS DISTINCT FROM $2",
        device_id,
        lan_id
    )
    .execute(&mut *conn)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use smith::utils::schema::{LanProbeOutcome, LanProbeResult};

    /// A LAN with `count` online devices on a smithd that probes, serials `d0`, `d1`, ...
    async fn seed_lan(pool: &PgPool, count: i32) -> Result<(i32, Vec<i32>)> {
        let lan_id: i32 = sqlx::query_scalar(
            "INSERT INTO lan (gateway_mac, network, gateway_ip)
             VALUES ('aa:bb:cc:dd:ee:01', '192.168.1.0/24', '192.168.1.1') RETURNING id",
        )
        .fetch_one(pool)
        .await?;
        let mut ids = Vec::new();
        for i in 0..count {
            let id: i32 = sqlx::query_scalar(
                "INSERT INTO device (serial_number, approved, token, last_ping, system_info)
                 VALUES ($1, true, $1, NOW(), '{\"smith\": {\"version\": \"0.2.253\"}}')
                 RETURNING id",
            )
            .bind(format!("d{i}"))
            .fetch_one(pool)
            .await?;
            sqlx::query(
                "INSERT INTO lan_member (device_id, lan_id, interface, address)
                 VALUES ($1, $2, 'wlan0', $3::inet)",
            )
            .bind(id)
            .bind(lan_id)
            .bind(format!("192.168.1.{}/24", 10 + i))
            .execute(pool)
            .await?;
            ids.push(id);
        }
        Ok((lan_id, ids))
    }

    async fn status(pool: &PgPool, lan_id: i32) -> Result<String> {
        Ok(sqlx::query_scalar("SELECT status FROM lan WHERE id = $1")
            .bind(lan_id)
            .fetch_one(pool)
            .await?)
    }

    /// Reports every assigned peer with `outcome`.
    async fn report_all(pool: &PgPool, device_id: i32, outcome: LanProbeOutcome) -> Result<bool> {
        let Some(round) = for_device(pool, device_id).await? else {
            return Ok(false);
        };
        let results = round
            .peers
            .into_iter()
            .map(|peer| LanProbeResult {
                serial_number: peer.serial_number,
                outcome,
            })
            .collect();
        report(
            pool,
            device_id,
            &LanProbeReport {
                round_id: round.id,
                results,
            },
        )
        .await
    }

    #[sqlx::test]
    #[ignore = "needs the compose Postgres; run with --test-threads=1"]
    async fn a_round_sets_the_lan_status(pool: PgPool) -> Result<()> {
        let (lan_id, ids) = seed_lan(&pool, 3).await?;

        let Started::Round { devices, .. } = start(&pool, lan_id).await? else {
            anyhow::bail!("round didn't start");
        };
        assert_eq!(devices, 3);
        assert!(matches!(
            start(&pool, lan_id).await?,
            Started::AlreadyRunning
        ));

        let round = for_device(&pool, ids[0]).await?;
        let round = round.ok_or_else(|| anyhow::anyhow!("no round for the device"))?;
        assert_eq!(round.peers.len(), 2);
        assert_eq!(round.address.to_string(), "192.168.1.10");
        assert!((50..=60).contains(&round.probe_in_secs));

        // Not everyone reported yet, so the round keeps running.
        assert!(report_all(&pool, ids[0], LanProbeOutcome::Ok).await?);
        assert_eq!(finish(&pool).await?, 0);

        // Refused says nothing about the network, so it doesn't make the LAN mixed.
        assert!(report_all(&pool, ids[1], LanProbeOutcome::Ok).await?);
        assert!(report_all(&pool, ids[2], LanProbeOutcome::Refused).await?);
        assert_eq!(finish(&pool).await?, 1);
        assert_eq!(status(&pool, lan_id).await?, "open");
        assert_eq!(for_device(&pool, ids[0]).await?, None);

        // A late report for a finished round is turned away.
        let late = LanProbeReport {
            round_id: round.id,
            results: Vec::new(),
        };
        assert!(!report(&pool, ids[0], &late).await?);

        // One pair failing makes the LAN mixed, and the next round probes every pair.
        start(&pool, lan_id).await?;
        assert!(report_all(&pool, ids[0], LanProbeOutcome::Timeout).await?);
        assert!(report_all(&pool, ids[1], LanProbeOutcome::Ok).await?);
        assert!(report_all(&pool, ids[2], LanProbeOutcome::Ok).await?);
        finish(&pool).await?;
        assert_eq!(status(&pool, lan_id).await?, "mixed");

        let pairs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM lan_pair")
            .fetch_one(&pool)
            .await?;
        assert_eq!(pairs, 6);
        let Started::Round { id: full, .. } = start(&pool, lan_id).await? else {
            anyhow::bail!("round didn't start");
        };
        let full_peers: Vec<Vec<i32>> =
            sqlx::query_scalar("SELECT peers FROM lan_round_member WHERE round_id = $1")
                .bind(full)
                .fetch_all(&pool)
                .await?;
        assert!(full_peers.iter().all(|peers| peers.len() == 2));

        // A device that moves to another LAN takes its pairs with it.
        let mut conn = pool.acquire().await?;
        forget_other_lans(&mut conn, ids[0], None).await?;
        let pairs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM lan_pair")
            .fetch_one(&pool)
            .await?;
        assert_eq!(pairs, 2);

        // Nor does it keep getting, or reporting for, the old LAN's round.
        sqlx::query("DELETE FROM lan_member WHERE device_id = $1")
            .bind(ids[0])
            .execute(&pool)
            .await?;
        assert_eq!(for_device(&pool, ids[0]).await?, None);
        let stale = LanProbeReport {
            round_id: full,
            results: Vec::new(),
        };
        assert!(!report(&pool, ids[0], &stale).await?);

        Ok(())
    }

    #[test]
    fn needs_a_smithd_that_takes_part() {
        assert!(supports_rounds("0.2.253"));
        assert!(supports_rounds("0.3.0-rc.1"));
        assert!(!supports_rounds("0.2.252"));
        assert!(!supports_rounds("dev"));
    }

    #[test]
    fn assigns_a_few_peers_or_every_pair() {
        let ids = [1, 2, 3, 4, 5];
        for (id, peers) in ids.iter().zip(assign_peers(&ids, false)) {
            assert_eq!(peers.len(), PEERS_PER_DEVICE);
            assert!(!peers.contains(id));
        }
        let all = assign_peers(&ids, true);
        assert!(all.iter().all(|peers| peers.len() == ids.len() - 1));
        assert_eq!(assign_peers(&[1, 2], false), vec![vec![2], vec![1]]);
    }
}
