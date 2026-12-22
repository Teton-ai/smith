-- JWTs issued to the device up to this time are rejected. Set on revoke and
-- archive. Approving the device again must not clear it.
ALTER TABLE device
    ADD COLUMN jwts_invalidated_at TIMESTAMPTZ;

UPDATE device d
SET jwts_invalidated_at = l.jwts_invalidated_at
FROM (
    SELECT device_id, MAX(timestamp) AS jwts_invalidated_at
    FROM ledger
    WHERE class IN ('revoked', 'archived')
    GROUP BY device_id
) l
WHERE d.id = l.device_id;

CREATE INDEX device_jwts_invalidated_at_idx ON device (jwts_invalidated_at) WHERE jwts_invalidated_at IS NOT NULL;
