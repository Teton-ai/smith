-- Whether devices on a LAN can open connections to each other, from its latest round.
ALTER TABLE lan
    ADD COLUMN status TEXT NOT NULL DEFAULT 'unknown'
        CHECK (status IN ('unknown', 'open', 'closed', 'mixed'));

-- Devices on a LAN listen and probe each other at the same time.
CREATE TABLE lan_round (
    id          SERIAL      PRIMARY KEY,
    lan_id      INTEGER     NOT NULL REFERENCES lan (id) ON DELETE CASCADE,
    started_at  TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    finished_at TIMESTAMPTZ
);

-- A device is on one LAN, so one running round per LAN keeps a device in one round.
CREATE UNIQUE INDEX lan_round_running_idx ON lan_round (lan_id) WHERE finished_at IS NULL;

CREATE TABLE lan_round_member (
    round_id    INTEGER     NOT NULL REFERENCES lan_round (id) ON DELETE CASCADE,
    device_id   INTEGER     NOT NULL REFERENCES device (id) ON DELETE CASCADE,
    -- Taken when the round starts, so every prober uses the same address.
    address     INET        NOT NULL,
    -- Devices this one probes.
    peers       INTEGER[]   NOT NULL,
    reported_at TIMESTAMPTZ,
    PRIMARY KEY (round_id, device_id)
);

CREATE INDEX lan_round_member_device_idx ON lan_round_member (device_id);

-- Latest result per direction: `from_device_id` could (or couldn't) connect to
-- `to_device_id`. Only pairs a round sampled are stored.
CREATE TABLE lan_pair (
    from_device_id INTEGER     NOT NULL REFERENCES device (id) ON DELETE CASCADE,
    to_device_id   INTEGER     NOT NULL REFERENCES device (id) ON DELETE CASCADE,
    round_id       INTEGER     NOT NULL REFERENCES lan_round (id) ON DELETE CASCADE,
    reachable      BOOLEAN     NOT NULL,
    probed_at      TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    PRIMARY KEY (from_device_id, to_device_id)
);

CREATE INDEX lan_pair_to_idx ON lan_pair (to_device_id);
CREATE INDEX lan_pair_round_idx ON lan_pair (round_id);
