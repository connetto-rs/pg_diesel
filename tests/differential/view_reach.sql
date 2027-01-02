CREATE SCHEMA app;
CREATE SCHEMA reach;
CREATE ROLE view_reach_reader;
CREATE TABLE reach.members (note integer, rank integer);
CREATE TABLE app.notes (id integer PRIMARY KEY);
CREATE TABLE app.skipped (id integer PRIMARY KEY);
CREATE VIEW reach.nested AS SELECT note, rank FROM reach.members;
CREATE VIEW reach.readable WITH (security_barrier = true) AS
    SELECT note FROM reach.nested WHERE rank > 0;
COMMENT ON VIEW reach.readable IS 'notes a member reads';
GRANT SELECT ON reach.readable TO view_reach_reader;
GRANT UPDATE (note) ON reach.readable TO view_reach_reader;
CREATE RULE readable_no_delete AS ON DELETE TO reach.readable DO INSTEAD NOTHING;
CREATE FUNCTION reach.refuse() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    RETURN NULL;
END
$$;
CREATE TRIGGER readable_refuse INSTEAD OF INSERT ON reach.readable
    FOR EACH ROW EXECUTE FUNCTION reach.refuse();
CREATE MATERIALIZED VIEW reach.ranked AS SELECT note, rank FROM reach.members;
CREATE INDEX ranked_rank ON reach.ranked (abs(rank)) WHERE rank > 1;
CREATE VIEW reach.bound AS SELECT note FROM reach.members;
CREATE FUNCTION reach.bound_notes() RETURNS SETOF integer LANGUAGE sql STABLE
    BEGIN ATOMIC SELECT note FROM reach.bound; END;
CREATE VIEW reach."Written" AS SELECT note FROM reach.members;
CREATE FUNCTION reach.written_notes() RETURNS SETOF integer LANGUAGE sql STABLE
    AS $$ SELECT note FROM reach."Written" $$;
CREATE VIEW reach.folded AS SELECT note FROM reach.members;
CREATE FUNCTION reach.folded_notes() RETURNS SETOF integer LANGUAGE plpgsql STABLE
    AS $$ BEGIN RETURN QUERY SELECT note FROM Reach.Folded, information_schema.tables; END $$;
CREATE VIEW reach.unread AS SELECT note FROM reach.members;
CREATE MATERIALIZED VIEW reach.unread_ranked AS SELECT rank FROM reach.members;
ALTER TABLE app.notes ENABLE ROW LEVEL SECURITY;
CREATE POLICY by_view ON app.notes
    USING (EXISTS (SELECT 1 FROM reach.readable AS reached WHERE reached.note = notes.id));
CREATE POLICY by_materialized_view ON app.notes
    USING (EXISTS (SELECT 1 FROM reach.ranked AS reached WHERE reached.note = notes.id));
CREATE POLICY by_bound_body ON app.notes
    USING (id IN (SELECT reached FROM reach.bound_notes() AS reached));
CREATE POLICY by_written_body ON app.notes
    USING (id IN (SELECT reached FROM reach.written_notes() AS reached));
CREATE POLICY by_folded_body ON app.notes
    USING (id IN (SELECT reached FROM reach.folded_notes() AS reached));
CREATE POLICY by_catalog_view ON app.notes
    USING (EXISTS (SELECT 1 FROM pg_catalog.pg_roles WHERE rolname = CURRENT_USER));
