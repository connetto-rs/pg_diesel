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
    model_metadata::{PgFunction, PgIndexEntry, PgTable},
};
use plain_server::server;
use sql_traits::{
    structs::{FunctionBody, SchemaProfile, generic_db::OwnedObject},
    traits::{ColumnLike, DatabaseLike, FunctionLike, PolicyLike, TableLike, TriggerLike},
};
use sqlparser::ast::{CreateRuleAction, Expr, Query, Statement};

/// The catalog rows of the `app` schema.
fn rows(connection: &mut PgConnection) -> PgCatalogRows {
    PgDieselDatabaseBuilder::default()
        .connection(connection)
        .catalog("postgres")
        .schemas(["app"])
        .fetch()
        .expect("the catalog is read")
}

/// The database of the `app` schema, read beside the objects of the reads
/// before.
fn read_shared(connection: &mut PgConnection, shared: &mut PgSharedObjects) -> PgDieselDatabase {
    PgDieselDatabaseBuilder::default()
        .connection(connection)
        .catalog("postgres")
        .schemas(["app"])
        .read_shared(shared)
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
    let before = read_shared(&mut connection, &mut shared);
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
    let after = read_shared(&mut connection, &mut shared);
    // `first` applies to another role now, yet its text is the one read before.
    assert!(ptr::eq(tree, using(&after, "first")));
    assert!(ptr::eq(tree, using(&after, "second")));
    assert_eq!(using(&after, "rewritten").to_string(), "(amount > 2)");
    assert_eq!(using(&before, "rewritten").to_string(), "(amount > 1)");
}

/// The bound expression the function `name` of `database` returns.
fn returned<'database>(database: &'database PgDieselDatabase, name: &str) -> &'database Expr {
    match function(database, name).written_body() {
        Some(FunctionBody::Return(expression)) => expression,
        body => panic!("{name} returns no bound expression but {body:?}"),
    }
}

/// The function `name` of `database`.
fn function<'database>(database: &'database PgDieselDatabase, name: &str) -> &'database PgFunction {
    database
        .functions()
        .find(|function| function.name() == name)
        .expect("the function is read")
}

/// The first statement of the bound block of the function `name` of
/// `database`.
fn first_statement<'database>(
    database: &'database PgDieselDatabase,
    name: &str,
) -> &'database Statement {
    match function(database, name).written_body() {
        Some(FunctionBody::Atomic([statement, ..])) => statement,
        body => panic!("{name} holds no bound block but {body:?}"),
    }
}

/// The default of the only argument of the function `name` of `database`.
fn argument_default<'database>(
    database: &'database PgDieselDatabase,
    name: &str,
) -> &'database Expr {
    function(database, name)
        .argument_defaults()
        .flatten()
        .next()
        .expect("the argument has a default")
}

/// The `WHEN` condition of the trigger `name` of `database`.
fn condition<'database>(database: &'database PgDieselDatabase, name: &str) -> &'database Expr {
    database
        .triggers()
        .find(|trigger| trigger.name() == name)
        .expect("the trigger is read")
        .condition()
        .expect("the trigger has a condition")
}

/// The query defining the view or materialized view `name` of `database`.
fn query<'database>(database: &'database PgDieselDatabase, name: &str) -> &'database Query {
    database
        .views()
        .chain(database.materialized_views())
        .find(|view| view.name() == name)
        .expect("the view is read")
        .definition()
}

/// The action of the rule `name` of `database`.
fn action<'database>(
    database: &'database PgDieselDatabase,
    name: &str,
) -> &'database CreateRuleAction {
    database
        .rules()
        .find(|rule| rule.name() == name)
        .expect("the rule is read")
        .action()
}

/// The default and the first check of the domain `name` of `database`.
fn domain<'database>(database: &'database PgDieselDatabase, name: &str) -> [&'database Expr; 2] {
    let domain = database
        .domains()
        .find(|domain| domain.name() == name)
        .expect("the domain is read");
    [
        domain
            .default_expression()
            .expect("the domain has a default"),
        domain.checks()[0].expression(),
    ]
}

