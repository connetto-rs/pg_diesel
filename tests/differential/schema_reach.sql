CREATE ROLE schema_reach_owner;
CREATE ROLE schema_reach_reader;
CREATE SCHEMA app;
CREATE SCHEMA reach;
GRANT USAGE ON SCHEMA app TO schema_reach_owner, schema_reach_reader;
CREATE SEQUENCE reach.ticket;
COMMENT ON SEQUENCE reach.ticket IS 'the next number';
GRANT USAGE ON SEQUENCE reach.ticket TO schema_reach_reader;
CREATE SEQUENCE reach.undrawn;
GRANT USAGE ON SEQUENCE reach.undrawn TO schema_reach_reader;
CREATE TYPE reach.mood AS ENUM ('sad', 'glad');
CREATE TYPE reach.pair AS (left_side integer, right_side text);
CREATE TYPE reach.packed AS (note integer, mood reach.mood);
CREATE TABLE reach.members (note integer, rank integer);
CREATE TABLE app.notes (
    id integer PRIMARY KEY,
    number bigint DEFAULT nextval('reach.ticket'),
    mood reach.mood
);
CREATE TABLE app.grants (note integer, reader text);
CREATE TABLE app.pairs OF reach.pair;
CREATE VIEW reach.readable AS
    SELECT grants.note, ROW(grants.note, 'sad')::reach.packed AS packed, members AS member
    FROM app.grants JOIN reach.members ON members.note = grants.note;
CREATE FUNCTION reach.granted() RETURNS SETOF integer LANGUAGE sql STABLE SECURITY DEFINER
    SET search_path = pg_catalog
    AS $$ SELECT note FROM app.grants WHERE reader = current_setting('app.user_id', true) $$;
CREATE FUNCTION app.visible() RETURNS SETOF integer LANGUAGE sql STABLE SECURITY DEFINER
    SET search_path = pg_catalog
    AS $$ SELECT id FROM app.notes WHERE id IN (SELECT reach.granted()) $$;
ALTER TABLE app.notes OWNER TO schema_reach_owner;
ALTER TABLE app.grants OWNER TO schema_reach_owner;
ALTER FUNCTION reach.granted() OWNER TO schema_reach_owner;
ALTER FUNCTION app.visible() OWNER TO schema_reach_owner;
ALTER TABLE app.notes ENABLE ROW LEVEL SECURITY;
CREATE POLICY readers ON app.notes TO schema_reach_reader
    USING (id IN (SELECT app.visible())
        AND EXISTS (SELECT 1 FROM reach.readable WHERE readable.note = notes.id));
