//! Catalog provenance follows object identity across renames and shadowing.

#![cfg(feature = "postgres-18")]

use diesel::{
    Connection, ExpressionMethods, PgConnection, QueryDsl, RunQueryDsl,
    connection::SimpleConnection,
};
use pg_diesel::{
    PgDieselDatabase,
    database::PgDieselDatabaseBuilder,
    schema::pg_catalog::pg_operator::pg_operator,
    sql_traits::traits::{CastLike, CatalogOrigin, DatabaseLike, FunctionLike, OperatorLike},
};
use testcontainers::{
    GenericImage, ImageExt,
    core::{IntoContainerPort, WaitFor},
    runners::AsyncRunner,
};

#[tokio::test]
async fn catalog_identity_survives_renaming_and_rejects_builtin_names() {
    let container = GenericImage::new("postgres", "18.7")
        .with_exposed_port(5432.tcp())
        .with_wait_for(WaitFor::message_on_stderr(
            "database system is ready to accept connections",
        ))
        .with_env_var("POSTGRES_PASSWORD", "password")
        .with_env_var("POSTGRES_DB", "catalog_origin")
        .start()
        .await
        .expect("the database starts");
    let port = container
        .get_host_port_ipv4(5432)
        .await
        .expect("the port is published");
    let host = container.get_host().await.expect("the host is available");
    let mut connection = PgConnection::establish(&format!(
        "postgres://postgres:password@{host}:{port}/catalog_origin"
    ))
    .expect("the connection opens");
    connection.batch_execute("
        CREATE SCHEMA app;
        CREATE FUNCTION app.lower(text) RETURNS text LANGUAGE sql AS 'SELECT $1';
        CREATE FUNCTION pg_catalog.lower(integer) RETURNS integer LANGUAGE sql AS 'SELECT $1';
        CREATE FUNCTION app.add(integer, integer) RETURNS integer LANGUAGE sql AS 'SELECT $1';
        CREATE OPERATOR app.+ (LEFTARG = integer, RIGHTARG = integer, FUNCTION = app.add);
        CREATE FUNCTION app.add_boolean(boolean, boolean) RETURNS boolean LANGUAGE sql AS 'SELECT $1';
        CREATE OPERATOR pg_catalog.+ (LEFTARG = boolean, RIGHTARG = boolean, FUNCTION = app.add_boolean);
        CREATE FUNCTION app.to_point(boolean) RETURNS point LANGUAGE sql AS 'SELECT point(0, 0)';
        CREATE CAST (boolean AS point) WITH FUNCTION app.to_point(boolean);
        CREATE TYPE app.int4 AS ENUM ('one');
        CREATE CAST (app.int4 AS text) WITH INOUT;
        ALTER FUNCTION pg_catalog.abs(integer) RENAME TO renamed_abs;
    ").expect("the fixture applies");
    assert_eq!(
        diesel::update(pg_operator::table.filter(pg_operator::oid.eq(551_u32)))
            .set(pg_operator::oprname.eq("#+#"))
            .execute(&mut connection)
            .expect("the isolated catalog operator is renamed"),
        1,
    );
    let database: PgDieselDatabase = PgDieselDatabaseBuilder::default()
        .connection(&mut connection)
        .catalog("catalog_origin")
        .schema("app")
        .try_into()
        .expect("the catalog loads");
    assert_catalog_origins(&database);

    connection
        .batch_execute(
            "ALTER OPERATOR pg_catalog.#+# (integer, integer) SET SCHEMA app;
             ALTER FUNCTION pg_catalog.renamed_abs(integer) SET SCHEMA app;",
        )
        .expect("the builtins move out of the catalog namespace");
    let relocated: PgDieselDatabase = PgDieselDatabaseBuilder::default()
        .connection(&mut connection)
        .catalog("catalog_origin")
        .schema("app")
        .try_into()
        .expect("the relocated catalog loads");
    let operator = relocated
        .operators()
        .expect("operators are loaded")
        .find(|operator| operator.oid() == 551)
        .expect("integer addition is loaded");
    assert_eq!(operator.origin(&relocated), CatalogOrigin::Builtin);
    assert_eq!(operator.builtin_name(), Some("+"));
    let function = relocated
        .functions()
        .find(|function| function.name() == "renamed_abs")
        .expect("the relocated function is loaded");
    assert_eq!(function.origin(&relocated), CatalogOrigin::Builtin);
}

#[cfg(feature = "test-support")]
#[test]
fn initdb_functions_outside_pg_catalog_are_builtin() {
    let pool = pg_diesel::test_support::Pool::from_env(env!("CARGO_TARGET_TMPDIR"))
        .expect("the pool configuration is valid");
    let lease = pool.lease().expect("a cluster is leased");
    let database = lease.create_database().expect("the database is created");
    database
        .apply("CREATE TABLE marker (id integer);")
        .expect("the fixture applies");
    let read = database.read(["public"]).expect("the catalog loads");
    let information_schema: Vec<_> = read
        .functions()
        .filter(|function| function.target_name().schema() == Some("information_schema"))
        .collect();
    assert!(
        information_schema
            .iter()
            .any(|function| function.name() == "_pg_expandarray"),
        "the initdb information_schema functions are loaded"
    );
    for function in information_schema {
        assert_eq!(
            function.origin(&read),
            CatalogOrigin::Builtin,
            "information_schema.{}",
            function.name()
        );
    }
}

/// Checks original catalog identities and declared lookalikes.
fn assert_catalog_origins(database: &PgDieselDatabase) {
    let renamed = database
        .operators()
        .expect("operators are loaded")
        .find(|operator| operator.oid() == 551)
        .expect("integer addition is loaded");
    assert_eq!(renamed.target_name().name(), "#+#");
    assert_eq!(renamed.origin(database), CatalogOrigin::Builtin);
    assert_eq!(renamed.builtin_name(), Some("+"));
    assert_eq!(
        renamed
            .implementation(database)
            .expect("addition has a function")
            .origin(database),
        CatalogOrigin::Builtin
    );

    for operator in database.operators().expect("operators are loaded") {
        if operator.oid() >= 16384 {
            assert_eq!(operator.origin(database), CatalogOrigin::Declared);
            assert_eq!(operator.builtin_name(), None);
            assert_eq!(
                operator
                    .implementation(database)
                    .expect("the declared operator has a function")
                    .origin(database),
                CatalogOrigin::Declared
            );
        } else {
            assert_eq!(operator.origin(database), CatalogOrigin::Builtin);
            assert!(
                operator.builtin_name().is_some(),
                "missing operator {}",
                operator.oid()
            );
        }
    }
    let mut shadowing_functions = 0;
    let mut renamed_functions = 0;
    for function in database.functions() {
        if function.name() == "lower" && function.oid() >= 16384 {
            assert_eq!(function.origin(database), CatalogOrigin::Declared);
            shadowing_functions += 1;
        }
        if function.name() == "renamed_abs" {
            assert_eq!(function.origin(database), CatalogOrigin::Builtin);
            renamed_functions += 1;
        }
    }
    assert_eq!(shadowing_functions, 2);
    assert_eq!(renamed_functions, 1);

    let mut declared_casts = 0;
    let mut builtin_casts = 0;
    for cast in database.casts().expect("casts are loaded") {
        if cast.oid() >= 16384 {
            assert_eq!(cast.origin(database), CatalogOrigin::Declared);
            declared_casts += 1;
        } else {
            assert_eq!(cast.origin(database), CatalogOrigin::Builtin);
            builtin_casts += 1;
        }
    }
    assert_eq!(declared_casts, 2);
    assert!(builtin_casts > 0);
}
