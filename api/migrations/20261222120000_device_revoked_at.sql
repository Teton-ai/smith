-- When the device last lost its credentials. Approving it again must not clear
-- this: JWTs issued before a revocation stay rejected.
ALTER TABLE device
    ADD COLUMN revoked_at TIMESTAMPTZ;

UPDATE device d
SET revoked_at = l.revoked_at
FROM (
    SELECT device_id, MAX(timestamp) AS revoked_at
    FROM ledger
    WHERE class IN ('revoked', 'archived')
    GROUP BY device_id
) l
WHERE d.id = l.device_id;

CREATE INDEX device_revoked_at_idx ON device (revoked_at) WHERE revoked_at IS NOT NULL;
