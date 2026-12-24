-- Requests to stop a run. A worker reads the newest ones every second and
-- stops the runs it is executing.
CREATE TABLE hot.cancel_request (
    -- A run, or an event: every run it starts, also one that hasn't started.
    target_id uuid PRIMARY KEY,
    env_id uuid NOT NULL REFERENCES hot.env(env_id) ON DELETE CASCADE,
    reason text NOT NULL,
    created_at timestamp with time zone NOT NULL
);
CREATE INDEX cancel_request_env_idx ON hot.cancel_request(env_id);
CREATE INDEX cancel_request_created_idx ON hot.cancel_request(created_at);

ALTER TABLE hot.cancel_request ENABLE ROW LEVEL SECURITY;
ALTER TABLE hot.cancel_request FORCE ROW LEVEL SECURITY;
CREATE POLICY hot_scope_read ON hot.cancel_request FOR SELECT USING (
    hot.scope_env_allows(env_id)
    OR hot.scope_maintenance('queue')
    OR hot.scope_maintenance('retention'));
CREATE POLICY hot_scope_insert ON hot.cancel_request FOR INSERT
    WITH CHECK (hot.scope_env_writes(env_id));
CREATE POLICY hot_scope_delete ON hot.cancel_request FOR DELETE
    USING (hot.scope_maintenance('retention'));
