//! Types and collations written in statement text, resolved against a
//! catalog read from `PostgreSQL`.

#![cfg(feature = "postgres-18")]

#[path = "test_utils/plain_server.rs"]
mod plain_server;

use std::borrow::Cow;

use diesel::{PgConnection, connection::SimpleConnection};
use pg_diesel::{PgDieselDatabase, database::PgDieselDatabaseBuilder};
use plain_server::server;
use sql_traits::{
    structs::TargetName,
    traits::{ColumnCollation, DataTypeLike, DatabaseLike, NamedColumnCollation, TypeModifier},
};
use sqlparser::{
    ast::{DataType, ObjectName},
    dialect::PostgreSqlDialect,
    parser::Parser,
};

/// The node `PostgreSQL` statement text writes as `sql`.
fn written(sql: &str) -> DataType {
    Parser::new(&PostgreSqlDialect {})
        .try_with_sql(sql)
        .and_then(|mut parser| parser.parse_data_type())
        .expect("a PostgreSQL type")
}

/// The name `PostgreSQL` statement text writes as `sql`.
fn written_name(sql: &str) -> ObjectName {
    Parser::new(&PostgreSqlDialect {})
        .try_with_sql(sql)
        .and_then(|mut parser| parser.parse_object_name(false))
        .expect("a PostgreSQL name")
}

#[tokio::test]
async fn written_types_resolve_along_the_given_search_path() {
    let (_container, mut connection) = server().await;
    connection
        .batch_execute(
            "CREATE SCHEMA app;
             CREATE DOMAIN app.score AS numeric(5, 2);
             CREATE TYPE app.mood AS ENUM ('sad', 'happy');
             CREATE DOMAIN app.text AS varchar(3);
             CREATE SCHEMA other;
             CREATE TYPE other.pair AS (left_value integer);",
        )
        .expect("fixture");
    let database: PgDieselDatabase = PgDieselDatabaseBuilder::default()
        .connection(&mut connection)
        .catalog("postgres")
        .schema("app")
        .tables(std::iter::empty::<(&str, &str)>())
        .try_into()
        .expect("catalog");
    let app = [("app", false)];
    let resolve = |sql: &str, path: &[(&str, bool)]| {
        let node = written(sql);
        let answer = database.written_data_type(&node, path);
        assert!(matches!(answer, Cow::Owned(_)), "{sql}");
        answer.into_owned()
    };

    let numeric = resolve("numeric(5, 2)", &app);
    assert_eq!(numeric.name(&database), "numeric");
    assert_eq!(numeric.numeric_precision(&database), Some(5));
    assert_eq!(numeric.numeric_scale(&database), Some(2));
    assert_eq!(
        numeric.typmod(&database),
        Some(TypeModifier::Modified(327_686))
    );

    let array = resolve("varchar(10)[][]", &app);
    assert_eq!(array.array_dimensions(&database).map(u32::from), Some(2));
    let element = array.array_element(&database).expect("an element");
    assert_eq!(element.name(&database), "character varying");
    assert_eq!(element.max_character_length(&database), Some(10));
    assert_eq!(array.typmod(&database), Some(TypeModifier::Modified(14)));

    let character = resolve("char", &app);
    assert_eq!(character.max_character_length(&database), Some(1));

    let score = resolve("app.score", &[("public", false)]);
    assert_eq!(score.name(&database), "app.score");
    assert_eq!(score.typmod(&database), Some(TypeModifier::Unmodified));
    let base = score.base_type(&database).expect("a domain");
    assert_eq!(base.numeric_precision(&database), Some(5));

    let mood = resolve("mood", &app);
    let labels: Vec<_> = mood
        .enumeration(&database)
        .expect("an enum")
        .into_members()
        .map(|member| member.label().to_owned())
        .collect();
    assert_eq!(labels, ["sad", "happy"]);

    // `pg_catalog` comes first unless the path lists it.
    let catalog_text = resolve("text", &app);
    assert_eq!(catalog_text.name(&database), "text");
    assert!(catalog_text.base_type(&database).is_none());
    let shadowing = resolve("text", &[("app", false), ("pg_catalog", false)]);
    let base = shadowing.base_type(&database).expect("app.text");
    assert_eq!(base.max_character_length(&database), Some(3));

    let unreached = resolve("mood", &[("public", false)]);
    assert_eq!(unreached.name(&database), "mood");
    assert!(unreached.enumeration(&database).is_none());
    assert_eq!(unreached.typmod(&database), None);

    let extension = resolve("geography(POINT, 4326)", &app);
    assert_eq!(extension.name(&database), "geography(POINT, 4326)");
    assert_eq!(extension.typmod(&database), None);

    let modified_enum = resolve("app.mood(3)", &app);
    assert!(modified_enum.enumeration(&database).is_some());
    assert_eq!(modified_enum.typmod(&database), None);

    let modified_array = resolve("app.mood(3)[]", &app);
    assert_eq!(modified_array.typmod(&database), None);
    let element = modified_array.array_element(&database).expect("an element");
    assert!(element.enumeration(&database).is_some());
    assert_eq!(element.typmod(&database), None);

    // A composite outside the schemas a table selection reads has its fields.
    let outside = resolve("other.pair", &app);
    assert_eq!(outside.name(&database), "other.pair");
    assert_eq!(
        outside.structured_fields(&database).map(Iterator::count),
        Some(1)
    );

    let catalog_qualified = resolve("postgres.app.score", &app);
    assert_eq!(catalog_qualified.name(&database), "postgres.app.score");
    assert!(catalog_qualified.base_type(&database).is_none());
}