/// Every statement of the second batch changes an object without the text of
/// its expression or definition, but for those named `rewritten`.
#[tokio::test]
async fn a_changed_object_keeps_the_tree_of_its_unchanged_text() {
    let (_container, mut connection) = server().await;
    connection
        .batch_execute(
            "CREATE SCHEMA app;
             CREATE TABLE app.notes (body text);
             CREATE FUNCTION app.fires() RETURNS trigger LANGUAGE plpgsql
                 AS 'BEGIN RETURN new; END';
             CREATE TRIGGER kept AFTER INSERT ON app.notes FOR EACH ROW
                 WHEN (new.body <> 'a') EXECUTE FUNCTION app.fires();
             CREATE TRIGGER rewritten AFTER INSERT ON app.notes FOR EACH ROW
                 WHEN (new.body <> 'a') EXECUTE FUNCTION app.fires();
             CREATE FUNCTION app.kept(amount int DEFAULT 1 + 2) RETURNS int
                 LANGUAGE sql RETURN amount + 1;
             CREATE FUNCTION app.rewritten(amount int DEFAULT 1 + 2) RETURNS int
                 LANGUAGE sql RETURN amount + 1;
             CREATE FUNCTION app.block() RETURNS bigint LANGUAGE sql
                 BEGIN ATOMIC SELECT count(*) FROM app.notes; END;
             CREATE VIEW app.kept_view AS SELECT body FROM app.notes;
             CREATE VIEW app.rewritten_view AS SELECT body FROM app.notes;
             CREATE MATERIALIZED VIEW app.snapshot AS SELECT body FROM app.notes;
             CREATE RULE kept AS ON DELETE TO app.notes
                 DO INSTEAD UPDATE app.notes SET body = 'gone';
             CREATE DOMAIN app.kept AS int DEFAULT 1 + 2 CHECK (value > 0);
             CREATE DOMAIN app.rewritten AS int DEFAULT 1 + 2 CHECK (value > 0);",
        )
        .expect("the schema is created");
    let mut shared = PgSharedObjects::default();
    let mut read = |connection: &mut PgConnection| read_shared(connection, &mut shared);
    let before = read(&mut connection);

    connection
        .batch_execute(
            "ALTER TABLE app.notes DISABLE TRIGGER kept;
             CREATE OR REPLACE TRIGGER rewritten AFTER INSERT ON app.notes FOR EACH ROW
                 WHEN (new.body <> 'b') EXECUTE FUNCTION app.fires();
             ALTER FUNCTION app.kept(int) OWNER TO pg_monitor;
             ALTER FUNCTION app.block() OWNER TO pg_monitor;
             CREATE OR REPLACE FUNCTION app.rewritten(amount int DEFAULT 1 + 3) RETURNS int
                 LANGUAGE sql RETURN amount + 2;
             ALTER VIEW app.kept_view OWNER TO pg_monitor;
             CREATE OR REPLACE VIEW app.rewritten_view AS
                 SELECT body FROM app.notes WHERE body <> 'b';
             ALTER MATERIALIZED VIEW app.snapshot OWNER TO pg_monitor;
             DROP RULE kept ON app.notes;
             CREATE RULE kept AS ON DELETE TO app.notes
                 DO INSTEAD UPDATE app.notes SET body = 'gone';
             ALTER DOMAIN app.kept RENAME TO renamed;
             ALTER DOMAIN app.rewritten SET DEFAULT 1 + 3;",
        )
        .expect("the schema changes");
    let after = read(&mut connection);

    assert!(ptr::eq(
        condition(&before, "kept"),
        condition(&after, "kept")
    ));
    assert!(ptr::eq(returned(&before, "kept"), returned(&after, "kept")));
    assert!(ptr::eq(
        argument_default(&before, "kept"),
        argument_default(&after, "kept")
    ));
    assert!(ptr::eq(
        first_statement(&before, "block"),
        first_statement(&after, "block")
    ));
    assert!(ptr::eq(
        query(&before, "kept_view"),
        query(&after, "kept_view")
    ));
    assert!(ptr::eq(
        query(&before, "snapshot"),
        query(&after, "snapshot")
    ));
    assert!(ptr::eq(action(&before, "kept"), action(&after, "kept")));
    let [held, read_again] = [domain(&before, "kept"), domain(&after, "renamed")];
    assert!(ptr::eq(held[0], read_again[0]));
    assert!(ptr::eq(held[1], read_again[1]));

    let alone = PgDieselDatabase::try_from(rows(&mut connection)).expect("the rows assemble alone");
    for [held, read_again, alone] in [
        [&before, &after, &alone].map(|database| condition(database, "rewritten").to_string()),
        [&before, &after, &alone].map(|database| returned(database, "rewritten").to_string()),
        [&before, &after, &alone]
            .map(|database| argument_default(database, "rewritten").to_string()),
        [&before, &after, &alone].map(|database| query(database, "rewritten_view").to_string()),
        [&before, &after, &alone].map(|database| domain(database, "rewritten")[0].to_string()),
    ] {
        assert_ne!(held, read_again);
        assert_eq!(read_again, alone);
    }
}

