//! Table-scoped catalog loading.

use pg_diesel::{
    database::{AclColumnGrant, AclTableGrant},
    model_metadata::PgRuleEntry,
    models::Table,
};

use pg_diesel::sql_traits::{
    errors::{LookupError, ObjectKind},
    structs::{Deployment, SessionSetting, SettingValue},
    traits::{
        ColumnLike, DataTypeLike, ForeignKeyLike, FunctionLike, SchemaLike, SequenceLike,
        SequenceOwner, TableLike, UserDefinedTypeLike, ViewLike,
    },
};
use pg_diesel::sqlparser::{ast::DataType, dialect::PostgreSqlDialect, parser::Parser};

use super::{
    AlreadyStored, BTreeSet, COMPILED_MAJORS, DatabaseLike, Facts, PgConnection, PgDieselDatabase,
    PgDieselDatabaseBuilder, SUPERUSER, Scope, SimpleConnection, describe, establish_connection,
    reference_docker,
};

/// Loads the selected tables within both fixture schemas.
fn load(connection: &mut PgConnection, tables: &[(&str, &str)]) -> PgDieselDatabase {
    PgDieselDatabaseBuilder::default()
        .connection(connection)
        .catalog("table_filter")
        .schemas(["app", "other"])
        .tables(tables.iter().copied())
        .try_into()
        .expect("the selected tables load")
}

/// Returns how many grants `database` holds on a relation.
fn relation_grants(database: &PgDieselDatabase) -> usize {
    database
        .table_grants()
        .filter(|grant| grant.relation_name().is_some())
        .count()
}

/// Selects facts owned by the named table.
fn table_facts(facts: Facts, table: &str) -> Facts {
    let table_prefix = format!("table {table} / ");
    let grant_target = format!(" on {table} to ");
    let column_target = format!(" on {table}.");
    let rule_target = format!(" on {table} / ");
    facts
        .into_iter()
        .filter(|(key, _)| {
            key.starts_with(&table_prefix)
                || (key.starts_with("grant ")
                    && (key.contains(&grant_target) || key.contains(&column_target)))
                || (key.starts_with("rule ") && key.contains(&rule_target))
        })
        .collect()
}

#[tokio::test]
async fn selected_tables_preserve_local_facts() {
    for &major in COMPILED_MAJORS {
        let docker = reference_docker(major, "table_filter").await.unwrap();
        let mut connection: PgConnection =
            establish_connection(docker.port, "table_filter").unwrap();
        connection
            .batch_execute(include_str!("corpus/relations/table_filter.sql"))
            .unwrap();
        connection
            .batch_execute("ALTER SEQUENCE app.skipped_seq OWNED BY NONE")
            .unwrap();
        let whole: PgDieselDatabase = PgDieselDatabaseBuilder::default()
            .connection(&mut connection)
            .catalog("table_filter")
            .schemas(["app", "other"])
            .try_into()
            .unwrap();
        let scope = Scope {
            default_schema: "public".to_owned(),
            schemas: vec!["app".to_owned(), "other".to_owned()],
            ignored_roles: vec![SUPERUSER.to_owned()],
            extension_members: BTreeSet::new(),
        };
        let selected = load(&mut connection, &[("app", "kept"), ("app", "kept")]);
        assert_eq!(scope.tables(&selected), [("app".into(), "kept".into())]);
        let whole_facts = describe(&whole, &scope, &mut AlreadyStored).unwrap();
        let selected_facts = describe(&selected, &scope, &mut AlreadyStored).unwrap();
        assert_eq!(
            table_facts(selected_facts, "app.kept"),
            table_facts(whole_facts, "app.kept")
        );
        assert_eq!(relation_grants(&selected), 3);
        assert_eq!(selected.column_grants().count(), 1);
        assert_eq!(selected.rules().count(), 1);
        assert_eq!(selected.views().count(), 1);
        assert_eq!(selected.sequences().count(), 1);

        let paired = load(&mut connection, &[("app", "kept"), ("other", "skipped")]);
        assert_eq!(
            scope.tables(&paired),
            [
                ("app".into(), "kept".into()),
                ("other".into(), "skipped".into())
            ]
        );
        let empty = load(&mut connection, &[]);
        assert_eq!(empty.tables().count(), 0);
        assert_eq!(empty.column_grants().count(), 0);
        assert_eq!(empty.rules().count(), 0);
        assert_eq!(relation_grants(&empty), 2);
        let missing = load(&mut connection, &[("app", "missing")]);
        assert_eq!(missing.tables().count(), 0);

        connection
            .batch_execute(
                "ALTER TABLE app.kept ADD FOREIGN KEY (value) REFERENCES app.skipped(id)",
            )
            .unwrap();
        let with_external_key = load(&mut connection, &[("app", "kept")]);
        let table = with_external_key.tables().next().unwrap();
        let key = table
            .foreign_keys(&with_external_key)
            .unwrap()
            .find(|key| key.referenced_name() == "skipped")
            .unwrap();
        assert!(matches!(
            key.referenced_table(&with_external_key),
            Err(LookupError::TableNotFound { .. })
        ));
        assert_eq!(key.referenced_attnames(), ["id"]);
        connection
            .batch_execute("DROP TABLE app.kept CASCADE")
            .unwrap();
        assert_eq!(
            load(&mut connection, &[("app", "kept")]).tables().count(),
            0
        );
    }
}

