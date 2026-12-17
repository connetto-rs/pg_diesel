//! Stored expression catalog selections.

#![cfg(feature = "postgres-18")]

use diesel::{Connection, PgConnection, connection::SimpleConnection};
use pg_diesel::{
    PgDieselDatabase,
    database::{PgDatabaseBuildError, PgDieselDatabaseBuilder},
    model_metadata::CheckDefinitionError,
    models::TableMetadataError,
};
use sql_traits::{
    structs::{IdentifierCase, TargetName},
    traits::{CheckConstraintLike, ColumnLike, DatabaseLike, DomainLike, TableLike},
};
use testcontainers::{
    GenericImage, ImageExt,
    core::{IntoContainerPort, WaitFor},
    runners::AsyncRunner,
};

/// A check `pg_get_expr` prints in a form `sqlparser` does not read fails the
/// load with the constraint and its printed expression.
#[tokio::test]
async fn unreadable_check_fails_the_load() {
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
    let mut connection = PgConnection::establish(&format!(
        "postgres://postgres:password@localhost:{port}/postgres"
    ))
    .expect("connection");
    connection
        .batch_execute(
            "CREATE TABLE documents (body xml CONSTRAINT whole CHECK (body IS DOCUMENT));",
        )
        .expect("fixture");
    let loaded: Result<PgDieselDatabase, _> = PgDieselDatabaseBuilder::default()
        .connection(&mut connection)
        .catalog("postgres")
        .schema("public")
        .try_into();
    let Err(error) = loaded else {
        panic!("the unreadable check fails the load");
    };
    let PgDatabaseBuildError::TableMetadata(TableMetadataError::CheckDefinition(
        CheckDefinitionError::UnparsableExpression {
            schema,
            table,
            constraint,
            expression,
            ..
        },
    )) = &error
    else {
        panic!("the load fails on the check constraint, not {error}");
    };
    assert_eq!(
        (
            schema.as_str(),
            table.as_str(),
            constraint.as_str(),
            expression.as_str()
        ),
        ("public", "documents", "whole", "(body IS DOCUMENT)")
    );
}

#[tokio::test]
async fn stored_checks_defaults_and_generated_columns_have_bindings() {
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
    let mut connection = PgConnection::establish(&format!(
        "postgres://postgres:password@localhost:{port}/postgres"
    ))
    .expect("connection");
    connection.batch_execute(
        "CREATE DOMAIN positive AS integer CHECK (VALUE > 0);
         CREATE TABLE bound_values (
             value integer CHECK (value > 0) CHECK (value < 0),
             generated integer GENERATED ALWAYS AS (abs(value)) STORED,
             defaulted integer DEFAULT abs(-1)
         );
         CREATE FUNCTION fails(value integer) RETURNS integer LANGUAGE sql IMMUTABLE STRICT RETURN value / 0;
         CREATE FUNCTION ratio(numerator integer, denominator integer DEFAULT 0) RETURNS integer LANGUAGE sql IMMUTABLE STRICT RETURN numerator / denominator;
         CREATE TABLE named_binding (value integer NOT NULL CHECK (ratio(denominator => 0, numerator => value) = 1));
         CREATE TYPE marker AS ENUM ('one');
         CREATE FUNCTION marker_integer(value marker) RETURNS integer LANGUAGE sql IMMUTABLE STRICT RETURN 1 / 0;
         CREATE CAST (marker AS integer) WITH FUNCTION marker_integer(marker) AS ASSIGNMENT;
         CREATE TABLE function_binding (value integer NOT NULL CHECK (fails(value) = 1));
         CREATE TABLE cast_binding (value marker NOT NULL CHECK (value::integer = 1));
         CREATE TABLE membership_binding (value integer CHECK (value = ANY(ARRAY[1, 2])) CHECK (value > 3));
         CREATE TABLE root_bindings (value marker, generated integer GENERATED ALWAYS AS (value) STORED, defaulted integer DEFAULT 'one'::marker);
         CREATE TABLE root_types (value integer, precise numeric(8,2) GENERATED ALWAYS AS (value) STORED, bounded positive GENERATED ALWAYS AS (value) STORED);
         CREATE FUNCTION marker_boolean(value marker) RETURNS boolean LANGUAGE sql IMMUTABLE STRICT RETURN false;
         CREATE CAST (marker AS boolean) WITH FUNCTION marker_boolean(marker) AS IMPLICIT;
         CREATE TABLE root_check (value marker NOT NULL CHECK (value));
         CREATE DOMAIN checked_marker AS marker CHECK (VALUE) CHECK (VALUE IS NOT NULL);
         CREATE TABLE case_binding (value integer NOT NULL CHECK (value = 1), CHECK (CASE value WHEN 1 THEN false ELSE true END));
         DROP CAST (marker AS integer);
         DROP CAST (marker AS boolean);
         CREATE SCHEMA shadow;
         CREATE FUNCTION shadow.unequal(integer, integer) RETURNS boolean LANGUAGE sql IMMUTABLE STRICT RETURN false;
         CREATE OPERATOR shadow.= (LEFTARG = integer, RIGHTARG = integer, FUNCTION = shadow.unequal);
         SET search_path = shadow, pg_catalog, public;"
    ).expect("fixture");
    let database: PgDieselDatabase = PgDieselDatabaseBuilder::default()
        .connection(&mut connection)
        .catalog("postgres")
        .schema("public")
        .schema("shadow")
        .try_into()
        .expect("catalog");
    assert_stored_bindings(&database);
    assert_root_bindings(&database);
}

