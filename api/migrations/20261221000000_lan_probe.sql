-- Whether devices can reach each other on their LAN: the latest TCP probe from a
-- device to a peer's address, replaced on each run, so it stays bounded by the
-- pairs that have been probed.
CREATE TABLE lan_probe (
    device_id   INTEGER     NOT NULL REFERENCES device (id) ON DELETE CASCADE,
    peer_id     INTEGER     NOT NULL REFERENCES device (id) ON DELETE CASCADE,
    address     INET        NOT NULL,
    -- NULL when the probe couldn't tell, e.g. the peer wasn't listening.
    reachable   BOOLEAN,
    outcome     TEXT        NOT NULL,
    rtt_ms      INTEGER,
    -- The device's LAN the address is on, kept here because LAN membership
    -- changes and device_interface_address only holds the latest.
    gateway_mac MACADDR,
    network     CIDR,
    checked_at  TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    PRIMARY KEY (device_id, peer_id, address)
);

CREATE INDEX lan_probe_lan_idx ON lan_probe (gateway_mac, network);

-- Devices to probe with peers on their LAN: queued when a device joins a LAN or
-- on request, and taken off by whichever api replica assigns them peers.
CREATE TABLE lan_probe_pending (
    device_id INTEGER     PRIMARY KEY REFERENCES device (id) ON DELETE CASCADE,
    since     TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

-- The latest peers each device was told to probe; /smith/home hands it out for
-- a short while after assigned_at.
CREATE TABLE lan_probe_assignment (
    device_id   INTEGER     PRIMARY KEY REFERENCES device (id) ON DELETE CASCADE,
    run         UUID        NOT NULL,
    peers       JSONB       NOT NULL,
    assigned_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

-- Grafana reads with its own role, granted per table; absent outside prod.
DO $$
BEGIN
    IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'grafana_reader') THEN
        GRANT SELECT ON lan_probe TO grafana_reader;
    END IF;
END
$$;
