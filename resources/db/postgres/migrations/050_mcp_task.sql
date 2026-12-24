-- Tool calls that a client follows as a task (MCP Tasks extension).
CREATE TABLE hot.mcp_task (
    -- Random: for a public tool, knowing it is all it takes to read the task.
    task_id uuid PRIMARY KEY,
    env_id uuid NOT NULL REFERENCES hot.env(env_id) ON DELETE CASCADE,
    service text NOT NULL,
    -- Who made the call. Nobody else finds the task. NULL for a public tool.
    caller text,
    -- What the client called and can do, to call the tool again with its answers.
    call jsonb NOT NULL,
    -- The event of the newest call. Its runs say how the task is doing.
    event_id uuid NOT NULL,
    round integer NOT NULL,
    -- The answers so far to what the newest call asked for.
    input_responses jsonb NOT NULL,
    -- A JSON-RPC error that ended the task.
    error jsonb,
    cancelled_at timestamp with time zone,
    version integer NOT NULL,
    created_at timestamp with time zone NOT NULL,
    updated_at timestamp with time zone NOT NULL,
    expires_at timestamp with time zone NOT NULL
);
CREATE INDEX mcp_task_env_idx ON hot.mcp_task(env_id);
CREATE INDEX mcp_task_expires_idx ON hot.mcp_task(expires_at);

ALTER TABLE hot.mcp_task ENABLE ROW LEVEL SECURITY;
ALTER TABLE hot.mcp_task FORCE ROW LEVEL SECURITY;
CREATE POLICY hot_scope_read ON hot.mcp_task FOR SELECT USING (
    hot.scope_env_allows(env_id) OR hot.scope_maintenance('retention'));
CREATE POLICY hot_scope_insert ON hot.mcp_task FOR INSERT
    WITH CHECK (hot.scope_env_writes(env_id));
CREATE POLICY hot_scope_update ON hot.mcp_task FOR UPDATE
    USING (hot.scope_env_writes(env_id)) WITH CHECK (hot.scope_env_writes(env_id));
CREATE POLICY hot_scope_delete ON hot.mcp_task FOR DELETE
    USING (hot.scope_maintenance('retention'));
