//! Databases read one after the other, which hold the objects no statement
//! changed between the reads once.

#![cfg(feature = "postgres-18")]

#[path = "test_utils/plain_server.rs"]
mod plain_server;

use std::{
    ptr,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use diesel::{
    Connection, PgConnection,
    connection::{InstrumentationEvent, SimpleConnection},
};
use pg_diesel::{
    PgDieselDatabase,
    database::{PgCatalogRows, PgDieselDatabaseBuilder, PgDieselProfile, PgSharedObjects},
    model_metadata::PgTable,
};
use plain_server::server;
use sql_traits::{
    structs::{SchemaProfile, generic_db::OwnedObject},
    traits::{DatabaseLike, FunctionLike, PolicyLike, TableLike},
};
use sqlparser::ast::Expr;

/// The catalog rows of the `app` schema.
fn rows(connection: &mut PgConnection) -> PgCatalogRows {
    PgDieselDatabaseBuilder::default()
        .connection(connection)
        .catalog("postgres")
        .schemas(["app"])
        .fetch()
        .expect("the catalog is read")
}

/// The table `name` of `database`.
fn table<'database>(database: &'database PgDieselDatabase, name: &str) -> &'database PgTable {
    database
        .tables()
        .find(|table| table.table_name() == name)
        .expect("the table is read")
}

/// The names of the columns `database` reads of the table `name`.
fn columns(database: &PgDieselDatabase, name: &str) -> Vec<String> {
    database
        .table_metadata(table(database, name))
        .expect("the table carries metadata")
        .column_arcs()
        .map(|column| column.column_name().to_owned())
        .collect()
}

/// The `USING` tree of the policy `name` of `database`.
fn using<'database>(database: &'database PgDieselDatabase, name: &str) -> &'database Expr {
    database
        .policies()
        .find(|policy| policy.name() == name)
        .expect("the policy is read")
        .using_expression(database)
        .expect("the policy is in the database")
        .expect("the policy has a USING clause")
}

#[tokio::test]
async fn policies_of_one_text_hold_one_tree() {
    let (_container, mut connection) = server().await;
    connection
        .batch_execute(
            "CREATE SCHEMA app;
             CREATE TABLE app.one (amount int);
             CREATE TABLE app.two (amount int);
             CREATE POLICY first ON app.one USING (amount > 1) WITH CHECK (amount > 1);
             CREATE POLICY second ON app.two USING (amount > 1);
             CREATE POLICY rewritten ON app.two USING (amount > 1);",
        )
        .expect("the schema is created");

    let mut shared = PgSharedObjects::default();
    let before = rows(&mut connection)
        .assemble(&mut shared)
        .expect("the first read assembles");
    let tree = using(&before, "first");
    assert_eq!(tree.to_string(), "(amount > 1)");
    assert!(ptr::eq(tree, using(&before, "second")));
    let check = before
        .policies()
        .find(|policy| policy.name() == "first")
        .expect("the policy is read")
        .check_expression(&before)
        .expect("the policy is in the database")
        .expect("the policy has a WITH CHECK clause");
    assert!(ptr::eq(tree, check));

    connection
        .batch_execute(
            "ALTER POLICY first ON app.one TO pg_monitor;
             ALTER POLICY rewritten ON app.two USING (amount > 2);",
        )
        .expect("the policies change");
    let after = rows(&mut connection)
        .assemble(&mut shared)
        .expect("the second read assembles");
    // `first` applies to another role now, yet its text is the one read before.
    assert!(ptr::eq(tree, using(&after, "first")));
    assert!(ptr::eq(tree, using(&after, "second")));
    assert_eq!(using(&after, "rewritten").to_string(), "(amount > 2)");
    assert_eq!(using(&before, "rewritten").to_string(), "(amount > 1)");
}

