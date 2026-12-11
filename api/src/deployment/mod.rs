use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, VecDeque};

use chrono::{DateTime, Utc};
use models::deployment::Deployment;
use models::deployment::DeploymentRequest;
use models::deployment::DeploymentStatus;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::PgPool;
use sqlx::types::Json as SqlxJson;
use sqlx::types::chrono;
use utoipa::ToSchema;

use crate::config::Config;
use crate::error::ApiError;
use crate::slack::send_slack_notification;

pub mod route;

/// Most buckets a staggered retarget is split into; smaller sets get one device
/// per bucket.
pub const STAGGER_MAX_BUCKETS: usize = 20;
pub const STAGGER_INTERVAL_MINUTES: i32 = 5;

/// Deploy to Selected above this many devices is staggered unless the caller
/// opts out.
pub const BULK_STAGGER_THRESHOLD: usize = 15;

pub fn bucket_count(device_count: usize) -> usize {
    device_count.min(STAGGER_MAX_BUCKETS)
}

/// Consecutive chunks of the ranked devices rather than a modulo, so bucket
/// sizes differ by at most one device whatever the set size.
pub fn bucket_for_rank(rank: usize, device_count: usize) -> usize {
    if device_count == 0 {
        return 0;
    }
    rank * bucket_count(device_count) / device_count
}

/// Minutes between the first and the last bucket opening.
pub fn stagger_window_minutes(device_count: usize) -> i32 {
    bucket_count(device_count).saturating_sub(1) as i32 * STAGGER_INTERVAL_MINUTES
}

/// A rollout times out twice its stagger window after it starts, so a device
/// whose wave opened last still has time to update, and never sooner than this.
pub const ROLLOUT_MIN_TIMEOUT_MINUTES: i32 = 60;

pub fn rollout_timeout_minutes(window_minutes: i32) -> i32 {
    (window_minutes * 2).max(ROLLOUT_MIN_TIMEOUT_MINUTES)
}

/// Deploy to Selected: the stagger window for `device_count` distinct devices,
/// or `None` when they all move at once.
pub fn bulk_stagger_window(device_count: usize, all_at_once: bool) -> Option<i32> {
    (device_count > BULK_STAGGER_THRESHOLD && !all_at_once)
        .then(|| stagger_window_minutes(device_count))
}

#[derive(PartialEq, Eq, Hash)]
enum Network {
    Ip(i64),
    /// A device without an IP is a network of its own.
    Alone(i32),
}

/// Each pick takes the next device (input = tie-break order) of the network with most left; a network
/// that took `ceil(left / groups left)` in the current group waits while others can fill it.
pub fn spread_by_network(
    devices: impl IntoIterator<Item = (i32, Option<i64>)>,
    group_of: impl Fn(usize) -> usize,
) -> Vec<i32> {
    let mut by_network: HashMap<Network, VecDeque<(usize, i32)>> = HashMap::new();
    let mut device_count = 0usize;
    for (position, (id, ip)) in devices.into_iter().enumerate() {
        by_network
            .entry(ip.map_or(Network::Alone(id), Network::Ip))
            .or_default()
            .push_back((position, id));
        device_count += 1;
    }
    let group_count = device_count
        .checked_sub(1)
        .map_or(0, |last| group_of(last) + 1);
    // (devices left, quota in the current group, picked in the current group)
    let mut networks: Vec<_> = by_network.into_values().map(|left| (left, 0, 0)).collect();

    let mut order = Vec::with_capacity(device_count);
    let mut current_group = None;
    loop {
        let group = group_of(order.len());
        if current_group != Some(group) {
            current_group = Some(group);
            let groups_left = group_count.saturating_sub(group).max(1);
            for (left, quota, picked) in &mut networks {
                *quota = left.len().div_ceil(groups_left);
                *picked = 0;
            }
        }
        let Some((left, _, picked)) = networks
            .iter_mut()
            .filter(|(left, _, _)| !left.is_empty())
            .min_by_key(|(left, quota, picked)| {
                (
                    picked >= quota,
                    Reverse(left.len()),
                    left.front().map(|d| d.0),
                )
            })
        else {
            return order;
        };
        if let Some((_, id)) = left.pop_front() {
            order.push(id);
            *picked += 1;
        }
    }
}

pub struct SelectedRetarget {
    /// Distinct devices retargeted.
    pub device_count: usize,
    /// `None` when every device moved at once.
    pub window_minutes: Option<i32>,
}

/// Deploy to Selected: staggered above the bulk threshold unless the caller
/// opts out, immediate otherwise.
pub async fn retarget_selected(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    release_id: i32,
    device_ids: &[i32],
    all_at_once: bool,
) -> sqlx::Result<SelectedRetarget> {
    // Duplicates would push a small selection over the threshold.
    let mut unique_ids = device_ids.to_vec();
    unique_ids.sort_unstable();
    unique_ids.dedup();

    if bulk_stagger_window(unique_ids.len(), all_at_once).is_some() {
        let staggered = stagger_retarget(tx, release_id, &unique_ids).await?;
        return Ok(SelectedRetarget {
            device_count: unique_ids.len(),
            window_minutes: Some(staggered.window_minutes),
        });
    }

    sqlx::query!(
        "UPDATE device SET target_release_id = $1, target_release_id_set_at = NOW(), target_release_eligible_at = NULL WHERE id = ANY($2)",
        release_id,
        &unique_ids
    )
    .execute(&mut **tx)
    .await?;
    Ok(SelectedRetarget {
        device_count: unique_ids.len(),
        window_minutes: None,
    })
}

pub struct RolloutPlan {
    pub device_ids: Vec<i32>,
    /// 1-based wave number for each device (wave 0 is reserved for canaries).
    pub waves: Vec<i32>,
}

pub struct StaggerOutcome {
    /// Every device now targeting the release, including those already on it.
    pub retargeted: u64,
    /// Minutes until the last bucket opens.
    pub window_minutes: i32,
    /// Devices scheduled to move, paired with their wave number.
    pub plan: RolloutPlan,
}

/// Points `device_ids` at `release_id`, letting each device move only once its
/// bucket opens.
pub async fn stagger_retarget(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    release_id: i32,
    device_ids: &[i32],
) -> sqlx::Result<StaggerOutcome> {
    // Devices already on the release download nothing, so they take
    // no bucket slot and keep the buckets even for the devices that do.
    let already_on_release = sqlx::query!(
        "UPDATE device
         SET target_release_id = $1,
             target_release_id_set_at = NOW(),
             target_release_eligible_at = NULL
         WHERE id = ANY($2) AND release_id = $1",
        release_id,
        device_ids
    )
    .execute(&mut **tx)
    .await?
    .rows_affected();

    // Ranked by a hash of device and release, not by id: sites are provisioned
    // in contiguous ids, and who goes first should change with every release.
    // md5 in Postgres is stable across API restarts and replicas.
    let devices = sqlx::query!(
        "SELECT id, ip_address_id FROM device
         WHERE id = ANY($1) AND release_id IS DISTINCT FROM $2
         ORDER BY md5(id::text || ':' || $2::int::text), id",
        device_ids,
        release_id
    )
    .fetch_all(&mut **tx)
    .await?;

    let device_count = devices.len();
    let ranked_ids = spread_by_network(devices.iter().map(|d| (d.id, d.ip_address_id)), |rank| {
        bucket_for_rank(rank, device_count)
    });
    let waves: Vec<i32> = (0..device_count)
        .map(|rank| bucket_for_rank(rank, device_count) as i32 + 1)
        .collect();
    let offset_minutes: Vec<i32> = waves
        .iter()
        .map(|wave| (wave - 1) * STAGGER_INTERVAL_MINUTES)
        .collect();

    // Eligibility uses the database clock, the same one the poll compares it to.
    let staggered = sqlx::query!(
        "UPDATE device d
         SET target_release_id = $1,
             target_release_id_set_at = NOW(),
             target_release_eligible_at = NOW() + make_interval(mins => u.offset_minutes)
         FROM UNNEST($2::int[], $3::int[]) AS u(id, offset_minutes)
         WHERE d.id = u.id",
        release_id,
        &ranked_ids,
        &offset_minutes
    )
    .execute(&mut **tx)
    .await?
    .rows_affected();

    Ok(StaggerOutcome {
        retargeted: already_on_release + staggered,
        window_minutes: stagger_window_minutes(device_count),
        plan: RolloutPlan {
            device_ids: ranked_ids,
            waves,
        },
    })
}

/// Where a device stands in its deployment, from the `deployment_device_state` view.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, ToSchema, sqlx::Type)]
#[serde(rename_all = "snake_case")]
#[sqlx(rename_all = "snake_case")]
pub enum DeploymentDeviceState {
    /// Reached the release, even if it moved on since.
    Updated,
    /// Retargeted to another release or archived before reaching this one.
    Superseded,
    /// Its wave hasn't opened yet.
    Scheduled,
    /// Allowed to move, but hasn't been seen for 3 minutes.
    Offline,
    /// Allowed to move and online, but not on the release yet.
    Updating,
    /// Hadn't updated when the deployment completed. Frozen from then on.
    TimedOut,
}

#[derive(Serialize, Deserialize, Debug, Clone, ToSchema)]
pub struct DeploymentDeviceWithStatus {
    pub device_id: i32,
    pub serial_number: String,
    pub release_id: Option<i32>,
    pub target_release_id: Option<i32>,
    pub last_ping: Option<chrono::DateTime<chrono::Utc>>,
    pub added_at: chrono::DateTime<chrono::Utc>,
    /// The same state the wave summary counts.
    pub state: DeploymentDeviceState,
    #[schema(value_type = BTreeMap<String, String>)]
    pub labels: SqlxJson<BTreeMap<String, String>>,
}