/// The default or generation expression of the column `name` of `goods`.
fn column<'database>(database: &'database PgDieselDatabase, name: &str) -> &'database Expr {
    let column = table(database, "goods")
        .columns(database)
        .expect("the table is in the database")
        .find(|column| column.column_name() == name)
        .expect("the column is read");
    column
        .default_expression()
        .or(column.generation_expression())
        .expect("the column has an expression")
}

/// The expression of the check constraint `name` of `goods`.
fn check<'database>(database: &'database PgDieselDatabase, name: &str) -> &'database Expr {
    table(database, "goods")
        .check_constraints(database)
        .expect("the table is in the database")
        .find(|check| check.name() == name)
        .expect("the check is read")
        .expression()
}

/// The index `name` of `database`.
fn index<'database>(database: &'database PgDieselDatabase, name: &str) -> &'database PgIndexEntry {
    database
        .indexes()
        .find(|index| index.name() == name)
        .expect("the index is read")
}

/// The predicate of the index `name` of `database`.
fn predicate<'database>(database: &'database PgDieselDatabase, name: &str) -> &'database Expr {
    index(database, name)
        .predicate()
        .expect("the index is partial")
}

/// Every statement of the second batch changes a part of the table without
/// the text of its expression, but for those named `rewritten`.
#[tokio::test]
async fn a_changed_table_keeps_the_trees_of_its_unchanged_texts() {
    let (_container, mut connection) = server().await;
    connection
        .batch_execute(
            "CREATE SCHEMA app;
             CREATE TABLE app.goods (
                 id int NOT NULL,
                 price int DEFAULT 1 + 2,
                 rewritten int DEFAULT 1 + 2,
                 twice int GENERATED ALWAYS AS (price * 2) STORED,
                 CONSTRAINT kept CHECK (price > 0),
                 CONSTRAINT rewritten CHECK (price > 0));
             CREATE UNIQUE INDEX kept_key ON app.goods (id);
             CREATE INDEX kept_predicate ON app.goods (id) WHERE price > 5;
             CREATE INDEX rewritten ON app.goods ((price + 1)) WHERE price > 5;",
        )
        .expect("the schema is created");
    let mut shared = PgSharedObjects::default();
    let mut read = |connection: &mut PgConnection| read_shared(connection, &mut shared);
    let before = read(&mut connection);

    connection
        .batch_execute(
            "ALTER TABLE app.goods
                 ALTER COLUMN price SET NOT NULL,
                 ALTER COLUMN twice SET NOT NULL,
                 ALTER COLUMN rewritten SET DEFAULT 1 + 3;
             ALTER TABLE app.goods RENAME CONSTRAINT kept TO renamed;
             ALTER TABLE app.goods DROP CONSTRAINT rewritten,
                 ADD CONSTRAINT rewritten CHECK (price > 1);
             ALTER TABLE app.goods REPLICA IDENTITY USING INDEX kept_key;
             ALTER INDEX app.kept_predicate RENAME TO renamed;
             DROP INDEX app.rewritten;
             CREATE INDEX rewritten ON app.goods ((price + 2)) WHERE price > 6;",
        )
        .expect("the schema changes");
    let after = read(&mut connection);

    let parsed_again: Vec<&str> = [
        ("default", column(&before, "price"), column(&after, "price")),
        (
            "generation",
            column(&before, "twice"),
            column(&after, "twice"),
        ),
        ("check", check(&before, "kept"), check(&after, "renamed")),
        (
            "index key",
            index(&before, "kept_key").expression(),
            index(&after, "kept_key").expression(),
        ),
        (
            "index predicate",
            predicate(&before, "kept_predicate"),
            predicate(&after, "renamed"),
        ),
    ]
    .into_iter()
    .filter(|(_, held, read_again)| !ptr::eq(*held, *read_again))
    .map(|(text, ..)| text)
    .collect();
    assert_eq!(parsed_again, Vec::<&str>::new());

    let alone = PgDieselDatabase::try_from(rows(&mut connection)).expect("the rows assemble alone");
    for rewritten in [
        |database: &PgDieselDatabase| column(database, "rewritten").to_string(),
        |database: &PgDieselDatabase| check(database, "rewritten").to_string(),
        |database: &PgDieselDatabase| index(database, "rewritten").expression().to_string(),
        |database: &PgDieselDatabase| predicate(database, "rewritten").to_string(),
    ] {
        assert_ne!(rewritten(&before), rewritten(&after));
        assert_eq!(rewritten(&after), rewritten(&alone));
    }
}

