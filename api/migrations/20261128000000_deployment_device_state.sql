-- One definition of each deployment device's rollout state, shared by the
-- wave summary and the device lists so they can't disagree.
CREATE VIEW deployment_device_state AS
SELECT
    dd.deployment_id,
    dd.device_id,
    dd.wave,
    dd.opens_at,
    dd.reached_at,
    CASE
        WHEN dd.reached_at IS NOT NULL OR dev.release_id = dep.release_id THEN 'updated'
        WHEN dev.target_release_id IS DISTINCT FROM dep.release_id OR dev.archived THEN 'superseded'
        WHEN dev.target_release_eligible_at > NOW() THEN 'scheduled'
        WHEN dev.last_ping IS NULL OR dev.last_ping < NOW() - INTERVAL '3 minutes' THEN 'offline'
        ELSE 'updating'
    END AS state
FROM deployment_devices dd
JOIN deployment dep ON dep.id = dd.deployment_id
JOIN device dev ON dev.id = dd.device_id;