pub async fn get_deployment(
    release_id: i32,
    pg_pool: &PgPool,
) -> anyhow::Result<Option<Deployment>> {
    Ok(sqlx::query_as!(
        Deployment,
        r#"
            SELECT id, release_id, status AS "status!: DeploymentStatus", confirmed_at, times_out_at, updated_at, created_at
            FROM deployment WHERE release_id = $1
            "#,
        release_id
    )
    .fetch_optional(pg_pool)
    .await?)
}

/// Deployments of every release in a distribution.
pub async fn get_distribution_deployments(
    distribution_id: i32,
    pg_pool: &PgPool,
) -> sqlx::Result<Vec<Deployment>> {
    sqlx::query_as!(
        Deployment,
        r#"SELECT dep.id, dep.release_id, dep.status AS "status!: DeploymentStatus",
                  dep.confirmed_at, dep.times_out_at, dep.updated_at, dep.created_at
           FROM deployment dep
           JOIN release r ON r.id = dep.release_id
           WHERE r.distribution_id = $1
           ORDER BY dep.created_at DESC"#,
        distribution_id
    )
    .fetch_all(pg_pool)
    .await
}

/// First key of the two key advisory lock that serializes deploys, confirms,
/// rollbacks and finish now within one distribution. Interleaved, they deadlock on each other's
/// device rows or miss a newer canary. Shares the key space of
/// `home::COMMAND_RESULT_LOCK` (2).
const DISTRIBUTION_ROLLOUT_LOCK: i32 = 4;

/// Takes the lock before any row lock, so it cannot invert with them.
async fn lock_distribution_rollouts(
    conn: &mut sqlx::PgConnection,
    release_id: i32,
) -> sqlx::Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock($1, distribution_id) FROM release WHERE id = $2")
        .bind(DISTRIBUTION_ROLLOUT_LOCK)
        .bind(release_id)
        .execute(conn)
        .await?;
    Ok(())
}

pub async fn new_deployment(
    release_id: i32,
    request: Option<DeploymentRequest>,
    pg_pool: &PgPool,
    config: &Config,
    user_email: Option<&str>,
) -> Result<Deployment, ApiError> {
    let mut tx = pg_pool.begin().await?;
    lock_distribution_rollouts(&mut tx, release_id).await?;
    let release = sqlx::query!(
        "SELECT distribution_id, draft, yanked, release_candidate FROM release WHERE id = $1 FOR SHARE",
        release_id
    )
    .fetch_one(&mut *tx)
    .await?;

    if release.draft {
        return Err(ApiError::bad_request("Cannot deploy a draft release."));
    }
    if release.yanked {
        return Err(ApiError::bad_request("Cannot deploy a yanked release."));
    }

    request
        .as_ref()
        .unwrap_or(&DeploymentRequest::default())
        .validate_selection(release.release_candidate)
        .map_err(ApiError::bad_request)?;

    // A release keeps a single deployment row, so deploying one that already
    // finished (e.g. going back to an older version) restarts that row with a
    // fresh canary instead of tripping the unique constraint.
    let deployment = sqlx::query_as!(
        Deployment,
        r#"
        INSERT INTO deployment (release_id, status, times_out_at)
        VALUES ($1, 'in_progress', CASE WHEN $2 THEN NOW() + make_interval(mins => $3) END)
        ON CONFLICT (release_id) DO UPDATE
            SET status = 'in_progress', confirmed_at = NULL, times_out_at = EXCLUDED.times_out_at,
                created_at = NOW(), updated_at = NOW()
            WHERE deployment.status <> 'in_progress'
        RETURNING id, release_id, status AS "status!: DeploymentStatus", confirmed_at, times_out_at, updated_at, created_at
        "#,
        release_id,
        // A release candidate has no confirmation: its devices move right away.
        release.release_candidate,
        rollout_timeout_minutes(0)
    )
    .fetch_optional(&mut *tx)
    .await?;

    let Some(deployment) = deployment else {
        return Err(ApiError::bad_request(
            "A deployment for this release is already in progress.",
        ));
    };

    // Release reports lock the device before updating its deployment membership.
    sqlx::query!(
        "SELECT d.id
         FROM deployment_devices dd
         JOIN device d ON d.id = dd.device_id
         WHERE dd.deployment_id = $1
         ORDER BY d.id
         FOR NO KEY UPDATE OF d",
        deployment.id
    )
    .fetch_all(&mut *tx)
    .await?;

    sqlx::query!(
        "DELETE FROM deployment_devices WHERE deployment_id = $1",
        deployment.id
    )
    .execute(&mut *tx)
    .await?;

    let labels_opt = request
        .as_ref()
        .and_then(|r| r.canary_device_labels.as_ref());
    let ids_opt = request.as_ref().and_then(|r| r.canary_device_ids.as_ref());

    let res = if let Some(canary_device_ids) = ids_opt {
        sqlx::query!(
            r#"
            WITH selected_devices AS (
                SELECT d.id FROM device d
                JOIN release r ON d.release_id = r.id
                WHERE
                    d.id = ANY($3)
                    AND d.release_id = d.target_release_id
                    AND d.release_id <> $4
                    AND d.last_ping > NOW() - INTERVAL '3 minutes'
                    AND r.distribution_id = $1
            )
            INSERT INTO deployment_devices (deployment_id, device_id)
            SELECT $2, id FROM selected_devices
            "#,
            release.distribution_id,
            deployment.id,
            canary_device_ids.as_slice(),
            release_id
        )
        .execute(&mut *tx)
        .await?
    } else if let Some(canary_device_labels) = labels_opt {
        sqlx::query!(
            r#"
            WITH selected_devices AS (
                SELECT DISTINCT d.id FROM device d
                JOIN release r ON d.release_id = r.id
                LEFT JOIN device_label dl ON dl.device_id = d.id
                LEFT JOIN label l ON l.id = dl.label_id
                WHERE
                    l.name || '=' || dl.value = ANY($3)
                    AND d.last_ping > NOW() - INTERVAL '3 minutes'
                    AND d.release_id = d.target_release_id
                    AND d.release_id <> $4
                    AND r.distribution_id = $1
            )
            INSERT INTO deployment_devices (deployment_id, device_id)
            SELECT $2, id FROM selected_devices
            "#,
            release.distribution_id,
            deployment.id,
            canary_device_labels.as_slice(),
            release_id
        )
        .execute(&mut *tx)
        .await?
    } else {
        let eligible = sqlx::query!(
            r#"
            SELECT d.id, d.ip_address_id,
                -- Unhealthy watchdog services only fill canary slots healthy devices leave
                NOT EXISTS (
                    SELECT 1 FROM device_service_status dss
                    JOIN release_services rs ON rs.id = dss.release_service_id
                    WHERE dss.device_id = d.id
                      AND rs.release_id = d.release_id
                      AND rs.watchdog_sec IS NOT NULL
                      AND dss.active_state != 'active'
                ) AS "healthy!"
            FROM device d
            JOIN release r ON d.release_id = r.id
            LEFT JOIN device_network dn ON d.id = dn.device_id
            WHERE d.last_ping > NOW() - INTERVAL '3 minutes'
            AND d.release_id = d.target_release_id
            AND d.release_id <> $2
            AND d.follow_latest
            AND r.distribution_id = $1
            ORDER BY
                COALESCE(dn.network_score, 0) DESC,
                d.last_ping DESC
            "#,
            release.distribution_id,
            release_id
        )
        .fetch_all(&mut *tx)
        .await?;
        const CANARY_COUNT: usize = 10;
        let (healthy, unhealthy): (Vec<_>, Vec<_>) = eligible.iter().partition(|d| d.healthy);
        let selected: Vec<i32> = [healthy, unhealthy]
            .into_iter()
            .flat_map(|devices| {
                // One group of CANARY_COUNT, then one-device groups, so every network's quota is 1.
                spread_by_network(
                    devices.into_iter().map(|d| (d.id, d.ip_address_id)),
                    |rank| if rank < CANARY_COUNT { 0 } else { rank },
                )
            })
            .take(CANARY_COUNT)
            .collect();
        sqlx::query!(
            "INSERT INTO deployment_devices (deployment_id, device_id) SELECT $1, UNNEST($2::int[])",
            deployment.id,
            &selected
        )
        .execute(&mut *tx)
        .await?
    };
    let device_count = res.rows_affected();
    if device_count == 0 {
        tx.rollback().await?;
        return Err(ApiError::bad_request(if release.release_candidate {
            "None of the selected devices can receive this release, aborting."
        } else {
            "No eligible canary devices found, aborting."
        }));
    }

    sqlx::query!(
        "
        UPDATE device
        SET target_release_id = $1, target_release_id_set_at = NOW(), target_release_eligible_at = NULL
        WHERE id IN (
            SELECT device_id FROM deployment_devices WHERE deployment_id = $2
        )
        ",
        release_id,
        deployment.id
    )
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;

    // Send Slack notification
    if let Some(deployment_slack_hook_url) = &config.deployment_slack_hook_url {
        let release_info = sqlx::query!(
            "SELECT r.version, d.name as distribution_name
             FROM release r
             JOIN distribution d ON r.distribution_id = d.id
             WHERE r.id = $1",
            release_id
        )
        .fetch_optional(pg_pool)
        .await;

        if let Ok(Some(info)) = release_info {
            let triggered_by = user_email.unwrap_or("Unknown");
            let message = json!({
                "blocks": [
                    {
                        "type": "section",
                        "text": {
                            "type": "mrkdwn",
                            "text": format!(
                                ":rocket: *Deployment Started*\n\n*Distribution:* {}\n*Version:* {}\n*{}:* {}\n*Triggered by:* {}",
                                info.distribution_name,
                                info.version,
                                if release.release_candidate { "Selected devices" } else { "Canary devices" },
                                device_count,
                                triggered_by
                            )
                        }
                    }
                ]
            });
            send_slack_notification(deployment_slack_hook_url, message).await;
        }
    }

    Ok(deployment)
}

