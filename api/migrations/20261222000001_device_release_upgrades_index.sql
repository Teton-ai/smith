-- no-transaction
-- deployment_device_state looks up whether a device reached a release.
CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_device_release_upgrades_device_release
    ON public.device_release_upgrades (device_id, upgraded_release_id);
