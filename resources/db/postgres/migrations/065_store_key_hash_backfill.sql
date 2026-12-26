-- no-transaction
-- Fill in the hash of the store keys written before 064. Stores can be large
-- and in use, so this commits every thousand entries, which keeps the locks it
-- holds short, and an interrupted run continues where it stopped. A batch locks
-- entries by `seq`, and a `put-many` by key, so the two can deadlock. Whichever
-- PostgreSQL ends is tried again: the server retries the write, and the migrator
-- this migration.
--
-- Like 023, it works under the same FORCE RLS contract used at runtime: a
-- non-BYPASS schema owner reads an account's entries in its billing scope, and
-- updates an environment's entries only in that environment's scope. A scope
-- ends with its transaction. Filter by account and environment explicitly: a
-- superuser or BYPASSRLS migration role sees every row in every pass. Policies
-- apply here even after 001's session turned row security off.
DO $$
DECLARE
    roots uuid[]; root_id uuid;
    orgs uuid[]; envs uuid[]; names text[];
    after_seq bigint; upto_seq bigint;
BEGIN
    PERFORM set_config('row_security','on',true);
    PERFORM hot.apply_scope('maintenance','','','[]','[]','scheduler','');
    SELECT COALESCE(array_agg(org_id),ARRAY[]::uuid[]) INTO roots FROM hot.org WHERE parent_org_id IS NULL;
    COMMIT;
    FOREACH root_id IN ARRAY roots LOOP
        PERFORM set_config('row_security','on',true);
        PERFORM hot.apply_scope('maintenance',root_id::text,'','[]','[]','billing','');
        SELECT COALESCE(array_agg(s.org_id),ARRAY[]::uuid[]), COALESCE(array_agg(s.env_id),ARRAY[]::uuid[]), COALESCE(array_agg(s.store_name),ARRAY[]::text[])
        INTO orgs, envs, names
        FROM (SELECT DISTINCT e.org_id, e.env_id, e.store_name FROM hot.store_map_entry e
              WHERE e.key_hash IS NULL AND jsonb_typeof(e.key) <> 'string'
                AND e.org_id IN (SELECT o.org_id FROM hot.org o WHERE o.org_id=root_id OR o.parent_org_id=root_id)) s;
        COMMIT;
        FOR i IN 1..COALESCE(array_length(orgs, 1), 0) LOOP
            after_seq := 0; -- seq counts from 1
            LOOP
                PERFORM set_config('row_security','on',true);
                PERFORM hot.apply_scope('environment',orgs[i]::text,envs[i]::text,'[]','[]','','');
                SELECT max(b.seq) INTO upto_seq
                FROM (SELECT e.seq FROM hot.store_map_entry e
                      WHERE e.org_id = orgs[i] AND e.env_id = envs[i] AND e.store_name = names[i]
                        AND e.seq > after_seq
                      ORDER BY e.seq LIMIT 1000) b;
                EXIT WHEN upto_seq IS NULL;
                -- Writing the key back unchanged runs the trigger.
                UPDATE hot.store_map_entry SET key = key
                WHERE org_id = orgs[i] AND env_id = envs[i] AND store_name = names[i]
                  AND seq > after_seq AND seq <= upto_seq
                  AND key_hash IS NULL AND jsonb_typeof(key) <> 'string';
                after_seq := upto_seq;
                COMMIT;
            END LOOP;
        END LOOP;
    END LOOP;
END $$;