#[tokio::test]
async fn sequences_require_loaded_owning_tables() {
    for &major in COMPILED_MAJORS {
        let docker = reference_docker(major, "table_filter").await.unwrap();
        let mut connection: PgConnection =
            establish_connection(docker.port, "table_filter").unwrap();
        connection
            .batch_execute(include_str!("corpus/relations/table_filter.sql"))
            .unwrap();
        let whole = load(&mut connection, &[("app", "kept"), ("app", "skipped")]);
        let sequence = whole.sequences().next().unwrap();
        assert!(matches!(
            SequenceLike::owner(sequence, &whole).unwrap(),
            Some(SequenceOwner::Column(column))
                if column.column_name() == "id" && column.table_name() == "skipped"
        ));

        let selected = load(&mut connection, &[("app", "kept")]);
        let sequence = selected.sequences().next().unwrap();
        assert_eq!(
            SequenceLike::owner(sequence, &selected).unwrap_err(),
            ObjectKind::Table.not_in_database("app.skipped")
        );
        assert_eq!(selected.sequences().count(), 1);
        assert_eq!(relation_grants(&selected), 3);
    }
}

#[tokio::test]
async fn sequence_owners_follow_catalog_column_positions() {
    for &major in COMPILED_MAJORS {
        let docker = reference_docker(major, "table_filter").await.unwrap();
        let mut connection: PgConnection =
            establish_connection(docker.port, "table_filter").unwrap();
        connection
            .batch_execute(
                "CREATE SCHEMA app;
         CREATE SCHEMA other;
         CREATE TABLE app.gapped (removed integer, kept integer, owned integer);
         ALTER TABLE app.gapped DROP COLUMN removed;
         CREATE SEQUENCE app.table_seq OWNED BY app.gapped.owned;
         CREATE VIEW app.owner_view AS SELECT 1 AS first, 2 AS owned;
         CREATE SEQUENCE app.view_seq OWNED BY app.owner_view.owned;
         CREATE SEQUENCE app.unowned;",
            )
            .unwrap();
        let database = load(&mut connection, &[("app", "gapped")]);
        let table_sequence = database
            .sequences()
            .find(|sequence| sequence.sequence_name() == "table_seq")
            .unwrap();
        assert!(matches!(
            SequenceLike::owner(table_sequence, &database).unwrap(),
            Some(SequenceOwner::Column(column))
                if column.column_name() == "owned" && column.ordinal_position() == 3
        ));
        let view_sequence = database
            .sequences()
            .find(|sequence| sequence.sequence_name() == "view_seq")
            .unwrap();
        assert!(matches!(
            SequenceLike::owner(view_sequence, &database).unwrap(),
            Some(SequenceOwner::ViewColumn { view, ordinal: 1 })
                if view.view_name() == "owner_view"
        ));
        let unowned = database
            .sequences()
            .find(|sequence| sequence.sequence_name() == "unowned")
            .unwrap();
        assert!(SequenceLike::owner(unowned, &database).unwrap().is_none());

        let without_view: PgDieselDatabase = PgDieselDatabaseBuilder::default()
            .connection(&mut connection)
            .catalog("table_filter")
            .schema("other")
            .try_into()
            .unwrap();
        assert_eq!(
            SequenceLike::owner(view_sequence, &without_view).unwrap_err(),
            ObjectKind::View.not_in_database("app.owner_view")
        );

        connection
            .batch_execute("ALTER TABLE app.gapped DROP COLUMN owned")
            .unwrap();
        let without_column = load(&mut connection, &[("app", "gapped")]);
        assert_eq!(
            SequenceLike::owner(table_sequence, &without_column).unwrap_err(),
            ObjectKind::Column.not_in_database("app.gapped.owned")
        );
    }
}

