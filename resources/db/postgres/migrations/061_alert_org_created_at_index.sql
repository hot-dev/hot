-- no-transaction
-- An organization's alert listing, newest first.
CREATE INDEX CONCURRENTLY IF NOT EXISTS alert_org_created_at_idx ON hot.alert(org_id, created_at DESC);
