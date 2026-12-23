-- An index and a unique constraint created on a partitioned table alone, which
-- PostgreSQL leaves invalid while a partition has no index attached to them.
DROP SCHEMA IF EXISTS app CASCADE;
CREATE SCHEMA app;
CREATE TABLE app.events (id int, kind text) PARTITION BY RANGE (id);
CREATE INDEX before_partitions ON ONLY app.events (kind);
CREATE TABLE app.events_low PARTITION OF app.events FOR VALUES FROM (0) TO (10);
CREATE INDEX after_partitions ON ONLY app.events (id);
ALTER TABLE ONLY app.events ADD CONSTRAINT events_key UNIQUE (id);