#[tokio::test]
async fn consecutive_reads_hold_unchanged_objects_once() {
    let (_container, mut connection) = server().await;
    connection
        .batch_execute(
            "CREATE SCHEMA app;
             CREATE TABLE app.kept (id int PRIMARY KEY, amount int DEFAULT 1 CHECK (amount > 0));
             CREATE POLICY readers ON app.kept USING (amount > 1);
             CREATE TABLE app.altered (id int);
             CREATE FUNCTION app.one() RETURNS int LANGUAGE sql AS 'SELECT 1';",
        )
        .expect("the schema is created");

    let mut shared = PgSharedObjects::default();
    let first = rows(&mut connection)
        .assemble(&mut shared)
        .expect("the first read assembles");
    connection
        .batch_execute(
            "CREATE TABLE app.added (id int);
             ALTER TABLE app.altered ADD COLUMN note text;",
        )
        .expect("the schema changes");
    let second = rows(&mut connection)
        .assemble(&mut shared)
        .expect("the second read assembles");

    assert!(ptr::eq(table(&first, "kept"), table(&second, "kept")));
    let [held, read] = [&first, &second].map(|database| {
        database
            .table_metadata(table(database, "kept"))
            .expect("the table carries metadata")
    });
    assert!(ptr::eq(held, read));
    assert!(ptr::eq(
        first.policies().next().expect("the policy is read"),
        second.policies().next().expect("the policy is read"),
    ));
    let [held, read] = [&first, &second].map(|database| {
        database
            .functions()
            .find(|function| function.name() == "one")
            .expect("the function is read")
    });
    assert!(ptr::eq(held, read));

    assert_eq!(columns(&first, "altered"), ["id"]);
    assert_eq!(columns(&second, "altered"), ["id", "note"]);
    assert_eq!(first.tables().count(), 2);
    assert_eq!(second.tables().count(), 3);

    let alone = PgDieselDatabase::try_from(rows(&mut connection)).expect("the rows assemble alone");
    assert_eq!(table(&alone, "kept"), table(&second, "kept"));
    assert!(!ptr::eq(table(&alone, "kept"), table(&second, "kept")));
}

/// The catalog rows of the `app` schema, those of the built-in objects taken
/// from `shared` where it still holds them.
fn shared_rows(connection: &mut PgConnection, shared: &mut PgSharedObjects) -> PgCatalogRows {
    PgDieselDatabaseBuilder::default()
        .connection(connection)
        .catalog("postgres")
        .schemas(["app"])
        .fetch_shared(shared)
        .expect("the catalog is read")
}

/// Sorts every list of rows in `value`, which the server returns in no order
/// unless its query asks for one.
#[cfg(feature = "serde")]
fn sort_rows(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(fields) => fields.values_mut().for_each(sort_rows),
        serde_json::Value::Array(rows)
            if rows.iter().all(|row| row.is_array() || row.is_object()) =>
        {
            rows.sort_by_cached_key(ToString::to_string);
        }
        _ => {}
    }
}

