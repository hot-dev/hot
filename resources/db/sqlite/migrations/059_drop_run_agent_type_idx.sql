-- Every query for an agent's runs names an environment, which 058's index
-- leads with.
DROP INDEX IF EXISTS idx_run_agent_type;