pub async fn confirm_full_rollout(
    release_id: i32,
    pg_pool: &PgPool,
    config: &Config,
    user_email: Option<&str>,
) -> Result<Deployment, ApiError> {
    let mut tx = pg_pool.begin().await?;
    lock_distribution_rollouts(&mut tx, release_id).await?;

    // Row lock so two confirms racing each other cannot both retarget the fleet.
    let deployment = sqlx::query_as!(
        Deployment,
        r#"SELECT id, release_id, status AS "status!: DeploymentStatus", confirmed_at, times_out_at, updated_at, created_at
           FROM deployment WHERE release_id = $1 FOR UPDATE"#,
        release_id
    )
    .fetch_one(&mut *tx)
    .await?;

    match deployment.status {
        DeploymentStatus::Done => return Ok(deployment),
        DeploymentStatus::InProgress if deployment.confirmed_at.is_some() => return Ok(deployment),
        DeploymentStatus::InProgress => {}
        DeploymentStatus::Failed | DeploymentStatus::Canceled => {
            return Err(ApiError::bad_request(format!(
                "Cannot confirm full rollout: deployment is {}",
                deployment.status
            )));
        }
    }

    let release = sqlx::query!(
        "SELECT distribution_id, release_candidate, yanked FROM release WHERE id = $1 FOR SHARE",
        release_id
    )
    .fetch_one(&mut *tx)
    .await?;

    if release.release_candidate {
        return Err(ApiError::bad_request(
            "Cannot perform full rollout for a release candidate",
        ));
    }
    if release.yanked {
        return Err(ApiError::bad_request(
            "Cannot perform full rollout for a yanked release",
        ));
    }

    let device_ids = sqlx::query_scalar!(
        "SELECT device_id FROM deployment_devices WHERE deployment_id = $1",
        deployment.id
    )
    .fetch_all(&mut *tx)
    .await?;

    if device_ids.is_empty() {
        return Err(ApiError::bad_request(
            "Cannot confirm full rollout: no canary devices found in deployment",
        ));
    }

    let mismatched_devices_count = sqlx::query_scalar!(
        "SELECT COUNT(*)
             FROM device
             WHERE id = ANY($1) AND release_id IS DISTINCT FROM target_release_id",
        &device_ids
    )
    .fetch_one(&mut *tx)
    .await?
    .unwrap_or(0);

    if mismatched_devices_count > 0 {
        return Err(ApiError::bad_request(format!(
            "Cannot confirm full rollout: {mismatched_devices_count} canary device(s) have not completed updating"
        )));
    }

    // Check service health for watchdog services
    let watchdog_service_count = sqlx::query_scalar!(
        "SELECT COUNT(*) FROM release_services WHERE release_id = $1 AND watchdog_sec IS NOT NULL",
        release_id
    )
    .fetch_one(&mut *tx)
    .await?
    .unwrap_or(0);

    if watchdog_service_count > 0 {
        let unhealthy_device_count = sqlx::query_scalar!(
            "SELECT COUNT(DISTINCT d.id)
             FROM device d
             WHERE d.id = ANY($1)
             AND EXISTS (
                 SELECT 1 FROM release_services rs
                 WHERE rs.release_id = $2 AND rs.watchdog_sec IS NOT NULL
                 AND NOT EXISTS (
                     SELECT 1 FROM device_service_status dss
                     WHERE dss.device_id = d.id
                     AND dss.release_service_id = rs.id
                     AND dss.active_state = 'active'
                 )
             )",
            &device_ids,
            release_id
        )
        .fetch_one(&mut *tx)
        .await?
        .unwrap_or(0);

        if unhealthy_device_count > 0 {
            return Err(ApiError::bad_request(format!(
                "Cannot confirm full rollout: {unhealthy_device_count} canary device(s) have unhealthy or unreported services"
            )));
        }
    }

    // Devices that do not follow latest stay where they are: a fleet-wide
    // rollout must never move a pinned device. The rows stay locked until the
    // retarget so a concurrent pin is either seen here or waits for us, and the
    // count reported below comes from the retarget itself. Canaries still
    // targeting a newer, unyanked release under test are left alone: moving
    // them here would downgrade them. Older in-progress deployments may be
    // abandoned, so they don't hold their devices back.
    let follower_ids = sqlx::query_scalar!(
        "SELECT id FROM device
             WHERE device.release_id IN (
                SELECT id FROM release WHERE distribution_id = $1
             )
             AND device.follow_latest
             AND NOT EXISTS (
                SELECT 1 FROM deployment_devices dd
                JOIN deployment dep ON dep.id = dd.deployment_id
                JOIN release newer ON newer.id = dep.release_id
                WHERE dd.device_id = device.id
                  AND dep.status = 'in_progress'
                  AND (newer.created_at, newer.id) > (SELECT created_at, id FROM release WHERE id = $2)
                  AND NOT newer.yanked
                  AND device.target_release_id = newer.id
             )
             FOR UPDATE",
        release.distribution_id,
        release_id
    )
    .fetch_all(&mut *tx)
    .await?;

    let outcome = stagger_retarget(&mut tx, release_id, &follower_ids).await?;
    let device_count = outcome.retargeted;

    // The deployment stays in progress until its rollout completes.
    let updated_deployment = sqlx::query_as!(
        Deployment,
        r#"UPDATE deployment
           SET confirmed_at = NOW(), times_out_at = NOW() + make_interval(mins => $2), updated_at = NOW()
           WHERE id = $1
           RETURNING id, release_id, status AS "status!: DeploymentStatus", confirmed_at, times_out_at, updated_at, created_at"#,
        deployment.id,
        rollout_timeout_minutes(outcome.window_minutes)
    )
    .fetch_one(&mut *tx)
    .await?;

    // Followers already on the release belong to the first open wave as
    // completed devices. They take no stagger slots, and canaries stay in wave 0.
    sqlx::query!(
        "INSERT INTO deployment_devices (deployment_id, device_id, wave, opens_at, reached_at)
         SELECT $1, d.id, COALESCE(u.wave, 1), COALESCE(d.target_release_eligible_at, NOW()),
                CASE WHEN u.id IS NULL THEN NOW() END
         FROM device d
         LEFT JOIN UNNEST($2::int[], $3::int[]) AS u(id, wave) ON d.id = u.id
         WHERE d.id = ANY($4)
         ON CONFLICT (deployment_id, device_id) DO UPDATE
            SET wave = EXCLUDED.wave, opens_at = EXCLUDED.opens_at,
                reached_at = COALESCE(deployment_devices.reached_at, EXCLUDED.reached_at)
            WHERE deployment_devices.wave <> 0",
        updated_deployment.id,
        &outcome.plan.device_ids,
        &outcome.plan.waves,
        &follower_ids
    )
    .execute(&mut *tx)
    .await?;

    sqlx::query!(
        "UPDATE distribution SET latest_release_id = $1 WHERE id = $2",
        release_id,
        release.distribution_id
    )
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;

    // Send Slack notification
    if let Some(deployment_slack_hook_url) = &config.deployment_slack_hook_url {
        let release_info = sqlx::query!(
            "SELECT r.version, d.name as distribution_name
             FROM release r
             JOIN distribution d ON r.distribution_id = d.id
             WHERE r.id = $1",
            release_id
        )
        .fetch_optional(pg_pool)
        .await;

        if let Ok(Some(info)) = release_info {
            let confirmed_by = user_email.unwrap_or("Unknown");
            let message = json!({
                "blocks": [
                    {
                        "type": "section",
                        "text": {
                            "type": "mrkdwn",
                            "text": format!(
                                ":white_check_mark: *Full Rollout Confirmed*\n\n*Distribution:* {}\n*Version:* {}\n*Devices updated:* {}\n*Confirmed by:* {}",
                                info.distribution_name,
                                info.version,
                                device_count,
                                confirmed_by
                            )
                        }
                    }
                ]
            });
            send_slack_notification(deployment_slack_hook_url, message).await;
        }
    }

    Ok(updated_deployment)
}

const COMPLETION_SWEEP_INTERVAL: std::time::Duration = std::time::Duration::from_secs(10);

