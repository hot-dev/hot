-- Reads by a store key that is not a string (`::hot::store/get`, `put-if`,
-- `increment`, `delete` with a number, list or map key). jsonb's equality is
-- not leakproof, so under forced row-level security PostgreSQL cannot use a
-- condition on `key` as an index condition, and reads every entry of the
-- store. 022 gave string keys their text to look up; the other keys get a hash.
--
-- The hash is the one PostgreSQL's own hash indexes and hash joins use for
-- jsonb, so keys that are equal (`1` and `1.0`, maps in any key order) have
-- the same hash. Keys that differ can share one (`1` and `[1]` do), so a read
-- compares the key itself too.
--
-- As in 022, a trigger keeps the column, because a generated column would
-- rewrite the table. This migration changes no row and commits at once. 065
-- fills in the existing entries, 066 builds the index, and 067 adds the function
-- that reads look a key up with.
ALTER TABLE hot.store_map_entry ADD COLUMN key_hash bigint;

-- A string key's text, or any other key's hash; the other column is null. Both
-- are recomputed whenever the key or one of them is written, so they never
-- disagree with the key.
CREATE OR REPLACE FUNCTION hot.store_map_entry_key_text() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF jsonb_typeof(NEW.key) = 'string' THEN
        NEW.key_text := NEW.key #>> '{}';
        NEW.key_hash := NULL;
    ELSE
        NEW.key_text := NULL;
        NEW.key_hash := pg_catalog.jsonb_hash_extended(NEW.key, 0);
    END IF;
    RETURN NEW;
END $$;
CREATE OR REPLACE TRIGGER store_map_entry_key_text BEFORE INSERT OR UPDATE OF key, key_text, key_hash ON hot.store_map_entry
    FOR EACH ROW EXECUTE FUNCTION hot.store_map_entry_key_text();