#[tokio::test]
async fn catalog_errors_report_unnamed_sequence_owner() {
    for &major in COMPILED_MAJORS {
        let docker = reference_docker(major, "table_filter").await.unwrap();
        let mut connection: PgConnection =
            establish_connection(docker.port, "table_filter").unwrap();
        connection
            .batch_execute(
                "CREATE SCHEMA app;
         CREATE SCHEMA other;
         CREATE TABLE app.owner (id integer);
         CREATE SEQUENCE app.owned_seq OWNED BY app.owner.id;
         UPDATE pg_catalog.pg_depend SET refobjsubid = 999
         WHERE classid = 'pg_class'::regclass
           AND objid = 'app.owned_seq'::regclass
           AND refclassid = 'pg_class'::regclass
           AND refobjid = 'app.owner'::regclass
           AND deptype = 'a';",
            )
            .unwrap();
        let database = load(&mut connection, &[("app", "owner")]);
        let sequence = database.sequences().next().unwrap();
        assert_eq!(
            SequenceLike::owner(sequence, &database).unwrap_err(),
            ObjectKind::Column.not_in_database("app.owner column 999")
        );
    }
}

#[tokio::test]
async fn table_names_are_exact_and_intersect_schemas() {
    for &major in COMPILED_MAJORS {
        let docker = reference_docker(major, "table_filter_names").await.unwrap();
        let mut connection: PgConnection =
            establish_connection(docker.port, "table_filter_names").unwrap();
        connection
            .batch_execute(
                r#"CREATE SCHEMA "odd.schema";
           CREATE SCHEMA other;
           CREATE TABLE "odd.schema"."odd.table" (id integer);
           CREATE TABLE "odd.schema"."Odd.Table" (id integer);
           CREATE TABLE other."odd.table" (id integer);
           CREATE EXTENSION file_fdw;
           CREATE SERVER files FOREIGN DATA WRAPPER file_fdw;
           CREATE FOREIGN TABLE "odd.schema".remote (id integer)
               SERVER files OPTIONS (filename '/dev/null');"#,
            )
            .unwrap();
        let database: PgDieselDatabase = PgDieselDatabaseBuilder::default()
            .connection(&mut connection)
            .catalog("table_filter_names")
            .schema("odd.schema")
            .tables([("odd.schema", "Odd.Table")])
            .tables([
                ("odd.schema", "odd.table"),
                ("other", "odd.table"),
                ("odd.schema", "remote"),
                ("odd.schema", "' OR true --"),
            ])
            .try_into()
            .unwrap();
        assert_eq!(
            database
                .tables()
                .map(TableLike::table_name)
                .collect::<Vec<_>>(),
            ["odd.table"]
        );
        assert_eq!(
            database
                .foreign_tables()
                .map(TableLike::table_name)
                .collect::<Vec<_>>(),
            ["remote"]
        );
    }
}

