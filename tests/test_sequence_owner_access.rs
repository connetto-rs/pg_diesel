//! The owner of a sequence whose owning column the reading role cannot see.

#![cfg(feature = "test-support")]

use diesel::connection::SimpleConnection;
use pg_diesel::{
    PgDieselDatabase,
    database::{PgDieselDatabaseBuilder, PgSharedObjects},
    sql_traits::{prelude::*, traits::SequenceOwner},
};

/// The sequences of `read` in name order, each with the kind and name of its
/// owner.
fn owners(read: &PgDieselDatabase) -> Vec<(String, String)> {
    let mut owners: Vec<(String, String)> = read
        .sequences()
        .map(|sequence| {
            let owner = match SequenceLike::owner(sequence, read).expect("the owner is answered") {
                None => "none".to_owned(),
                Some(SequenceOwner::Column(column)) => {
                    format!("column {}.{}", column.table_name(), column.column_name())
                }
                Some(SequenceOwner::ViewColumn { view, ordinal }) => {
                    format!("view {} {ordinal}", view.view_name())
                }
                Some(SequenceOwner::Hidden {
                    schema,
                    relation,
                    column,
                }) => format!("hidden {schema}.{relation}.{column}"),
            };
            (sequence.sequence_name().to_owned(), owner)
        })
        .collect();
    owners.sort_unstable();
    owners
}

#[test]
fn a_sequence_names_the_owning_column_its_reader_may_not_see() {
    let pool = pg_diesel::test_support::Pool::from_env(env!("CARGO_TARGET_TMPDIR"))
        .expect("the pool configuration is valid");
    let lease = pool.lease().expect("a cluster is leased");
    let database = lease.create_database().expect("the database is created");
    let mut connection = database.connect().expect("the connection opens");
    connection
        .batch_execute(
            "CREATE ROLE reader;
             CREATE SCHEMA app;
             GRANT USAGE ON SCHEMA app TO reader;
             CREATE TABLE app.notes (id serial PRIMARY KEY);
             CREATE TABLE app.seen (id serial PRIMARY KEY);
             GRANT SELECT ON app.seen TO reader;
             CREATE SEQUENCE app.alone;
             CREATE TABLE app.identified (id integer GENERATED ALWAYS AS IDENTITY);
             CREATE TABLE app.usable (id serial);
             GRANT USAGE ON SEQUENCE app.usable_id_seq TO reader;
             CREATE TABLE app.columned (id serial, other integer);
             GRANT SELECT (other) ON app.columned TO reader;
             CREATE VIEW app.shown AS SELECT 1 AS id;
             CREATE SEQUENCE app.view_seq OWNED BY app.shown.id;
             SET ROLE reader;",
        )
        .expect("the fixture applies");
    let mut shared = PgSharedObjects::default();
    let mut read = || {
        PgDieselDatabaseBuilder::default()
            .connection(&mut connection)
            .catalog(database.name())
            .schema("app")
            .read_shared(&mut shared)
            .expect("the catalog loads")
    };
    let expected = |notes: &str| {
        [
            ("alone", "none"),
            ("columned_id_seq", "hidden app.columned.id"),
            ("identified_id_seq", "hidden app.identified.id"),
            ("notes_id_seq", notes),
            ("seen_id_seq", "column seen.id"),
            ("usable_id_seq", "hidden app.usable.id"),
            ("view_seq", "view shown 0"),
        ]
        .map(|(sequence, owner)| (sequence.to_owned(), owner.to_owned()))
    };
    assert_eq!(owners(&read()), expected("hidden app.notes.id"));

    // A later read beside the first follows the privilege as it changes.
    database
        .apply("GRANT SELECT ON app.notes TO reader")
        .expect("the grant applies");
    assert_eq!(owners(&read()), expected("column notes.id"));
    database
        .apply("REVOKE SELECT ON app.notes FROM reader")
        .expect("the revoke applies");
    assert_eq!(owners(&read()), expected("hidden app.notes.id"));
}
