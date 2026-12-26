-- no-transaction
-- A read set names its environments and organizations in settings, and the
-- billing scope covers every organization and environment of one account. The
-- read policies parsed those settings, or queried `org` and `env`, again for
-- every row. On an account with a few million calls the Billing page's queries
-- took tens of seconds each, and each billing transaction checked all the
-- account's environments one by one.
--
-- PostgreSQL evaluates `(SELECT f())` once per execution of a statement, when
-- it first needs it, and hashes what `IN (SELECT unnest(...))` compares with.
-- So a scope applied later in the transaction takes effect at the next
-- statement, also for a prepared one. But never change the scope while a cursor
-- or a statement is open: what it still reads would keep the lists it began
-- with. Each policy grants exactly the rows it did. Only the tables that these
-- scopes read in bulk change, and no policy for writes does. Those of the
-- large tables test the environment first, which nearly every read has, and
-- billing after it. Keep the inner SELECT: without it the planner evaluates
-- the list too, and a malformed one fails statements that a write policy
-- refuses. Keep each COALESCE and each test for billing too: the planner
-- assumes that half of all rows pass a COALESCE and hardly any a scope by its
-- name, as it did before, and a list outside them would count twice and change
-- plans.
--
-- Changing a policy locks its table against reads, so each change commits on
-- its own: traffic that uses several of these tables can't deadlock with this
-- migration, and a retry after a lock timeout repeats finished steps harmlessly.
DO $migration$
BEGIN
    -- The one environment or organization of a scope, compared as before.
    CREATE OR REPLACE FUNCTION hot.scope_env_is_current(target uuid) RETURNS boolean LANGUAGE sql STABLE PARALLEL SAFE AS $$
        SELECT hot.scope_mode() = 'environment'
            AND target = NULLIF(current_setting('hot.scope_env_verified', true), '')::uuid
    $$;
    CREATE OR REPLACE FUNCTION hot.scope_org_is_current(target uuid) RETURNS boolean LANGUAGE sql STABLE PARALLEL SAFE AS $$
        SELECT hot.scope_mode() IN ('environment', 'organization') AND target = hot.scope_org_id()
    $$;
    -- The lists, each empty in any other scope.
    CREATE OR REPLACE FUNCTION hot.scope_read_envs() RETURNS uuid[] LANGUAGE sql STABLE PARALLEL SAFE AS $$
        SELECT CASE WHEN hot.scope_mode() = 'read_set'
            THEN COALESCE(NULLIF(current_setting('hot.scope_envs_verified', true), ''), '{}')::uuid[] ELSE '{}' END
    $$;
    CREATE OR REPLACE FUNCTION hot.scope_read_orgs() RETURNS jsonb LANGUAGE sql STABLE PARALLEL SAFE AS $$
        SELECT CASE WHEN hot.scope_mode() = 'read_set'
            THEN COALESCE(NULLIF(current_setting('hot.scope_orgs', true), ''), '[]')::jsonb ELSE '[]' END
    $$;
    -- As in 013, a lookup is its own function, which runs only when the
    -- inlined mode test selects it.
    CREATE OR REPLACE FUNCTION hot.scope_billing_orgs_lookup() RETURNS uuid[] LANGUAGE sql STABLE PARALLEL SAFE AS $$
        SELECT ARRAY(SELECT o.org_id FROM hot.org o
            WHERE o.org_id = hot.scope_org_id() OR o.parent_org_id = hot.scope_org_id())
    $$;
    CREATE OR REPLACE FUNCTION hot.scope_billing_orgs() RETURNS uuid[] LANGUAGE sql STABLE PARALLEL SAFE AS $$
        SELECT CASE WHEN hot.scope_maintenance('billing') THEN hot.scope_billing_orgs_lookup() ELSE '{}' END
    $$;
    -- hot.apply_scope leaves its list empty for an account with many environments.
    CREATE OR REPLACE FUNCTION hot.scope_billing_envs_lookup() RETURNS uuid[] LANGUAGE sql STABLE PARALLEL SAFE AS $$
        SELECT ARRAY(SELECT e.env_id FROM hot.env e WHERE e.org_id IN (SELECT unnest(hot.scope_billing_orgs())))
    $$;
    CREATE OR REPLACE FUNCTION hot.scope_billing_envs() RETURNS uuid[] LANGUAGE sql STABLE PARALLEL SAFE AS $$
        SELECT CASE WHEN hot.scope_maintenance('billing')
            THEN COALESCE(NULLIF(current_setting('hot.scope_billing_envs', true), '')::uuid[], hot.scope_billing_envs_lookup())
            ELSE '{}' END
    $$;
    COMMIT;

    SET LOCAL lock_timeout = '5s';
    ALTER POLICY hot_scope_read ON hot.env USING (
        hot.scope_maintenance('blob_gc')
        OR (hot.scope_env_id_allows(env_id) AND hot.scope_org_allows(org_id))
        OR (hot.scope_mode() = 'organization' AND hot.scope_org_allows(org_id))
        OR hot.scope_bootstrap('authentication') OR hot.scope_bootstrap('routing')
        OR hot.scope_bootstrap('membership') OR hot.scope_bootstrap('onboarding')
        OR hot.scope_maintenance('queue') OR hot.scope_maintenance('scheduler')
        OR hot.scope_maintenance('retention') OR hot.scope_maintenance('alerts')
        OR hot.scope_maintenance('billing') AND org_id IN (SELECT unnest((SELECT hot.scope_billing_orgs())))
        OR hot.scope_provisions_org(org_id));
    COMMIT;
    SET LOCAL lock_timeout = '5s';
    ALTER POLICY hot_scope_read ON hot.run USING (
        COALESCE(hot.scope_env_is_current(env_id)
            OR env_id IN (SELECT unnest((SELECT hot.scope_read_envs() || hot.scope_billing_envs()))), false)
        OR hot.scope_maintenance('queue') OR hot.scope_maintenance('scheduler')
        OR hot.scope_maintenance('retention') OR hot.scope_maintenance('alerts'));
    COMMIT;
    SET LOCAL lock_timeout = '5s';
    ALTER POLICY hot_scope_read ON hot.task USING (
        COALESCE(hot.scope_env_is_current(env_id)
            OR env_id IN (SELECT unnest((SELECT hot.scope_read_envs() || hot.scope_billing_envs()))), false)
        OR hot.scope_maintenance('queue') OR hot.scope_maintenance('scheduler')
        OR hot.scope_maintenance('retention') OR hot.scope_maintenance('alerts'));
    COMMIT;
    SET LOCAL lock_timeout = '5s';
    ALTER POLICY hot_scope_read ON hot.call USING (
        COALESCE(hot.scope_env_is_current(env_id)
            OR env_id IN (SELECT unnest((SELECT hot.scope_read_envs() || hot.scope_billing_envs()))), false)
        OR hot.scope_maintenance('queue') OR hot.scope_maintenance('scheduler')
        OR hot.scope_maintenance('retention') OR hot.scope_maintenance('alerts'));
    COMMIT;
    SET LOCAL lock_timeout = '5s';
    ALTER POLICY hot_scope_read ON hot.file USING (
        (env_id IS NULL OR COALESCE(hot.scope_env_is_current(env_id)
            OR env_id IN (SELECT unnest((SELECT hot.scope_read_envs()))), false))
        AND COALESCE(hot.scope_org_is_current(org_id) OR (SELECT hot.scope_read_orgs()) ? org_id::text, false)
        OR hot.scope_maintenance('billing') AND org_id IN (SELECT unnest((SELECT hot.scope_billing_orgs()))));
    COMMIT;
    SET LOCAL lock_timeout = '5s';
    ALTER POLICY hot_scope_read ON hot.blob_object USING (
        (env_id IS NULL OR COALESCE(hot.scope_env_is_current(env_id)
            OR env_id IN (SELECT unnest((SELECT hot.scope_read_envs()))), false))
        AND COALESCE(hot.scope_org_is_current(org_id) OR (SELECT hot.scope_read_orgs()) ? org_id::text, false)
        OR hot.scope_maintenance('billing') AND org_id IN (SELECT unnest((SELECT hot.scope_billing_orgs())))
        OR hot.scope_maintenance('blob_gc'));
    COMMIT;
    SET LOCAL lock_timeout = '5s';
    ALTER POLICY hot_scope_read ON hot.store_map_entry USING (
        COALESCE(hot.scope_env_is_current(env_id)
            OR env_id IN (SELECT unnest((SELECT hot.scope_read_envs()))), false)
        AND COALESCE(hot.scope_org_is_current(org_id) OR (SELECT hot.scope_read_orgs()) ? org_id::text, false)
        OR hot.scope_maintenance('billing') AND org_id IN (SELECT unnest((SELECT hot.scope_billing_orgs()))));
    COMMIT;
    SET LOCAL lock_timeout = '5s';
    ALTER POLICY hot_scope_read ON hot.alert USING (
        COALESCE(hot.scope_env_is_current(env_id)
            OR env_id IN (SELECT unnest((SELECT hot.scope_read_envs()))), false)
        AND COALESCE(hot.scope_org_is_current(org_id) OR (SELECT hot.scope_read_orgs()) ? org_id::text, false)
        OR hot.scope_maintenance('alerts') OR hot.scope_maintenance('retention'));
END $migration$;
