-- What plex's watchdog saw right before it rebooted a device, posted on the
-- next boot. The id comes from the device, so a retried post is a no-op.
CREATE TABLE watchdog_incident (
    id uuid PRIMARY KEY,
    device_id int4 NOT NULL REFERENCES device(id) ON DELETE CASCADE,
    -- the plex rule that fired, e.g. nvgpu, bpmp, snakebrain
    rule text NOT NULL,
    -- device clock, can be off after a power cut on hardware without an RTC
    -- battery, so received_at is the one to sort by
    occurred_at timestamptz NOT NULL,
    received_at timestamptz NOT NULL DEFAULT now(),
    -- left to plex, so it can add fields without a change here
    evidence jsonb NOT NULL
);

CREATE INDEX idx_watchdog_incident_device ON watchdog_incident (device_id, received_at DESC);
CREATE INDEX idx_watchdog_incident_rule ON watchdog_incident (rule, received_at DESC);

-- Grafana reads with its own role, granted per table; absent outside prod.
DO $$
BEGIN
    IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'grafana_reader') THEN
        GRANT SELECT ON watchdog_incident TO grafana_reader;
    END IF;
END
$$;
