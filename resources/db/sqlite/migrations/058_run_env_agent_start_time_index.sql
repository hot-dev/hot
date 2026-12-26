-- An agent's runs in one environment, newest first.
CREATE INDEX run_env_agent_start_time_idx
    ON run(env_id, agent_type, start_time DESC) WHERE agent_type IS NOT NULL;