#[tokio::test]
async fn written_collations_resolve_along_the_search_path() {
    let (_container, mut connection) = server().await;
    connection
        .batch_execute(
            "CREATE SCHEMA app;
             CREATE COLLATION app.ci (provider = icu, locale = 'und-u-ks-level2', deterministic = false);
             CREATE COLLATION app.\"POSIX\" (provider = icu, locale = 'und-u-ks-level2', deterministic = false);
             SET search_path = app, public;",
        )
        .expect("fixture");
    let build = |connection: &mut PgConnection| -> PgDieselDatabase {
        PgDieselDatabaseBuilder::default()
            .connection(connection)
            .catalog("postgres")
            .schema("app")
            .tables(std::iter::empty::<(&str, &str)>())
            .try_into()
            .expect("catalog")
    };
    let resolved = |written: TargetName<'static>,
                    deterministic: bool,
                    schema: &'static str,
                    name: &'static str| {
        ColumnCollation::Named(
            NamedColumnCollation::new(written)
                .with_postgres_deterministic(Some(deterministic))
                .with_postgres_resolution(Some(
                    TargetName::new(name, true).with_schema(schema, true),
                )),
        )
    };
    let unresolved =
        |written: TargetName<'static>| ColumnCollation::Named(NamedColumnCollation::new(written));

    let database = build(&mut connection);
    let named = |sql: &str| database.collation_named(&written_name(sql)).into_owned();

    // `pg_catalog` comes first unless the path lists it.
    assert_eq!(
        named("\"POSIX\""),
        resolved(TargetName::new("POSIX", true), true, "pg_catalog", "POSIX")
    );
    assert_eq!(
        named("\"C\""),
        resolved(TargetName::new("C", true), true, "pg_catalog", "C")
    );
    assert_eq!(
        named("CI"),
        resolved(TargetName::new("CI", false), false, "app", "ci")
    );
    assert_eq!(
        named("app.ci"),
        resolved(
            TargetName::new("ci", false).with_schema("app", false),
            false,
            "app",
            "ci"
        )
    );
    assert_eq!(
        named("app.\"POSIX\""),
        resolved(
            TargetName::new("POSIX", true).with_schema("app", false),
            false,
            "app",
            "POSIX"
        )
    );
    assert_eq!(named("\"CI\""), unresolved(TargetName::new("CI", true)));
    assert_eq!(
        named("public.ci"),
        unresolved(TargetName::new("ci", false).with_schema("public", false))
    );
    assert_eq!(
        named("\"default\""),
        ColumnCollation::Named(
            NamedColumnCollation::new(TargetName::new("default", true))
                .with_postgres_deterministic(Some(true))
        )
    );

    connection
        .batch_execute("SET search_path = app, pg_catalog;")
        .expect("search path");
    let listed = build(&mut connection);
    assert_eq!(
        listed
            .collation_named(&written_name("\"POSIX\""))
            .into_owned(),
        resolved(TargetName::new("POSIX", true), false, "app", "POSIX")
    );
}
