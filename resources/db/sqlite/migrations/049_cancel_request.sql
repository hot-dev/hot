-- Requests to stop a run. A worker reads the newest ones every second and
-- stops the runs it is executing.
CREATE TABLE cancel_request (
    -- A run, or an event: every run it starts, also one that hasn't started.
    target_id BLOB PRIMARY KEY,
    env_id BLOB NOT NULL REFERENCES env(env_id) ON DELETE CASCADE,
    reason TEXT NOT NULL,
    created_at TEXT NOT NULL
);
CREATE INDEX cancel_request_env_idx ON cancel_request(env_id);
CREATE INDEX cancel_request_created_idx ON cancel_request(created_at);
