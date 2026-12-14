ALTER TABLE device ADD COLUMN ever_approved BOOLEAN NOT NULL DEFAULT FALSE;

UPDATE device d
SET ever_approved = TRUE
WHERE d.approved OR d.approved_at IS NOT NULL OR d.token IS NOT NULL OR d.id IN (
    SELECT device_id FROM ledger WHERE class = 'approved'
);

CREATE FUNCTION mark_device_ever_approved() RETURNS trigger AS $$
BEGIN
    NEW.ever_approved = TRUE;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;

CREATE TRIGGER mark_device_ever_approved
BEFORE INSERT OR UPDATE OF approved ON device
FOR EACH ROW WHEN (NEW.approved)
EXECUTE FUNCTION mark_device_ever_approved();
