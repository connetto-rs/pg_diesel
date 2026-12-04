-- Comments set with COMMENT ON FUNCTION, one replaced, one removed by a
-- later COMMENT ON FUNCTION ... IS NULL and one by an empty comment, beside
-- comments that a CREATE OR REPLACE, a rename and a move to another schema
-- keep, one that dropping the function takes with it, and a function that
-- has none.
DROP SCHEMA IF EXISTS app CASCADE;
DROP SCHEMA IF EXISTS archive CASCADE;
CREATE SCHEMA app;
CREATE SCHEMA archive;

CREATE FUNCTION app.documented(v int) RETURNS int LANGUAGE sql AS 'SELECT v';
COMMENT ON FUNCTION app.documented IS 'Returns its argument.';

CREATE FUNCTION app.reworded() RETURNS int LANGUAGE sql AS 'SELECT 1';
COMMENT ON FUNCTION app.reworded IS 'First wording.';
COMMENT ON FUNCTION app.reworded IS 'Second wording.';

CREATE FUNCTION app.nulled() RETURNS int LANGUAGE sql AS 'SELECT 1';
COMMENT ON FUNCTION app.nulled IS 'Dropped below.';
COMMENT ON FUNCTION app.nulled IS NULL;

CREATE FUNCTION app.emptied() RETURNS int LANGUAGE sql AS 'SELECT 1';
COMMENT ON FUNCTION app.emptied IS 'Emptied below.';
COMMENT ON FUNCTION app.emptied IS '';

CREATE FUNCTION app.replaced() RETURNS int LANGUAGE sql AS 'SELECT 1';
COMMENT ON FUNCTION app.replaced IS 'Survives the replacement.';
CREATE OR REPLACE FUNCTION app.replaced() RETURNS int LANGUAGE sql AS 'SELECT 2';

CREATE FUNCTION app.before_rename() RETURNS int LANGUAGE sql AS 'SELECT 1';
COMMENT ON FUNCTION app.before_rename IS 'Survives the rename.';
ALTER FUNCTION app.before_rename() RENAME TO after_rename;

CREATE FUNCTION app.moved() RETURNS int LANGUAGE sql AS 'SELECT 1';
COMMENT ON FUNCTION app.moved IS 'Survives the move.';
ALTER FUNCTION app.moved() SET SCHEMA archive;

CREATE FUNCTION app.recreated() RETURNS int LANGUAGE sql AS 'SELECT 1';
COMMENT ON FUNCTION app.recreated IS 'Gone with the function.';
DROP FUNCTION app.recreated();
CREATE FUNCTION app.recreated() RETURNS int LANGUAGE sql AS 'SELECT 1';

CREATE FUNCTION app.bare() RETURNS int LANGUAGE sql AS 'SELECT 1';
