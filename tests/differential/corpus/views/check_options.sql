-- Views without a check option, with a local one and with a cascaded one,
-- one whose option `ALTER VIEW` sets and one whose option it resets, and a
-- materialized view, which takes no check option.
DROP SCHEMA IF EXISTS app CASCADE;
CREATE SCHEMA app;
CREATE TABLE app.resources (id int PRIMARY KEY, parent_id int);
CREATE VIEW app.unchecked AS
    SELECT id, parent_id FROM app.resources;
CREATE VIEW app.positive WITH (check_option = cascaded)
    AS SELECT id, parent_id FROM app.resources WHERE parent_id > 0;
CREATE VIEW app.small WITH (check_option = 'LOCAL')
    AS SELECT id, parent_id FROM app.positive WHERE id < 9;
CREATE VIEW app.altered
    AS SELECT id, parent_id FROM app.resources WHERE id > 0;
ALTER VIEW app.altered SET (check_option = local);
CREATE VIEW app.reset WITH (check_option = cascaded)
    AS SELECT id, parent_id FROM app.resources WHERE id < 0;
ALTER VIEW app.reset RESET (check_option);
CREATE MATERIALIZED VIEW app.snapshot
    AS SELECT id, parent_id FROM app.resources WHERE parent_id > 0;
