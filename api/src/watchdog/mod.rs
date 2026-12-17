pub mod route;

use anyhow::Result;
use chrono::{DateTime, Utc};
use serde::Deserialize;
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    async fn insert_device(pool: &PgPool) -> Result<i32> {
        Ok(
            sqlx::query_scalar("INSERT INTO device (serial_number) VALUES ('d') RETURNING id")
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
        let device = insert_device(&pool).await?;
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
    async fn an_unknown_device_is_an_error(pool: PgPool) -> Result<()> {
        assert!(save_incident(&pool, 12345, &incident()).await.is_err());
        Ok(())
    }
}