/// Checks stored operation identities against their evaluated behavior.
fn assert_stored_bindings(database: &PgDieselDatabase) {
    let table = database
        .table_by_target(
            TargetName::new("bound_values", false),
            IdentifierCase::AsWritten,
        )
        .expect("lookup")
        .expect("table");
    for constraint in table.check_constraints(database).expect("checks") {
        assert!(
            constraint
                .expression_bindings(database)
                .expect("check bindings")
                .is_some()
        );
        assert_eq!(
            constraint
                .truth_under_other_checks(database)
                .expect("stored comparison")
                .outcomes,
            sqlparser_expr_eval::Outcomes::NOT_TRUE,
        );
    }
    for name in ["generated", "defaulted"] {
        let column = table
            .column(name, database, IdentifierCase::AsWritten)
            .expect("lookup")
            .expect("column");
        assert!(
            column
                .expression_bindings(database)
                .expect("column bindings")
                .is_some()
        );
    }
    for name in ["function_binding", "cast_binding", "named_binding"] {
        let table = database
            .table_by_target(TargetName::new(name, false), IdentifierCase::AsWritten)
            .expect("lookup")
            .expect("table");
        let constraint = table
            .check_constraints(database)
            .expect("checks")
            .next()
            .expect("check");
        assert_eq!(
            constraint
                .truth_under(database, &[])
                .expect("bound call")
                .raising,
            sql_traits::prelude::Raising::Always,
            "{name}",
        );
    }
    let membership = database
        .table_by_target(
            TargetName::new("membership_binding", false),
            IdentifierCase::AsWritten,
        )
        .expect("lookup")
        .expect("table");
    let reference = sql_traits::structs::ParserDB::parse(
        &sqlparser::dialect::PostgreSqlDialect {},
        "CREATE TABLE membership_binding (value integer CHECK (value = ANY(ARRAY[1, 2])) CHECK (value > 3));",
    ).expect("reference catalog");
    let reference_table = reference
        .table_by_target(
            TargetName::new("membership_binding", false),
            IdentifierCase::AsWritten,
        )
        .expect("reference lookup")
        .expect("reference table");
    let actual = membership
        .check_constraints(database)
        .expect("checks")
        .map(|constraint| {
            constraint
                .truth_under_other_checks(database)
                .expect("bound membership")
        })
        .collect::<Vec<_>>();
    let expected = reference_table
        .check_constraints(&reference)
        .expect("reference checks")
        .map(|constraint| {
            constraint
                .truth_under_other_checks(&reference)
                .expect("reference membership")
        })
        .collect::<Vec<_>>();
    assert_eq!(actual, expected);
    assert_eq!(actual[0].outcomes, sqlparser_expr_eval::Outcomes::NOT_TRUE);
    for domain in database.domains() {
        assert!(
            domain
                .expression_bindings(database)
                .expect("domain bindings")
                .is_some()
        );
    }
}

/// Checks omitted root conversions and simple-case equality identities.
fn assert_root_bindings(database: &PgDieselDatabase) {
    for name in ["root_bindings", "root_types"] {
        let table = database
            .table_by_target(TargetName::new(name, false), IdentifierCase::AsWritten)
            .expect("lookup")
            .expect("table");
        for column in table.columns(database).expect("columns") {
            if let Some(expression) = column
                .generation_expression()
                .or_else(|| column.default_expression())
            {
                let bindings = column
                    .expression_bindings(database)
                    .expect("bindings")
                    .expect("stored bindings");
                let plan = bindings
                    .root_conversion(expression)
                    .expect("stored root conversion");
                assert!(!plan.steps.is_empty(), "{}", column.column_name());
                if column.column_name() == "precise" {
                    assert!(matches!(
                        plan.steps.last(),
                        Some(sqlparser_expr_eval::CoercionStep::LengthCoercion {
                            typmod: 524294,
                            ..
                        })
                    ));
                }
            }
        }
    }
    let table = database
        .table_by_target(
            TargetName::new("root_check", false),
            IdentifierCase::AsWritten,
        )
        .expect("lookup")
        .expect("table");
    let constraint = table
        .check_constraints(database)
        .expect("checks")
        .next()
        .expect("check");
    assert_eq!(
        constraint
            .truth_under(database, &[])
            .expect("root check")
            .outcomes,
        sqlparser_expr_eval::Outcomes::FALSE
    );
    let table = database
        .table_by_target(
            TargetName::new("case_binding", false),
            IdentifierCase::AsWritten,
        )
        .expect("lookup")
        .expect("table");
    let constraint = table
        .check_constraints(database)
        .expect("checks")
        .find(|constraint| constraint.expression().to_string().contains("CASE"))
        .expect("case check");
    assert_eq!(
        constraint
            .truth_under_other_checks(database)
            .expect("case comparison")
            .outcomes,
        sqlparser_expr_eval::Outcomes::FALSE
    );
}