/// Each change alters a row of one built-in object, or how the server prints
/// one, and its rollback brings the former row back.
#[cfg(feature = "serde")]
#[tokio::test]
async fn a_read_sharing_builtin_rows_answers_as_a_whole_one() {
    let (_container, mut connection) = server().await;
    connection
        .batch_execute(
            "CREATE SCHEMA app;
             CREATE TYPE app.pair AS (low int, high int);
             CREATE FUNCTION app.abs(int) RETURNS int LANGUAGE sql AS 'SELECT $1';
             COMMENT ON FUNCTION app.abs(int) IS 'Not the built-in one';
             CREATE OPERATOR app.+ (LEFTARG = int, RIGHTARG = int, FUNCTION = int4pl);
             CREATE COLLATION app.plain FROM \"C\";
             CREATE TABLE app.amounts (amount money DEFAULT 1);",
        )
        .expect("the schema is created");
    connection
        .begin_test_transaction()
        .expect("the transaction begins");

    let mut shared = PgSharedObjects::default();
    let mut answers_alike = |connection: &mut PgConnection, state: &str| {
        let [mut shared, mut whole] = [shared_rows(connection, &mut shared), rows(connection)]
            .map(|rows| serde_json::to_value(rows).expect("the rows serialize"));
        sort_rows(&mut shared);
        sort_rows(&mut whole);
        for (kind, rows) in whole.as_object().expect("the rows are named") {
            assert!(shared[kind] == *rows, "{kind} differ {state}");
        }
    };
    answers_alike(&mut connection, "at first");
    answers_alike(&mut connection, "with nothing changed");
    for change in [
        "GRANT EXECUTE ON FUNCTION pg_catalog.pg_read_file(text) TO pg_monitor",
        "REVOKE EXECUTE ON FUNCTION pg_catalog.abs(int) FROM PUBLIC",
        "ALTER FUNCTION pg_catalog.abs(int) COST 7",
        "COMMENT ON FUNCTION pg_catalog.abs(int) IS 'Changed'",
        "UPDATE pg_catalog.pg_operator SET oprcanhash = NOT oprcanhash WHERE oid = 551",
        "UPDATE pg_catalog.pg_type SET typispreferred = NOT typispreferred WHERE typname = 'money'",
        "UPDATE pg_catalog.pg_attribute SET attndims = 3 \
         WHERE attrelid = 'pg_catalog.pg_proc'::regclass AND attname = 'proname'",
        "UPDATE pg_catalog.pg_collation SET collisdeterministic = false WHERE collname = 'C'",
        "CREATE TYPE pg_temp.money AS (amount int)",
        "DROP FUNCTION app.abs(int)",
    ] {
        connection
            .batch_execute(&format!("SAVEPOINT unchanged; {change};"))
            .expect("the change applies");
        answers_alike(&mut connection, &format!("after {change}"));
        connection
            .batch_execute("ROLLBACK TO SAVEPOINT unchanged; RELEASE SAVEPOINT unchanged;")
            .expect("the change is rolled back");
        answers_alike(&mut connection, &format!("after the rollback of {change}"));
    }
}

/// The built-in rows take queries of their own only when a read fetches
/// them.
#[tokio::test]
async fn builtin_rows_are_fetched_again_only_after_a_change() {
    let (_container, mut connection) = server().await;
    connection
        .batch_execute("CREATE SCHEMA app;")
        .expect("the schema is created");
    let queries = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&queries);
    connection.set_instrumentation(move |event: InstrumentationEvent<'_>| {
        if matches!(event, InstrumentationEvent::StartQuery { .. }) {
            counted.fetch_add(1, Ordering::Relaxed);
        }
    });

    let mut shared = PgSharedObjects::default();
    let mut read = |connection: &mut PgConnection| {
        queries.store(0, Ordering::Relaxed);
        shared_rows(connection, &mut shared);
        queries.load(Ordering::Relaxed)
    };
    let fetching = read(&mut connection);
    connection
        .batch_execute("CREATE TABLE app.added (id int);")
        .expect("the table is created");
    read(&mut connection);
    connection
        .batch_execute("DROP TABLE app.added;")
        .expect("the table is dropped");
    let holding = read(&mut connection);
    assert!(holding < fetching, "{holding} queries against {fetching}");
    connection
        .batch_execute("ALTER FUNCTION pg_catalog.abs(int) COST 7;")
        .expect("the built-in function changes");
    assert_eq!(read(&mut connection), fetching);
    assert_eq!(read(&mut connection), holding);
}

/// The kind and the name of an object beside the relation it answers.
fn owner(
    kind: &'static str,
    name: &str,
    object: OwnedObject<'_, PgDieselProfile>,
) -> (&'static str, String, String) {
    let (schema, relation) =
        PgDieselProfile::owner(object).expect("the object belongs to a relation");
    let schema = schema.expect("the relation lives in a schema");
    (kind, name.to_owned(), format!("{schema}.{relation}"))
}