/// A read under another path answers what it answers alone, and so does one
/// after a temporary relation takes the name a definition leaves bare.
#[tokio::test]
async fn a_read_under_another_path_answers_as_one_alone() {
    let (_container, mut connection) = server().await;
    connection
        .batch_execute(
            "CREATE SCHEMA app;
             CREATE TABLE app.notes (body text);
             CREATE VIEW app.titles AS SELECT body FROM app.notes;
             CREATE VIEW app.classes AS SELECT relname FROM pg_class;
             CREATE FUNCTION app.plus(int) RETURNS int LANGUAGE sql AS 'SELECT $1';
             CREATE FUNCTION app.bound(amount int DEFAULT app.plus(1)) RETURNS bigint
                 LANGUAGE sql BEGIN ATOMIC SELECT count(*) FROM app.notes; END;",
        )
        .expect("the schema is created");
    let mut shared = PgSharedObjects::default();
    for path in [
        "SET search_path = public",
        "SET search_path = app",
        "CREATE TEMPORARY TABLE pg_class (relname text)",
        "SET search_path = public",
    ] {
        connection.batch_execute(path).expect("the path changes");
        let held = read_shared(&mut connection, &mut shared);
        let alone =
            PgDieselDatabase::try_from(rows(&mut connection)).expect("the rows assemble alone");
        for name in ["titles", "classes"] {
            assert_eq!(
                query(&held, name),
                query(&alone, name),
                "{name} after {path}"
            );
        }
        assert_eq!(
            first_statement(&held, "bound"),
            first_statement(&alone, "bound"),
            "after {path}"
        );
        assert_eq!(
            argument_default(&held, "bound"),
            argument_default(&alone, "bound"),
            "after {path}"
        );
    }
}

