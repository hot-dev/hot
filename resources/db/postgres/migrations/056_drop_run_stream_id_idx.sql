-- no-transaction
-- 055's index serves everything this one did, and every run insert would
-- otherwise maintain both. Dropped concurrently so run writes never wait.
DROP INDEX CONCURRENTLY IF EXISTS hot.idx_run_stream_id;
