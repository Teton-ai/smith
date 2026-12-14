-- Track staggered rollout waves on deployment_devices alongside canaries (wave 0).
ALTER TABLE deployment_devices
    ADD COLUMN wave integer NOT NULL DEFAULT 0,
    ADD COLUMN opens_at timestamptz NOT NULL DEFAULT now(),
    ADD COLUMN reached_at timestamptz;

-- Retain the earliest membership for each deployment and device.
DELETE FROM deployment_devices AS dd
USING (
    SELECT deployment_id, device_id, MIN(id) AS keep_id
    FROM deployment_devices
    GROUP BY deployment_id, device_id
    HAVING COUNT(*) > 1
) AS duplicates
WHERE dd.deployment_id = duplicates.deployment_id
    AND dd.device_id = duplicates.device_id
    AND dd.id <> duplicates.keep_id;

-- Existing memberships are canaries. Record which devices are already on target.
UPDATE deployment_devices AS dd
SET opens_at = dd.created_at,
    reached_at = CASE WHEN d.release_id = dep.release_id THEN NOW() END
FROM deployment AS dep, device AS d
WHERE dd.deployment_id = dep.id AND dd.device_id = d.id;

CREATE UNIQUE INDEX deployment_devices_deployment_device_key
    ON deployment_devices (deployment_id, device_id);
CREATE INDEX deployment_devices_device_id_idx
    ON deployment_devices (device_id);
