-- As 027 did for `call`: an index-only count of an environment's runs or events
-- still visits the heap for pages vacuum hasn't marked all-visible, and by
-- default autovacuum waits until new rows reach 20% of the table. A run is also
-- updated after it is inserted, so its newest pages always need those visits.
-- With the newest 250,000 of 2 million runs unvacuumed, a count read 72 times as
-- many blocks. Vacuuming needs no lock that reads or writes wait for.
ALTER TABLE hot.run SET (autovacuum_vacuum_insert_scale_factor = 0.02);
ALTER TABLE hot.event SET (autovacuum_vacuum_insert_scale_factor = 0.02);
