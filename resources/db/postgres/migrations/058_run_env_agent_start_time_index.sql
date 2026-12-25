-- no-transaction
-- An agent's runs in one environment, newest first.
CREATE INDEX CONCURRENTLY IF NOT EXISTS run_env_agent_start_time_idx
    ON hot.run(env_id, agent_type, start_time DESC) WHERE agent_type IS NOT NULL;
