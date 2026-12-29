-- no-transaction
-- Nearly every read of `run` and `event` is scoped to one environment. Their
-- read policies parsed that scope's settings again for every row, which was
-- most of the work of counting a large environment: `/v1/runs` and `/v1/events`
-- count it for each page.
--
-- As in 063, `(SELECT f())` is evaluated once per execution of a statement, so
-- a scope applied later in the transaction takes effect at the next statement.
-- Each policy grants exactly the rows it did, and no policy for writes changes.
-- `event` also reads a scope's lists once now, as `run` has since 063. Keep each
-- COALESCE: the planner assumes that half of all rows pass one, as before.
--
-- Changing a policy locks its table against reads, so each change commits on
-- its own, and a retry after a lock timeout repeats finished steps harmlessly.
DO $migration$
BEGIN
    -- The environment of an environment scope that hot.apply_scope verified,
    -- and null in any other scope.
    CREATE OR REPLACE FUNCTION hot.scope_current_env() RETURNS uuid LANGUAGE sql STABLE PARALLEL SAFE AS $$
        SELECT CASE WHEN hot.scope_mode() = 'environment'
            THEN NULLIF(current_setting('hot.scope_env_verified', true), '')::uuid END
    $$;
    COMMIT;

    SET LOCAL lock_timeout = '5s';
    ALTER POLICY hot_scope_read ON hot.run USING (
        COALESCE(env_id = (SELECT hot.scope_current_env())
            OR env_id IN (SELECT unnest((SELECT hot.scope_read_envs() || hot.scope_billing_envs()))), false)
        OR hot.scope_maintenance('queue') OR hot.scope_maintenance('scheduler')
        OR hot.scope_maintenance('retention') OR hot.scope_maintenance('alerts'));
    COMMIT;
    SET LOCAL lock_timeout = '5s';
    ALTER POLICY hot_scope_read ON hot.event USING (
        COALESCE(env_id = (SELECT hot.scope_current_env())
            OR env_id IN (SELECT unnest((SELECT hot.scope_read_envs() || hot.scope_billing_envs()))), false)
        OR hot.scope_maintenance('queue') OR hot.scope_maintenance('scheduler')
        OR hot.scope_maintenance('retention') OR hot.scope_maintenance('alerts'));
END $migration$;