/// The relation each owned object of `database` answers, by the kind and the
/// name of the object, in the order the database lists them.
fn owners(database: &PgDieselDatabase) -> Vec<(&'static str, String, String)> {
    let mut owners = Vec::new();
    for table in database.tables() {
        let metadata = database
            .table_metadata(table)
            .expect("the table carries metadata");
        owners.extend(
            metadata
                .column_arcs()
                .map(Arc::as_ref)
                .map(|column| owner("column", column.column_name(), OwnedObject::Column(column))),
        );
        owners.extend(metadata.index_arcs().map(Arc::as_ref).map(|index| {
            assert!(database.index_metadata(index).is_some());
            owner("index", index.name(), OwnedObject::Index(index))
        }));
        owners.extend(metadata.unique_index_arcs().map(Arc::as_ref).map(|index| {
            assert!(database.unique_index_metadata(index).is_some());
            owner(
                "unique index",
                index.name(),
                OwnedObject::UniqueIndex(index),
            )
        }));
        owners.extend(
            metadata
                .exclusion_index_arcs()
                .map(Arc::as_ref)
                .map(|index| {
                    assert!(database.exclusion_index_metadata(index).is_some());
                    owner(
                        "exclusion index",
                        index.name(),
                        OwnedObject::ExclusionIndex(index),
                    )
                }),
        );
        owners.extend(metadata.foreign_key_arcs().map(Arc::as_ref).map(|key| {
            assert!(database.foreign_key_metadata(key).is_some());
            owner(
                "foreign key",
                &key.model().constraint_name,
                OwnedObject::ForeignKey(key),
            )
        }));
        owners.extend(
            metadata
                .check_constraint_arcs()
                .map(Arc::as_ref)
                .map(|check| {
                    assert!(database.check_constraint_metadata(check).is_some());
                    owner("check", check.name(), OwnedObject::CheckConstraint(check))
                }),
        );
    }
    owners.extend(database.materialized_view_indexes().map(|index| {
        assert!(database.materialized_view_index_metadata(index).is_some());
        owner(
            "materialized view index",
            index.name(),
            OwnedObject::MaterializedViewIndex(index),
        )
    }));
    owners
}

/// A renamed relation takes its objects along, also those of an index whose
/// own row did not change.
#[tokio::test]
async fn owned_objects_answer_the_relation_they_belong_to() {
    let (_container, mut connection) = server().await;
    connection
        .batch_execute(
            "CREATE SCHEMA app;
             CREATE SCHEMA extra;
             CREATE TABLE app.docs (
                 id int CONSTRAINT docs_key PRIMARY KEY,
                 parent int CONSTRAINT docs_parent REFERENCES app.docs,
                 CONSTRAINT docs_check CHECK (id > 0),
                 CONSTRAINT docs_exclusion EXCLUDE USING btree (parent WITH =)
             );
             CREATE INDEX docs_probe ON app.docs (parent);
             CREATE MATERIALIZED VIEW app.z AS SELECT 1 AS n;
             CREATE MATERIALIZED VIEW extra.a AS SELECT 1 AS n;
             CREATE INDEX z_probe ON app.z (n);
             CREATE INDEX a_probe ON extra.a (n);
             GRANT SELECT ON app.docs TO pg_monitor;",
        )
        .expect("the schema is created");
    let mut shared = PgSharedObjects::default();
    let mut read = |connection: &mut PgConnection| {
        PgDieselDatabaseBuilder::default()
            .connection(connection)
            .catalog("postgres")
            .schemas(["app", "extra"])
            .fetch()
            .expect("the catalog is read")
            .assemble(&mut shared)
            .expect("the read assembles")
    };
    let expected = |table: &str, view: &str| {
        [
            ("column", "id", table),
            ("column", "parent", table),
            ("index", "docs_probe", table),
            ("unique index", "docs_key", table),
            ("exclusion index", "docs_exclusion", table),
            ("foreign key", "docs_parent", table),
            ("check", "docs_check", table),
            ("materialized view index", "z_probe", view),
            ("materialized view index", "a_probe", "extra.a"),
        ]
        .map(|(kind, name, relation)| (kind, name.to_owned(), relation.to_owned()))
    };
    let before = read(&mut connection);
    assert_eq!(owners(&before), expected("app.docs", "app.z"));
    // A grant belongs to no relation, so grants stay in the order granted.
    let grant = before.table_grants().next().expect("the grant is read");
    assert_eq!(PgDieselProfile::owner(OwnedObject::TableGrant(grant)), None);
    connection
        .batch_execute(
            "ALTER TABLE app.docs RENAME TO papers;
             ALTER MATERIALIZED VIEW app.z RENAME TO y;",
        )
        .expect("the relations are renamed");
    assert_eq!(
        owners(&read(&mut connection)),
        expected("app.papers", "app.y")
    );
}