/// Completes rollouts with nothing left to wait for: none of their devices is
/// waiting for its wave or online without the release yet. Offline devices
/// don't hold a rollout open, and at its timeout it completes regardless.
/// Devices still heading to the release are marked timed out, which freezes
/// the result. A stable release's rollout starts at its confirmation.
pub async fn complete_finished_deployments(pg_pool: &PgPool) -> sqlx::Result<Vec<i32>> {
    sqlx::query_scalar!(
        r#"WITH completed AS (
            UPDATE deployment dep SET status = 'done', updated_at = NOW()
            FROM release r
            WHERE r.id = dep.release_id
              AND dep.status = 'in_progress'
              AND (r.release_candidate OR dep.confirmed_at IS NOT NULL)
              AND (dep.times_out_at <= NOW() OR NOT EXISTS (
                  SELECT 1 FROM deployment_device_state ds
                  WHERE ds.deployment_id = dep.id AND ds.state IN ('scheduled', 'updating')
              ))
            RETURNING dep.id, dep.release_id
        ), timed_out AS (
            UPDATE deployment_devices dd SET timed_out = true
            FROM completed c, deployment_device_state ds
            WHERE dd.deployment_id = c.id
              AND ds.deployment_id = dd.deployment_id
              AND ds.device_id = dd.device_id
              AND ds.state IN ('scheduled', 'updating', 'offline')
        )
        SELECT release_id AS "release_id!" FROM completed"#
    )
    .fetch_all(pg_pool)
    .await
}

/// Completion depends on device check-ins, retargets from anywhere in the API
/// and the clock, so it is swept rather than triggered by each of them.
pub fn spawn_completion_sweeper(pool: PgPool) {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(COMPLETION_SWEEP_INTERVAL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            ticker.tick().await;
            match complete_finished_deployments(&pool).await {
                Ok(release_ids) if !release_ids.is_empty() => {
                    tracing::info!(?release_ids, "Completed deployments")
                }
                Ok(_) => {}
                Err(err) => tracing::error!("Failed to complete deployments: {err}"),
            }
        }
    });
}

#[derive(Serialize, Deserialize, Debug, Clone, ToSchema)]
pub struct RollbackRequest {
    /// Stable release in the same distribution to move devices to.
    pub target_release_id: i32,
}

#[derive(Serialize, Deserialize, Debug, Clone, ToSchema)]
pub struct RollbackResult {
    pub target_release_id: i32,
    pub devices_retargeted: i64,
}

/// Disaster recovery for a yanked release: every device targeting it is moved
/// to `target_release_id` at once, skipping the canary phase, because leaving
/// the fleet on a withdrawn release for a canary round is the worse outcome.
pub async fn rollback_release(
    release_id: i32,
    target_release_id: i32,
    pg_pool: &PgPool,
    config: &Config,
    user_email: Option<&str>,
) -> Result<RollbackResult, ApiError> {
    if release_id == target_release_id {
        return Err(ApiError::bad_request(
            "Cannot roll back a release onto itself.",
        ));
    }

    let mut tx = pg_pool.begin().await?;
    lock_distribution_rollouts(&mut tx, release_id).await?;

    let source = sqlx::query!(
        "SELECT distribution_id, yanked, version FROM release WHERE id = $1 FOR UPDATE",
        release_id
    )
    .fetch_one(&mut *tx)
    .await?;

    // Without the yank, a later fleet rollout or the canary could send devices
    // straight back to the release we are rolling away from.
    if !source.yanked {
        return Err(ApiError::bad_request(
            "Only a yanked release can be rolled back.",
        ));
    }

    let target = sqlx::query!(
        "SELECT distribution_id, draft, yanked, release_candidate, version FROM release WHERE id = $1",
        target_release_id
    )
    .fetch_optional(&mut *tx)
    .await?;

    let Some(target) = target else {
        return Err(ApiError::bad_request("Target release not found."));
    };
    if target.distribution_id != source.distribution_id {
        return Err(ApiError::bad_request(
            "Target release belongs to a different distribution.",
        ));
    }
    if target.draft || target.yanked || target.release_candidate {
        return Err(ApiError::bad_request(
            "Target release must be published, not yanked and not a release candidate.",
        ));
    }

    sqlx::query!(
        "UPDATE deployment SET status = 'canceled', updated_at = NOW()
         WHERE release_id = $1 AND status = 'in_progress'",
        release_id
    )
    .execute(&mut *tx)
    .await?;

    // Pinned devices move too: a yanked release cannot be pinned to anymore,
    // so a device still targeting it is exactly what this is meant to rescue.
    let devices_retargeted = sqlx::query!(
        "UPDATE device
         SET target_release_id = $2, target_release_id_set_at = NOW(), target_release_eligible_at = NULL
         WHERE target_release_id = $1",
        release_id,
        target_release_id
    )
    .execute(&mut *tx)
    .await?
    .rows_affected();

    sqlx::query!(
        "UPDATE distribution SET latest_release_id = $2
         WHERE id = $3 AND latest_release_id = $1",
        release_id,
        target_release_id,
        source.distribution_id
    )
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;

    if let Some(deployment_slack_hook_url) = &config.deployment_slack_hook_url {
        let triggered_by = user_email.unwrap_or("Unknown");
        let message = json!({
            "blocks": [
                {
                    "type": "section",
                    "text": {
                        "type": "mrkdwn",
                        "text": format!(
                            ":rewind: *Rollback*\n\n*From:* {} (yanked)\n*To:* {}\n*Devices retargeted:* {}\n*Triggered by:* {}",
                            source.version,
                            target.version,
                            devices_retargeted,
                            triggered_by
                        )
                    }
                }
            ]
        });
        send_slack_notification(deployment_slack_hook_url, message).await;
    }

    Ok(RollbackResult {
        target_release_id,
        devices_retargeted: i64::try_from(devices_retargeted).unwrap_or(i64::MAX),
    })
}

#[derive(Serialize, Deserialize, Debug, Clone, ToSchema)]
pub struct StaggerPolicy {
    /// Deploy to Selected staggers selections of more than this many devices.
    pub bulk_threshold: i32,
    /// Most buckets a staggered rollout is split into.
    pub max_buckets: i32,
    /// Minutes between two buckets opening.
    pub interval_minutes: i32,
    /// Whether Deploy to Selected staggers the requested number of devices.
    pub staggered: bool,
    /// Minutes until the last bucket opens for that many devices; 0 when not
    /// staggered.
    pub window_minutes: i32,
}

pub fn stagger_policy(device_count: usize) -> StaggerPolicy {
    let window = bulk_stagger_window(device_count, false);
    StaggerPolicy {
        bulk_threshold: BULK_STAGGER_THRESHOLD as i32,
        max_buckets: STAGGER_MAX_BUCKETS as i32,
        interval_minutes: STAGGER_INTERVAL_MINUTES,
        staggered: window.is_some(),
        window_minutes: window.unwrap_or(0),
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, ToSchema)]
pub struct FinishNowResult {
    pub devices_released: i64,
}

/// Opens every remaining bucket of the release at once, and the deployment's
/// waves with them.
pub async fn release_waiting_devices<'e, E>(release_id: i32, executor: E) -> sqlx::Result<u64>
where
    E: sqlx::PgExecutor<'e>,
{
    let released = sqlx::query_scalar!(
        r#"WITH released AS (
            UPDATE device SET target_release_eligible_at = NOW()
            WHERE target_release_id = $1
            AND target_release_eligible_at > NOW()
            AND release_id IS DISTINCT FROM target_release_id
            AND archived = false
            RETURNING id
        ), opened AS (
            UPDATE deployment_devices dd SET opens_at = NOW()
            FROM deployment dep
            WHERE dep.id = dd.deployment_id
              AND dep.release_id = $1
              AND dd.opens_at > NOW()
        )
        SELECT COUNT(*) AS "count!" FROM released"#,
        release_id
    )
    .fetch_one(executor)
    .await?;
    Ok(released as u64)
}

pub async fn finish_now(
    release_id: i32,
    pg_pool: &PgPool,
    config: &Config,
    user_email: Option<&str>,
) -> Result<FinishNowResult, ApiError> {
    let mut tx = pg_pool.begin().await?;
    lock_distribution_rollouts(&mut tx, release_id).await?;
    // Opening the waves of a yanked release would roll it out further. The
    // share lock holds off a concurrent yank until the waves are opened.
    let yanked = sqlx::query_scalar!(
        "SELECT yanked FROM release WHERE id = $1 FOR SHARE",
        release_id
    )
    .fetch_one(&mut *tx)
    .await?;
    if yanked {
        return Err(ApiError::bad_request(
            "Cannot finish the rollout of a yanked release",
        ));
    }
    let devices_released = release_waiting_devices(release_id, &mut *tx).await?;
    tx.commit().await?;

    if devices_released > 0
        && let Some(deployment_slack_hook_url) = &config.deployment_slack_hook_url
    {
        let release_info = sqlx::query!(
            "SELECT r.version, d.name as distribution_name
             FROM release r
             JOIN distribution d ON r.distribution_id = d.id
             WHERE r.id = $1",
            release_id
        )
        .fetch_optional(pg_pool)
        .await;

        match release_info {
            Ok(Some(info)) => {
                let triggered_by = user_email.unwrap_or("Unknown");
                let message = json!({
                    "blocks": [
                        {
                            "type": "section",
                            "text": {
                                "type": "mrkdwn",
                                "text": format!(
                                    ":fast_forward: *Staggered Rollout Finished Early*\n\n*Distribution:* {}\n*Version:* {}\n*Devices released at once:* {}\n*Triggered by:* {}",
                                    info.distribution_name,
                                    info.version,
                                    devices_released,
                                    triggered_by
                                )
                            }
                        }
                    ]
                });
                send_slack_notification(deployment_slack_hook_url, message).await;
            }
            Ok(None) => {}
            Err(err) => tracing::error!("Failed to look up release {release_id} for Slack: {err}"),
        }
    }

    Ok(FinishNowResult {
        devices_released: i64::try_from(devices_released).unwrap_or(i64::MAX),
    })
}