#[tokio::test]
async fn unfiltered_readers_return_all_schema_metadata() {
    for &major in COMPILED_MAJORS {
        let docker = reference_docker(major, "unfiltered_readers").await.unwrap();
        let mut connection: PgConnection =
            establish_connection(docker.port, "unfiltered_readers").unwrap();
        connection
            .batch_execute(include_str!("corpus/relations/table_filter.sql"))
            .unwrap();
        let schemas = ["app".to_owned()];

        let tables = Table::load_all(&mut connection, "unfiltered_readers", "app").unwrap();
        assert_eq!(
            tables
                .iter()
                .map(|table| (table.table_schema.as_str(), table.table_name.as_str()))
                .collect::<Vec<_>>(),
            [("app", "kept"), ("app", "skipped")]
        );

        let grants = AclTableGrant::load(&schemas, &mut connection).unwrap();
        assert_eq!(
            grants
                .iter()
                .map(|grant| (
                    grant.table_name.as_str(),
                    grant.privilege_type.as_str(),
                    grant.grantee.as_deref(),
                ))
                .collect::<BTreeSet<_>>(),
            BTreeSet::from([
                ("kept", "SELECT", None),
                ("kept_view", "SELECT", None),
                ("skipped", "SELECT", None),
                ("skipped_seq", "USAGE", None),
            ])
        );

        let grants = AclColumnGrant::load(&schemas, &mut connection).unwrap();
        assert_eq!(
            grants
                .iter()
                .map(|grant| (
                    grant.table_name.as_str(),
                    grant.column_name.as_str(),
                    grant.privilege_type.as_str(),
                    grant.grantee.as_deref(),
                ))
                .collect::<BTreeSet<_>>(),
            BTreeSet::from([
                ("kept", "value", "UPDATE", None),
                ("skipped", "id", "UPDATE", None),
            ])
        );

        let rules: Vec<_> = PgRuleEntry::load_rows(&schemas, &mut connection)
            .unwrap()
            .into_iter()
            .map(|row| PgRuleEntry::new(row, None).unwrap())
            .collect();
        assert_eq!(
            rules
                .iter()
                .map(|rule| (rule.target().schema(), rule.target().name(), rule.name()))
                .collect::<BTreeSet<_>>(),
            BTreeSet::from([
                ("app", "kept", "kept_no_delete"),
                ("app", "skipped", "skipped_no_delete"),
            ])
        );
    }
}

/// Selects the facts about the plain or materialized view `view`.
fn view_facts(facts: Facts, view: &str) -> Facts {
    let prefixes = ["view", "materialized view"].map(|kind| format!("{kind} {view} / "));
    let grant_target = format!(" on {view} to ");
    let column_target = format!(" on {view}.");
    let rule_target = format!(" on {view} / ");
    facts
        .into_iter()
        .filter(|(key, _)| {
            prefixes.iter().any(|prefix| key.starts_with(prefix))
                || (key.starts_with("grant ")
                    && (key.contains(&grant_target) || key.contains(&column_target)))
                || (key.starts_with("rule ") && key.contains(&rule_target))
        })
        .collect()
}

/// The sorted qualified names of `views`.
fn view_names<'view, V: ViewLike + 'view>(
    views: impl Iterator<Item = &'view V>,
) -> Vec<(String, String)> {
    let mut names: Vec<(String, String)> = views
        .map(|view| {
            (
                view.stored_view_schema().unwrap_or_default().into_owned(),
                view.stored_view_name().into_owned(),
            )
        })
        .collect();
    names.sort_unstable();
    names
}

