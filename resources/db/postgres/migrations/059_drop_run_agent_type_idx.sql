-- no-transaction
-- Every query for an agent's runs names an environment, which 058's index
-- leads with. This one mixed all environments' runs.
DROP INDEX CONCURRENTLY IF EXISTS hot.idx_run_agent_type;
