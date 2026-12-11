-- A stable deployment stays in progress through its staggered rollout and
-- completes once its devices finish or it times out, so confirmation is
-- recorded separately. Devices that hadn't updated by then are marked.
ALTER TABLE deployment
    ADD COLUMN confirmed_at timestamptz,
    ADD COLUMN times_out_at timestamptz;

UPDATE deployment SET confirmed_at = updated_at WHERE status = 'done';
UPDATE deployment d SET times_out_at = d.created_at + INTERVAL '1 hour'
FROM release r
WHERE r.id = d.release_id AND r.release_candidate AND d.status = 'in_progress';

ALTER TABLE deployment_devices ADD COLUMN timed_out boolean NOT NULL DEFAULT false;