/// A selection loads the views its policies reach in a schema it does not
/// select, through other views and through bound and written function
/// bodies, with the facts a read of that schema gives them, and neither the
/// other relations of that schema, the views `PostgreSQL` provides nor a
/// temporary view of another session.
#[tokio::test]
async fn selected_tables_reach_views_of_other_schemas() {
    for &major in COMPILED_MAJORS {
        let docker = reference_docker(major, "view_reach").await.unwrap();
        let mut connection: PgConnection = establish_connection(docker.port, "view_reach").unwrap();
        connection
            .batch_execute(include_str!("view_reach.sql"))
            .unwrap();
        let mut other_session: PgConnection =
            establish_connection(docker.port, "view_reach").unwrap();
        other_session
            .batch_execute("CREATE TEMPORARY VIEW folded AS SELECT 1 AS note")
            .unwrap();
        let whole: PgDieselDatabase = PgDieselDatabaseBuilder::default()
            .connection(&mut connection)
            .catalog("view_reach")
            .schemas(["app", "reach"])
            .try_into()
            .unwrap();
        let selected: PgDieselDatabase = PgDieselDatabaseBuilder::default()
            .connection(&mut connection)
            .catalog("view_reach")
            .schema("app")
            .tables([("app", "notes")])
            .try_into()
            .unwrap();

        let reached = |name: &str| ("reach".to_owned(), name.to_owned());
        assert_eq!(
            view_names(selected.views()),
            ["Written", "bound", "folded", "nested", "readable"].map(reached),
            "PostgreSQL {major}"
        );
        assert_eq!(
            view_names(selected.materialized_views()),
            [reached("ranked")],
            "PostgreSQL {major}"
        );
        assert_eq!(
            selected
                .tables()
                .map(TableLike::table_name)
                .collect::<Vec<_>>(),
            ["notes"],
            "PostgreSQL {major}"
        );

        let scope = Scope {
            default_schema: "public".to_owned(),
            schemas: vec!["app".to_owned(), "reach".to_owned()],
            ignored_roles: vec![SUPERUSER.to_owned()],
            extension_members: BTreeSet::new(),
        };
        let whole_facts = describe(&whole, &scope, &mut AlreadyStored).unwrap();
        let selected_facts = describe(&selected, &scope, &mut AlreadyStored).unwrap();
        for view in ["reach.readable", "reach.ranked"] {
            let facts = view_facts(whole_facts.clone(), view);
            assert!(!facts.is_empty(), "the whole read describes {view}");
            assert_eq!(
                view_facts(selected_facts.clone(), view),
                facts,
                "PostgreSQL {major} {view}"
            );
        }
        let readable = view_facts(selected_facts, "reach.readable");
        for kind in ["grant ", "rule ", "view reach.readable / trigger "] {
            assert!(
                readable.keys().any(|key| key.starts_with(kind)),
                "PostgreSQL {major} loads a `{kind}` fact: {readable:#?}"
            );
        }
    }
}

/// Returns how many fields the composite type `written` names has, `None`
/// when `database` holds no attributes for it.
fn field_count(database: &PgDieselDatabase, written: &str) -> Option<usize> {
    let written: DataType = Parser::new(&PostgreSqlDialect {})
        .try_with_sql(written)
        .and_then(|mut parser| parser.parse_data_type())
        .unwrap();
    database
        .written_data_type(&written, &[("pg_catalog", false)])
        .structured_fields(database)
        .map(Iterator::count)
}

/// Checks that `database` lists the schemas a load does not name and refuses
/// the helper whose owner lacks `USAGE` on one.
fn assert_schema_usage(database: &PgDieselDatabase, deployment: &Deployment, context: &str) {
    let schemas: Vec<_> = database
        .schemas()
        .map(|(schema, ())| schema.stored_name().into_owned())
        .collect();
    for declared in ["app", "public", "reach"] {
        assert!(
            schemas.iter().any(|name| name == declared),
            "{context}: {schemas:?}"
        );
    }
    for provided in ["pg_catalog", "pg_toast", "information_schema"] {
        assert!(
            schemas.iter().all(|name| name != provided),
            "{context}: {schemas:?}"
        );
    }
    let reach = database.schema("reach").unwrap();
    let owner = database.role("schema_reach_owner").unwrap();
    assert!(!reach.has_usage(owner, database), "{context}");
    let error = database
        .functions()
        .find(|function| function.name() == "visible")
        .unwrap()
        .helper_set(&[], deployment, Some("schema_reach_reader"), database, &[])
        .map(|_| ())
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("lacks USAGE on schema `reach`"),
        "{context}: {error}"
    );
}

