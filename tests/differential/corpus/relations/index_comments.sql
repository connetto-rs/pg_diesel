-- Comments set with COMMENT ON INDEX, one replaced, one removed by a later
-- IS NULL and one by an empty comment, beside a comment that a rename keeps,
-- the index behind a primary key commented apart from its constraint, a
-- commented index on a partitioned table whose copy on the partition has
-- none, a commented index on a materialized view, and an index that has none.
DROP SCHEMA IF EXISTS app CASCADE;
CREATE SCHEMA app;

CREATE TABLE app.notes (
    id int CONSTRAINT notes_key PRIMARY KEY,
    body text,
    author text,
    title text,
    tag text
);
COMMENT ON CONSTRAINT notes_key ON app.notes IS 'One note per id.';
COMMENT ON INDEX app.notes_key IS 'Note lookup.';

CREATE INDEX notes_by_body ON app.notes (body);
COMMENT ON INDEX app.notes_by_body IS 'First wording.';
COMMENT ON INDEX app.notes_by_body IS 'Second wording.';

CREATE INDEX notes_by_author ON app.notes (author);
COMMENT ON INDEX app.notes_by_author IS 'Dropped below.';
COMMENT ON INDEX app.notes_by_author IS NULL;

CREATE INDEX notes_by_title ON app.notes (title);
COMMENT ON INDEX app.notes_by_title IS 'Emptied below.';
COMMENT ON INDEX app.notes_by_title IS '';

CREATE INDEX before_rename ON app.notes (tag);
COMMENT ON INDEX app.before_rename IS 'Survives the rename.';
ALTER INDEX app.before_rename RENAME TO after_rename;

CREATE TABLE app.events (id int) PARTITION BY RANGE (id);
CREATE INDEX events_by_id ON app.events (id);
COMMENT ON INDEX app.events_by_id IS 'Events in order.';
CREATE TABLE app.events_low PARTITION OF app.events FOR VALUES FROM (0) TO (10);

CREATE MATERIALIZED VIEW app.note_ids AS SELECT id FROM app.notes;
CREATE INDEX note_ids_by_id ON app.note_ids (id);
COMMENT ON INDEX app.note_ids_by_id IS 'Snapshot lookup.';

CREATE TABLE app.plain (id int);
CREATE INDEX plain_by_id ON app.plain (id);
