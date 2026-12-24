-- Tool calls that a client follows as a task (MCP Tasks extension).
CREATE TABLE mcp_task (
    -- Random: for a public tool, knowing it is all it takes to read the task.
    task_id BLOB PRIMARY KEY,
    env_id BLOB NOT NULL REFERENCES env(env_id) ON DELETE CASCADE,
    service TEXT NOT NULL,
    -- Who made the call. Nobody else finds the task. NULL for a public tool.
    caller TEXT,
    -- What the client called and can do, to call the tool again with its answers.
    call TEXT NOT NULL,
    -- The event of the newest call. Its runs say how the task is doing.
    event_id BLOB NOT NULL,
    round INTEGER NOT NULL,
    -- The answers so far to what the newest call asked for.
    input_responses TEXT NOT NULL,
    -- A JSON-RPC error that ended the task.
    error TEXT,
    cancelled_at TEXT,
    version INTEGER NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    expires_at TEXT NOT NULL
);
CREATE INDEX mcp_task_env_idx ON mcp_task(env_id);
CREATE INDEX mcp_task_expires_idx ON mcp_task(expires_at);