/// Checks that `database` lists the types of the schema it does not name and
/// holds the fields of its composites and row types.
fn assert_declared_types(database: &PgDieselDatabase, context: &str) {
    let mut types: Vec<_> = database
        .user_defined_types()
        .filter(|listed| listed.stored_schema().as_deref() == Some("reach"))
        .map(UserDefinedTypeLike::name)
        .collect();
    types.sort_unstable();
    assert_eq!(types, ["mood", "packed", "pair"], "{context}");
    let pairs = database
        .tables()
        .find(|table| table.table_name() == "pairs")
        .unwrap();
    let pair = pairs.of_type(database).unwrap().unwrap();
    assert_eq!(UserDefinedTypeLike::name(pair), "pair", "{context}");
    assert_eq!(field_count(database, "reach.packed"), Some(2), "{context}");
    assert_eq!(field_count(database, "reach.members"), Some(2), "{context}");
}

/// A load naming one schema, with a table selection or without, holds the
/// other schemas with their grants, the sequences its column defaults draw
/// from there with their facts, and the types declared there, so what it
/// answers about `USAGE` is what `PostgreSQL` enforces.
#[tokio::test]
async fn loads_hold_what_they_reach_in_schemas_they_do_not_name() {
    for &major in COMPILED_MAJORS {
        let docker = reference_docker(major, "schema_reach").await.unwrap();
        let mut connection: PgConnection =
            establish_connection(docker.port, "schema_reach").unwrap();
        connection
            .batch_execute(include_str!("schema_reach.sql"))
            .unwrap();
        connection
            .batch_execute(
                "BEGIN; SET LOCAL ROLE schema_reach_reader; SET LOCAL app.user_id = 'ann';",
            )
            .unwrap();
        let refusal = connection
            .batch_execute("SELECT app.visible()")
            .unwrap_err()
            .to_string();
        assert_eq!(refusal, "permission denied for schema reach");
        connection.batch_execute("ROLLBACK").unwrap();

        let mut read = |schemas: &[&str], tables: Option<&[(&str, &str)]>| -> PgDieselDatabase {
            let mut builder = PgDieselDatabaseBuilder::default()
                .connection(&mut connection)
                .catalog("schema_reach")
                .schemas(schemas);
            if let Some(tables) = tables {
                builder = builder.tables(tables.iter().copied());
            }
            builder.try_into().unwrap()
        };
        let whole = read(&["app", "reach"], None);
        let named = read(&["app"], None);
        let selected = read(
            &["app"],
            Some(&[("app", "notes"), ("app", "grants"), ("app", "pairs")]),
        );

        let caller =
            SessionSetting::value("app.user_id", SettingValue::Caller(DataType::Text)).unwrap();
        let deployment =
            Deployment::new("schema_reach_reader", ["schema_reach_reader"], [caller]).unwrap();
        let sequence_facts = |database: &PgDieselDatabase| {
            let scope = Scope {
                default_schema: "public".to_owned(),
                schemas: vec!["app".to_owned(), "reach".to_owned()],
                ignored_roles: vec![SUPERUSER.to_owned()],
                extension_members: BTreeSet::new(),
            };
            describe(database, &scope, &mut AlreadyStored)
                .unwrap()
                .into_iter()
                .filter(|(key, _)| key.contains("reach.ticket"))
                .collect::<Facts>()
        };
        let ticket = sequence_facts(&whole);
        assert!(
            ticket.keys().any(|key| key.starts_with("grant ")),
            "{ticket:#?}"
        );

        for (load, database) in [("named", &named), ("selected", &selected)] {
            let context = format!("PostgreSQL {major}, {load}");
            assert_schema_usage(database, &deployment, &context);
            assert_declared_types(database, &context);

            let sequences: Vec<_> = database
                .sequences()
                .map(SequenceLike::sequence_name)
                .collect();
            assert_eq!(sequences, ["ticket"], "{context}");
            assert_eq!(sequence_facts(database), ticket, "{context}");
            let number = database
                .tables()
                .flat_map(|table| table.columns(database).unwrap())
                .find(|column| column.column_name() == "number")
                .unwrap();
            assert_eq!(number.drawn_sequences(database).count(), 1, "{context}");
        }
    }
}
