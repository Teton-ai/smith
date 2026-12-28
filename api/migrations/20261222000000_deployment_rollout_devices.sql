-- The wave a confirmed full rollout put each follower in. Only the rollout
-- writes it; canaries stay in deployment_devices and count as wave 0.
CREATE TABLE deployment_rollout_devices (
    deployment_id int4 NOT NULL REFERENCES deployment(id) ON DELETE CASCADE,
    device_id int4 NOT NULL REFERENCES device(id) ON DELETE CASCADE,
    wave int4 NOT NULL,
    opens_at timestamptz NOT NULL,
    -- Already on the release when the rollout was confirmed.
    already_updated boolean NOT NULL,
    created_at timestamptz NOT NULL DEFAULT NOW(),
    PRIMARY KEY (deployment_id, device_id)
);

-- One definition of each deployment device's state, shared by the wave
-- summary and the device lists so they can't disagree. A device that reached
-- the release during the deployment stays updated after it moves on.
CREATE VIEW deployment_device_state AS
WITH members AS (
    SELECT deployment_id, device_id, 0 AS wave, created_at AS opens_at,
        false AS already_updated, created_at
    FROM deployment_devices
    UNION ALL
    SELECT deployment_id, device_id, wave, opens_at, already_updated, created_at
    FROM deployment_rollout_devices
)
SELECT
    m.deployment_id,
    m.device_id,
    m.wave,
    m.opens_at,
    m.created_at AS added_at,
    CASE
        WHEN m.already_updated
            OR dev.release_id = dep.release_id
            OR EXISTS (
                SELECT 1 FROM device_release_upgrades u
                WHERE u.device_id = m.device_id
                  AND u.upgraded_release_id = dep.release_id
                  AND u.created_at >= dep.created_at
            ) THEN 'updated'
        WHEN dev.target_release_id IS DISTINCT FROM dep.release_id OR dev.archived THEN 'superseded'
        WHEN dev.target_release_eligible_at > NOW() THEN 'scheduled'
        WHEN dev.last_ping IS NULL OR dev.last_ping < NOW() - INTERVAL '3 minutes' THEN 'offline'
        ELSE 'updating'
    END AS state
FROM members m
JOIN deployment dep ON dep.id = m.deployment_id
JOIN device dev ON dev.id = m.device_id;
