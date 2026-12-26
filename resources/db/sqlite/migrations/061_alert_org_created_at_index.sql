-- An organization's alert listing, newest first.
CREATE INDEX alert_org_created_at_idx ON alert(org_id, created_at DESC);
