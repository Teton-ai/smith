pub mod route;

use anyhow::Result;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::PgPool;
use utoipa::ToSchema;
use uuid::Uuid;

/// What plex's watchdog saw right before it rebooted the device.
#[derive(Debug, Deserialize, ToSchema)]
pub struct NewIncident {
    /// Picked by the device, so a retried post is stored once.
    pub id: Uuid,
    /// When the watchdog acted, by the device's clock.
    pub at: DateTime<Utc>,
    /// The plex rule that fired, e.g. `nvgpu`.
    pub rule: String,
    /// Stuck threads, kernel lines and notes, as plex sends them.
    #[schema(value_type = Object)]
    pub evidence: Value,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct Incident {
    pub id: Uuid,
    pub rule: String,
    /// By the device's clock, which can be off after a power cut.
    pub occurred_at: DateTime<Utc>,
    pub received_at: DateTime<Utc>,
    #[schema(value_type = Object)]
    pub evidence: Value,
}

/// Most incidents one request returns. A device stuck in a reboot loop posts
/// at most one a day after the first few.
pub const MAX_LISTED: i64 = 50;

/// Returns false when the incident was already stored.
pub async fn save_incident(pool: &PgPool, device_id: i32, incident: &NewIncident) -> Result<bool> {
    let saved = sqlx::query!(
        "INSERT INTO watchdog_incident (id, device_id, rule, occurred_at, evidence)
         VALUES ($1, $2, $3, $4, $5)
         ON CONFLICT (id) DO NOTHING",
        incident.id,
        device_id,
        incident.rule,
        incident.at,
        incident.evidence,
    )
    .execute(pool)
    .await?;
    Ok(saved.rows_affected() == 1)
}

/// Newest first, by when smith got them.
pub async fn list_incidents(pool: &PgPool, device_id: i32) -> Result<Vec<Incident>> {
    Ok(sqlx::query_as!(
        Incident,
        "SELECT id, rule, occurred_at, received_at, evidence FROM watchdog_incident
         WHERE device_id = $1
         ORDER BY received_at DESC
         LIMIT $2",
        device_id,
        MAX_LISTED,
    )
    .fetch_all(pool)
    .await?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    async fn insert_device(pool: &PgPool, serial: &str) -> Result<i32> {
        Ok(
            sqlx::query_scalar("INSERT INTO device (serial_number) VALUES ($1) RETURNING id")
                .bind(serial)
                .fetch_one(pool)
                .await?,
        )
    }

    fn incident() -> NewIncident {
        NewIncident {
            id: Uuid::new_v4(),
            at: Utc::now(),
            rule: "nvgpu".into(),
            evidence: json!({ "threads": [], "kernel_lines": ["nvgpu: queue push failed"], "notes": [] }),
        }
    }

    #[sqlx::test]
    #[ignore = "needs the compose Postgres; run with --test-threads=1"]
    async fn a_retried_post_is_stored_once(pool: PgPool) -> Result<()> {
        let device = insert_device(&pool, "a").await?;
        let incident = incident();

        assert!(save_incident(&pool, device, &incident).await?);
        assert!(!save_incident(&pool, device, &incident).await?);

        let (rule, lines): (String, Value) = sqlx::query_as(
            "SELECT rule, evidence->'kernel_lines' FROM watchdog_incident WHERE device_id = $1",
        )
        .bind(device)
        .fetch_one(&pool)
        .await?;
        assert_eq!(rule, "nvgpu");
        assert_eq!(lines, json!(["nvgpu: queue push failed"]));
        Ok(())
    }

    #[sqlx::test]
    #[ignore = "needs the compose Postgres; run with --test-threads=1"]
    async fn lists_only_the_device_s_incidents_newest_first(pool: PgPool) -> Result<()> {
        let device = insert_device(&pool, "a").await?;
        let other = insert_device(&pool, "b").await?;
        let (first, second) = (incident(), incident());
        save_incident(&pool, device, &first).await?;
        save_incident(&pool, other, &incident()).await?;
        save_incident(&pool, device, &second).await?;
        // now() is the same for the whole transaction, so spread them out by hand
        sqlx::query(
            "UPDATE watchdog_incident SET received_at = now() - interval '1 hour' WHERE id = $1",
        )
        .bind(first.id)
        .execute(&pool)
        .await?;

        let ids: Vec<Uuid> = list_incidents(&pool, device)
            .await?
            .into_iter()
            .map(|incident| incident.id)
            .collect();
        assert_eq!(ids, [second.id, first.id]);
        Ok(())
    }

    #[sqlx::test]
    #[ignore = "needs the compose Postgres; run with --test-threads=1"]
    async fn caps_the_list(pool: PgPool) -> Result<()> {
        let device = insert_device(&pool, "a").await?;
        for _ in 0..MAX_LISTED + 5 {
            save_incident(&pool, device, &incident()).await?;
        }
        assert_eq!(
            list_incidents(&pool, device).await?.len() as i64,
            MAX_LISTED
        );
        Ok(())
    }

    #[sqlx::test]
    #[ignore = "needs the compose Postgres; run with --test-threads=1"]
    async fn an_unknown_device_is_an_error(pool: PgPool) -> Result<()> {
        assert!(save_incident(&pool, 12345, &incident()).await.is_err());
        Ok(())
    }
}
