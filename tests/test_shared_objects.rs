//! Databases read one after the other, which hold the objects no statement
//! changed between the reads once.

#![cfg(feature = "postgres-18")]

use std::ptr;

use diesel::{Connection, PgConnection, connection::SimpleConnection};
use pg_diesel::{
    PgDieselDatabase,
    database::{PgCatalogRows, PgDieselDatabaseBuilder, PgSharedObjects},
    model_metadata::PgTable,
};
use sql_traits::traits::{DatabaseLike, FunctionLike, PolicyLike, TableLike};
use sqlparser::ast::Expr;
use testcontainers::{
    ContainerAsync, GenericImage, ImageExt,
    core::{IntoContainerPort, WaitFor},
    runners::AsyncRunner,
};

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

/// A `PostgreSQL` server of its own and a connection to it.
async fn server() -> (ContainerAsync<GenericImage>, PgConnection) {
    let container = GenericImage::new("postgres", "18.7")
        .with_exposed_port(5432.tcp())
        .with_wait_for(WaitFor::message_on_stderr(
            "database system is ready to accept connections",
        ))
        .with_env_var("POSTGRES_PASSWORD", "password")
        .start()
        .await
        .expect("PostgreSQL starts");
    let port = container
        .get_host_port_ipv4(5432)
        .await
        .expect("published port");
    let connection = PgConnection::establish(&format!(
        "postgres://postgres:password@localhost:{port}/postgres"
    ))
    .expect("connection");
    (container, connection)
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