/// The privileges `uuid_generate_v4` was installed with come from the server
/// again only once the extension, an owner or a role changed.
#[tokio::test]
async fn installed_privileges_are_fetched_again_only_after_a_change() {
    let (_container, mut connection) = server().await;
    connection
        .batch_execute(
            "CREATE SCHEMA app;
             CREATE ROLE keeper;
             CREATE EXTENSION \"uuid-ossp\" SCHEMA app;",
        )
        .expect("the extension is installed");
    let queries = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&queries);
    connection.set_instrumentation(move |event: InstrumentationEvent<'_>| {
        if let InstrumentationEvent::StartQuery { query, .. } = event
            && query.to_string().contains("acldefault('f'")
        {
            counted.fetch_add(1, Ordering::Relaxed);
        }
    });

    let mut shared = PgSharedObjects::default();
    for (change, fetches) in [
        ("SELECT 1", 1),
        (
            "CREATE FUNCTION app.own() RETURNS int LANGUAGE sql AS 'SELECT 1'",
            0,
        ),
        ("ALTER FUNCTION app.uuid_generate_v4() OWNER TO keeper", 1),
        ("ALTER ROLE keeper RENAME TO holder", 1),
        ("SELECT 1", 0),
        (
            "ALTER EXTENSION \"uuid-ossp\" DROP FUNCTION app.uuid_nil()",
            1,
        ),
        ("DROP EXTENSION \"uuid-ossp\"", 1),
        ("DROP FUNCTION app.uuid_nil()", 0),
        ("CREATE EXTENSION \"uuid-ossp\" SCHEMA app", 1),
        (
            "INSERT INTO pg_catalog.pg_init_privs \
             SELECT oid, 'pg_proc'::regclass, 0, 'e', '{holder=X/holder}' FROM pg_catalog.pg_proc \
             WHERE proname = 'uuid_generate_v4'",
            1,
        ),
    ] {
        connection
            .batch_execute(change)
            .expect("the change applies");
        queries.store(0, Ordering::Relaxed);
        let held = read_shared(&mut connection, &mut shared);
        assert_eq!(queries.load(Ordering::Relaxed), fetches, "after {change}");
        let alone =
            PgDieselDatabase::try_from(rows(&mut connection)).expect("the rows assemble alone");
        let [held, alone] = [&held, &alone].map(|database| {
            database
                .functions()
                .map(|function| {
                    let metadata = database
                        .function_metadata(function)
                        .expect("the function carries metadata");
                    (function.oid(), metadata.extension_grants().to_vec())
                })
                .collect::<Vec<_>>()
        });
        assert!(
            held == alone,
            "the installed privileges differ after {change}"
        );
    }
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
    let first = read_shared(&mut connection, &mut shared);
    connection
        .batch_execute(
            "CREATE TABLE app.added (id int);
             ALTER TABLE app.altered ADD COLUMN note text;",
        )
        .expect("the schema changes");
    let second = read_shared(&mut connection, &mut shared);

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

