-- The hash a store read looks up in `key_hash`. It must stay the expression that
-- fills the column in the trigger of 064 (065 fills existing entries through that
-- trigger too), or reads miss entries.
--
-- It is the last of these migrations on purpose. Before 065 has filled in every
-- entry a read by hash could miss one, so a server that starts too early fails
-- on the missing function instead of reporting no entry.
--
-- PostgreSQL inlines the function, so a read stays an index probe.
CREATE FUNCTION hot.store_key_hash(key jsonb) RETURNS bigint LANGUAGE sql IMMUTABLE PARALLEL SAFE
    AS $$ SELECT pg_catalog.jsonb_hash_extended(key, 0) $$;