#[derive(Serialize, Deserialize, Debug, Clone, ToSchema)]
pub struct RolloutProgress {
    /// Not on the release yet and waiting for their bucket to open.
    pub scheduled: i64,
    /// Allowed to move but not on the release yet.
    pub eligible: i64,
    /// Already on the release.
    pub updated: i64,
    /// Part of `eligible`: not told to download yet because their public IP
    /// has no free download slot.
    pub waiting_for_slot: i64,
    pub next_bucket_at: Option<chrono::DateTime<chrono::Utc>>,
    /// When the last bucket opens (or opened).
    pub expected_end_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// Counts every device currently targeting the release, so a device moved to
/// another release afterwards drops out.
pub async fn rollout_progress<'e, E>(release_id: i32, executor: E) -> sqlx::Result<RolloutProgress>
where
    E: sqlx::PgExecutor<'e>,
{
    sqlx::query_as!(
        RolloutProgress,
        r#"SELECT
            COUNT(*) FILTER (
                WHERE release_id IS DISTINCT FROM target_release_id
                AND target_release_eligible_at > NOW()
            ) AS "scheduled!",
            COUNT(*) FILTER (
                WHERE release_id IS DISTINCT FROM target_release_id
                AND (target_release_eligible_at IS NULL OR target_release_eligible_at <= NOW())
            ) AS "eligible!",
            COUNT(*) FILTER (WHERE release_id = target_release_id) AS "updated!",
            COUNT(*) FILTER (
                WHERE release_id IS DISTINCT FROM target_release_id
                AND (target_release_eligible_at IS NULL OR target_release_eligible_at <= NOW())
                AND ip_address_id IS NOT NULL
                -- Same validity as get_target_release: a slot from an earlier
                -- assignment of this release no longer lets the device through.
                AND (download_slot_release_id IS DISTINCT FROM target_release_id
                     OR download_slot_at IS NULL
                     OR download_slot_at < COALESCE(target_release_id_set_at, '-infinity'))
            ) AS "waiting_for_slot!",
            MIN(target_release_eligible_at) FILTER (
                WHERE release_id IS DISTINCT FROM target_release_id
                AND target_release_eligible_at > NOW()
            ) AS next_bucket_at,
            MAX(target_release_eligible_at) AS expected_end_at
        FROM device
        WHERE target_release_id = $1 AND archived = false"#,
        release_id
    )
    .fetch_one(executor)
    .await
}

#[derive(Serialize, Deserialize, Debug, Clone, ToSchema)]
pub struct DeploymentWave {
    /// 0 is the canary; staggered rollout waves start at 1.
    pub wave: i32,
    pub opens_at: DateTime<Utc>,
    pub total: i64,
    pub updated: i64,
    pub scheduled: i64,
    pub updating: i64,
    pub offline: i64,
    pub superseded: i64,
    /// Hadn't updated when the deployment completed. Frozen from then on.
    pub timed_out: i64,
    /// Devices currently on the release whose watchdog services are failing.
    pub unhealthy: i64,
}

/// Wave-by-wave progress of a release's deployment.
pub async fn get_deployment_waves(
    release_id: i32,
    pg_pool: &PgPool,
) -> sqlx::Result<Vec<DeploymentWave>> {
    sqlx::query_as!(
        DeploymentWave,
        r#"WITH states AS (
            SELECT
                ds.wave,
                ds.opens_at,
                ds.state,
                dev.release_id = dep.release_id AND EXISTS (
                    SELECT 1 FROM release_services rs
                    WHERE rs.release_id = dep.release_id
                      AND rs.watchdog_sec IS NOT NULL
                      AND NOT EXISTS (
                          SELECT 1 FROM device_service_status dss
                          WHERE dss.device_id = dev.id
                            AND dss.release_service_id = rs.id
                            AND dss.active_state = 'active'
                      )
                ) AS unhealthy
            FROM deployment dep
            JOIN deployment_device_state ds ON ds.deployment_id = dep.id
            JOIN device dev ON dev.id = ds.device_id
            WHERE dep.release_id = $1
        )
        SELECT
            wave AS "wave!",
            MIN(opens_at) AS "opens_at!",
            COUNT(*) AS "total!",
            COUNT(*) FILTER (WHERE state = 'updated') AS "updated!",
            COUNT(*) FILTER (WHERE state = 'scheduled') AS "scheduled!",
            COUNT(*) FILTER (WHERE state = 'updating') AS "updating!",
            COUNT(*) FILTER (WHERE state = 'offline') AS "offline!",
            COUNT(*) FILTER (WHERE state = 'superseded') AS "superseded!",
            COUNT(*) FILTER (WHERE state = 'timed_out') AS "timed_out!",
            COUNT(*) FILTER (WHERE unhealthy) AS "unhealthy!"
        FROM states
        GROUP BY wave
        ORDER BY wave"#,
        release_id
    )
    .fetch_all(pg_pool)
    .await
}

pub async fn get_devices_in_deployment(
    release_id: i32,
    wave: i32,
    pg_pool: &PgPool,
) -> anyhow::Result<Vec<DeploymentDeviceWithStatus>> {
    let deployment = sqlx::query!(
        "SELECT id FROM deployment WHERE release_id = $1",
        release_id
    )
    .fetch_optional(pg_pool)
    .await?;

    let Some(deployment) = deployment else {
        return Ok(Vec::new());
    };

    let devices = sqlx::query_as!(
        DeploymentDeviceWithStatus,
        r#"
            SELECT
                d.id AS device_id,
                d.serial_number,
                d.release_id,
                d.target_release_id,
                d.last_ping,
                dd.created_at AS added_at,
                ds.state AS "state!: DeploymentDeviceState",
                COALESCE(JSONB_OBJECT_AGG(l.name, dl.value) FILTER (WHERE l.name IS NOT NULL), '{}') as "labels!: SqlxJson<BTreeMap<String, String>>"
            FROM deployment_devices dd
            JOIN deployment_device_state ds
                ON ds.deployment_id = dd.deployment_id AND ds.device_id = dd.device_id
            JOIN device d ON dd.device_id = d.id
            LEFT JOIN device_label dl ON dl.device_id = d.id
            LEFT JOIN label l ON l.id = dl.label_id
            WHERE dd.deployment_id = $1 AND dd.wave = $2
            GROUP BY d.id, d.serial_number, d.release_id, d.target_release_id, d.last_ping,
                dd.created_at, ds.state
            ORDER BY dd.created_at ASC, d.id ASC
            "#,
        deployment.id,
        wave
    )
    .fetch_all(pg_pool)
    .await?;

    Ok(devices)
}

#[derive(Serialize, Deserialize, Debug, Clone, ToSchema)]
pub struct DeviceServiceHealth {
    pub device_id: i32,
    pub serial_number: String,
    pub release_service_id: i32,
    pub service_name: String,
    pub active_state: String,
    pub n_restarts: i32,
    pub checked_at: DateTime<Utc>,
}