/// What `database` answers about each of its functions and tables, with
/// their metadata.
#[cfg(feature = "serde")]
fn answers(database: &PgDieselDatabase) -> Vec<String> {
    let mut answers: Vec<String> = database
        .functions()
        .map(|function| format!("{function:?} {:?}", database.function_metadata(function)))
        .chain(
            database
                .tables()
                .map(|table| format!("{table:?} {:?}", database.table_metadata(table))),
        )
        .collect();
    answers.sort_unstable();
    answers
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
        let held = answers(&read_shared(connection, &mut shared));
        let whole = answers(
            &PgDieselDatabase::try_from(rows(connection)).expect("the rows assemble alone"),
        );
        assert!(held == whole, "the reads differ {state}");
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

/// A read that failed and a read of selected tables leave nothing a later
/// read answers from.
#[cfg(feature = "serde")]
#[tokio::test]
async fn a_read_after_a_failed_or_a_selected_one_answers_as_a_whole_one() {
    let (_container, mut connection) = server().await;
    connection
        .batch_execute("CREATE SCHEMA app; CREATE TABLE app.first (id int);")
        .expect("the schema is created");
    let mut shared = PgSharedObjects::default();
    read_shared(&mut connection, &mut shared);

    let assert_alike =
        |connection: &mut PgConnection, shared: &mut PgSharedObjects, state: &str| {
            let held = answers(&read_shared(connection, shared));
            let whole = answers(
                &PgDieselDatabase::try_from(rows(connection)).expect("the rows assemble alone"),
            );
            assert!(held == whole, "the reads differ {state}");
        };
    // No schema to read.
    PgDieselDatabaseBuilder::default()
        .connection(&mut connection)
        .catalog("postgres")
        .read_shared(&mut shared)
        .expect_err("a read of no schema fails");
    connection
        .batch_execute("CREATE TABLE app.second (id int);")
        .expect("the table is created");
    assert_alike(&mut connection, &mut shared, "after a failed read");

    let selected = PgDieselDatabaseBuilder::default()
        .connection(&mut connection)
        .catalog("postgres")
        .schemas(["app"])
        .tables([("app", "first")])
        .read_shared(&mut shared)
        .expect("the selected table is read");
    let names: Vec<&str> = selected.tables().map(TableLike::table_name).collect();
    assert_eq!(names, ["first"]);
    assert_alike(&mut connection, &mut shared, "after a selected read");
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
        read_shared(connection, &mut shared);
        queries.load(Ordering::Relaxed)
    };
    // A schema changes what every object answers, so each read below but
    // the one after a change of a built-in object reads all the rows of
    // the other objects.
    let fetching = read(&mut connection);
    connection
        .batch_execute("CREATE SCHEMA added;")
        .expect("the schema is created");
    read(&mut connection);
    connection
        .batch_execute("DROP SCHEMA added;")
        .expect("the schema is dropped");
    let holding = read(&mut connection);
    assert!(holding < fetching, "{holding} queries against {fetching}");
    connection
        .batch_execute("ALTER FUNCTION pg_catalog.abs(int) COST 7;")
        .expect("the built-in function changes");
    // One query lists the changed functions and finds the built-in one.
    assert_eq!(read(&mut connection), fetching + 1);
    connection
        .batch_execute("CREATE SCHEMA added;")
        .expect("the schema is created");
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
            .read_shared(&mut shared)
            .expect("the catalog is read")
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

/// A read after a statement changing one table runs fewer queries than a
/// whole read of the same state.
#[tokio::test]
async fn a_read_after_a_table_change_runs_fewer_queries_than_a_whole_one() {
    let (_container, mut connection) = server().await;
    connection
        .batch_execute(
            "CREATE SCHEMA app;
             CREATE TABLE app.notes (id int PRIMARY KEY, body text);
             CREATE TABLE app.kept (id int);",
        )
        .expect("the schema is created");
    let queries = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&queries);
    connection.set_instrumentation(move |event: InstrumentationEvent<'_>| {
        if matches!(event, InstrumentationEvent::StartQuery { .. }) {
            counted.fetch_add(1, Ordering::Relaxed);
        }
    });
    let mut shared = PgSharedObjects::default();
    read_shared(&mut connection, &mut shared);
    connection
        .batch_execute("ALTER TABLE app.notes ADD COLUMN title text;")
        .expect("the table changes");
    queries.store(0, Ordering::Relaxed);
    let partial = read_shared(&mut connection, &mut shared);
    let partial_queries = queries.load(Ordering::Relaxed);
    queries.store(0, Ordering::Relaxed);
    let whole = PgDieselDatabase::try_from(rows(&mut connection)).expect("the rows assemble");
    let whole_queries = queries.load(Ordering::Relaxed);
    assert!(
        partial_queries < whole_queries,
        "{partial_queries} queries against {whole_queries}"
    );
    assert_eq!(columns(&partial, "notes"), columns(&whole, "notes"));
}
