-- Comments set with COMMENT ON VIEW and COMMENT ON MATERIALIZED VIEW, one
-- replaced, one removed by a later COMMENT ON VIEW ... IS NULL and one by an
-- empty comment, beside comments that a CREATE OR REPLACE, a rename and a
-- move to another schema keep, one that dropping the view takes with it,
-- and views that have none.
DROP SCHEMA IF EXISTS app CASCADE;
DROP SCHEMA IF EXISTS archive CASCADE;
CREATE SCHEMA app;
CREATE SCHEMA archive;
CREATE TABLE app.a (id int, label text);

CREATE VIEW app.documented AS SELECT id FROM app.a;
COMMENT ON VIEW app.documented IS 'Identifiers of a.';

CREATE MATERIALIZED VIEW app.snapshot AS SELECT id FROM app.a;
COMMENT ON MATERIALIZED VIEW app.snapshot IS 'A snapshot of a.';

CREATE VIEW app.reworded AS SELECT id FROM app.a;
COMMENT ON VIEW app.reworded IS 'First wording.';
COMMENT ON VIEW app.reworded IS 'Second wording.';

CREATE VIEW app.nulled AS SELECT id FROM app.a;
COMMENT ON VIEW app.nulled IS 'Dropped below.';
COMMENT ON VIEW app.nulled IS NULL;

CREATE MATERIALIZED VIEW app.emptied AS SELECT id FROM app.a;
COMMENT ON MATERIALIZED VIEW app.emptied IS 'Emptied below.';
COMMENT ON MATERIALIZED VIEW app.emptied IS '';

CREATE VIEW app.replaced AS SELECT id FROM app.a;
COMMENT ON VIEW app.replaced IS 'Survives the replacement.';
CREATE OR REPLACE VIEW app.replaced AS SELECT id, label FROM app.a;

CREATE VIEW app.before_rename AS SELECT id FROM app.a;
COMMENT ON VIEW app.before_rename IS 'Survives the rename.';
ALTER VIEW app.before_rename RENAME TO after_rename;

CREATE MATERIALIZED VIEW app.moved AS SELECT id FROM app.a;
COMMENT ON MATERIALIZED VIEW app.moved IS 'Survives the move.';
ALTER MATERIALIZED VIEW app.moved SET SCHEMA archive;

CREATE VIEW app.recreated AS SELECT id FROM app.a;
COMMENT ON VIEW app.recreated IS 'Gone with the view.';
DROP VIEW app.recreated;
CREATE VIEW app.recreated AS SELECT id FROM app.a;

CREATE VIEW app.bare AS SELECT id FROM app.a;
CREATE MATERIALIZED VIEW app.bare_snapshot AS SELECT id FROM app.a;