pub async fn get_deployment_service_health(
    release_id: i32,
    wave: i32,
    pg_pool: &PgPool,
) -> anyhow::Result<Vec<DeviceServiceHealth>> {
    let deployment = sqlx::query!(
        "SELECT id FROM deployment WHERE release_id = $1",
        release_id
    )
    .fetch_optional(pg_pool)
    .await?;

    let Some(deployment) = deployment else {
        return Ok(Vec::new());
    };

    let health = sqlx::query_as!(
        DeviceServiceHealth,
        r#"
        SELECT
            d.id AS device_id,
            d.serial_number,
            dss.release_service_id,
            rs.service_name,
            dss.active_state,
            dss.n_restarts,
            dss.checked_at
        FROM deployment_devices dd
        JOIN device d ON dd.device_id = d.id
        JOIN device_service_status dss ON dss.device_id = d.id
        JOIN release_services rs ON rs.id = dss.release_service_id
        WHERE dd.deployment_id = $1
          AND dd.wave = $3
          AND rs.release_id = $2
          AND rs.watchdog_sec IS NOT NULL
        ORDER BY d.serial_number, rs.service_name
        "#,
        deployment.id,
        release_id,
        wave
    )
    .fetch_all(pg_pool)
    .await?;

    Ok(health)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn bucket_sizes(device_count: usize) -> Vec<usize> {
        let mut sizes = vec![0; bucket_count(device_count)];
        for rank in 0..device_count {
            sizes[bucket_for_rank(rank, device_count)] += 1;
        }
        sizes
    }

    #[test]
    fn bucket_sizes_differ_by_at_most_one() {
        for device_count in (1..=200).chain([5000]) {
            let sizes = bucket_sizes(device_count);
            let min = sizes.iter().min().copied().unwrap_or(0);
            let max = sizes.iter().max().copied().unwrap_or(0);
            assert!(max - min <= 1, "{device_count} devices: sizes {sizes:?}");
            assert_eq!(sizes.iter().sum::<usize>(), device_count);
        }
    }

    #[test]
    fn window_covers_every_bucket_but_the_first() {
        assert_eq!(stagger_window_minutes(0), 0);
        assert_eq!(stagger_window_minutes(1), 0);
        assert_eq!(stagger_window_minutes(16), 75);
        assert_eq!(stagger_window_minutes(5000), 95);
    }

    #[test]
    fn bulk_staggers_only_above_the_threshold_without_opt_out() {
        assert!(bulk_stagger_window(BULK_STAGGER_THRESHOLD, false).is_none());
        assert!(bulk_stagger_window(BULK_STAGGER_THRESHOLD + 1, false).is_some());
        assert!(bulk_stagger_window(BULK_STAGGER_THRESHOLD + 1, true).is_none());
    }

    #[test]
    fn bucket_count_is_capped() {
        assert_eq!(bucket_count(0), 0);
        assert_eq!(bucket_count(16), 16);
        assert_eq!(bucket_count(21), STAGGER_MAX_BUCKETS);
        assert_eq!(bucket_count(5000), STAGGER_MAX_BUCKETS);
    }

    #[test]
    fn spread_by_network_drains_biggest_networks_within_group_quota() {
        // Letters name networks; E has no IP, so each E device is a network of its own.
        let five_networks = [
            ('A', 9, Some(1)),
            ('B', 9, Some(2)),
            ('C', 3, Some(3)),
            ('D', 2, Some(4)),
            ('E', 2, None),
        ];
        let big_site = [('A', 10, Some(1)), ('E', 6, None)];
        let canary = |rank: usize, _| if rank < 10 { 0 } else { rank };
        let groups_of_four = |rank: usize, _| rank / 4;
        let cases = [
            (
                "stagger",
                &five_networks[..],
                bucket_for_rank as fn(usize, usize) -> usize,
                "AB|A|B|A|BA|B|A|B|AB|A|B|C|AB|C|D|A|BC|D|E|E",
            ),
            (
                "canary",
                &five_networks,
                canary,
                "ABCDEEABAB|A|B|A|B|A|B|A|B|A|B|C|A|B|C|D",
            ),
            (
                "big site never piles up at the tail",
                &big_site,
                groups_of_four,
                "AAAE|AAAE|AAEE|AAEE",
            ),
        ];
        for (name, networks, group_of, want) in cases {
            let devices: Vec<(i32, Option<i64>, char)> = networks
                .iter()
                .flat_map(|&(name, count, ip)| std::iter::repeat_n((ip, name), count))
                .zip(1..)
                .map(|((ip, name), id)| (id, ip, name))
                .collect();
            let group_of = |rank| group_of(rank, devices.len());
            let order = spread_by_network(devices.iter().map(|&(id, ip, _)| (id, ip)), group_of);
            let mut got = String::new();
            for (rank, id) in order.iter().enumerate() {
                if rank > 0 && group_of(rank) != group_of(rank - 1) {
                    got.push('|');
                }
                got.extend(devices.iter().find(|d| d.0 == *id).map(|d| d.2));
            }
            assert_eq!(got, want, "{name}");
        }
    }

    /// `N` releases of one distribution, so a test can move devices between them.
    pub(crate) async fn insert_releases<const N: usize>(pool: &PgPool) -> anyhow::Result<[i32; N]> {
        let distribution_id: i32 = sqlx::query_scalar(
            "INSERT INTO distribution (name) VALUES ('stagger-test') RETURNING id",
        )
        .fetch_one(pool)
        .await?;
        let ids: Vec<i32> = sqlx::query_scalar(
            "INSERT INTO release (distribution_id, version)
             SELECT $1, n || '.0.0' FROM generate_series(1, $2) AS n RETURNING id",
        )
        .bind(distribution_id)
        .bind(i32::try_from(N)?)
        .fetch_all(pool)
        .await?;
        ids.try_into()
            .map_err(|ids| anyhow::anyhow!("expected {N} releases, got {ids:?}"))
    }

    /// Devices on `release_id`, or with no release reported when `None`.
    pub(crate) async fn insert_devices(
        pool: &PgPool,
        count: usize,
        release_id: Option<i32>,
    ) -> anyhow::Result<Vec<i32>> {
        Ok(sqlx::query_scalar(
            "INSERT INTO device (serial_number, release_id)
             SELECT gen_random_uuid()::text, $2 FROM generate_series(1, $1)
             RETURNING id",
        )
        .bind(i32::try_from(count)?)
        .bind(release_id)
        .fetch_all(pool)
        .await?)
    }

    /// Minutes from now until each device's bucket opens; `None` for no bucket.
    async fn offsets_by_device(
        pool: &PgPool,
        device_ids: &[i32],
    ) -> anyhow::Result<HashMap<i32, Option<i64>>> {
        let rows: Vec<(i32, Option<f64>)> = sqlx::query_as(
            "SELECT id, EXTRACT(EPOCH FROM target_release_eligible_at - NOW())::float8
             FROM device WHERE id = ANY($1)",
        )
        .bind(device_ids)
        .fetch_all(pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|(id, secs)| (id, secs.map(|secs| (secs / 60.0).round() as i64)))
            .collect())
    }

    #[sqlx::test]
    #[ignore = "needs disposable Postgres; run with --test-threads=1"]
    async fn deployment_selection_depends_on_release_type(pool: PgPool) -> anyhow::Result<()> {
        let state = crate::State::test_state(pool.clone())?;
        let [current, stable, candidate] = insert_releases(&pool).await?;
        sqlx::query("UPDATE release SET draft = false, release_candidate = (id = $1)")
            .bind(candidate)
            .execute(&pool)
            .await?;
        let devices = insert_devices(&pool, 3, Some(current)).await?;
        sqlx::query("UPDATE device SET target_release_id = release_id, last_ping = NOW(), follow_latest = (id = $1)")
            .bind(devices[2]).execute(&pool).await?;
        let selected = DeploymentRequest {
            canary_device_ids: Some(vec![devices[0]]),
            ..Default::default()
        };
        assert!(
            new_deployment(stable, Some(selected.clone()), &pool, state.config, None)
                .await
                .is_err()
        );
        assert!(
            new_deployment(candidate, None, &pool, state.config, None)
                .await
                .is_err()
        );
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM deployment")
            .fetch_one(&pool)
            .await?;
        assert_eq!(rows, 0, "invalid selection must not create a deployment");

        let auto = new_deployment(stable, None, &pool, state.config, None)
            .await
            .map_err(|err| anyhow::anyhow!("{err:?}"))?;
        let picked: Vec<i32> =
            sqlx::query_scalar("SELECT device_id FROM deployment_devices WHERE deployment_id = $1")
                .bind(auto.id)
                .fetch_all(&pool)
                .await?;
        assert_eq!(
            picked,
            vec![devices[2]],
            "stable canaries must be chosen automatically from followers"
        );

        let rc = new_deployment(candidate, Some(selected), &pool, state.config, None)
            .await
            .map_err(|err| anyhow::anyhow!("{err:?}"))?;
        let picked: Vec<i32> =
            sqlx::query_scalar("SELECT device_id FROM deployment_devices WHERE deployment_id = $1")
                .bind(rc.id)
                .fetch_all(&pool)
                .await?;
        assert_eq!(
            picked,
            vec![devices[0]],
            "an RC targets only the selected device, including pinned devices"
        );
        assert!(
            confirm_full_rollout(candidate, &pool, state.config, None)
                .await
                .is_err()
        );
        let untouched: Option<i32> =
            sqlx::query_scalar("SELECT target_release_id FROM device WHERE id = $1")
                .bind(devices[1])
                .fetch_one(&pool)
                .await?;
        assert_eq!(untouched, Some(current));
        Ok(())
    }

    #[sqlx::test]
    #[ignore = "needs the compose Postgres; run with --test-threads=1"]
    async fn stagger_retarget_spreads_movers_and_skips_canaries(
        pool: PgPool,
    ) -> anyhow::Result<()> {
        let [current, target, next] = insert_releases(&pool).await?;
        let movers = insert_devices(&pool, 19, Some(current)).await?;
        let canary = insert_devices(&pool, 1, Some(target)).await?;
        let all: Vec<i32> = movers.iter().chain(&canary).copied().collect();

        let mut tx = pool.begin().await?;
        let outcome = stagger_retarget(&mut tx, target, &all).await?;
        tx.commit().await?;

        assert_eq!(outcome.retargeted, 20);
        assert_eq!(
            outcome.window_minutes, 90,
            "the canary downloads nothing, so it doesn't widen the window"
        );
        let to_target = offsets_by_device(&pool, &all).await?;
        assert_eq!(to_target.get(&canary[0]), Some(&None));
        let mut minutes: Vec<i64> = movers
            .iter()
            .filter_map(|id| to_target.get(id).copied().flatten())
            .collect();
        minutes.sort_unstable();
        let expected: Vec<i64> = (0..19).map(|bucket| bucket * 5).collect();
        assert_eq!(minutes, expected, "one mover per bucket, 5 min apart");

        let mut tx = pool.begin().await?;
        stagger_retarget(&mut tx, next, &movers).await?;
        tx.commit().await?;
        let to_next = offsets_by_device(&pool, &movers).await?;
        let movers_to_target: HashMap<i32, Option<i64>> = movers
            .iter()
            .map(|id| (*id, to_target.get(id).copied().flatten()))
            .collect();
        assert_ne!(
            to_next, movers_to_target,
            "who goes first should change with the release"
        );
        Ok(())
    }

    #[sqlx::test]
    #[ignore = "needs the compose Postgres; run with --test-threads=1"]
    async fn deploy_to_selected_counts_each_device_once(pool: PgPool) -> anyhow::Result<()> {
        let [target] = insert_releases(&pool).await?;
        let ids = insert_devices(&pool, BULK_STAGGER_THRESHOLD, None).await?;
        let doubled: Vec<i32> = ids.iter().chain(&ids).copied().collect();

        let mut tx = pool.begin().await?;
        let retarget = retarget_selected(&mut tx, target, &doubled, false).await?;
        tx.commit().await?;

        assert_eq!(retarget.device_count, BULK_STAGGER_THRESHOLD);
        assert_eq!(retarget.window_minutes, None);
        Ok(())
    }

    #[sqlx::test]
    #[ignore = "needs disposable Postgres; run with --test-threads=1"]
    async fn finish_now_rejects_a_yanked_release(pool: PgPool) -> anyhow::Result<()> {
        let state = crate::State::test_state(pool.clone())?;
        let [current, target] = insert_releases(&pool).await?;
        let ids = insert_devices(&pool, 20, Some(current)).await?;
        let mut tx = pool.begin().await?;
        stagger_retarget(&mut tx, target, &ids).await?;
        tx.commit().await?;
        let waiting = rollout_progress(target, &pool).await?.scheduled;
        assert!(waiting > 0);

        sqlx::query("UPDATE release SET yanked = true WHERE id = $1")
            .bind(target)
            .execute(&pool)
            .await?;
        assert!(matches!(
            finish_now(target, &pool, state.config, None).await,
            Err(ApiError::BadRequest(_))
        ));
        assert_eq!(rollout_progress(target, &pool).await?.scheduled, waiting);
        Ok(())
    }

    #[sqlx::test]
    #[ignore = "needs the compose Postgres; run with --test-threads=1"]
    async fn progress_and_finish_now_follow_the_buckets(pool: PgPool) -> anyhow::Result<()> {
        let [current, target] = insert_releases(&pool).await?;
        let ids = insert_devices(&pool, 20, Some(current)).await?;
        let [updated_early, holder, no_ip, ..] = ids[..] else {
            anyhow::bail!("expected 20 devices, got {}", ids.len());
        };
        let mut tx = pool.begin().await?;
        stagger_retarget(&mut tx, target, &ids).await?;
        tx.commit().await?;
        // Only devices with an IP can be held back for a slot.
        sqlx::query(
            "WITH ip AS (INSERT INTO ip_address (ip_address) VALUES ('203.0.113.7') RETURNING id)
             UPDATE device SET ip_address_id = (SELECT id FROM ip) WHERE id = ANY($1)",
        )
        .bind(&ids)
        .execute(&pool)
        .await?;
        // Updated before its bucket opened: counted as updated, and finish now
        // must leave it alone.
        sqlx::query("UPDATE device SET release_id = target_release_id WHERE id = $1")
            .bind(updated_early)
            .execute(&pool)
            .await?;

        let progress = rollout_progress(target, &pool).await?;
        assert_eq!(progress.updated, 1);
        assert_eq!(progress.scheduled + progress.eligible, 19);
        assert!(
            progress.scheduled >= 18,
            "only bucket 0 is open: {progress:?}"
        );
        assert!(progress.next_bucket_at.is_some());
        assert!(progress.expected_end_at.is_some());

        let released = release_waiting_devices(target, &pool).await?;
        assert_eq!(i64::try_from(released)?, progress.scheduled);

        let after = rollout_progress(target, &pool).await?;
        assert_eq!(after.scheduled, 0);
        assert_eq!(after.eligible, 19);
        assert_eq!(after.next_bucket_at, None);
        assert_eq!(
            after.waiting_for_slot, 19,
            "nobody has been told to download yet"
        );

        sqlx::query("UPDATE device SET download_slot_release_id = $1, download_slot_at = NOW() WHERE id = $2")
            .bind(target)
            .bind(holder)
            .execute(&pool)
            .await?;
        assert_eq!(rollout_progress(target, &pool).await?.waiting_for_slot, 18);

        sqlx::query("UPDATE device SET ip_address_id = NULL WHERE id = $1")
            .bind(no_ip)
            .execute(&pool)
            .await?;
        assert_eq!(
            rollout_progress(target, &pool).await?.waiting_for_slot,
            17,
            "a device without an IP is never held back"
        );
        Ok(())
    }

    fn wave(waves: &[DeploymentWave], number: i32) -> anyhow::Result<&DeploymentWave> {
        waves
            .iter()
            .find(|w| w.wave == number)
            .ok_or_else(|| anyhow::anyhow!("wave {number} missing"))
    }

    /// Every wave's counts must match the states its device list reports.
    async fn assert_waves_match_device_lists(release_id: i32, pool: &PgPool) -> anyhow::Result<()> {
        for wave in get_deployment_waves(release_id, pool).await? {
            let devices = get_devices_in_deployment(release_id, wave.wave, pool).await?;
            let count = |state| devices.iter().filter(|d| d.state == state).count() as i64;
            assert_eq!(
                [
                    wave.total,
                    wave.updated,
                    wave.superseded,
                    wave.scheduled,
                    wave.offline,
                    wave.updating,
                    wave.timed_out,
                ],
                [
                    devices.len() as i64,
                    count(DeploymentDeviceState::Updated),
                    count(DeploymentDeviceState::Superseded),
                    count(DeploymentDeviceState::Scheduled),
                    count(DeploymentDeviceState::Offline),
                    count(DeploymentDeviceState::Updating),
                    count(DeploymentDeviceState::TimedOut),
                ],
                "wave {} summary and device list disagree",
                wave.wave
            );
        }
        Ok(())
    }

    #[sqlx::test]
    #[ignore = "needs disposable Postgres; run with --test-threads=1"]
    async fn full_rollout_leaves_newer_canaries_alone(pool: PgPool) -> anyhow::Result<()> {
        let state = crate::State::test_state(pool.clone())?;
        let [base, older, newer] = insert_releases(&pool).await?;
        sqlx::query(
            "UPDATE release SET draft = false,
                 created_at = NOW() + (id - $1) * INTERVAL '1 minute'",
        )
        .bind(base)
        .execute(&pool)
        .await?;
        let device = async |release_id| -> anyhow::Result<i32> {
            insert_devices(&pool, 1, Some(release_id))
                .await?
                .first()
                .copied()
                .ok_or_else(|| anyhow::anyhow!("no device inserted"))
        };
        let follower = device(base).await?;
        let older_canary = device(older).await?;
        let newer_canary = device(newer).await?;
        // Deploy to Selected moved this canary off the newer release.
        let moved_canary = device(newer).await?;
        sqlx::query(
            "UPDATE device SET target_release_id = CASE WHEN id = $1 THEN $2 ELSE release_id END,
                 follow_latest = true",
        )
        .bind(moved_canary)
        .bind(base)
        .execute(&pool)
        .await?;
        sqlx::query(
            "WITH dep AS (
                INSERT INTO deployment (release_id, status)
                VALUES ($1, 'in_progress'), ($2, 'in_progress')
                RETURNING id, release_id
             )
             INSERT INTO deployment_devices (deployment_id, device_id)
             SELECT id, UNNEST(CASE WHEN release_id = $1 THEN ARRAY[$3] ELSE ARRAY[$4, $5] END)
             FROM dep",
        )
        .bind(older)
        .bind(newer)
        .bind(older_canary)
        .bind(newer_canary)
        .bind(moved_canary)
        .execute(&pool)
        .await?;

        confirm_full_rollout(older, &pool, state.config, None)
            .await
            .map_err(|err| anyhow::anyhow!("{err:?}"))?;

        let target = |id: i32| {
            sqlx::query_scalar::<_, Option<i32>>(
                "SELECT target_release_id FROM device WHERE id = $1",
            )
            .bind(id)
            .fetch_one(&pool)
        };
        assert_eq!(target(newer_canary).await?, Some(newer));
        assert_eq!(target(moved_canary).await?, Some(older));
        assert_eq!(target(follower).await?, Some(older));
        Ok(())
    }

    #[sqlx::test]
    #[ignore = "needs disposable Postgres; run with --test-threads=1"]
    async fn deployment_waves_track_canaries_staggered_waves_and_outcomes(
        pool: PgPool,
    ) -> anyhow::Result<()> {
        let state = crate::State::test_state(pool.clone())?;
        let [base, target, later] = insert_releases(&pool).await?;
        sqlx::query("UPDATE release SET draft = false WHERE id = ANY($1)")
            .bind(&[base, target, later][..])
            .execute(&pool)
            .await?;

        // 1 online canary + 2 offline followers so only the canary starts in wave 0.
        let devices = insert_devices(&pool, 3, Some(base)).await?;
        let [canary, follower_a, follower_b] = devices[..] else {
            anyhow::bail!("expected 3 devices, got {}", devices.len());
        };
        sqlx::query(
            "UPDATE device
             SET target_release_id = release_id,
                 follow_latest = true,
                 last_ping = CASE WHEN id = $1 THEN NOW() ELSE NOW() - INTERVAL '10 minutes' END",
        )
        .bind(canary)
        .execute(&pool)
        .await?;

        new_deployment(target, None, &pool, state.config, None)
            .await
            .map_err(|err| anyhow::anyhow!("{err:?}"))?;

        let waves = get_deployment_waves(target, &pool).await?;
        assert_eq!(waves.len(), 1);
        assert_eq!(wave(&waves, 0)?.total, 1);
        assert_eq!(wave(&waves, 0)?.updating, 1);

        // Canary reports the release -> reached_at is stamped and wave 0 is updated.
        crate::device::save_release_id(canary, Some(target), &pool).await?;
        let waves = get_deployment_waves(target, &pool).await?;
        assert_eq!(wave(&waves, 0)?.updated, 1);
        assert_eq!(wave(&waves, 0)?.updating, 0);

        // Confirm full rollout: waves 1 and 2 are recorded for the 2 followers,
        // while the legacy canary device list still returns only wave 0.
        confirm_full_rollout(target, &pool, state.config, None)
            .await
            .map_err(|err| anyhow::anyhow!("{err:?}"))?;

        let canaries = get_devices_in_deployment(target, 0, &pool).await?;
        let canary_ids: Vec<i32> = canaries.iter().map(|d| d.device_id).collect();
        assert_eq!(canary_ids, vec![canary]);

        let first_wave = get_devices_in_deployment(target, 1, &pool).await?;
        let second_wave = get_devices_in_deployment(target, 2, &pool).await?;
        let (Some(first), Some(second)) = (first_wave.first(), second_wave.first()) else {
            anyhow::bail!("expected a follower in waves 1 and 2");
        };
        assert_eq!(first_wave.len(), 1);
        assert_eq!(second_wave.len(), 1);
        let mut followers = [first.device_id, second.device_id];
        followers.sort_unstable();
        let mut expected_followers = [follower_a, follower_b];
        expected_followers.sort_unstable();
        assert_eq!(followers, expected_followers);

        let waves = get_deployment_waves(target, &pool).await?;
        assert_eq!(waves.len(), 3, "wave 0 (canary) + waves 1 and 2");
        assert_eq!(wave(&waves, 0)?.updated, 1);
        assert_eq!(wave(&waves, 1)?.total, 1);
        assert_eq!(wave(&waves, 1)?.offline, 1);
        assert_eq!(wave(&waves, 2)?.total, 1);
        assert_eq!(wave(&waves, 2)?.scheduled, 1);
        assert_waves_match_device_lists(target, &pool).await?;

        // Finish Now opens the scheduled wave, not just its devices.
        assert_eq!(release_waiting_devices(target, &pool).await?, 1);
        let waves = get_deployment_waves(target, &pool).await?;
        assert_eq!(wave(&waves, 2)?.scheduled, 0);
        // The database clock opened it, so compare against that one.
        let db_now: DateTime<Utc> = sqlx::query_scalar("SELECT NOW()").fetch_one(&pool).await?;
        assert!(wave(&waves, 2)?.opens_at <= db_now);

        // Retargeting a pending follower marks it superseded; moving the canary
        // to a later release preserves its `updated` status via reached_at.
        sqlx::query("UPDATE device SET target_release_id = $1 WHERE id = $2")
            .bind(later)
            .bind(follower_a)
            .execute(&pool)
            .await?;
        crate::device::save_release_id(canary, Some(later), &pool).await?;
        crate::device::save_release_id(follower_b, Some(target), &pool).await?;

        let waves = get_deployment_waves(target, &pool).await?;
        assert_eq!(
            wave(&waves, 0)?.updated,
            1,
            "reached_at preserves wave 0 history"
        );
        let followers = waves.iter().filter(|w| w.wave > 0);
        let total_updated: i64 = followers.clone().map(|w| w.updated).sum();
        let total_superseded: i64 = followers.map(|w| w.superseded).sum();
        assert_eq!(total_updated, 1);
        assert_eq!(total_superseded, 1);
        assert_waves_match_device_lists(target, &pool).await?;

        // Nothing is left to wait for, so the sweep completes the rollout and
        // the release can be redeployed.
        assert_eq!(complete_finished_deployments(&pool).await?, vec![target]);

        // Redeploy with one follower still on the target and one that needs to move.
        sqlx::query("UPDATE device SET target_release_id = release_id WHERE id = $1")
            .bind(canary)
            .execute(&pool)
            .await?;
        new_deployment(target, None, &pool, state.config, None)
            .await
            .map_err(|err| anyhow::anyhow!("{err:?}"))?;
        crate::device::save_release_id(canary, Some(target), &pool).await?;
        confirm_full_rollout(target, &pool, state.config, None)
            .await
            .map_err(|err| anyhow::anyhow!("{err:?}"))?;

        let waves = get_deployment_waves(target, &pool).await?;
        assert_eq!(waves.len(), 2);
        let (canaries, first) = (wave(&waves, 0)?, wave(&waves, 1)?);
        assert_eq!((canaries.total, canaries.updated), (1, 1));
        assert_eq!((first.total, first.updated), (2, 1));
        let devices = get_devices_in_deployment(target, 1, &pool).await?;
        assert!(devices.iter().any(|device| {
            device.device_id == follower_b && device.state == DeploymentDeviceState::Updated
        }));

        let service_id: i32 = sqlx::query_scalar(
            "INSERT INTO release_services (release_id, service_name, watchdog_sec)
             VALUES ($1, 'watchdog.service', 30) RETURNING id",
        )
        .bind(target)
        .fetch_one(&pool)
        .await?;
        sqlx::query(
            "INSERT INTO device_service_status (device_id, release_service_id, active_state)
             VALUES ($1, $3, 'active'), ($2, $3, 'failed')",
        )
        .bind(canary)
        .bind(follower_b)
        .bind(service_id)
        .execute(&pool)
        .await?;
        let health_of = async |wave| -> anyhow::Result<Vec<i32>> {
            Ok(get_deployment_service_health(target, wave, &pool)
                .await?
                .iter()
                .map(|check| check.device_id)
                .collect())
        };
        assert_eq!(health_of(0).await?, vec![canary]);
        assert_eq!(health_of(1).await?, vec![follower_b]);

        crate::device::save_release_id(follower_b, Some(later), &pool).await?;
        let waves = get_deployment_waves(target, &pool).await?;
        assert_eq!(
            wave(&waves, 1)?.updated,
            1,
            "preserve an already-current follower's history"
        );
        assert_waves_match_device_lists(target, &pool).await?;
        Ok(())
    }

    /// Canary + one online and one offline follower, confirmed and with every
    /// wave opened.
    async fn confirmed_rollout(pool: &PgPool) -> anyhow::Result<(i32, i32, i32)> {
        let state = crate::State::test_state(pool.clone())?;
        let [base, target] = insert_releases(pool).await?;
        sqlx::query("UPDATE release SET draft = false WHERE id = ANY($1)")
            .bind(&[base, target][..])
            .execute(pool)
            .await?;
        let devices = insert_devices(pool, 3, Some(base)).await?;
        let [canary, online, offline] = [devices[0], devices[1], devices[2]];
        sqlx::query(
            "UPDATE device
             SET target_release_id = release_id,
                 follow_latest = true,
                 last_ping = CASE WHEN id = $1 THEN NOW() - INTERVAL '10 minutes' ELSE NOW() END",
        )
        .bind(offline)
        .execute(pool)
        .await?;
        // Only one online device left over to pick as the canary.
        sqlx::query("UPDATE device SET last_ping = NOW() - INTERVAL '10 minutes' WHERE id = $1")
            .bind(online)
            .execute(pool)
            .await?;
        new_deployment(target, None, pool, state.config, None)
            .await
            .map_err(|err| anyhow::anyhow!("{err:?}"))?;
        crate::device::save_release_id(canary, Some(target), pool).await?;
        sqlx::query("UPDATE device SET last_ping = NOW() WHERE id = $1")
            .bind(online)
            .execute(pool)
            .await?;

        assert!(
            complete_finished_deployments(pool).await?.is_empty(),
            "an unconfirmed rollout waits for its confirmation"
        );
        let deployment = confirm_full_rollout(target, pool, state.config, None)
            .await
            .map_err(|err| anyhow::anyhow!("{err:?}"))?;
        assert_eq!(deployment.status, DeploymentStatus::InProgress);
        assert!(deployment.confirmed_at.is_some());
        release_waiting_devices(target, pool).await?;
        Ok((target, online, offline))
    }

    #[sqlx::test]
    #[ignore = "needs disposable Postgres; run with --test-threads=1"]
    async fn rollout_completes_without_waiting_for_offline_devices(
        pool: PgPool,
    ) -> anyhow::Result<()> {
        let (target, online, offline) = confirmed_rollout(&pool).await?;
        assert!(
            complete_finished_deployments(&pool).await?.is_empty(),
            "an online device is still updating"
        );

        crate::device::save_release_id(online, Some(target), &pool).await?;
        assert_eq!(complete_finished_deployments(&pool).await?, vec![target]);

        // The offline device timed out, and stays so after it updates late.
        crate::device::save_release_id(offline, Some(target), &pool).await?;
        let waves = get_deployment_waves(target, &pool).await?;
        let timed_out: i64 = waves.iter().map(|w| w.timed_out).sum();
        let updated: i64 = waves.iter().map(|w| w.updated).sum();
        assert_eq!((timed_out, updated), (1, 2));
        assert_waves_match_device_lists(target, &pool).await?;
        Ok(())
    }

    #[sqlx::test]
    #[ignore = "needs disposable Postgres; run with --test-threads=1"]
    async fn rollout_completes_at_its_timeout(pool: PgPool) -> anyhow::Result<()> {
        let (target, _, _) = confirmed_rollout(&pool).await?;
        sqlx::query("UPDATE deployment SET times_out_at = NOW() WHERE release_id = $1")
            .bind(target)
            .execute(&pool)
            .await?;
        assert_eq!(complete_finished_deployments(&pool).await?, vec![target]);
        let waves = get_deployment_waves(target, &pool).await?;
        let timed_out: i64 = waves.iter().map(|w| w.timed_out).sum();
        assert_eq!(timed_out, 2, "the online and offline followers");
        Ok(())
    }
}
