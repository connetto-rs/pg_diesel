//! End-to-end test of [`PgDieselDatabase`] built from a live `PostgreSQL`.

mod test_utils;

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use diesel::{
    Connection, PgConnection,
    connection::{InstrumentationEvent, SimpleConnection},
};
use parking_lot::Mutex;
use pg_diesel::dialect::PostgresDialect;
use pg_diesel::sqlparser::{
    ast::{
        Action, ArgMode, ConstraintReferenceMatchKind, DataType, Expr, Function, FunctionArg,
        FunctionArgExpr, FunctionArguments, FunctionCalledOnNull, FunctionSecurity,
        GeneratedExpressionMode, InTarget, ReferentialAction, SelectItem, SetExpr, Statement,
        TriggerEvent, TriggerObject, TriggerObjectKind, TriggerPeriod,
    },
    dialect::PostgreSqlDialect,
    parser::Parser,
};
use pg_diesel::{
    PgDieselDatabase,
    database::{CATALOG_ROWS_FORMAT_VERSION, PgDatabaseBuildError, PgDieselDatabaseBuilder},
    model_metadata::{
        PgCheckConstraint, PgDataType, PgDomainEntry, PgFunction, PgTable, TriggerDefinitionError,
    },
    models::PgRole,
    sql_traits::{
        errors::{LookupError, ObjectKind},
        structs::{
            AggregateKind, ConstraintDeferral, Deployment, ExtensionGrant, FunctionKind, HelperArm,
            IdentifierCase, PrivilegeHolder, SequenceType, SessionSetting, SettingValue,
            TablePrivileges, TargetName, TransitionTable, TriggerRow, WrittenCall, WrittenRelation,
        },
        traits::{
            CheckConstraintLike, ColumnCollation, ColumnGrantLike, ColumnLike, DataTypeLike,
            DatabaseLike, DialectLike, DomainConstraintLike, DomainLike, ExtensionLike,
            ForeignKeyLike, FunctionLike, GrantLike, IndexLike, PartitionStrategy, PolicyLike,
            Relation, RoleLike, RuleLike, SchemaLike, SequenceLike, TableGrantLike, TableIndexLike,
            TableLike, TriggerLike, TypeMatch, UserDefinedTypeKind, UserDefinedTypeLike, ViewLike,
            grant::GrantTarget,
        },
    },
};
use test_utils::{COMPILED_MAJORS, establish_connection, reference_docker};

/// The schema the test introspects, as raw SQL since the typed DSL has no DDL.
const FIXTURE: &str = r#"
CREATE ROLE app_owner;
CREATE SCHEMA app;

CREATE TABLE app.parents (
    id INTEGER PRIMARY KEY,
    name TEXT COLLATE "C" NOT NULL
);
COMMENT ON TABLE app.parents IS 'every parent';
COMMENT ON COLUMN app.parents.name IS 'the parent name';
ALTER TABLE app.parents OWNER TO app_owner;
ALTER TABLE app.parents ENABLE ROW LEVEL SECURITY;
CREATE POLICY parents_are_visible ON app.parents FOR SELECT USING (true);

CREATE TABLE app.children (
    id INTEGER PRIMARY KEY,
    parent_id INTEGER NOT NULL REFERENCES app.parents(id) ON DELETE CASCADE,
    CONSTRAINT children_id_is_positive CHECK (id > 0)
);
CREATE INDEX children_by_parent ON app.children (parent_id);
GRANT SELECT ON app.children TO app_owner;
GRANT UPDATE (parent_id) ON app.children TO app_owner;

CREATE FUNCTION app.doubled(value INTEGER) RETURNS INTEGER
    LANGUAGE sql STRICT SECURITY DEFINER
    SET search_path = app
    AS 'SELECT value * 2';
ALTER FUNCTION app.doubled(INTEGER) OWNER TO app_owner;
COMMENT ON FUNCTION app.doubled(INTEGER) IS 'twice the value';
CREATE POLICY parents_are_doubled ON app.parents FOR UPDATE TO app_owner
    USING (app.doubled(id) > 0)
    WITH CHECK (app.doubled(id) > 0);

CREATE FUNCTION app.visible_ids() RETURNS SETOF INTEGER
    LANGUAGE sql STABLE
    AS 'SELECT 1';
CREATE POLICY parents_from_visible ON app.parents FOR UPDATE
    USING (id IN (SELECT visible FROM app.visible_ids() visible))
    WITH CHECK (id IN (SELECT visible FROM app.visible_ids() visible));

CREATE FUNCTION app.keep_row() RETURNS trigger
    LANGUAGE plpgsql STRICT
    AS $$ BEGIN RETURN NEW; END; $$;
CREATE TRIGGER children_are_kept BEFORE INSERT ON app.children
    FOR EACH ROW EXECUTE FUNCTION app.keep_row();
COMMENT ON TRIGGER children_are_kept ON app.children IS 'keeps every child';

CREATE TABLE app.notes (id INTEGER PRIMARY KEY);
CREATE TABLE app.secret_notes (classification TEXT) INHERITS (app.notes);

CREATE TABLE app.events (id INTEGER, region TEXT) PARTITION BY LIST (region);
CREATE TABLE app.events_north PARTITION OF app.events FOR VALUES IN ('north');

CREATE VIEW app.parent_names AS SELECT id, name FROM app.parents;
COMMENT ON VIEW app.parent_names IS 'names of the parents';
CREATE MATERIALIZED VIEW app.parent_ids AS SELECT id FROM app.parents;
COMMENT ON MATERIALIZED VIEW app.parent_ids IS 'ids of the parents';

CREATE ROLE app_worker;

CREATE TYPE app.placeholder;

CREATE SEQUENCE app.counts;
CREATE SEQUENCE app.odd INCREMENT 2 MINVALUE 1 MAXVALUE 100 START 3 CACHE 5 CYCLE;

GRANT USAGE ON SCHEMA app TO app_owner;
GRANT SELECT ON app.events TO PUBLIC;
GRANT SELECT ON app.events TO app_owner WITH GRANT OPTION;
SET ROLE app_owner;
GRANT SELECT ON app.events TO app_worker;
RESET ROLE;
GRANT ALL ON SEQUENCE app.counts TO app_owner;
GRANT USAGE ON SEQUENCE app.odd TO app_worker;

CREATE FUNCTION app.guarded(value INTEGER) RETURNS INTEGER
    LANGUAGE plpgsql
    AS $$ BEGIN RETURN value; END; $$;
ALTER FUNCTION app.guarded(INTEGER) OWNER TO app_owner;
REVOKE EXECUTE ON FUNCTION app.guarded(INTEGER) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION app.guarded(INTEGER) TO app_owner;

CREATE FUNCTION app.summed(numbers VARIADIC INTEGER[]) RETURNS INTEGER
    LANGUAGE sql STRICT
    AS 'SELECT 0';

CREATE FUNCTION app.nullish(value INTEGER) RETURNS INTEGER
    LANGUAGE sql
    AS 'SELECT value';

CREATE FUNCTION app.bind_total(lo INTEGER, hi INTEGER) RETURNS INTEGER
    LANGUAGE sql IMMUTABLE
    RETURN lo + hi;

CREATE FUNCTION app.splits(value INTEGER) RETURNS TABLE (lo INTEGER, hi INTEGER)
    LANGUAGE sql
    AS 'SELECT value / 2, value % 2';
CREATE FUNCTION app.out_first(OUT x RECORD, value INTEGER)
    LANGUAGE sql
    AS 'SELECT NULL::record';

CREATE FUNCTION app.admitted(value INTEGER) RETURNS boolean
    LANGUAGE sql IMMUTABLE
    AS 'SELECT value % 7 <> 0';
ALTER TABLE app.children
    ADD CONSTRAINT children_parent_admitted CHECK (app.admitted(parent_id));

CREATE TRIGGER events_truncated BEFORE TRUNCATE ON app.events
    FOR EACH STATEMENT EXECUTE FUNCTION app.keep_row();
CREATE TRIGGER events_kept BEFORE INSERT ON app.events
    FOR EACH ROW EXECUTE FUNCTION app.keep_row();
COMMENT ON TRIGGER events_kept ON app.events IS 'keeps every event';
CREATE TRIGGER children_parent_kept BEFORE UPDATE OF parent_id ON app.children
    FOR EACH ROW EXECUTE FUNCTION app.keep_row();

CREATE TABLE app.docs (id INTEGER, body TEXT)
    WITH (autovacuum_enabled = true, toast.autovacuum_enabled = false);
ALTER TABLE app.docs SET (toast.vacuum_truncate);

CREATE EXTENSION file_fdw;
CREATE SERVER app_files FOREIGN DATA WRAPPER file_fdw;
CREATE FOREIGN TABLE app.remote_lines (id INTEGER, body TEXT) SERVER app_files
    OPTIONS (filename '/dev/null', format 'csv');
GRANT SELECT (id) ON app.remote_lines TO app_owner;
GRANT SELECT (id) ON app.parent_names TO app_owner;
GRANT SELECT (id) ON app.parent_ids TO app_owner;

ALTER FOREIGN TABLE app.remote_lines ALTER COLUMN body OPTIONS (force_not_null 'true');

ALTER TABLE app.notes ADD COLUMN flag BOOLEAN, ADD COLUMN stamp UUID;

ALTER SCHEMA app OWNER TO app_owner;
"#;

/// Returns the table recorded under `name`, failing the test when absent.
fn table<'db>(database: &'db PgDieselDatabase, name: &str) -> &'db PgTable {
    database
        .tables()
        .find(|table| table.name() == name)
        .unwrap_or_else(|| panic!("the database holds the table {name}"))
}

/// Returns the function `schema.name` taking `arguments`, failing the test
/// when absent.
fn function<'db>(
    database: &'db PgDieselDatabase,
    schema: &str,
    name: &str,
    arguments: &[&str],
) -> &'db PgFunction {
    database
        .functions()
        .find(|function| {
            function.target_name().schema() == Some(schema)
                && function.name() == name
                && function
                    .argument_type_names(database)
                    .eq(arguments.iter().copied())
        })
        .unwrap_or_else(|| panic!("the function {schema}.{name} is recorded"))
}

/// The function a call of `name` holds at the top of the expression,
/// unwrapping the parentheses and comparisons the clause stores, for a call
/// the test feeds to `functions_reached_by`.
fn first_call<'db>(expression: &'db Expr, name: &str) -> &'db Function {
    match expression {
        Expr::Function(function) => {
            if function
                .name
                .0
                .iter()
                .any(|part| part.as_ident().is_some_and(|ident| ident.value == name))
            {
                function
            } else {
                panic!("the expression calls another function: {function:?}")
            }
        }
        Expr::Nested(inner) => first_call(inner, name),
        Expr::BinaryOp { left, .. } => first_call(left, name),
        other => panic!("no call of `{name}` at the top, got {other:?}"),
    }
}

/// The single expression a one-projection `SELECT` spells, for a call the
/// test feeds to `functions_reached_by`.
fn select_expr(sql: &str) -> Expr {
    let statements = Parser::parse_sql(&PostgreSqlDialect {}, sql).expect("the query parses");
    let [Statement::Query(query)] = statements.as_slice() else {
        panic!("one statement, got two or more")
    };
    let SetExpr::Select(select) = &*query.body else {
        panic!("a plain `SELECT`")
    };
    let [SelectItem::UnnamedExpr(expr)] = select.projection.as_slice() else {
        panic!("one expression, got something else")
    };
    expr.clone()
}

/// The call written as the one `FROM` item of the subquery an `IN` holds,
/// unwrapping the parentheses the clause stores, for a call the test feeds to
/// `functions_reached_by`.
fn from_call(expression: &Expr) -> WrittenCall<'_> {
    match expression {
        Expr::Nested(inner) => from_call(inner),
        Expr::In {
            target: InTarget::Subquery(subquery),
            ..
        } => {
            let SetExpr::Select(select) = &*subquery.body else {
                panic!("a plain `SELECT`")
            };
            let [from] = select.from.as_slice() else {
                panic!("one `FROM` item, got {:?}", select.from)
            };
            WrittenCall::relation(&from.relation).expect("the `FROM` item is a call")
        }
        other => panic!("no `IN` subquery at the top, got {other:?}"),
    }
}

/// The schema and name of each function a call reaches.
fn reached<'db>(
    reached: Result<impl Iterator<Item = &'db pg_diesel::model_metadata::PgFunction>, LookupError>,
) -> Vec<String> {
    reached
        .expect("the call is a node of the expressions")
        .map(|function| format!("{}.{}", function.schema(), FunctionLike::name(function)))
        .collect()
}

/// Recorded table relations outside the loaded schemas report lookup errors.
#[tokio::test]
async fn unloaded_table_relations() {
    for &major in COMPILED_MAJORS {
        let database_name = "unloaded_table_relations";
        let docker = reference_docker(major, database_name)
            .await
            .expect("the database starts");
        let mut conn: PgConnection =
            establish_connection(docker.port, database_name).expect("the connection opens");
        conn.batch_execute(
            "
    CREATE SCHEMA app;
    CREATE SCHEMA audit;
    CREATE TABLE app.base (local_id INTEGER);
    CREATE TABLE audit.base (remote_id INTEGER);
    CREATE TABLE app.child () INHERITS (audit.base);
    CREATE TABLE app.mixed () INHERITS (app.base, audit.base);
    CREATE TABLE app.events (id INTEGER);
    CREATE TABLE audit.events (id INTEGER) PARTITION BY RANGE (id);
    CREATE TABLE app.events_low PARTITION OF audit.events
        FOR VALUES FROM (1) TO (9);
    ",
        )
        .expect("the cross-schema fixture applies");

        let partial: PgDieselDatabase = PgDieselDatabaseBuilder::default()
            .connection(&mut conn)
            .catalog(database_name)
            .schema("app")
            .try_into()
            .expect("the app schema loads");
        for name in ["child", "mixed"] {
            assert!(matches!(
                table(&partial, name).inherits_from(&partial),
                Err(LookupError::TableNotFound { object_name }) if object_name == "audit.base"
            ));
        }
        assert!(matches!(
            table(&partial, "events_low").partition_root(&partial),
            Err(LookupError::TableNotFound { object_name }) if object_name == "audit.events"
        ));
        assert_eq!(
            table(&partial, "base")
                .inherits_from(&partial)
                .expect("the base table has no parents")
                .count(),
            0
        );
        assert_eq!(
            table(&partial, "events")
                .partition_root(&partial)
                .expect("the ordinary table has no partition root"),
            None
        );

        let complete: PgDieselDatabase = PgDieselDatabaseBuilder::default()
            .connection(&mut conn)
            .catalog(database_name)
            .schemas(["app", "audit"])
            .try_into()
            .expect("both schemas load");
        for (name, expected) in [
            ("child", vec![("audit", "base")]),
            ("mixed", vec![("app", "base"), ("audit", "base")]),
        ] {
            let parents: Vec<_> = table(&complete, name)
                .inherits_from(&complete)
                .expect("every parent is loaded")
                .map(|parent| (parent.schema(), parent.name()))
                .collect();
            assert_eq!(parents, expected);
        }
        assert_eq!(
            table(&complete, "events_low")
                .partition_root(&complete)
                .expect("the partition root is loaded")
                .map(|root| (root.schema(), root.name())),
            Some(("audit", "events"))
        );
    }
}

/// Column defaults and generation expressions, and domain defaults and
/// checks, parse from the catalog and resolve their calls under the reading
/// session's search path, which qualifies a call into another schema.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn column_and_domain_expressions() {
    for &major in COMPILED_MAJORS {
        let database_name = "column_and_domain_expressions";
        let docker = reference_docker(major, database_name)
            .await
            .expect("the database starts");
        let mut conn: PgConnection =
            establish_connection(docker.port, database_name).expect("the connection opens");
        conn.batch_execute(
            "
        CREATE SCHEMA app;
        CREATE FUNCTION app.twice(x INTEGER) RETURNS INTEGER
            LANGUAGE sql IMMUTABLE AS 'SELECT 2 * x';
        CREATE FUNCTION app.ok(x INTEGER) RETURNS BOOLEAN
            LANGUAGE sql IMMUTABLE AS 'SELECT x > 0';
        SET search_path TO app, public;
        CREATE TABLE public.measures (
            x INTEGER DEFAULT twice(1),
            y INTEGER GENERATED ALWAYS AS (twice(x)) STORED,
            id INTEGER GENERATED ALWAYS AS IDENTITY
        );
        CREATE DOMAIN public.checked AS INTEGER DEFAULT twice(2)
            CONSTRAINT checked_is_small CHECK (VALUE < 100)
            CONSTRAINT checked_is_ok CHECK (ok(VALUE));
        RESET search_path;
        ",
        )
        .expect("the expression fixture applies");
        if major >= 18 {
            conn.batch_execute(
                "CREATE TABLE public.halves (
                    price INTEGER,
                    halved INTEGER GENERATED ALWAYS AS (price / 2) VIRTUAL,
                    thirded INTEGER GENERATED ALWAYS AS (price / 3)
                );",
            )
            .expect("the virtual generated columns apply");
        }

        let database: PgDieselDatabase = PgDieselDatabaseBuilder::default()
            .connection(&mut conn)
            .catalog(database_name)
            .schema("public")
            .try_into()
            .expect("the public schema loads");

        let column = |name: &str| {
            table(&database, "measures")
                .columns(&database)
                .expect("in database")
                .find(|column| column.column_name() == name)
                .unwrap_or_else(|| panic!("the column {name} is recorded"))
        };
        let printed = |expression: Option<&Expr>| expression.map(ToString::to_string);

        let x = column("x");
        assert_eq!(
            printed(ColumnLike::default_expression(x)).as_deref(),
            Some("app.twice(1)")
        );
        assert_eq!(ColumnLike::generation_expression(x), None);
        assert_eq!(ColumnLike::generation_storage(x, &database), None);
        let Some(Expr::Function(call)) = ColumnLike::default_expression(x) else {
            panic!("the default is the call itself")
        };
        assert_eq!(
            reached(ColumnLike::functions_reached_by(x, call, &database)),
            ["app.twice"]
        );

        let y = column("y");
        assert_eq!(ColumnLike::default_expression(y), None);
        assert_eq!(
            printed(ColumnLike::generation_expression(y)).as_deref(),
            Some("app.twice(x)")
        );
        assert_eq!(
            ColumnLike::generation_storage(y, &database),
            Some(GeneratedExpressionMode::Stored)
        );
        let Some(Expr::Function(call)) = ColumnLike::generation_expression(y) else {
            panic!("the generation expression is the call itself")
        };
        assert_eq!(
            reached(ColumnLike::functions_reached_by(y, call, &database)),
            ["app.twice"]
        );
        // A copy of the call is not a node of the expression, which is matched
        // by address.
        assert!(matches!(
            ColumnLike::functions_reached_by(y, &call.clone(), &database),
            Err(LookupError::CallNotInExpression { .. })
        ));

        let id = column("id");
        assert!(id.identity_generation(&database).is_some());
        assert_eq!(ColumnLike::default_expression(id), None);
        assert_eq!(ColumnLike::generation_expression(id), None);
        assert_eq!(ColumnLike::generation_storage(id, &database), None);
        assert!(matches!(
            ColumnLike::functions_reached_by(id, call, &database),
            Err(LookupError::CallNotInExpression { .. })
        ));

        if major >= 18 {
            for name in ["halved", "thirded"] {
                let column = table(&database, "halves")
                    .columns(&database)
                    .expect("in database")
                    .find(|column| column.column_name() == name)
                    .unwrap_or_else(|| panic!("the column {name} is recorded"));
                assert_eq!(
                    ColumnLike::generation_storage(column, &database),
                    Some(GeneratedExpressionMode::Virtual),
                    "{name}"
                );
            }
        }

        let checked = database
            .domains()
            .find(|domain| domain.name() == "checked")
            .expect("the domain is recorded");
        assert_eq!(
            printed(DomainLike::default_expression(checked)).as_deref(),
            Some("app.twice(2)")
        );
        let checks: Vec<String> = DomainLike::check_expressions(checked)
            .map(ToString::to_string)
            .collect();
        // `pg_get_expr` parenthesizes an operator expression, and the checks
        // come in declaration order.
        assert_eq!(checks, ["(VALUE < 100)", "app.ok(VALUE)"]);
        let Some(Expr::Function(default_call)) = DomainLike::default_expression(checked) else {
            panic!("the domain default is the call itself")
        };
        assert_eq!(
            reached(DomainLike::functions_reached_by(
                checked,
                default_call,
                &database
            )),
            ["app.twice"]
        );
        let Some(Expr::Function(check_call)) = DomainLike::check_expressions(checked).nth(1) else {
            panic!("the second check is the call itself")
        };
        assert_eq!(
            reached(DomainLike::functions_reached_by(
                checked, check_call, &database
            )),
            ["app.ok"]
        );
        assert!(matches!(
            DomainLike::functions_reached_by(checked, call, &database),
            Err(LookupError::CallNotInExpression { .. })
        ));
    }
}

/// An exclusion index over an expression reports that expression in
/// parentheses, as `pg_get_indexdef` prints it and `ParserDB` holds it.
#[tokio::test]
async fn exclusion_index_over_an_expression() {
    for &major in COMPILED_MAJORS {
        let database_name = "exclusion_index_over_an_expression";
        let docker = reference_docker(major, database_name)
            .await
            .expect("the database starts");
        let mut conn: PgConnection =
            establish_connection(docker.port, database_name).expect("the connection opens");
        conn.batch_execute(
            "
            CREATE SCHEMA app;
            CREATE TABLE app.tags (
                name TEXT NOT NULL,
                CONSTRAINT tags_name_folded EXCLUDE USING btree (lower(name) WITH =)
            );
            ",
        )
        .expect("the expression index fixture applies");

        let database: PgDieselDatabase = PgDieselDatabaseBuilder::default()
            .connection(&mut conn)
            .catalog(database_name)
            .schema("app")
            .try_into()
            .expect("the app schema loads");
        let index = table(&database, "tags")
            .exclusion_indices(&database)
            .expect("in database")
            .next()
            .expect("the exclusion constraint's index is recorded");
        assert_eq!(
            IndexLike::expression(index, &database)
                .expect("in database")
                .to_string(),
            "(lower(name))",
            "PostgreSQL {major}"
        );
    }
}

/// The calls of an index's key and predicate reach the function `PostgreSQL`
/// bound at `CREATE INDEX`, which `pg_get_expr` qualifies once the search
/// path the index was written under no longer finds it first.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn index_key_and_predicate_calls() {
    for &major in COMPILED_MAJORS {
        let database_name = "index_key_and_predicate_calls";
        let docker = reference_docker(major, database_name)
            .await
            .expect("the database starts");
        let mut conn: PgConnection =
            establish_connection(docker.port, database_name).expect("the connection opens");
        conn.batch_execute(
            "
            CREATE SCHEMA earlier;
            CREATE SCHEMA later;
            CREATE FUNCTION earlier.norm(x INTEGER) RETURNS INTEGER
                LANGUAGE sql IMMUTABLE AS 'SELECT x';
            CREATE FUNCTION later.norm(x INTEGER) RETURNS INTEGER
                LANGUAGE sql IMMUTABLE AS 'SELECT -x';
            CREATE TABLE public.index_probe (x INTEGER);
            SET search_path = earlier, public;
            CREATE INDEX expression_probe ON public.index_probe (norm(x));
            CREATE INDEX predicate_probe ON public.index_probe (x) WHERE norm(x) > 0;
            ALTER TABLE public.index_probe ADD CONSTRAINT excluded_probe
                EXCLUDE USING btree (norm(x) WITH =);
            SET search_path = later, public;
            ",
        )
        .expect("the index fixture applies");

        let database: PgDieselDatabase = PgDieselDatabaseBuilder::default()
            .connection(&mut conn)
            .catalog(database_name)
            .schema("public")
            .try_into()
            .expect("the public schema loads");
        let probe = table(&database, "index_probe");
        let index = |name: &str| {
            probe
                .indices(&database)
                .expect("in database")
                .find(|index| IndexLike::name(*index) == Some(name))
                .unwrap_or_else(|| panic!("the index {name} is recorded"))
        };

        let expression_probe = index("expression_probe");
        let key = IndexLike::expression(expression_probe, &database).expect("in database");
        assert_eq!(key.to_string(), "(earlier.norm(x))", "PostgreSQL {major}");
        assert_eq!(IndexLike::predicate(expression_probe), None);
        let key_call = first_call(key, "norm");
        assert_eq!(
            reached(IndexLike::functions_reached_by(
                expression_probe,
                key_call,
                &database
            )),
            ["earlier.norm"],
            "PostgreSQL {major}"
        );
        // A copy of the call is not a node of the key, which is matched by
        // address.
        assert!(matches!(
            IndexLike::functions_reached_by(expression_probe, &key_call.clone(), &database),
            Err(LookupError::CallNotInExpression { .. })
        ));

        let predicate_probe = index("predicate_probe");
        let predicate = IndexLike::predicate(predicate_probe).expect("the index is partial");
        assert_eq!(
            predicate.to_string(),
            "(earlier.norm(x) > 0)",
            "PostgreSQL {major}"
        );
        assert_eq!(
            reached(IndexLike::functions_reached_by(
                predicate_probe,
                first_call(predicate, "norm"),
                &database
            )),
            ["earlier.norm"],
            "PostgreSQL {major}"
        );
        assert!(matches!(
            IndexLike::functions_reached_by(predicate_probe, key_call, &database),
            Err(LookupError::CallNotInExpression { .. })
        ));

        let excluded_probe = probe
            .exclusion_indices(&database)
            .expect("in database")
            .next()
            .expect("the exclusion constraint's index is recorded");
        let excluded_key = IndexLike::expression(excluded_probe, &database).expect("in database");
        assert_eq!(
            reached(IndexLike::functions_reached_by(
                excluded_probe,
                first_call(excluded_key, "norm"),
                &database
            )),
            ["earlier.norm"],
            "PostgreSQL {major}"
        );
    }
}

#[tokio::test]
async fn function_leakproof_marking() {
    for &major in COMPILED_MAJORS {
        let database_name = "function_leakproof_marking";
        let docker = reference_docker(major, database_name)
            .await
            .expect("the database starts");
        let mut conn: PgConnection =
            establish_connection(docker.port, database_name).expect("the connection opens");
        conn.batch_execute(
            "
            CREATE FUNCTION public.declared(v TEXT) RETURNS BOOLEAN
                LANGUAGE sql LEAKPROOF AS 'SELECT true';
            CREATE FUNCTION public.unmarked(v TEXT) RETURNS BOOLEAN
                LANGUAGE sql AS 'SELECT true';
            CREATE FUNCTION public.marked_later(v TEXT) RETURNS BOOLEAN
                LANGUAGE sql AS 'SELECT true';
            ALTER FUNCTION public.marked_later(TEXT) LEAKPROOF;
            CREATE FUNCTION public.unmarked_later(v TEXT) RETURNS BOOLEAN
                LANGUAGE sql LEAKPROOF AS 'SELECT true';
            ALTER FUNCTION public.unmarked_later(TEXT) NOT LEAKPROOF;
            CREATE FUNCTION public.replaced(v TEXT) RETURNS BOOLEAN
                LANGUAGE sql LEAKPROOF AS 'SELECT true';
            CREATE OR REPLACE FUNCTION public.replaced(v TEXT) RETURNS BOOLEAN
                LANGUAGE sql AS 'SELECT true';
            ",
        )
        .expect("the function fixture applies");

        let database: PgDieselDatabase = PgDieselDatabaseBuilder::default()
            .connection(&mut conn)
            .catalog(database_name)
            .schema("public")
            .try_into()
            .expect("the public schema loads");
        let cases: [(&str, &str, &[&str], bool); 7] = [
            ("public", "declared", &["text"], true),
            ("public", "unmarked", &["text"], false),
            ("public", "marked_later", &["text"], true),
            ("public", "unmarked_later", &["text"], false),
            ("public", "replaced", &["text"], false),
            ("pg_catalog", "int4eq", &["integer", "integer"], true),
            ("pg_catalog", "lower", &["text"], false),
        ];
        for (schema, name, arguments, leakproof) in cases {
            let function = function(&database, schema, name, arguments);
            assert_eq!(
                function.is_leakproof(),
                leakproof,
                "{schema}.{name} on PostgreSQL {major}"
            );
        }
    }
}

#[tokio::test]
async fn function_row_estimate() {
    for &major in COMPILED_MAJORS {
        let database_name = "function_row_estimate";
        let docker = reference_docker(major, database_name)
            .await
            .expect("the database starts");
        let mut conn: PgConnection =
            establish_connection(docker.port, database_name).expect("the connection opens");
        conn.batch_execute(
            "
            CREATE FUNCTION public.scalar() RETURNS INT
                LANGUAGE sql AS 'SELECT 1';
            CREATE FUNCTION public.unsized() RETURNS SETOF INT
                LANGUAGE sql AS 'SELECT 1';
            CREATE FUNCTION public.sized_later() RETURNS SETOF INT
                LANGUAGE sql AS 'SELECT 1';
            ALTER FUNCTION public.sized_later() ROWS 10;
            ",
        )
        .expect("the function fixture applies");

        let database: PgDieselDatabase = PgDieselDatabaseBuilder::default()
            .connection(&mut conn)
            .catalog(database_name)
            .schema("public")
            .try_into()
            .expect("the public schema loads");
        let cases: [(&str, &str, &[&str], Option<f32>); 4] = [
            ("public", "scalar", &[], None),
            ("public", "unsized", &[], Some(1000.0)),
            ("public", "sized_later", &[], Some(10.0)),
            ("pg_catalog", "unnest", &["anyarray"], Some(100.0)),
        ];
        for (schema, name, arguments, estimated_rows) in cases {
            let function = function(&database, schema, name, arguments);
            assert_eq!(
                function.estimated_rows(),
                estimated_rows,
                "{schema}.{name} on PostgreSQL {major}"
            );
        }
    }
}

/// A function name, its argument types and the default each input argument
/// prints.
type DefaultsCase<'a> = (&'a str, &'a [&'a str], &'a [Option<&'a str>]);

#[tokio::test]
async fn function_argument_defaults() {
    for &major in COMPILED_MAJORS {
        let database_name = "function_argument_defaults";
        let docker = reference_docker(major, database_name)
            .await
            .expect("the database starts");
        let mut conn: PgConnection =
            establish_connection(docker.port, database_name).expect("the connection opens");
        conn.batch_execute(
            "
            CREATE FUNCTION public.f(a integer, OUT total integer, b integer DEFAULT NULL)
                LANGUAGE sql AS 'SELECT a';
            CREATE FUNCTION public.labelled(a integer DEFAULT 1, label text DEFAULT 'reader, writer')
                RETURNS integer LANGUAGE sql AS 'SELECT a';
            CREATE FUNCTION public.rows_from(x integer DEFAULT 2) RETURNS TABLE (y integer)
                LANGUAGE sql AS 'SELECT x';
            CREATE FUNCTION public.no_defaults(a integer) RETURNS integer
                LANGUAGE sql AS 'SELECT a';
            ",
        )
        .expect("the function fixture applies");

        let database: PgDieselDatabase = PgDieselDatabaseBuilder::default()
            .connection(&mut conn)
            .catalog(database_name)
            .schema("public")
            .try_into()
            .expect("the public schema loads");
        let cases: [DefaultsCase<'_>; 4] = [
            (
                "f",
                &["integer", "integer", "integer"],
                &[None, Some("NULL::INTEGER")],
            ),
            (
                "labelled",
                &["integer", "text"],
                &[Some("1"), Some("'reader, writer'::TEXT")],
            ),
            ("rows_from", &["integer"], &[Some("2")]),
            ("no_defaults", &["integer"], &[None]),
        ];
        for (name, arguments, expected) in cases {
            let function = function(&database, "public", name, arguments);
            let defaults: Vec<Option<String>> = function
                .argument_defaults()
                .map(|default| default.map(ToString::to_string))
                .collect();
            assert_eq!(
                defaults,
                expected
                    .iter()
                    .map(|default| default.map(str::to_owned))
                    .collect::<Vec<_>>(),
                "public.{name} on PostgreSQL {major}"
            );
        }
    }
}

/// The name, character length, precision and scale `declared` answers.
fn type_facts(
    declared: &PgDataType,
    database: &PgDieselDatabase,
) -> (String, Option<u64>, Option<u64>, Option<i64>) {
    (
        declared.name(database).into_owned(),
        declared.max_character_length(database),
        declared.numeric_precision(database),
        declared.numeric_scale(database),
    )
}

#[tokio::test]
async fn function_declared_types() {
    for &major in COMPILED_MAJORS {
        let database_name = "function_declared_types";
        let docker = reference_docker(major, database_name)
            .await
            .expect("the database starts");
        let mut conn: PgConnection =
            establish_connection(docker.port, database_name).expect("the connection opens");
        conn.batch_execute(
            "
            CREATE FUNCTION public.coded(
                code VARCHAR(3), OUT amount NUMERIC(5,2), OUT label VARCHAR(4)
            ) LANGUAGE sql AS 'SELECT 1.5, ''ab''';
            CREATE FUNCTION public.labelled(code VARCHAR(3)) RETURNS SETOF VARCHAR(4)
                LANGUAGE sql AS 'SELECT code';
            CREATE FUNCTION public.priced() RETURNS TABLE (code VARCHAR(3), amount NUMERIC(5,2))
                LANGUAGE sql AS 'SELECT ''ab'', 1.5';
            ",
        )
        .expect("the function fixture applies");

        let database: PgDieselDatabase = PgDieselDatabaseBuilder::default()
            .connection(&mut conn)
            .catalog(database_name)
            .schema("public")
            .try_into()
            .expect("the public schema loads");
        let unmodified = |name: &str| (name.to_owned(), None, None, None);

        // `pg_proc` keeps no type modifier, so every declared type is unmodified.
        let coded = function(
            &database,
            "public",
            "coded",
            &["character varying", "numeric", "character varying"],
        );
        assert_eq!(
            coded
                .argument_types(&database)
                .map(|declared| type_facts(declared, &database))
                .collect::<Vec<_>>(),
            [
                unmodified("character varying"),
                unmodified("numeric"),
                unmodified("character varying"),
            ],
            "PostgreSQL {major}"
        );
        assert_eq!(
            coded.return_type(&database),
            None,
            "several output arguments declare no return type on PostgreSQL {major}"
        );

        let labelled = function(&database, "public", "labelled", &["character varying"]);
        assert_eq!(
            labelled
                .return_type(&database)
                .map(|declared| type_facts(declared, &database)),
            Some(unmodified("character varying")),
            "a set answers its element type on PostgreSQL {major}"
        );

        let priced = function(&database, "public", "priced", &[]);
        assert_eq!(
            priced
                .returned_columns(&database)
                .map(|(column, declared)| (
                    column.name().to_owned(),
                    type_facts(declared, &database)
                ))
                .collect::<Vec<_>>(),
            [
                ("code".to_owned(), unmodified("character varying")),
                ("amount".to_owned(), unmodified("numeric")),
            ],
            "PostgreSQL {major}"
        );
        assert_eq!(
            priced
                .return_type(&database)
                .map(|declared| declared.name(&database).into_owned()),
            Some("record".to_owned()),
            "`RETURNS TABLE` answers the type `prorettype` stores on PostgreSQL {major}"
        );
    }
}

#[tokio::test]
async fn view_privileges() {
    for &major in COMPILED_MAJORS {
        let database_name = "view_privileges";
        let docker = reference_docker(major, database_name)
            .await
            .expect("the database starts");
        let mut conn: PgConnection =
            establish_connection(docker.port, database_name).expect("the connection opens");
        conn.batch_execute(
            "
            CREATE ROLE app;
            CREATE ROLE mover;
            CREATE TABLE public.resources (id INT PRIMARY KEY, parent_id INT);
            CREATE VIEW public.resource_moves AS
                SELECT id, parent_id FROM public.resources WHERE parent_id > 0;
            ALTER VIEW public.resource_moves OWNER TO mover;
            GRANT SELECT, UPDATE (parent_id) ON public.resource_moves TO app;
            CREATE VIEW public.trimmed AS SELECT id FROM public.resources;
            ALTER VIEW public.trimmed OWNER TO mover;
            REVOKE TRUNCATE, TRIGGER ON public.trimmed FROM mover;
            ",
        )
        .expect("the view fixture applies");

        let database: PgDieselDatabase = PgDieselDatabaseBuilder::default()
            .connection(&mut conn)
            .catalog(database_name)
            .schema("public")
            .try_into()
            .expect("the public schema loads");
        let view = |name: &str| {
            database
                .views()
                .find(|view| view.view_name() == name)
                .unwrap_or_else(|| panic!("the view {name} is recorded"))
        };
        let owner_privileges = |name: &str| {
            ViewLike::owner_privileges(view(name), &database)
                .expect("in database")
                .map(ToString::to_string)
                .collect::<Vec<_>>()
        };
        let mut every = vec![
            "SELECT",
            "INSERT",
            "UPDATE",
            "DELETE",
            "TRUNCATE",
            "REFERENCES",
            "TRIGGER",
        ];
        if major >= 17 {
            every.push("MAINTAIN");
        }
        assert_eq!(
            owner_privileges("resource_moves"),
            every,
            "an untouched owner entry holds every privilege on PostgreSQL {major}"
        );
        every.retain(|privilege| !matches!(*privilege, "TRUNCATE" | "TRIGGER"));
        assert_eq!(
            owner_privileges("trimmed"),
            every,
            "a revoke takes from the owner's entry on PostgreSQL {major}"
        );

        let resource_moves = view("resource_moves");
        let app = resource_moves
            .privileges(
                database.role("app").expect("the role is recorded"),
                &database,
            )
            .expect("in database");
        assert!(app.select.on_table(), "PostgreSQL {major}");
        assert!(!app.update.on_column(0), "PostgreSQL {major}");
        assert!(
            app.update.on_column(1),
            "a column grant on a view holds on the column it names on PostgreSQL {major}"
        );
        assert!(!app.delete, "PostgreSQL {major}");
        let owner = resource_moves
            .privileges(
                database.role("mover").expect("the role is recorded"),
                &database,
            )
            .expect("in database");
        assert!(
            owner.insert.on_table() && owner.update.on_table() && owner.delete,
            "the owner holds its own entry on PostgreSQL {major}"
        );
    }
}

/// Returns the keywords of the privileges `held` answers on the whole
/// relation.
fn whole_relation_privileges<Column: PartialEq>(
    held: &TablePrivileges<Column>,
) -> Vec<&'static str> {
    [
        ("SELECT", held.select.on_table()),
        ("INSERT", held.insert.on_table()),
        ("UPDATE", held.update.on_table()),
        ("DELETE", held.delete),
        ("TRUNCATE", held.truncate),
        ("REFERENCES", held.references.on_table()),
        ("TRIGGER", held.trigger),
        ("MAINTAIN", held.maintain),
    ]
    .into_iter()
    .filter_map(|(keyword, holds)| holds.then_some(keyword))
    .collect()
}

#[tokio::test]
async fn grant_all_on_views_and_foreign_tables() {
    for &major in COMPILED_MAJORS {
        let database_name = "grant_all_relations";
        let docker = reference_docker(major, database_name)
            .await
            .expect("the database starts");
        let mut conn: PgConnection =
            establish_connection(docker.port, database_name).expect("the connection opens");
        conn.batch_execute(
            "
            CREATE ROLE writer;
            CREATE ROLE holder;
            CREATE EXTENSION file_fdw;
            CREATE SERVER files FOREIGN DATA WRAPPER file_fdw;
            CREATE SCHEMA app;
            CREATE TABLE app.base (id INT PRIMARY KEY);
            CREATE VIEW app.shown AS SELECT id FROM app.base;
            CREATE MATERIALIZED VIEW app.stored AS SELECT id FROM app.base;
            CREATE FOREIGN TABLE app.remote (id INT)
                SERVER files OPTIONS (filename '/dev/null');
            GRANT SELECT, INSERT, UPDATE, DELETE
                ON app.shown, app.stored, app.remote TO writer;
            GRANT ALL ON app.shown, app.stored, app.remote TO holder;
            ",
        )
        .expect("the grant fixture applies");

        let database: PgDieselDatabase = PgDieselDatabaseBuilder::default()
            .connection(&mut conn)
            .catalog(database_name)
            .schema("app")
            .try_into()
            .expect("the app schema loads");
        let role = |name: &str| database.role(name).expect("the role is recorded");

        let view_answers = database
            .views()
            .chain(database.materialized_views())
            .map(|view| {
                let held = |name: &str| {
                    whole_relation_privileges(
                        &view.privileges(role(name), &database).expect("in database"),
                    )
                };
                (view.view_name(), held("writer"), held("holder"))
            });
        let table_answers = database.foreign_tables().map(|table| {
            let held = |name: &str| {
                whole_relation_privileges(
                    &table
                        .privileges(role(name), &database)
                        .expect("in database"),
                )
            };
            (table.table_name(), held("writer"), held("holder"))
        });
        let mut relations = BTreeSet::new();
        for (name, writer, holder) in view_answers.chain(table_answers) {
            assert_eq!(
                writer,
                ["SELECT", "INSERT", "UPDATE", "DELETE"],
                "only the granted privileges are held on {name} on PostgreSQL {major}"
            );
            assert!(
                ["TRUNCATE", "REFERENCES", "TRIGGER"]
                    .iter()
                    .all(|keyword| holder.contains(keyword)),
                "`GRANT ALL` hands every privilege on {name} on PostgreSQL {major}"
            );
            relations.insert(name);
        }
        assert_eq!(relations, BTreeSet::from(["remote", "shown", "stored"]));

        let folded = database
            .table_grants()
            .filter(GrantLike::is_all_privileges)
            .count();
        assert_eq!(
            folded, 3,
            "each `GRANT ALL` reads back as one grant on PostgreSQL {major}"
        );
    }
}

#[tokio::test]
async fn sequence_privileges() {
    for &major in COMPILED_MAJORS {
        let database_name = "sequence_privileges";
        let docker = reference_docker(major, database_name)
            .await
            .expect("the database starts");
        let mut conn: PgConnection =
            establish_connection(docker.port, database_name).expect("the connection opens");
        conn.batch_execute(
            "
            CREATE ROLE mover;
            CREATE SEQUENCE public.ticket_seq;
            ALTER SEQUENCE public.ticket_seq OWNER TO mover;
            CREATE SEQUENCE public.trimmed_seq;
            ALTER SEQUENCE public.trimmed_seq OWNER TO mover;
            REVOKE UPDATE ON SEQUENCE public.trimmed_seq FROM mover;
            CREATE TABLE public.notes (id SERIAL PRIMARY KEY);
            ALTER TABLE public.notes OWNER TO mover;
            ",
        )
        .expect("the sequence fixture applies");

        let database: PgDieselDatabase = PgDieselDatabaseBuilder::default()
            .connection(&mut conn)
            .catalog(database_name)
            .schema("public")
            .try_into()
            .expect("the public schema loads");
        let sequence = |name: &str| {
            database
                .sequences()
                .find(|sequence| sequence.sequence_name() == name)
                .unwrap_or_else(|| panic!("the sequence {name} is recorded"))
        };
        let held = |name: &str| {
            SequenceLike::authorization_privileges(sequence(name))
                .map(ToString::to_string)
                .collect::<Vec<_>>()
        };
        for name in ["ticket_seq", "trimmed_seq", "notes_id_seq"] {
            assert_eq!(
                SequenceLike::authorization(sequence(name)),
                Some("mover"),
                "{name} is owned by the role its owner change named on PostgreSQL {major}"
            );
        }
        assert_eq!(
            held("ticket_seq"),
            ["USAGE", "SELECT", "UPDATE"],
            "an untouched owner entry holds every privilege on PostgreSQL {major}"
        );
        assert_eq!(
            held("notes_id_seq"),
            ["USAGE", "SELECT", "UPDATE"],
            "a table owner change hands its sequence's entry over on PostgreSQL {major}"
        );
        assert_eq!(
            held("trimmed_seq"),
            ["USAGE", "SELECT"],
            "a revoke takes from the owner's entry on PostgreSQL {major}"
        );

        let trimmed = sequence("trimmed_seq")
            .privileges(
                database.role("mover").expect("the role is recorded"),
                &database,
            )
            .expect("in database");
        assert!(
            trimmed.usage && trimmed.select && !trimmed.update,
            "the owner holds what its own entry keeps on PostgreSQL {major}"
        );
    }
}

#[tokio::test]
async fn object_comments() {
    for &major in COMPILED_MAJORS {
        let database_name = "object_comments";
        let docker = reference_docker(major, database_name)
            .await
            .expect("the database starts");
        let mut conn: PgConnection =
            establish_connection(docker.port, database_name).expect("the connection opens");
        conn.batch_execute(
            "
            CREATE TYPE public.mood AS ENUM ('happy');
            COMMENT ON TYPE public.mood IS 'how one feels';
            CREATE TYPE public.pair AS (a INTEGER, b INTEGER);
            CREATE DOMAIN public.positive AS INTEGER
                CONSTRAINT positive_sign CHECK (VALUE > 0)
                CONSTRAINT positive_nonzero CHECK (VALUE <> 0);
            COMMENT ON DOMAIN public.positive IS 'a count';
            COMMENT ON CONSTRAINT positive_sign ON DOMAIN public.positive IS 'above zero';
            CREATE SEQUENCE public.tickets;
            COMMENT ON SEQUENCE public.tickets IS 'ticket numbers';
            CREATE TABLE public.notes (id SERIAL CONSTRAINT notes_key PRIMARY KEY, body TEXT);
            COMMENT ON CONSTRAINT notes_key ON public.notes IS 'one note per id';
            COMMENT ON INDEX public.notes_key IS 'note lookup';
            CREATE INDEX notes_by_body ON public.notes (body);
            CREATE TABLE public.events (id INTEGER) PARTITION BY RANGE (id);
            CREATE INDEX events_by_id ON public.events (id);
            COMMENT ON INDEX public.events_by_id IS 'events in order';
            CREATE TABLE public.events_low PARTITION OF public.events
                FOR VALUES FROM (0) TO (10);
            ",
        )
        .expect("the comment fixture applies");

        let database: PgDieselDatabase = PgDieselDatabaseBuilder::default()
            .connection(&mut conn)
            .catalog(database_name)
            .schema("public")
            .try_into()
            .expect("the public schema loads");
        type_and_domain_comments(&database, major);
        sequence_and_index_comments(&database, major);
    }
}

/// The schema and name of each domain a value of `data_type` is checked by,
/// outermost first.
fn domain_chain(database: &PgDieselDatabase, data_type: &PgDataType) -> Vec<String> {
    std::iter::successors(data_type.domain(database), |domain| {
        DomainLike::data_type(*domain, database).domain(database)
    })
    .map(|domain| format!("{}.{}", domain.schema(), domain.name()))
    .collect()
}

/// A domain type answers its domain wherever it is declared, a schema the
/// read leaves out included, and every other type answers none.
#[tokio::test]
async fn domain_types_answer_their_domain() {
    for &major in COMPILED_MAJORS {
        let database_name = "domain_types_answer_their_domain";
        let docker = reference_docker(major, database_name)
            .await
            .expect("the database starts");
        let mut conn: PgConnection =
            establish_connection(docker.port, database_name).expect("the connection opens");
        conn.batch_execute(
            r#"
        CREATE SCHEMA app;
        CREATE SCHEMA "Shared";
        CREATE FUNCTION "Shared".ok(x TEXT) RETURNS BOOLEAN
            LANGUAGE sql IMMUTABLE AS 'SELECT x <> ''''';
        CREATE DOMAIN "Shared"."Tag" AS TEXT CONSTRAINT tag_ok CHECK ("Shared".ok(VALUE));
        COMMENT ON DOMAIN "Shared"."Tag" IS 'a tag';
        COMMENT ON CONSTRAINT tag_ok ON DOMAIN "Shared"."Tag" IS 'not empty';
        CREATE DOMAIN "Shared".doc_tag AS INTEGER;
        CREATE DOMAIN app.doc_tag AS "Shared"."Tag" CHECK (VALUE <> 'none');
        CREATE TYPE "Shared".unread AS (label TEXT);
        CREATE DOMAIN "Shared".unread_domain AS "Shared".unread;
        CREATE TABLE app.docs (
            id TEXT PRIMARY KEY,
            tag app.doc_tag,
            shared "Shared"."Tag",
            number "Shared".doc_tag,
            tags app.doc_tag[]
        );
        CREATE FUNCTION app.docs_tagged(wanted app.doc_tag) RETURNS SETOF TEXT
            LANGUAGE sql STABLE SECURITY DEFINER
            AS 'SELECT id FROM app.docs WHERE id = wanted';
        "#,
        )
        .expect("the domain fixture applies");

        for selected in [false, true] {
            let mut builder = PgDieselDatabaseBuilder::default()
                .connection(&mut conn)
                .catalog(database_name)
                .schema("app");
            if selected {
                builder = builder.tables([("app", "docs")]);
            }
            let database: PgDieselDatabase = builder.try_into().expect("the database builds");

            assert_eq!(
                database
                    .domains()
                    .map(|domain| format!("{}.{}", domain.schema(), domain.name()))
                    .collect::<Vec<_>>(),
                ["app.doc_tag"],
                "only the read schemas list their domains"
            );

            let docs = table(&database, "docs");
            let chains: Vec<(&str, Vec<String>)> = docs
                .columns(&database)
                .expect("in database")
                .map(|column| {
                    (
                        column.column_name(),
                        domain_chain(&database, column.data_type(&database)),
                    )
                })
                .collect();
            let nested = || vec!["app.doc_tag".to_owned(), "Shared.Tag".to_owned()];
            assert_eq!(
                chains,
                [
                    ("id", vec![]),
                    ("tag", nested()),
                    ("shared", vec!["Shared.Tag".to_owned()]),
                    ("number", vec!["Shared.doc_tag".to_owned()]),
                    ("tags", vec![]),
                ],
                "PostgreSQL {major}, selected tables {selected}"
            );
            let column = |name: &str| {
                docs.columns(&database)
                    .expect("in database")
                    .find(|column| column.column_name() == name)
                    .expect("the column is recorded")
                    .data_type(&database)
            };
            let element = column("tags").array_element(&database).expect("an array");
            assert_eq!(domain_chain(&database, element), nested());

            let parameter = function(&database, "app", "docs_tagged", &["app.doc_tag"])
                .argument_types(&database)
                .next()
                .expect("one parameter");
            let listed = parameter.domain(&database).expect("a domain");
            assert!(
                std::ptr::eq(listed, database.domains().next().expect("one domain")),
                "the domain answered is the one the database lists"
            );

            unlisted_domain_expressions(
                &database,
                column("shared").domain(&database).expect("a domain"),
            );
        }
    }
}

/// Checks that the check of `domain`, whose schema was not read, resolves its
/// call and keeps its comments as that of a listed domain does.
fn unlisted_domain_expressions(database: &PgDieselDatabase, domain: &PgDomainEntry) {
    let check = DomainLike::check_expressions(domain)
        .next()
        .expect("one check");
    assert_eq!(
        reached(domain.functions_reached_by(first_call(check, "ok"), database)),
        ["Shared.ok"]
    );
    assert!(
        domain
            .expression_bindings(database)
            .expect("in database")
            .is_some()
    );
    assert_eq!(domain.domain_doc(database), Ok(Some("a tag")));
    assert_eq!(
        domain
            .constraints(database)
            .expect("in database")
            .map(|constraint| constraint.constraint_doc(database).expect("in database"))
            .collect::<Vec<_>>(),
        [Some("not empty")]
    );
}

/// Checks the comments of the types and the domain the `object_comments`
/// fixture documents, read from a server of `major`.
fn type_and_domain_comments(database: &PgDieselDatabase, major: u32) {
    let user_defined_type = |name: &str| {
        database
            .user_defined_types()
            .find(|user_defined_type| user_defined_type.name() == name)
            .unwrap_or_else(|| panic!("the type {name} is recorded"))
    };
    let mood = user_defined_type("mood");
    assert_eq!(mood.type_doc(database), Ok(Some("how one feels")));
    assert_eq!(user_defined_type("pair").type_doc(database), Ok(None));
    assert_eq!(
        mood.clone().type_doc(database),
        Err(ObjectKind::Type.not_in_database("mood")),
        "a copy of a type is not the type the database holds on PostgreSQL {major}"
    );

    let domain = database
        .domains()
        .find(|domain| DomainLike::name(*domain) == "positive")
        .expect("the domain is recorded");
    assert_eq!(domain.domain_doc(database), Ok(Some("a count")));
    let constraints: Vec<(String, String, Option<&str>)> = domain
        .constraints(database)
        .expect("in database")
        .map(|constraint| {
            (
                constraint.name().to_owned(),
                constraint
                    .expression()
                    .to_string()
                    .trim_matches(['(', ')'])
                    .to_owned(),
                constraint.constraint_doc(database).expect("in database"),
            )
        })
        .collect();
    assert_eq!(
        constraints,
        [
            (
                "positive_sign".to_owned(),
                "VALUE > 0".to_owned(),
                Some("above zero")
            ),
            ("positive_nonzero".to_owned(), "VALUE <> 0".to_owned(), None),
        ],
        "each check keeps its declaration position, its expression and its own comment apart from the domain's on PostgreSQL {major}"
    );
    let checks: Vec<String> = domain
        .check_expressions()
        .map(|check| check.to_string().trim_matches(['(', ')']).to_owned())
        .collect();
    assert_eq!(
        checks,
        ["VALUE > 0", "VALUE <> 0"],
        "the check expressions follow declaration order on PostgreSQL {major}"
    );
    let detached = domain.clone();
    let absent = ObjectKind::Domain.not_in_database("positive");
    assert_eq!(detached.domain_doc(database).err().as_ref(), Some(&absent));
    assert_eq!(detached.constraints(database).err(), Some(absent));
}

/// Checks the comments of the sequences and the indexes the
/// `object_comments` fixture documents, read from a server of `major`.
fn sequence_and_index_comments(database: &PgDieselDatabase, major: u32) {
    let sequence = |name: &str| {
        database
            .sequences()
            .find(|sequence| sequence.sequence_name() == name)
            .unwrap_or_else(|| panic!("the sequence {name} is recorded"))
    };
    assert_eq!(
        sequence("tickets").sequence_doc(database),
        Ok(Some("ticket numbers"))
    );
    assert_eq!(
        sequence("notes_id_seq").sequence_doc(database),
        Ok(None),
        "a SERIAL sequence starts undocumented on PostgreSQL {major}"
    );
    assert_eq!(
        sequence("tickets").clone().sequence_doc(database),
        Err(ObjectKind::Sequence.not_in_database("public.tickets"))
    );

    let key = table(database, "notes")
        .unique_indices(database)
        .expect("in database")
        .find(|index| IndexLike::name(*index) == Some("notes_key"))
        .expect("the primary key index is recorded");
    assert_eq!(key.index_doc(database), Ok(Some("note lookup")));
    assert_eq!(
        key.constraint_doc(database),
        Ok(Some("one note per id")),
        "the index behind a key keeps its comment apart from the constraint's on PostgreSQL {major}"
    );
    let index_doc = |relation: &str, name: &str| {
        table(database, relation)
            .indices(database)
            .expect("in database")
            .find(|index| IndexLike::name(*index) == Some(name))
            .unwrap_or_else(|| panic!("the index {name} on {relation} is recorded"))
            .index_doc(database)
            .expect("in database")
    };
    assert_eq!(index_doc("notes", "notes_by_body"), None);
    assert_eq!(index_doc("events", "events_by_id"), Some("events in order"));
    assert_eq!(
        index_doc("events_low", "events_low_id_idx"),
        None,
        "the index a partition gets from its parent's starts undocumented on PostgreSQL {major}"
    );
}

#[tokio::test]
async fn function_extension_membership() {
    for &major in COMPILED_MAJORS {
        let database_name = "function_extension_membership";
        let docker = reference_docker(major, database_name)
            .await
            .expect("the database starts");
        let mut conn: PgConnection =
            establish_connection(docker.port, database_name).expect("the connection opens");
        conn.batch_execute(
            r#"
            CREATE EXTENSION "uuid-ossp";
            CREATE FUNCTION public.mine() RETURNS INT
                LANGUAGE sql AS 'SELECT 1';
            CREATE FUNCTION public.tied() RETURNS INT
                LANGUAGE sql AS 'SELECT 1';
            ALTER FUNCTION public.tied() DEPENDS ON EXTENSION "uuid-ossp";
            "#,
        )
        .expect("the function fixture applies");

        let database: PgDieselDatabase = PgDieselDatabaseBuilder::default()
            .connection(&mut conn)
            .catalog(database_name)
            .schema("public")
            .try_into()
            .expect("the public schema loads");
        let cases: [(&str, &str, &[&str], Option<&str>); 5] = [
            ("public", "uuid_generate_v4", &[], Some("uuid-ossp")),
            ("pg_catalog", "plpgsql_call_handler", &[], Some("plpgsql")),
            ("public", "mine", &[], None),
            ("public", "tied", &[], None),
            ("pg_catalog", "lower", &["text"], None),
        ];
        for (schema, name, arguments, extension) in cases {
            let function = function(&database, schema, name, arguments);
            assert_eq!(
                function
                    .extension(&database)
                    .expect("the function is loaded")
                    .map(ExtensionLike::name),
                extension,
                "{schema}.{name} on PostgreSQL {major}"
            );
        }
    }
}

#[tokio::test]
async fn table_view_and_type_extension_membership() {
    for &major in COMPILED_MAJORS {
        let database_name = "table_view_and_type_extension_membership";
        let docker = reference_docker(major, database_name)
            .await
            .expect("the database starts");
        let mut conn: PgConnection =
            establish_connection(docker.port, database_name).expect("the connection opens");
        conn.batch_execute(
            r#"
            CREATE EXTENSION "uuid-ossp";
            CREATE TABLE public.member_table (id INT);
            CREATE TABLE public.own_table (id INT);
            CREATE VIEW public.member_view AS SELECT 1 AS id;
            CREATE VIEW public.own_view AS SELECT 1 AS id;
            CREATE MATERIALIZED VIEW public.member_snapshot AS SELECT 1 AS id;
            CREATE MATERIALIZED VIEW public.own_snapshot AS SELECT 1 AS id;
            CREATE TYPE public.member_enum AS ENUM ('a');
            CREATE TYPE public.member_pair AS (x INT, y INT);
            CREATE TYPE public.own_pair AS (x INT, y INT);
            ALTER EXTENSION "uuid-ossp" ADD TABLE public.member_table;
            ALTER EXTENSION "uuid-ossp" ADD VIEW public.member_view;
            ALTER EXTENSION "uuid-ossp" ADD MATERIALIZED VIEW public.member_snapshot;
            ALTER EXTENSION "uuid-ossp" ADD TYPE public.member_enum;
            ALTER EXTENSION "uuid-ossp" ADD TYPE public.member_pair;
            "#,
        )
        .expect("the membership fixture applies");

        let database: PgDieselDatabase = PgDieselDatabaseBuilder::default()
            .connection(&mut conn)
            .catalog(database_name)
            .schema("public")
            .try_into()
            .expect("the public schema loads");
        let mut owners: Vec<(&str, Option<&str>)> = Vec::new();
        for table in database.tables() {
            let extension = table.extension(&database).expect("the table is loaded");
            owners.push((table.table_name(), extension.map(ExtensionLike::name)));
        }
        for view in database.views().chain(database.materialized_views()) {
            let extension = view.extension(&database).expect("the view is loaded");
            owners.push((view.view_name(), extension.map(ExtensionLike::name)));
        }
        for user_type in database.user_defined_types() {
            let extension = user_type.extension(&database).expect("the type is loaded");
            owners.push((
                UserDefinedTypeLike::name(user_type),
                extension.map(ExtensionLike::name),
            ));
        }
        for member in [
            "spatial_ref_sys",
            "geometry_columns",
            "geography_columns",
            "geometry",
        ] {
            assert!(
                owners.contains(&(member, Some("postgis"))),
                "{member} on PostgreSQL {major}: {owners:?}"
            );
        }
        owners.retain(|(name, _)| name.starts_with("member_") || name.starts_with("own_"));
        owners.sort_unstable();
        assert_eq!(
            owners,
            [
                ("member_enum", Some("uuid-ossp")),
                ("member_pair", Some("uuid-ossp")),
                ("member_snapshot", Some("uuid-ossp")),
                ("member_table", Some("uuid-ossp")),
                ("member_view", Some("uuid-ossp")),
                ("own_pair", None),
                ("own_snapshot", None),
                ("own_table", None),
                ("own_view", None),
            ],
            "PostgreSQL {major}"
        );
    }
}

/// Each holder in `grants`, `PUBLIC` spelled so, beside the privileges it held
/// and the ones it held with grant option, every one printed as SQL.
fn installed<'db>(
    grants: impl Iterator<Item = ExtensionGrant<'db>>,
) -> BTreeMap<String, (Vec<String>, Vec<String>)> {
    grants
        .map(|grant| {
            let holder = match grant.holder() {
                PrivilegeHolder::Public => "PUBLIC".to_owned(),
                PrivilegeHolder::Role(role) => role.to_string(),
                PrivilegeHolder::SessionPrincipal(principal) => {
                    panic!("an access list names a stored role, never {principal:?}")
                }
            };
            let printed = |actions: &[Action]| actions.iter().map(ToString::to_string).collect();
            (
                holder,
                (printed(grant.privileges()), printed(grant.grantable())),
            )
        })
        .collect()
}

/// Extension members beside a table no extension owns, with grants made before
/// and after each joined its extension. The install script of
/// `pg_stat_statements` grants `SELECT` on its view to `PUBLIC` and revokes
/// `EXECUTE` on its reset function.
const INSTALLED_PRIVILEGES: &str = r#"
CREATE ROLE install_owner;
CREATE ROLE install_reader;
CREATE EXTENSION pg_stat_statements SCHEMA public;
CREATE EXTENSION "uuid-ossp" SCHEMA public;
CREATE TABLE public.member_table (id INT, label TEXT);
CREATE TABLE public.untouched_table (id INT);
CREATE TABLE public.own_table (id INT);
CREATE MATERIALIZED VIEW public.member_snapshot AS SELECT 1 AS id;
ALTER TABLE public.untouched_table OWNER TO install_owner;
GRANT SELECT ON public.member_table TO install_reader WITH GRANT OPTION;
GRANT UPDATE (label) ON public.member_table TO install_reader;
GRANT SELECT ON public.member_snapshot TO install_reader;
ALTER EXTENSION "uuid-ossp" ADD TABLE public.member_table;
ALTER EXTENSION "uuid-ossp" ADD TABLE public.untouched_table;
ALTER EXTENSION "uuid-ossp" ADD MATERIALIZED VIEW public.member_snapshot;

GRANT INSERT ON public.member_table, public.own_table TO PUBLIC;
GRANT DELETE ON public.pg_stat_statements TO install_reader;
GRANT EXECUTE ON FUNCTION public.pg_stat_statements_reset TO PUBLIC;
REVOKE EXECUTE ON FUNCTION public.uuid_generate_v4 FROM PUBLIC;
"#;

#[tokio::test]
async fn privileges_an_extension_was_installed_with() {
    for &major in COMPILED_MAJORS {
        let database_name = "privileges_an_extension_was_installed_with";
        let docker = reference_docker(major, database_name)
            .await
            .expect("the database starts");
        let mut conn: PgConnection =
            establish_connection(docker.port, database_name).expect("the connection opens");
        conn.batch_execute(INSTALLED_PRIVILEGES)
            .expect("the installation fixture applies");

        let database: PgDieselDatabase = PgDieselDatabaseBuilder::default()
            .connection(&mut conn)
            .catalog(database_name)
            .schema("public")
            .try_into()
            .expect("the public schema loads");

        let held = |privileges: &[&str], grantable: &[&str]| {
            let owned = |names: &[&str]| names.iter().map(ToString::to_string).collect();
            Some::<(Vec<String>, Vec<String>)>((owned(privileges), owned(grantable)))
        };
        let on_table = |name| {
            let privileges = table(&database, name).extension_privileges(&database);
            installed(privileges.expect("the table is loaded"))
        };
        let on_view = |name| {
            let view = database
                .views()
                .chain(database.materialized_views())
                .find(|view| view.view_name() == name)
                .expect("the view is recorded");
            installed(
                view.extension_privileges(&database)
                    .expect("the view is loaded"),
            )
        };
        let on_function = |name| {
            let function = database
                .functions()
                .find(|function| function.name() == name)
                .expect("the function is recorded");
            installed(
                function
                    .extension_privileges(&database)
                    .expect("the function is loaded"),
            )
        };

        let member = on_table("member_table");
        assert_eq!(member.len(), 2, "PostgreSQL {major}: {member:?}");
        assert_eq!(
            member.get("install_reader").cloned(),
            held(&["SELECT", r#"UPDATE ("label")"#], &["SELECT"]),
            "PostgreSQL {major}"
        );
        let untouched = on_table("untouched_table");
        assert_eq!(untouched.len(), 1, "PostgreSQL {major}: {untouched:?}");
        assert!(
            untouched["install_owner"].0.contains(&"INSERT".to_owned()),
            "the owner starts with every privilege on PostgreSQL {major}: {untouched:?}"
        );
        assert_eq!(on_table("own_table"), BTreeMap::new(), "PostgreSQL {major}");

        let statements = on_view("pg_stat_statements");
        assert_eq!(statements.len(), 2, "PostgreSQL {major}: {statements:?}");
        assert_eq!(
            statements.get("PUBLIC").cloned(),
            held(&["SELECT"], &[]),
            "PostgreSQL {major}"
        );
        assert_eq!(
            on_view("member_snapshot").get("install_reader").cloned(),
            held(&["SELECT"], &[]),
            "PostgreSQL {major}"
        );

        let reset = on_function("pg_stat_statements_reset");
        assert_eq!(reset.len(), 1, "PostgreSQL {major}: {reset:?}");
        assert!(!reset.contains_key("PUBLIC"), "PostgreSQL {major}");
        assert_eq!(
            on_function("uuid_generate_v4").get("PUBLIC").cloned(),
            held(&["EXECUTE"], &[]),
            "PostgreSQL {major}"
        );
        assert_eq!(on_function("lower"), BTreeMap::new(), "PostgreSQL {major}");
    }
}

#[tokio::test]
async fn foreign_key_deferral() {
    for &major in COMPILED_MAJORS {
        let database_name = "foreign_key_deferral";
        let docker = reference_docker(major, database_name)
            .await
            .expect("the database starts");
        let mut conn: PgConnection =
            establish_connection(docker.port, database_name).expect("the connection opens");
        conn.batch_execute(
            "
            CREATE TABLE public.p (id INTEGER PRIMARY KEY);
            CREATE TABLE public.c (
                plain INTEGER REFERENCES public.p (id),
                def INTEGER REFERENCES public.p (id) DEFERRABLE,
                initdef INTEGER REFERENCES public.p (id) INITIALLY DEFERRED
            );
            ",
        )
        .expect("the foreign key fixture applies");

        let database: PgDieselDatabase = PgDieselDatabaseBuilder::default()
            .connection(&mut conn)
            .catalog(database_name)
            .schema("public")
            .try_into()
            .expect("the public schema loads");
        let deferrals: BTreeSet<(&str, ConstraintDeferral)> = table(&database, "c")
            .foreign_keys(&database)
            .expect("in database")
            .map(|key| {
                (
                    key.foreign_key_name().expect("the key is named"),
                    key.deferral(&database),
                )
            })
            .collect();
        assert_eq!(
            deferrals,
            BTreeSet::from([
                ("c_plain_fkey", ConstraintDeferral::NotDeferrable),
                ("c_def_fkey", ConstraintDeferral::InitiallyImmediate),
                ("c_initdef_fkey", ConstraintDeferral::InitiallyDeferred),
            ]),
            "PostgreSQL {major}"
        );
    }
}

#[tokio::test]
async fn keys_and_checks_list_in_creation_order() {
    for &major in COMPILED_MAJORS {
        let database_name = "keys_and_checks_in_creation_order";
        let docker = reference_docker(major, database_name)
            .await
            .expect("the database starts");
        let mut conn: PgConnection =
            establish_connection(docker.port, database_name).expect("the connection opens");
        conn.batch_execute(
            "
            CREATE TABLE public.p (id INTEGER PRIMARY KEY, other INTEGER UNIQUE);
            CREATE TABLE public.c (
                a INTEGER,
                b INTEGER,
                CONSTRAINT zz_fk FOREIGN KEY (a) REFERENCES public.p (id),
                CONSTRAINT zz_check CHECK (a > 0),
                CONSTRAINT aa_check CHECK (b > 0)
            );
            ALTER TABLE public.c ADD CONSTRAINT aa_fk FOREIGN KEY (b) REFERENCES public.p (other);
            ALTER TABLE public.c ADD CONSTRAINT mm_fk FOREIGN KEY (a) REFERENCES public.p (other);
            ALTER TABLE public.c ADD CONSTRAINT mm_check CHECK (a <> b);
            ",
        )
        .expect("the out-of-name-order fixture applies");

        let database: PgDieselDatabase = PgDieselDatabaseBuilder::default()
            .connection(&mut conn)
            .catalog(database_name)
            .schema("public")
            .try_into()
            .expect("the public schema loads");
        let foreign_keys: Vec<&str> = table(&database, "c")
            .foreign_keys(&database)
            .expect("in database")
            .map(|key| key.foreign_key_name().expect("the key is named"))
            .collect();
        assert_eq!(
            foreign_keys,
            ["zz_fk", "aa_fk", "mm_fk"],
            "PostgreSQL {major}"
        );
        let checks: Vec<&str> = table(&database, "c")
            .check_constraints(&database)
            .expect("in database")
            .map(PgCheckConstraint::name)
            .collect();
        assert_eq!(
            checks,
            ["zz_check", "aa_check", "mm_check"],
            "PostgreSQL {major}"
        );
    }
}

#[tokio::test]
async fn constraint_trigger_deferral() {
    for &major in COMPILED_MAJORS {
        let database_name = "constraint_trigger_deferral";
        let docker = reference_docker(major, database_name)
            .await
            .expect("the database starts");
        let mut conn: PgConnection =
            establish_connection(docker.port, database_name).expect("the connection opens");
        conn.batch_execute(
            "
            CREATE TABLE public.parents (id INTEGER PRIMARY KEY);
            CREATE FUNCTION public.f() RETURNS trigger LANGUAGE plpgsql
                AS $$ BEGIN RETURN NULL; END $$;
            CREATE CONSTRAINT TRIGGER deferred AFTER INSERT ON public.parents
                DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION public.f();
            CREATE CONSTRAINT TRIGGER immediate AFTER INSERT ON public.parents
                DEFERRABLE FOR EACH ROW EXECUTE FUNCTION public.f();
            CREATE CONSTRAINT TRIGGER fixed AFTER INSERT ON public.parents
                FOR EACH ROW EXECUTE FUNCTION public.f();
            CREATE TRIGGER plain AFTER INSERT ON public.parents
                FOR EACH ROW EXECUTE FUNCTION public.f();
            CREATE TABLE public.events (id INTEGER) PARTITION BY RANGE (id);
            CREATE TABLE public.events_low PARTITION OF public.events
                FOR VALUES FROM (0) TO (100);
            CREATE CONSTRAINT TRIGGER copied AFTER INSERT ON public.events
                DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION public.f();
            ",
        )
        .expect("the trigger fixture applies");

        let database: PgDieselDatabase = PgDieselDatabaseBuilder::default()
            .connection(&mut conn)
            .catalog(database_name)
            .schema("public")
            .try_into()
            .expect("the public schema loads");
        let deferrals = |relation: &str| -> BTreeSet<(&str, Option<ConstraintDeferral>)> {
            table(&database, relation)
                .triggers(&database)
                .expect("in database")
                .map(|trigger| (TriggerLike::name(trigger), trigger.deferral()))
                .collect()
        };
        assert_eq!(
            deferrals("parents"),
            BTreeSet::from([
                ("deferred", Some(ConstraintDeferral::InitiallyDeferred)),
                ("immediate", Some(ConstraintDeferral::InitiallyImmediate)),
                ("fixed", Some(ConstraintDeferral::NotDeferrable)),
                ("plain", None),
            ]),
            "PostgreSQL {major}"
        );
        for relation in ["events", "events_low"] {
            assert_eq!(
                deferrals(relation),
                BTreeSet::from([("copied", Some(ConstraintDeferral::InitiallyDeferred))]),
                "{relation} on PostgreSQL {major}"
            );
        }
    }
}

#[tokio::test]
async fn trigger_transition_tables() {
    for &major in COMPILED_MAJORS {
        let database_name = "trigger_transition_tables";
        let docker = reference_docker(major, database_name)
            .await
            .expect("the database starts");
        let mut conn: PgConnection =
            establish_connection(docker.port, database_name).expect("the connection opens");
        conn.batch_execute(
            r#"
            CREATE TABLE public.memberships (user_id INTEGER PRIMARY KEY);
            CREATE FUNCTION public.f() RETURNS trigger LANGUAGE plpgsql
                AS $$ BEGIN RETURN NULL; END $$;
            CREATE TRIGGER accept AFTER INSERT ON public.memberships
                REFERENCING NEW TABLE AS new_rows
                FOR EACH STATEMENT EXECUTE FUNCTION public.f();
            CREATE TRIGGER audit AFTER UPDATE ON public.memberships
                REFERENCING NEW TABLE AS "After_Rows" OLD TABLE AS Before_Rows
                FOR EACH STATEMENT EXECUTE FUNCTION public.f();
            CREATE TRIGGER forget AFTER DELETE ON public.memberships
                REFERENCING OLD TABLE AS old_rows
                FOR EACH ROW EXECUTE FUNCTION public.f();
            CREATE TRIGGER plain AFTER INSERT ON public.memberships
                FOR EACH STATEMENT EXECUTE FUNCTION public.f();
            "#,
        )
        .expect("the trigger fixture applies");

        let database: PgDieselDatabase = PgDieselDatabaseBuilder::default()
            .connection(&mut conn)
            .catalog(database_name)
            .schema("public")
            .try_into()
            .expect("the public schema loads");
        let tables: BTreeMap<&str, Vec<TransitionTable<'_>>> = table(&database, "memberships")
            .triggers(&database)
            .expect("in database")
            .map(|trigger| {
                (
                    TriggerLike::name(trigger),
                    trigger.transition_tables().collect(),
                )
            })
            .collect();
        assert_eq!(
            tables,
            BTreeMap::from([
                (
                    "accept",
                    vec![TransitionTable::new(TriggerRow::New, "new_rows", true)]
                ),
                (
                    "audit",
                    vec![
                        TransitionTable::new(TriggerRow::Old, "before_rows", true),
                        TransitionTable::new(TriggerRow::New, "After_Rows", true),
                    ]
                ),
                (
                    "forget",
                    vec![TransitionTable::new(TriggerRow::Old, "old_rows", true)]
                ),
                ("plain", vec![]),
            ]),
            "PostgreSQL {major}"
        );
    }
}

#[tokio::test]
async fn stored_names_keep_their_case() {
    for &major in COMPILED_MAJORS {
        let database_name = "stored_names";
        let docker = reference_docker(major, database_name)
            .await
            .expect("the database starts");
        let mut conn: PgConnection =
            establish_connection(docker.port, database_name).expect("the connection opens");
        conn.batch_execute(
            r#"
            CREATE ROLE admin;
            CREATE ROLE "Admin";
            CREATE ROLE alice;
            GRANT admin TO alice;
            CREATE SCHEMA "Notes";
            CREATE TABLE "Notes".memos (id INTEGER PRIMARY KEY, "Title" TEXT);
            ALTER TABLE "Notes".memos ENABLE ROW LEVEL SECURITY;
            CREATE POLICY readable ON "Notes".memos FOR SELECT TO "Admin" USING (true);
            GRANT SELECT ON "Notes".memos TO "Admin";
            GRANT UPDATE ("Title") ON "Notes".memos TO "Admin";
            CREATE FUNCTION "Notes".f() RETURNS trigger LANGUAGE plpgsql
                AS $$ BEGIN RETURN NEW; END $$;
            CREATE TRIGGER "Retitled" BEFORE UPDATE OF "Title" ON "Notes".memos
                FOR EACH ROW EXECUTE FUNCTION "Notes".f();
            "#,
        )
        .expect("the fixture applies");

        let database: PgDieselDatabase = PgDieselDatabaseBuilder::default()
            .connection(&mut conn)
            .catalog(database_name)
            .schema("Notes")
            .try_into()
            .expect("the Notes schema loads");
        assert!(
            database
                .schemas()
                .any(|(schema, ())| schema.stored_name() == "Notes"),
            "PostgreSQL {major}"
        );
        let memos = table(&database, "memos");

        let policy = memos
            .policies(&database)
            .expect("in database")
            .next()
            .expect("the policy is read");
        let roles: Vec<String> = policy.roles(&database).map(ToString::to_string).collect();
        assert_eq!(roles, ["\"Admin\""], "PostgreSQL {major}");
        let role = |name: &str| database.role(name).expect("the role is read");
        assert_eq!(role("Admin").stored_name(), "Admin", "PostgreSQL {major}");
        assert!(
            policy.applies_to_role(role("Admin"), &database),
            "PostgreSQL {major}"
        );
        assert!(
            !policy.applies_to_role(role("alice"), &database),
            "PostgreSQL {major}"
        );

        let table_grantees: Vec<String> = database
            .table_grants()
            .filter(|grant| grant.schema_name() == "Notes")
            .flat_map(|grant| grant.grantees(&database))
            .map(ToString::to_string)
            .collect();
        assert_eq!(table_grantees, ["\"Admin\""], "PostgreSQL {major}");
        let column_grantees: Vec<String> = database
            .column_grants()
            .flat_map(|grant| grant.grantees(&database))
            .map(ToString::to_string)
            .collect();
        assert_eq!(column_grantees, ["\"Admin\""], "PostgreSQL {major}");
        assert_eq!(
            memos.grants(&database).expect("in database").count(),
            1,
            "PostgreSQL {major}"
        );
        let column_grant = database
            .column_grants()
            .next()
            .expect("the column grant is read");
        assert!(
            column_grant
                .table(&database)
                .is_some_and(|granted| std::ptr::eq(granted, memos)),
            "PostgreSQL {major}"
        );

        let trigger = memos
            .triggers(&database)
            .expect("in database")
            .next()
            .expect("the trigger is read");
        assert_eq!(trigger.stored_name(), "Retitled", "PostgreSQL {major}");
        let events: Vec<String> = trigger.events().iter().map(ToString::to_string).collect();
        assert_eq!(events, ["UPDATE OF \"Title\""], "PostgreSQL {major}");
    }
}

#[tokio::test]
async fn session_temporary_relations_load_under_pg_temp() {
    for &major in COMPILED_MAJORS {
        let database_name = "session_temporary";
        let docker = reference_docker(major, database_name)
            .await
            .expect("the database starts");
        let mut other: PgConnection =
            establish_connection(docker.port, database_name).expect("the connection opens");
        other
            .batch_execute("CREATE TEMP TABLE scratch (elsewhere TEXT);")
            .expect("the other session's fixture applies");
        let mut conn: PgConnection =
            establish_connection(docker.port, database_name).expect("the connection opens");
        conn.batch_execute(
            "CREATE TABLE public.scratch (shadowed TEXT);
            CREATE TEMP TABLE scratch (id SERIAL PRIMARY KEY, note TEXT);
            CREATE INDEX scratch_by_note ON scratch (note);
            CREATE TEMP VIEW recent AS SELECT id FROM scratch;",
        )
        .expect("the fixture applies");
        let case = IdentifierCase::AsWritten;
        let temporary = |name| TargetName::new(name, false).with_schema("pg_temp", false);

        let database: PgDieselDatabase = PgDieselDatabaseBuilder::default()
            .connection(&mut conn)
            .catalog(database_name)
            .schemas(["public", "pg_temp"])
            .try_into()
            .expect("the schemas load");
        let scratch = database
            .table_by_target(temporary("scratch"), case)
            .expect("one table")
            .expect("the session's temporary table loads");
        assert!(scratch.is_temporary(), "PostgreSQL {major}");
        let columns: Vec<&str> = scratch
            .columns(&database)
            .expect("in database")
            .map(ColumnLike::column_name)
            .collect();
        assert_eq!(columns, ["id", "note"], "PostgreSQL {major}");
        let key: Vec<&str> = scratch
            .primary_key_columns(&database)
            .expect("in database")
            .map(ColumnLike::column_name)
            .collect();
        assert_eq!(key, ["id"], "PostgreSQL {major}");
        assert_eq!(
            scratch.indices(&database).expect("in database").count(),
            1,
            "PostgreSQL {major}"
        );
        let sequence = database
            .sequence_by_target(temporary("scratch_id_seq"), case)
            .expect("one sequence")
            .expect("the serial's temporary sequence loads");
        assert!(sequence.is_temporary(), "PostgreSQL {major}");
        let recent = database
            .view_by_target(temporary("recent"), case)
            .expect("one view")
            .expect("the session's temporary view loads");
        assert!(recent.is_temporary(), "PostgreSQL {major}");
        let unqualified = database
            .resolve_target_relation(TargetName::new("scratch", false), case)
            .expect("one relation");
        assert!(
            matches!(unqualified, Some(Relation::Table(table)) if std::ptr::eq(table, scratch)),
            "PostgreSQL {major}: pg_temp precedes the path"
        );

        conn.batch_execute("SET search_path = public, pg_temp")
            .expect("the path is set");
        let database: PgDieselDatabase = PgDieselDatabaseBuilder::default()
            .connection(&mut conn)
            .catalog(database_name)
            .schemas(["public", "pg_temp"])
            .try_into()
            .expect("the schemas load");
        let unqualified = database
            .resolve_target_relation(TargetName::new("scratch", false), case)
            .expect("one relation");
        assert!(
            matches!(unqualified, Some(Relation::Table(table)) if !table.is_temporary()),
            "PostgreSQL {major}: a path naming pg_temp places it"
        );
    }
}

/// Returns the schema of the table a write through the view `view` lands
/// on, and whether that table is temporary.
fn written_table(database: &PgDieselDatabase, view: TargetName<'_>) -> (Option<String>, bool) {
    let view = database
        .view_by_target(view, IdentifierCase::AsWritten)
        .expect("one view")
        .expect("the view loads");
    let base = view
        .updatable_base(database)
        .expect("the source resolves")
        .expect("the view is updatable");
    let WrittenRelation::Table { table, .. } = base.relation else {
        panic!("the view writes a table");
    };
    (
        table.table_schema().map(ToOwned::to_owned),
        table.is_temporary(),
    )
}

/// Views whose sources a reading path of `archive, public` makes visible, in
/// `archive`, in the session's temporary schema and behind a `WITH` name.
const VIEW_SOURCES: &str = "CREATE SCHEMA archive;
    CREATE TABLE archive.items (id INT PRIMARY KEY);
    CREATE TABLE public.items (id INT PRIMARY KEY, shadowed TEXT);
    CREATE TABLE public.scratch (id INT PRIMARY KEY, shadowed TEXT);
    CREATE TYPE archive.mood AS ENUM ('calm');
    CREATE FUNCTION archive.doubled(value INT) RETURNS INT
        LANGUAGE sql IMMUTABLE AS 'SELECT value * 2';
    CREATE FUNCTION archive.same(left_value INT, right_value INT) RETURNS BOOLEAN
        LANGUAGE sql IMMUTABLE AS 'SELECT left_value = right_value';
    CREATE OPERATOR archive.~ (FUNCTION = archive.same, LEFTARG = INT, RIGHTARG = INT);
    CREATE VIEW public.archived_ids AS SELECT id FROM archive.items;
    CREATE VIEW public.doubled_ids AS
        SELECT archive.doubled(id) AS doubled, 'calm'::archive.mood AS mood,
            id OPERATOR(archive.~) 1 AS first
        FROM archive.items;
    CREATE MATERIALIZED VIEW public.stored_ids AS SELECT id FROM archive.items;
    SET search_path TO archive, public;
    CREATE TEMP TABLE scratch (id INT);
    CREATE TEMP VIEW recent AS SELECT id FROM scratch;
    CREATE TEMP VIEW layered AS
        WITH scratch AS (SELECT 2 AS id)
        SELECT scratch.id FROM scratch
        UNION ALL SELECT scratch.id FROM pg_temp.scratch;";

/// Returns the session's `search_path` setting.
fn search_path(conn: &mut PgConnection) -> String {
    use diesel::{RunQueryDsl, dsl::sql, sql_types::Text};

    diesel::select(sql::<Text>("current_setting('search_path')"))
        .get_result(conn)
        .expect("the path reads")
}

/// Asserts that the definitions of the [`VIEW_SOURCES`] views name every
/// relation, function, type and operator with its schema, on `major`.
fn assert_qualified_definitions(database: &PgDieselDatabase, major: u32) {
    let public = |name| TargetName::new(name, false).with_schema("public", false);
    let temporary = |name| TargetName::new(name, false).with_schema("pg_temp", false);
    let printed = |view: TargetName<'_>| {
        database
            .view_by_target(view, IdentifierCase::AsWritten)
            .expect("one view")
            .expect("the view loads")
            .definition()
            .to_string()
    };
    // Whether a column reference carries its relation varies by version.
    let doubled_ids = printed(public("doubled_ids"));
    for qualified in [
        "archive.doubled(",
        "'calm'::archive.mood AS mood",
        "OPERATOR(archive.~) 1",
        "FROM archive.items",
    ] {
        assert!(
            doubled_ids.contains(qualified),
            "PostgreSQL {major}: {doubled_ids} names {qualified}"
        );
    }
    let recent = printed(temporary("recent"));
    assert!(
        recent.ends_with("FROM pg_temp.scratch"),
        "PostgreSQL {major}: {recent}"
    );
    let stored_ids = database
        .materialized_view_by_target(public("stored_ids"), IdentifierCase::AsWritten)
        .expect("one materialized view")
        .expect("the materialized view loads")
        .definition()
        .to_string();
    assert!(
        stored_ids.ends_with("FROM archive.items"),
        "PostgreSQL {major}: {stored_ids}"
    );
    assert_eq!(
        printed(temporary("layered")),
        "WITH scratch AS (SELECT 2 AS id) SELECT scratch.id FROM scratch \
         UNION ALL SELECT scratch.id FROM pg_temp.scratch",
        "PostgreSQL {major}: a WITH name stays bare"
    );
}

#[tokio::test]
async fn view_definitions_keep_their_sources_under_any_reading_path() {
    for &major in COMPILED_MAJORS {
        let database_name = "view_sources";
        let docker = reference_docker(major, database_name)
            .await
            .expect("the database starts");
        let mut conn: PgConnection =
            establish_connection(docker.port, database_name).expect("the connection opens");
        conn.batch_execute(VIEW_SOURCES)
            .expect("the fixture applies");
        let read = |conn: &mut PgConnection| -> PgDieselDatabase {
            PgDieselDatabaseBuilder::default()
                .connection(conn)
                .catalog(database_name)
                .schemas(["public", "archive", "pg_temp"])
                .try_into()
                .expect("the schemas load")
        };
        let public = |name| TargetName::new(name, false).with_schema("public", false);

        let database = read(&mut conn);
        assert_eq!(
            search_path(&mut conn),
            "archive, public",
            "PostgreSQL {major}"
        );
        assert_eq!(
            written_table(&database, public("archived_ids")),
            (Some("archive".to_owned()), false),
            "PostgreSQL {major}: a source on the path keeps its schema"
        );
        assert_eq!(
            written_table(
                &database,
                TargetName::new("recent", false).with_schema("pg_temp", false)
            ),
            (Some("pg_temp".to_owned()), true),
            "PostgreSQL {major}: a temporary source stays temporary"
        );
        assert_qualified_definitions(&database, major);

        conn.transaction::<_, diesel::result::Error, _>(|conn| {
            conn.batch_execute("SET LOCAL search_path TO public, archive")?;
            let database = read(conn);
            assert_eq!(search_path(conn), "public, archive", "PostgreSQL {major}");
            assert_eq!(
                written_table(&database, public("archived_ids")),
                (Some("archive".to_owned()), false),
                "PostgreSQL {major}"
            );
            Ok(())
        })
        .expect("the transaction commits");
        assert_eq!(
            search_path(&mut conn),
            "archive, public",
            "PostgreSQL {major}"
        );
    }
}

const RULE_AND_BODY_SOURCES: &str = "CREATE SCHEMA archive;
    CREATE TABLE archive.items (id INT PRIMARY KEY);
    CREATE TABLE public.items (id INT PRIMARY KEY);
    CREATE TABLE archive.log (id INT);
    CREATE TABLE public.log (id INT);
    CREATE TABLE public.notes (id INT);
    CREATE FUNCTION public.lower(value TEXT) RETURNS TEXT
        LANGUAGE sql IMMUTABLE AS 'SELECT value';
    SET search_path TO archive, public, pg_catalog;
    CREATE TEMP TABLE scratch (id INT);
    CREATE FUNCTION public.counted() RETURNS BIGINT LANGUAGE sql
        BEGIN ATOMIC SELECT count(*) FROM archive.items; END;
    CREATE FUNCTION public.temporary_count() RETURNS BIGINT LANGUAGE sql
        BEGIN ATOMIC SELECT count(*) FROM scratch; END;
    CREATE FUNCTION public.folded(value TEXT) RETURNS TEXT LANGUAGE sql
        RETURN pg_catalog.lower(value);
    CREATE RULE logged AS ON INSERT TO public.notes
        DO ALSO INSERT INTO archive.log VALUES (NEW.id);
    CREATE RULE scratched AS ON DELETE TO public.notes
        DO ALSO WITH scratch AS (SELECT 1 AS id)
        INSERT INTO pg_temp.scratch SELECT scratch.id FROM scratch;";

#[tokio::test]
async fn rule_actions_and_bound_bodies_keep_their_sources_under_any_reading_path() {
    for &major in COMPILED_MAJORS {
        let database_name = "rule_and_body_sources";
        let docker = reference_docker(major, database_name)
            .await
            .expect("the database starts");
        let mut conn: PgConnection =
            establish_connection(docker.port, database_name).expect("the connection opens");
        conn.batch_execute(RULE_AND_BODY_SOURCES)
            .expect("the fixture applies");
        let database: PgDieselDatabase = PgDieselDatabaseBuilder::default()
            .connection(&mut conn)
            .catalog(database_name)
            .schemas(["public", "archive", "pg_temp"])
            .try_into()
            .expect("the schemas load");

        let action = |name: &str| {
            database
                .rules()
                .find(|rule| rule.name() == name)
                .expect("the rule loads")
                .action()
                .to_string()
        };
        let logged = action("logged");
        assert!(
            logged.contains("INSERT INTO archive.log"),
            "PostgreSQL {major}: {logged}"
        );
        let scratched = action("scratched");
        assert!(
            scratched.contains("INSERT INTO pg_temp.scratch")
                && scratched.ends_with("FROM scratch scratch_1"),
            "PostgreSQL {major}: a WITH name binds no target, {scratched}"
        );

        let function = |name| {
            database
                .function_by_target(
                    TargetName::new(name, false).with_schema("public", false),
                    IdentifierCase::AsWritten,
                )
                .expect("one function")
                .expect("the function loads")
        };
        let read = |name| -> Vec<(Option<String>, bool)> {
            function(name)
                .referenced_tables(&database)
                .expect("the body resolves")
                .into_iter()
                .map(|table| {
                    (
                        table.table_schema().map(ToOwned::to_owned),
                        table.is_temporary(),
                    )
                })
                .collect()
        };
        assert_eq!(
            read("counted"),
            [(Some("archive".to_owned()), false)],
            "PostgreSQL {major}: a source on the path keeps its schema"
        );
        assert_eq!(
            read("temporary_count"),
            [(Some("pg_temp".to_owned()), true)],
            "PostgreSQL {major}: a temporary source stays temporary"
        );
        let called: BTreeSet<(Option<String>, String)> = function("folded")
            .referenced_functions(&database)
            .expect("the calls resolve")
            .into_iter()
            .map(|called| {
                let name = called.target_name();
                (name.schema().map(ToOwned::to_owned), name.name().to_owned())
            })
            .collect();
        assert_eq!(
            called,
            BTreeSet::from([(Some("pg_catalog".to_owned()), "lower".to_owned())]),
            "PostgreSQL {major}: a call the path shadows keeps its function"
        );
    }
}

/// Returns a grant's privileges and grantees, each joined, whether it applies
/// to `PUBLIC`, and whether it applies to `outsider` and to `named`.
fn grant_reach<G: GrantLike<DB = PgDieselDatabase>>(
    grant: &G,
    database: &PgDieselDatabase,
    outsider: &PgRole,
    named: &PgRole,
) -> (String, String, bool, bool, bool) {
    let joined = |values: Vec<String>| values.join(", ");
    (
        joined(
            grant
                .privileges(database)
                .map(ToString::to_string)
                .collect(),
        ),
        joined(grant.grantees(database).map(ToString::to_string).collect()),
        grant.applies_to_public(),
        grant.applies_to_role(outsider),
        grant.applies_to_role(named),
    )
}

#[tokio::test]
async fn a_role_named_public_is_not_the_pseudo_role() {
    for &major in COMPILED_MAJORS {
        let database_name = "role_named_public";
        let docker = reference_docker(major, database_name)
            .await
            .expect("the database starts");
        let mut conn: PgConnection =
            establish_connection(docker.port, database_name).expect("the connection opens");
        conn.batch_execute(
            r#"
            CREATE ROLE "PUBLIC";
            CREATE ROLE outsider;
            CREATE SCHEMA vault;
            CREATE TABLE vault.secrets (id INTEGER PRIMARY KEY, note TEXT);
            CREATE TABLE vault.open (id INTEGER PRIMARY KEY);
            GRANT USAGE ON SCHEMA vault TO "PUBLIC";
            GRANT SELECT ON vault.secrets TO "PUBLIC";
            GRANT UPDATE (note) ON vault.secrets TO "PUBLIC";
            GRANT SELECT ON vault.open TO PUBLIC;
            "#,
        )
        .expect("the fixture applies");

        let database: PgDieselDatabase = PgDieselDatabaseBuilder::default()
            .connection(&mut conn)
            .catalog(database_name)
            .schema("vault")
            .try_into()
            .expect("the vault schema loads");
        let named = database.role("PUBLIC").expect("the role is read");
        let outsider = database.role("outsider").expect("the role is read");

        let mut table_grants: Vec<_> = database
            .table_grants()
            .filter(|grant| grant.schema_name() == "vault")
            .map(|grant| grant_reach(grant, &database, outsider, named))
            .collect();
        table_grants.sort();
        assert_eq!(
            table_grants,
            [
                (
                    "SELECT".to_owned(),
                    "\"PUBLIC\"".to_owned(),
                    false,
                    false,
                    true
                ),
                ("SELECT".to_owned(), "PUBLIC".to_owned(), true, true, true),
                (
                    "USAGE".to_owned(),
                    "\"PUBLIC\"".to_owned(),
                    false,
                    false,
                    true
                ),
            ],
            "PostgreSQL {major}"
        );

        let column_grants: Vec<_> = database
            .column_grants()
            .map(|grant| grant_reach(grant, &database, outsider, named))
            .collect();
        assert_eq!(
            column_grants,
            [(
                "UPDATE".to_owned(),
                "\"PUBLIC\"".to_owned(),
                false,
                false,
                true
            )],
            "PostgreSQL {major}"
        );
    }
}

/// An index answers `pg_index.indisvalid`, and a unique index whose
/// concurrent build failed on repeated keys is no key of its table.
#[tokio::test]
async fn index_validity() {
    for &major in COMPILED_MAJORS {
        let database_name = "index_validity";
        let docker = reference_docker(major, database_name)
            .await
            .expect("the database starts");
        let mut conn: PgConnection =
            establish_connection(docker.port, database_name).expect("the connection opens");
        conn.batch_execute(
            "
            CREATE ROLE reader NOLOGIN BYPASSRLS;
            CREATE SCHEMA app;
            GRANT USAGE ON SCHEMA app TO reader;
            CREATE TABLE app.docs (id TEXT PRIMARY KEY, owner_id TEXT NOT NULL);
            CREATE TABLE app.failed (doc_id TEXT NOT NULL);
            CREATE TABLE app.built (doc_id TEXT NOT NULL);
            GRANT SELECT ON app.docs, app.failed, app.built TO reader;
            INSERT INTO app.failed VALUES ('a'), ('a');
            CREATE UNIQUE INDEX built_key ON app.built (doc_id);
            CREATE FUNCTION app.docs_without_failed() RETURNS SETOF TEXT
                LANGUAGE sql STABLE SECURITY DEFINER SET search_path = app AS $$
                SELECT id FROM docs WHERE owner_id = current_setting('app.user_id', true)
                    AND NOT EXISTS (SELECT 1 FROM failed WHERE failed.doc_id = docs.id) $$;
            CREATE FUNCTION app.docs_without_built() RETURNS SETOF TEXT
                LANGUAGE sql STABLE SECURITY DEFINER SET search_path = app AS $$
                SELECT id FROM docs WHERE owner_id = current_setting('app.user_id', true)
                    AND NOT EXISTS (SELECT 1 FROM built WHERE built.doc_id = docs.id) $$;
            ALTER FUNCTION app.docs_without_failed() OWNER TO reader;
            ALTER FUNCTION app.docs_without_built() OWNER TO reader;
            ",
        )
        .expect("the fixture applies");
        conn.batch_execute("CREATE UNIQUE INDEX CONCURRENTLY failed_key ON app.failed (doc_id)")
            .expect_err("two rows repeat the key");

        let database: PgDieselDatabase = PgDieselDatabaseBuilder::default()
            .connection(&mut conn)
            .catalog(database_name)
            .schema("app")
            .try_into()
            .expect("the app schema loads");
        let caller = SessionSetting::value("app.user_id", SettingValue::Caller(DataType::Text))
            .expect("a custom setting name");
        let deployment = Deployment::new("web", ["web"], [caller]).expect("a valid deployment");

        for (name, valid) in [("failed", false), ("built", true)] {
            let index = table(&database, name)
                .indices(&database)
                .expect("in database")
                .next()
                .expect("the index is read");
            assert_eq!(
                index.is_valid(&database),
                Ok(valid),
                "PostgreSQL {major}: {name}"
            );

            let helper = function(&database, "app", &format!("docs_without_{name}"), &[]);
            let set = helper
                .helper_set(&[], &deployment, None, &database, &[])
                .expect("the helper reads");
            let [HelperArm::Grant(grant)] = set.arms() else {
                panic!("PostgreSQL {major}: {name}: one grant arm");
            };
            let [blocked] = grant.anti_joins() else {
                panic!("PostgreSQL {major}: {name}: one anti join");
            };
            assert_eq!(
                blocked.is_keyed(),
                valid,
                "PostgreSQL {major}: only a valid index keys {name}"
            );
        }
    }
}

#[tokio::test]
async fn index_deferral() {
    for &major in COMPILED_MAJORS {
        let database_name = "index_deferral";
        let docker = reference_docker(major, database_name)
            .await
            .expect("the database starts");
        let mut conn: PgConnection =
            establish_connection(docker.port, database_name).expect("the connection opens");
        conn.batch_execute(
            "
            CREATE TABLE public.t (
                id INTEGER PRIMARY KEY DEFERRABLE,
                a INTEGER UNIQUE,
                b INTEGER UNIQUE DEFERRABLE INITIALLY DEFERRED,
                c INTEGER,
                d INTEGER,
                r INT4RANGE,
                EXCLUDE USING gist (r WITH &&) DEFERRABLE INITIALLY DEFERRED
            );
            CREATE UNIQUE INDEX t_c ON public.t (c);
            CREATE INDEX t_d ON public.t (d);
            ",
        )
        .expect("the index fixture applies");

        let database: PgDieselDatabase = PgDieselDatabaseBuilder::default()
            .connection(&mut conn)
            .catalog(database_name)
            .schema("public")
            .try_into()
            .expect("the public schema loads");
        let t = table(&database, "t");
        let deferrals: BTreeSet<(&str, ConstraintDeferral)> = t
            .unique_indices(&database)
            .expect("in database")
            .map(|index| {
                (
                    IndexLike::name(index).expect("the index is named"),
                    index.deferral(&database),
                )
            })
            .chain(
                t.exclusion_indices(&database)
                    .expect("in database")
                    .map(|index| {
                        (
                            IndexLike::name(index).expect("the index is named"),
                            index.deferral(&database),
                        )
                    }),
            )
            .chain(t.indices(&database).expect("in database").map(|index| {
                (
                    IndexLike::name(index).expect("the index is named"),
                    index.deferral(&database),
                )
            }))
            .collect();
        assert_eq!(
            deferrals,
            BTreeSet::from([
                ("t_pkey", ConstraintDeferral::InitiallyImmediate),
                ("t_a_key", ConstraintDeferral::NotDeferrable),
                ("t_b_key", ConstraintDeferral::InitiallyDeferred),
                ("t_r_excl", ConstraintDeferral::InitiallyDeferred),
                ("t_c", ConstraintDeferral::NotDeferrable),
                ("t_d", ConstraintDeferral::NotDeferrable),
            ]),
            "PostgreSQL {major}"
        );
    }
}

/// Only an `EXCLUDE` constraint makes a table answer that it has an
/// exclusion constraint, whether written in its definition or added later,
/// and the unique index a primary or unique key builds does not.
#[tokio::test]
async fn table_exclusion_constraints() {
    for &major in COMPILED_MAJORS {
        let database_name = "table_exclusion_constraints";
        let docker = reference_docker(major, database_name)
            .await
            .expect("the database starts");
        let mut conn: PgConnection =
            establish_connection(docker.port, database_name).expect("the connection opens");
        conn.batch_execute(
            "
            CREATE TABLE public.reservations (
                period INT4RANGE,
                EXCLUDE USING gist (period WITH &&)
            );
            CREATE TABLE public.bookings (period INT4RANGE);
            ALTER TABLE public.bookings ADD EXCLUDE USING gist (period WITH &&);
            CREATE TABLE public.rooms (id INTEGER PRIMARY KEY, name TEXT UNIQUE);
            CREATE TABLE public.notes (body TEXT);
            ",
        )
        .expect("the exclusion fixture applies");

        let database: PgDieselDatabase = PgDieselDatabaseBuilder::default()
            .connection(&mut conn)
            .catalog(database_name)
            .schema("public")
            .try_into()
            .expect("the public schema loads");
        let excluded: BTreeMap<&str, bool> = ["bookings", "notes", "reservations", "rooms"]
            .into_iter()
            .map(|name| {
                (
                    name,
                    table(&database, name)
                        .has_exclusion_constraints(&database)
                        .expect("in database"),
                )
            })
            .collect();
        assert_eq!(
            excluded,
            BTreeMap::from([
                ("bookings", true),
                ("notes", false),
                ("reservations", true),
                ("rooms", false),
            ]),
            "PostgreSQL {major}"
        );
    }
}

#[tokio::test]
async fn typed_table_of_type() {
    for &major in COMPILED_MAJORS {
        let database_name = "typed_table_of_type";
        let docker = reference_docker(major, database_name)
            .await
            .expect("the database starts");
        let mut conn: PgConnection =
            establish_connection(docker.port, database_name).expect("the connection opens");
        conn.batch_execute(
            "
            CREATE TYPE public.point2 AS (x INTEGER, y INTEGER);
            CREATE TABLE public.points OF public.point2 (x WITH OPTIONS NOT NULL);
            CREATE TABLE public.readings OF public.point2 PARTITION BY RANGE (x);
            CREATE TABLE public.readings_low PARTITION OF public.readings
                FOR VALUES FROM (0) TO (10);
            CREATE TABLE public.copied (LIKE public.points);
            CREATE TABLE public.plain (x INTEGER);
            CREATE SCHEMA elsewhere;
            CREATE TYPE elsewhere.pair AS (a INTEGER, b INTEGER);
            CREATE TABLE public.pairs OF elsewhere.pair;
            ",
        )
        .expect("the typed table fixture applies");

        let database: PgDieselDatabase = PgDieselDatabaseBuilder::default()
            .connection(&mut conn)
            .catalog(database_name)
            .schema("public")
            .try_into()
            .expect("the public schema loads");
        let of_type = |name: &str| {
            table(&database, name)
                .of_type(&database)
                .map(|type_| type_.map(|type_| (type_.schema(), type_.name())))
        };
        for (name, expected) in [
            ("points", Some(("public", "point2"))),
            ("readings", Some(("public", "point2"))),
            ("readings_low", None),
            ("copied", None),
            ("plain", None),
            ("pairs", Some(("elsewhere", "pair"))),
        ] {
            assert_eq!(
                of_type(name).expect("in database"),
                expected,
                "{name} on PostgreSQL {major}"
            );
        }
    }
}

#[tokio::test]
async fn foreign_key_referenced_column_names() {
    for &major in COMPILED_MAJORS {
        let database_name = "foreign_key_referenced_column_names";
        let docker = reference_docker(major, database_name)
            .await
            .expect("the database starts");
        let mut conn: PgConnection =
            establish_connection(docker.port, database_name).expect("the connection opens");
        conn.batch_execute(
            r#"
            CREATE TABLE public.p (a INTEGER, "Code" TEXT, b INTEGER, UNIQUE (b, "Code", a));
            CREATE TABLE public.c (
                x INTEGER,
                y TEXT,
                z INTEGER,
                FOREIGN KEY (z, y, x) REFERENCES public.p (b, "Code", a)
            );
            "#,
        )
        .expect("the foreign key fixture applies");

        let database: PgDieselDatabase = PgDieselDatabaseBuilder::default()
            .connection(&mut conn)
            .catalog(database_name)
            .schema("public")
            .try_into()
            .expect("the public schema loads");
        let key = table(&database, "c")
            .foreign_keys(&database)
            .expect("in database")
            .next()
            .expect("the reference is recorded");
        let written: Vec<(&str, bool)> = key.referenced_column_names().collect();
        assert_eq!(
            written,
            [("b", true), ("Code", true), ("a", true)],
            "PostgreSQL {major}"
        );
        let resolved: Vec<&str> = key
            .referenced_columns(&database)
            .expect("in database")
            .map(ColumnLike::column_name)
            .collect();
        assert_eq!(resolved, ["b", "Code", "a"], "PostgreSQL {major}");
    }
}

/// Every foreign key carries the first `key_column_usage` row, the columns
/// and the `referential_constraints` row the `information_schema` views show
/// for it, across schemas, for a referenced unique constraint whose columns
/// the key lists in another order, for a referenced unique index that backs
/// no constraint, and for a unique key with included columns.
#[tokio::test]
async fn foreign_keys_match_the_information_schema_views() {
    use diesel::{ExpressionMethods, QueryDsl, RunQueryDsl, SelectableHelper};
    use pg_diesel::models::{KeyColumnUsage, ReferentialConstraint};
    use pg_diesel::schema::information_schema::{
        key_column_usage::key_column_usage, referential_constraints::referential_constraints,
    };

    for &major in COMPILED_MAJORS {
        let database_name = "foreign_keys_match_the_views";
        let docker = reference_docker(major, database_name)
            .await
            .expect("the database starts");
        let mut conn: PgConnection =
            establish_connection(docker.port, database_name).expect("the connection opens");
        conn.batch_execute(
            "
            CREATE SCHEMA app;
            CREATE SCHEMA other;
            CREATE TABLE other.targets (
                a INTEGER,
                b INTEGER,
                c INTEGER PRIMARY KEY,
                CONSTRAINT targets_pair UNIQUE (b, a) INCLUDE (c)
            );
            CREATE TABLE other.indexed (k INTEGER NOT NULL, l INTEGER NOT NULL);
            CREATE UNIQUE INDEX indexed_lk ON other.indexed (l, k);
            CREATE TABLE app.sources (
                id INTEGER PRIMARY KEY,
                x INTEGER,
                y INTEGER,
                t INTEGER REFERENCES other.targets (c) ON DELETE CASCADE,
                k INTEGER,
                l INTEGER,
                UNIQUE (y, x),
                CONSTRAINT sources_pair FOREIGN KEY (x, y) REFERENCES other.targets (a, b)
                    MATCH FULL ON UPDATE SET NULL,
                CONSTRAINT sources_indexed FOREIGN KEY (k, l) REFERENCES other.indexed (k, l)
            );
            CREATE TABLE app.nodes (
                id INTEGER PRIMARY KEY,
                parent INTEGER REFERENCES app.nodes (id) DEFERRABLE INITIALLY DEFERRED
            );
            ",
        )
        .expect("the key fixture applies");

        let usages: Vec<KeyColumnUsage> = key_column_usage::table
            .filter(key_column_usage::table_schema.eq_any(["app", "other"]))
            .select(KeyColumnUsage::as_select())
            .load(&mut conn)
            .expect("the key_column_usage view reads");
        let mut references: Vec<ReferentialConstraint> = referential_constraints::table
            .filter(referential_constraints::constraint_schema.eq_any(["app", "other"]))
            .select(ReferentialConstraint::as_select())
            .load(&mut conn)
            .expect("the referential_constraints view reads");
        references.sort_by(|left, right| left.constraint_name.cmp(&right.constraint_name));

        let database: PgDieselDatabase = PgDieselDatabaseBuilder::default()
            .connection(&mut conn)
            .catalog(database_name)
            .schemas(["app", "other"])
            .try_into()
            .expect("the schemas load");
        let mut read_references = Vec::new();
        for loaded in database.tables() {
            for key in loaded.foreign_keys(&database).expect("in database") {
                let mut viewed: Vec<&KeyColumnUsage> = usages
                    .iter()
                    .filter(|usage| {
                        usage.constraint_schema == key.model().constraint_schema
                            && usage.constraint_name == key.model().constraint_name
                    })
                    .collect();
                viewed.sort_by_key(|usage| usage.ordinal_position);
                assert_eq!(key.model(), viewed[0], "PostgreSQL {major}");
                let metadata = database
                    .foreign_key_metadata(key)
                    .expect("the key carries its metadata");
                let viewed_columns: Vec<&str> = viewed
                    .iter()
                    .map(|usage| usage.column_name.as_str())
                    .collect();
                assert_eq!(
                    metadata.host_columns(),
                    viewed_columns,
                    "PostgreSQL {major}"
                );
                read_references.push(metadata.referential_constraint().clone());
            }
        }
        read_references.sort_by(|left, right| left.constraint_name.cmp(&right.constraint_name));
        assert_eq!(read_references.len(), 4, "PostgreSQL {major}");
        assert_eq!(read_references, references, "PostgreSQL {major}");
    }
}

#[tokio::test]
async fn foreign_keys_sharing_a_name_keep_their_own_rules() {
    for &major in COMPILED_MAJORS {
        let database_name = "foreign_keys_sharing_a_name";
        let docker = reference_docker(major, database_name)
            .await
            .expect("the database starts");
        let mut conn: PgConnection =
            establish_connection(docker.port, database_name).expect("the connection opens");
        conn.batch_execute(
            "
            CREATE TABLE public.owners (id INTEGER, code INTEGER, UNIQUE (id, code));
            CREATE TABLE public.cats (
                owner INTEGER,
                code INTEGER,
                CONSTRAINT owner_fk FOREIGN KEY (owner, code) REFERENCES public.owners (id, code)
                    MATCH FULL ON DELETE CASCADE ON UPDATE RESTRICT
            );
            CREATE TABLE public.dogs (
                owner INTEGER,
                code INTEGER,
                CONSTRAINT owner_fk FOREIGN KEY (owner, code) REFERENCES public.owners (id, code)
                    ON DELETE SET NULL ON UPDATE CASCADE
            );
            ",
        )
        .expect("the foreign key fixture applies");

        let database: PgDieselDatabase = PgDieselDatabaseBuilder::default()
            .connection(&mut conn)
            .catalog(database_name)
            .schema("public")
            .try_into()
            .expect("the public schema loads");
        let rules = |name: &str| {
            table(&database, name)
                .foreign_keys(&database)
                .expect("in database")
                .map(|key| {
                    (
                        key.host_columns(&database)
                            .expect("in database")
                            .map(ColumnLike::column_name)
                            .collect::<Vec<_>>(),
                        key.on_delete(&database),
                        key.on_update(&database),
                        key.match_kind(&database),
                    )
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            rules("cats"),
            [(
                vec!["owner", "code"],
                ReferentialAction::Cascade,
                ReferentialAction::Restrict,
                ConstraintReferenceMatchKind::Full,
            )],
            "PostgreSQL {major}"
        );
        assert_eq!(
            rules("dogs"),
            [(
                vec!["owner", "code"],
                ReferentialAction::SetNull,
                ReferentialAction::Cascade,
                ConstraintReferenceMatchKind::Simple,
            )],
            "PostgreSQL {major}"
        );
    }
}

#[tokio::test]
async fn foreign_keys_of_unselected_namesakes_stay_out() {
    for &major in COMPILED_MAJORS {
        let database_name = "foreign_keys_of_unselected_namesakes";
        let docker = reference_docker(major, database_name)
            .await
            .expect("the database starts");
        let mut conn: PgConnection =
            establish_connection(docker.port, database_name).expect("the connection opens");
        conn.batch_execute(
            "
            CREATE SCHEMA left_side;
            CREATE SCHEMA right_side;
            CREATE TABLE left_side.targets (id INTEGER PRIMARY KEY);
            CREATE TABLE left_side.kept (id INTEGER PRIMARY KEY);
            CREATE TABLE left_side.skipped (target INTEGER REFERENCES left_side.targets (id));
            CREATE TABLE right_side.skipped (
                target INTEGER CONSTRAINT right_fk REFERENCES left_side.kept (id)
            );
            ",
        )
        .expect("the selection fixture applies");

        let database: PgDieselDatabase = PgDieselDatabaseBuilder::default()
            .connection(&mut conn)
            .catalog(database_name)
            .schemas(["left_side", "right_side"])
            .tables([("left_side", "kept"), ("right_side", "skipped")])
            .try_into()
            .expect("the selected tables load");
        let loaded: BTreeSet<(Option<&str>, &str)> = database
            .tables()
            .map(|table| (table.table_schema(), table.table_name()))
            .collect();
        assert_eq!(
            loaded,
            BTreeSet::from([(Some("left_side"), "kept"), (Some("right_side"), "skipped")]),
            "PostgreSQL {major}"
        );
        let keys: Vec<(Option<&str>, &str, &str)> = database
            .tables()
            .flat_map(|table| {
                table
                    .foreign_keys(&database)
                    .expect("in database")
                    .map(move |key| {
                        (
                            table.table_schema(),
                            table.table_name(),
                            key.foreign_key_name().expect("the key is named"),
                        )
                    })
            })
            .collect();
        assert_eq!(
            keys,
            [(Some("right_side"), "skipped", "right_fk")],
            "PostgreSQL {major}"
        );
    }
}

#[tokio::test]
async fn undocumented_trigger_enablement_is_refused() {
    for &major in COMPILED_MAJORS {
        let database_name = "undocumented_trigger_enablement";
        let docker = reference_docker(major, database_name)
            .await
            .expect("the database starts");
        let mut conn: PgConnection =
            establish_connection(docker.port, database_name).expect("the connection opens");
        conn.batch_execute(
            "
            CREATE TABLE public.t (id INTEGER);
            CREATE FUNCTION public.f() RETURNS trigger LANGUAGE plpgsql
                AS $$ BEGIN RETURN NEW; END $$;
            CREATE TRIGGER audit AFTER INSERT ON public.t
                FOR EACH ROW EXECUTE FUNCTION public.f();
            UPDATE pg_catalog.pg_trigger SET tgenabled = 'X' WHERE tgname = 'audit';
            ",
        )
        .expect("the trigger fixture applies");

        let refused: Result<PgDieselDatabase, PgDatabaseBuildError> =
            PgDieselDatabaseBuilder::default()
                .connection(&mut conn)
                .catalog(database_name)
                .schema("public")
                .try_into();
        match refused {
            Err(PgDatabaseBuildError::TriggerDefinition(
                TriggerDefinitionError::UnknownEnablement {
                    schema,
                    relation,
                    trigger,
                    tgenabled,
                },
            )) => assert_eq!(
                (
                    schema.as_str(),
                    relation.as_str(),
                    trigger.as_str(),
                    tgenabled.as_str()
                ),
                ("public", "t", "audit", "X"),
                "PostgreSQL {major}"
            ),
            other => panic!("PostgreSQL {major} loads an undocumented tgenabled: {other:?}"),
        }
    }
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn test_database_build() {
    for &major in COMPILED_MAJORS {
        let database_name = "test_database_build";
        let docker = reference_docker(major, database_name)
            .await
            .expect("Failed to start docker");
        let mut conn: PgConnection = establish_connection(docker.port, database_name)
            .expect("Failed to establish connection to database");

        conn.batch_execute(FIXTURE).expect("the fixture applies");

        let database: PgDieselDatabase = PgDieselDatabaseBuilder::default()
            .connection(&mut conn)
            .catalog(database_name)
            .schema("app")
            .try_into()
            .expect("the app schema is introspected");

        // Only base tables land in the table collection.
        let table_names: BTreeSet<&str> = database.tables().map(PgTable::name).collect();
        assert_eq!(
            table_names,
            BTreeSet::from([
                "children",
                "docs",
                "events",
                "events_north",
                "notes",
                "parents",
                "secret_notes"
            ]),
            "views must not be recorded as tables"
        );

        // Views and materialized views land in their own collections.
        let views: Vec<&str> = database.views().map(ViewLike::view_name).collect();
        assert_eq!(views, vec!["parent_names"]);
        let view = database.views().next().expect("the plain view is recorded");
        assert!(!view.is_materialized());
        assert!(
            view.definition().to_string().contains("parents"),
            "the definition names the relation it selects from: {}",
            view.definition()
        );
        assert_eq!(
            view.view_doc(&database).expect("in database"),
            Some("names of the parents")
        );
        let materialized: Vec<&str> = database
            .materialized_views()
            .map(ViewLike::view_name)
            .collect();
        assert_eq!(materialized, vec!["parent_ids"]);
        let snapshot = database
            .materialized_views()
            .next()
            .expect("the snapshot is recorded");
        assert!(snapshot.is_materialized());
        assert_eq!(
            snapshot.view_doc(&database).expect("in database"),
            Some("ids of the parents")
        );

        // The schema itself is recorded, so unqualified names resolve.
        assert!(DatabaseLike::schemas(&database).any(|schema| SchemaLike::name(schema) == "app"));

        // Partitioning.
        assert_eq!(
            table(&database, "events").partition_strategy(),
            Some(PartitionStrategy::List)
        );
        assert_eq!(table(&database, "parents").partition_strategy(), None);
        let partition = table(&database, "events_north");
        assert_eq!(
            partition
                .partition_root(&database)
                .expect("the partition is in the database")
                .map(PgTable::name),
            Some("events")
        );
        assert_eq!(
            partition
                .inherits_from(&database)
                .expect("in database")
                .count(),
            0
        );

        // Inheritance.
        let child = table(&database, "secret_notes");
        let parents: Vec<&str> = child
            .inherits_from(&database)
            .expect("in database")
            .map(PgTable::name)
            .collect();
        assert_eq!(parents, vec!["notes"]);
        let local: Vec<&str> = child
            .local_columns(&database)
            .expect("in database")
            .map(ColumnLike::column_name)
            .collect();
        assert_eq!(
            local,
            vec!["classification"],
            "an inherited column is not local"
        );
        assert!(
            child.columns(&database).expect("in database").count() > local.len(),
            "the inherited column is still a column"
        );

        // Ownership and row level security.
        let owned = table(&database, "parents");
        assert_eq!(
            owned.owner(&database).expect("in database"),
            Some("app_owner")
        );
        assert!(
            owned
                .has_row_level_security(&database)
                .expect("in database")
        );
        assert!(
            !owned
                .has_forced_row_level_security(&database)
                .expect("in database")
        );

        // Comments, on the table and on one of its columns.
        assert_eq!(
            owned.table_doc(&database).expect("in database"),
            Some("every parent")
        );
        assert_eq!(
            table(&database, "children")
                .table_doc(&database)
                .expect("in database"),
            None
        );

        // Collation.
        let name_column = owned
            .columns(&database)
            .expect("in database")
            .find(|column| column.column_name() == "name")
            .expect("the collated column is recorded");
        assert_eq!(
            name_column.column_doc(&database).expect("in database"),
            Some("the parent name")
        );
        match name_column.collation(&database).expect("in database") {
            ColumnCollation::Named(collation) => {
                assert_eq!(collation.name().name(), "C");
                assert_eq!(collation.postgres_deterministic(), Some(true));
            }
            other => panic!("a COLLATE clause is reported as a named collation, got {other:?}"),
        }
        let id_column = owned
            .columns(&database)
            .expect("in database")
            .find(|column| column.column_name() == "id")
            .expect("the primary key column is recorded");
        assert_eq!(
            id_column.collation(&database).expect("in database"),
            ColumnCollation::DatabaseDefault
        );

        // Foreign keys name their target as the catalog stores it.
        let foreign_key = table(&database, "children")
            .foreign_keys(&database)
            .expect("in database")
            .next()
            .expect("the reference is recorded");
        assert_eq!(foreign_key.referenced_table_name().name(), "parents");
        assert_eq!(foreign_key.referenced_table_name().schema(), Some("app"));
        assert_eq!(
            foreign_key
                .referenced_table(&database)
                .expect("the target is in the database")
                .name(),
            "parents"
        );
        assert_eq!(foreign_key.on_delete(&database), ReferentialAction::Cascade);

        // Check constraints resolve their columns.
        let check = table(&database, "children")
            .check_constraints(&database)
            .expect("in database")
            .find(|constraint| constraint.name() == "children_id_is_positive")
            .expect("the check constraint is recorded");
        let checked: Vec<&str> = CheckConstraintLike::columns(check, &database)
            .expect("in database")
            .map(ColumnLike::column_name)
            .collect();
        assert_eq!(checked, vec!["id"]);

        // A unique index is not an index and the other way around.
        let indexed = table(&database, "children");
        let indices: Vec<&str> = indexed
            .indices(&database)
            .expect("in database")
            .filter_map(IndexLike::name)
            .collect();
        assert_eq!(indices, vec!["children_by_parent"]);
        let unique: Vec<&str> = indexed
            .unique_indices(&database)
            .expect("in database")
            .filter_map(IndexLike::name)
            .collect();
        assert_eq!(unique, vec!["children_pkey"]);
        let index = indexed
            .indices(&database)
            .expect("in database")
            .next()
            .expect("the index is recorded");
        assert_eq!(TableIndexLike::table(index, &database).name(), "children");
        let indexed_columns: Vec<&str> = index
            .columns(&database)
            .expect("in database")
            .map(ColumnLike::column_name)
            .collect();
        assert_eq!(indexed_columns, vec!["parent_id"]);

        // Policies name the table they were declared on.
        let policy = database
            .policies()
            .find(|policy| PolicyLike::name(policy) == "parents_are_visible")
            .expect("the policy is recorded");
        assert_eq!(policy.target_table_name().name(), "parents");
        assert_eq!(policy.target_table_name().schema(), Some("app"));
        assert!(
            policy.applies_to_public(),
            "a policy without a TO clause applies to PUBLIC"
        );

        // A policy resolves the functions its expressions call, and the role it
        // names holds it back.
        let calling = database
            .policies()
            .find(|policy| PolicyLike::name(policy) == "parents_are_doubled")
            .expect("the policy is recorded");
        assert!(!calling.applies_to_public());
        assert_eq!(
            calling
                .using_expression(&database)
                .expect("in database")
                .map(ToString::to_string),
            Some("(app.doubled(id) > 0)".to_string())
        );
        assert_eq!(
            calling
                .check_expression(&database)
                .expect("in database")
                .map(ToString::to_string),
            Some("(app.doubled(id) > 0)".to_string())
        );
        let using: Vec<&str> = calling
            .using_functions(&database)
            .expect("in database")
            .map(FunctionLike::name)
            .collect();
        assert_eq!(using, vec!["doubled"]);
        let checking: Vec<&str> = calling
            .check_functions(&database)
            .expect("in database")
            .map(FunctionLike::name)
            .collect();
        assert_eq!(checking, vec!["doubled"]);
        assert_eq!(
            calling.written_using(&database).expect("in database"),
            None,
            "a catalog stores the typed constants, never the clause as written"
        );
        assert_eq!(calling.written_check(&database).expect("in database"), None);

        let role = database
            .roles()
            .find(|role| RoleLike::name(role) == "app_owner")
            .expect("the role is recorded");
        let role_policies: Vec<&str> = role.policies(&database).map(PolicyLike::name).collect();
        assert_eq!(role_policies, vec!["parents_are_doubled"]);

        // Grants name their target relation and resolve to it.
        let grant = database
            .table_grants()
            .find(|grant| {
                grant.grantee_role() == Some("app_owner")
                    && grant.relation_name() == Some("children")
            })
            .expect("the grant is recorded");
        let GrantTarget::Tables(names) = grant.target() else {
            panic!("a relation grant names its table");
        };
        let targets: Vec<String> = names.map(|name| name.to_string()).collect();
        // A catalog name is reported quoted, the spelling that resolves back.
        assert_eq!(targets, vec![r#""app"."children""#.to_string()]);
        assert_eq!(grant.relations(&database).count(), 1);
        let granted_tables: Vec<&str> = grant.tables(&database).map(PgTable::name).collect();
        assert_eq!(granted_tables, vec!["children"]);
        assert!(!grant.applies_to_public());

        // A column grant names the relation and resolves to the granted column.
        let column_grant = database
            .column_grants()
            .find(|grant| {
                grant.grantee_role() == Some("app_owner") && grant.column_name() == "parent_id"
            })
            .expect("the column grant is recorded");
        let granted_table = column_grant
            .table(&database)
            .expect("the granted relation is in the database");
        assert_eq!(granted_table.name(), "children");
        let granted: Vec<&str> = column_grant
            .columns(granted_table, &database)
            .expect("in database")
            .map(ColumnLike::column_name)
            .collect();
        assert_eq!(granted, vec!["parent_id"]);
        assert!(matches!(
            column_grant.relation(&database),
            Some(Relation::Table(_))
        ));

        // Functions carry the facts `pg_proc` records only as OIDs or raw text.
        let function = database
            .functions()
            .find(|function| function.name() == "doubled")
            .expect("the function is recorded");
        assert_eq!(function.target_name().schema(), Some("app"));
        assert_eq!(function.language(), Some("sql"));
        assert_eq!(
            function.owner(&database).expect("in database"),
            Some("app_owner")
        );
        assert_eq!(
            function.function_doc(&database).expect("in database"),
            Some("twice the value")
        );
        assert_eq!(
            database
                .functions()
                .find(|function| function.name() == "keep_row")
                .expect("the function is recorded")
                .function_doc(&database)
                .expect("in database"),
            None
        );
        assert_eq!(function.security_mode(), FunctionSecurity::Definer);
        assert_eq!(function.null_input_behavior(), FunctionCalledOnNull::Strict);
        assert!(!function.returns_set());
        assert_eq!(
            function.kind(&database).expect("in database"),
            FunctionKind::Normal
        );
        assert_eq!(
            function.aggregate_kind(&database).expect("in database"),
            None
        );
        // `pg_aggregate` tells the aggregates apart by how they read arguments.
        let mut aggregate_kinds: Vec<(&str, Option<AggregateKind>)> = database
            .functions()
            .filter(|function| {
                function.target_name().schema() == Some("pg_catalog")
                    && ["count", "percentile_cont", "rank"].contains(&function.name())
            })
            .map(|function| {
                (
                    function.name(),
                    function.aggregate_kind(&database).expect("in database"),
                )
            })
            .collect();
        aggregate_kinds.sort();
        aggregate_kinds.dedup();
        assert_eq!(
            aggregate_kinds,
            vec![
                ("count", Some(AggregateKind::Normal)),
                (
                    "percentile_cont",
                    Some(AggregateKind::OrderedSet {
                        direct_arguments: 1
                    })
                ),
                ("rank", None),
                (
                    "rank",
                    Some(AggregateKind::HypotheticalSet {
                        direct_arguments: 1
                    })
                ),
            ]
        );
        let modes: Vec<ArgMode> = function.argument_modes().collect();
        assert_eq!(modes, vec![ArgMode::In]);
        assert_eq!(function.argument_default_count(), 0);
        assert!(
            function
                .is_executable_by_public(&database)
                .expect("in database"),
            "no `REVOKE` took `EXECUTE` from `PUBLIC`"
        );
        let app_owner = database.role("app_owner").expect("the role is recorded");
        assert!(
            function
                .can_execute(app_owner, &database)
                .expect("in database")
        );
        assert!(
            function
                .can_grant_execute(app_owner, &database)
                .expect("in database"),
            "the owner may grant whatever its own entry says"
        );
        // A body written as a string literal is parsed only when the function runs.
        assert!(
            !function.body_is_bound(),
            "a string-literal SQL body leaves `prosqlbody` empty"
        );
        assert_eq!(
            function.search_path(&database).expect("in database"),
            Some(vec![("app".into(), false)])
        );
        let argument_names: Vec<String> = function
            .argument_names(&database)
            .map(|name| name.expect("the argument is named").name().to_string())
            .collect();
        assert_eq!(argument_names, vec!["value".to_string()]);
        let argument_types: Vec<String> = function
            .argument_type_names(&database)
            .map(std::borrow::Cow::into_owned)
            .collect();
        assert_eq!(argument_types, vec!["integer".to_string()]);
        assert_eq!(
            function.return_type_name(&database).as_deref(),
            Some("integer")
        );
        assert!(
            function
                .body()
                .is_some_and(|body| body.contains("value * 2"))
        );
        let configuration: Vec<String> = function
            .configuration_parameters()
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(configuration, vec!["SET search_path = app".to_string()]);

        // Triggers name their table and resolve the function they execute.
        let trigger = database
            .triggers()
            .find(|trigger| TriggerLike::name(trigger) == "children_are_kept")
            .expect("the trigger is recorded");
        assert_eq!(trigger.target_relation_name().name(), "children");
        assert_eq!(trigger.target_relation_name().schema(), Some("app"));
        // `COMMENT ON TRIGGER` documents a trigger, and the copy of a
        // partitioned table's row trigger on each partition has no comment.
        let trigger_doc = |relation: &str, name: &str| {
            table(&database, relation)
                .triggers(&database)
                .expect("in database")
                .find(|trigger| TriggerLike::name(*trigger) == name)
                .unwrap_or_else(|| panic!("the trigger {name} on {relation} is recorded"))
                .trigger_doc(&database)
                .expect("in database")
        };
        assert_eq!(
            trigger_doc("children", "children_are_kept"),
            Some("keeps every child")
        );
        assert_eq!(trigger_doc("children", "children_parent_kept"), None);
        assert_eq!(
            trigger_doc("events", "events_kept"),
            Some("keeps every event")
        );
        assert_eq!(trigger_doc("events_north", "events_kept"), None);
        let Relation::Table(on) = TriggerLike::relation(trigger, &database).expect("in database")
        else {
            panic!("the trigger is on a table")
        };
        assert_eq!(on.name(), "children");
        assert_eq!(trigger.timing(), Some(TriggerPeriod::Before));
        assert_eq!(
            trigger.orientation(),
            Some(TriggerObjectKind::ForEach(TriggerObject::Row))
        );
        assert_eq!(trigger.events(), &[TriggerEvent::Insert]);
        assert_eq!(trigger.function_name(), Some("keep_row"));
        assert_eq!(
            trigger.function(&database).map(FunctionLike::name),
            Some("keep_row")
        );

        // A function names the type its call yields, and settles per-argument
        // null behaviour the way the catalog records it.
        assert_eq!(
            function.result_type_name(&database).as_deref(),
            Some("integer"),
            "the concrete return type names the call's result"
        );
        assert!(
            function.returns_null_on_null_argument(&database, 0),
            "a strict function settles its `IN` argument"
        );
        assert!(!function.returns_null_on_null_argument(&database, 1));
        let summed = database
            .functions()
            .find(|function| function.name() == "summed")
            .expect("the variadic function is recorded");
        assert!(
            !summed.returns_null_on_null_argument(&database, 0),
            "strictness does not settle a `VARIADIC` argument"
        );
        let nullish = database
            .functions()
            .find(|function| function.name() == "nullish")
            .expect("the non-strict function is recorded");
        assert!(
            !nullish.returns_null_on_null_argument(&database, 0),
            "the catalog records no per-argument behaviour for a non-strict user function"
        );
        let splits = database
            .functions()
            .find(|function| function.name() == "splits")
            .expect("the output-argument function is recorded");
        assert_eq!(
            splits.result_type_name(&database).as_deref(),
            Some("record"),
            "several output arguments leave the result the `record` type"
        );
        let out_first = database
            .functions()
            .find(|function| function.name() == "out_first")
            .expect("the output-first function is recorded");
        assert_eq!(
            out_first.result_type_name(&database).as_deref(),
            Some("record"),
            "a single output argument resolves to the type it declares"
        );

        // A bound body resolves the functions it calls, or reports the refusal.
        let bound = database
            .functions()
            .find(|function| function.name() == "bind_total")
            .expect("the bound function is recorded");
        assert_eq!(
            bound
                .bound_body_functions(&database)
                .expect("in database")
                .count(),
            0
        );

        // `EXECUTE` holders, `PUBLIC` first while it holds the privilege, then
        // the owner, then the grantees in the order first granted.
        let holders: Vec<PrivilegeHolder> = function
            .execute_holders(&database)
            .expect("in database")
            .collect();
        assert_eq!(
            holders,
            vec![
                PrivilegeHolder::Public,
                PrivilegeHolder::Role("app_owner".into()),
            ]
        );
        let guarded = database
            .functions()
            .find(|function| function.name() == "guarded")
            .expect("the guarded function is recorded");
        let holders: Vec<PrivilegeHolder> = guarded
            .execute_holders(&database)
            .expect("in database")
            .collect();
        assert_eq!(holders, vec![PrivilegeHolder::Role("app_owner".into())]);
        assert!(
            !guarded
                .is_executable_by_public(&database)
                .expect("in database"),
            "the `REVOKE` took `EXECUTE` from `PUBLIC`"
        );
        assert!(
            guarded
                .can_execute(app_owner, &database)
                .expect("in database")
        );

        // A check constraint resolves its table and the functions its expression
        // calls, and reports a call the expression does not hold.
        let admitted = table(&database, "children")
            .check_constraints(&database)
            .expect("in database")
            .find(|constraint| constraint.name() == "children_parent_admitted")
            .expect("the constraint is recorded");
        assert_eq!(
            CheckConstraintLike::table(admitted, &database)
                .expect("in database")
                .name(),
            "children"
        );
        let call = first_call(admitted.expression(), "admitted");
        let reached: Vec<&str> =
            CheckConstraintLike::functions_reached_by(admitted, call, &database)
                .expect("the call is a node of the expression")
                .map(FunctionLike::name)
                .collect();
        assert_eq!(reached, vec!["admitted"]);
        let absent = match select_expr("SELECT app.doubled(parent_id)") {
            Expr::Function(function) => function,
            other => panic!("the projection is the call itself, got {other:?}"),
        };
        assert!(
            CheckConstraintLike::functions_reached_by(admitted, &absent, &database)
                .is_err_and(|error| matches!(error, LookupError::CallNotInExpression { .. }))
        );

        // A policy resolves the functions its expressions call, the same way the
        // check constraint does.
        let using = calling
            .using_expression(&database)
            .expect("in database")
            .expect("the policy carries a `USING` expression");
        let call = first_call(using, "doubled");
        let reached: Vec<&str> = calling
            .functions_reached_by(call, &database)
            .expect("the call is a node of the expression")
            .map(FunctionLike::name)
            .collect();
        assert_eq!(reached, vec!["doubled"]);
        assert!(
            calling
                .functions_reached_by(&absent, &database)
                .is_err_and(|error| matches!(
                    error,
                    pg_diesel::sql_traits::errors::LookupError::CallNotInExpression { .. }
                ))
        );

        // A set-returning call written in `FROM` inside a policy's subquery
        // reaches its function from either clause, matched by address, so the
        // same call parsed apart is refused under its written name.
        let from_visible = database
            .policies()
            .find(|policy| PolicyLike::name(policy) == "parents_from_visible")
            .expect("the policy is recorded");
        let using = from_visible
            .using_expression(&database)
            .expect("in database")
            .expect("the policy carries a `USING` expression");
        let check = from_visible
            .check_expression(&database)
            .expect("in database")
            .expect("the policy carries a `WITH CHECK` expression");
        for clause in [using, check] {
            let reached: Vec<&str> = from_visible
                .functions_reached_by(from_call(clause), &database)
                .expect("the call is a node of the expression")
                .map(FunctionLike::name)
                .collect();
            assert_eq!(reached, vec!["visible_ids"], "{clause}");
        }
        let copy = using.clone();
        let refused = from_visible
            .functions_reached_by(from_call(&copy), &database)
            .map(|_| ())
            .expect_err("a copy of the call is no node of the expression");
        let LookupError::CallNotInExpression { call } = refused else {
            panic!("a call outside the expression is refused, got {refused:?}")
        };
        assert_eq!(call, "app.visible_ids()");

        // A column grant on a relation that is no table resolves to that
        // relation, and the grant names the role that granted it.
        let foreign_grant = database
            .column_grants()
            .find(|grant| grant.relation_name() == "remote_lines")
            .expect("the foreign table column grant is recorded");
        assert!(matches!(
            foreign_grant.relation(&database),
            Some(Relation::ForeignTable(_))
        ));
        assert_eq!(foreign_grant.granted_by(&database), Some("user"));
        let worker = database.role("app_worker").expect("the role is recorded");
        assert!(foreign_grant.applies_to_role(app_owner));
        assert!(!foreign_grant.applies_to_role(worker));
        let GrantTarget::Tables(names) = foreign_grant.target() else {
            panic!("a relation grant names its table");
        };
        let targets: Vec<String> = names.map(|name| name.to_string()).collect();
        assert_eq!(targets, vec![r#""app"."remote_lines""#.to_string()]);
        let body = database
            .foreign_tables()
            .find(|foreign| foreign.name() == "remote_lines")
            .expect("the foreign table is recorded")
            .columns(&database)
            .expect("in database")
            .find(|column| column.column_name() == "body")
            .expect("the column is recorded");
        let options: Vec<(String, String)> = ColumnLike::foreign_options(body)
            .map(|(key, value)| (key.into_owned(), value.to_string()))
            .collect();
        assert_eq!(
            options,
            vec![("force_not_null".to_string(), "true".to_string())]
        );
        let view_grant = database
            .column_grants()
            .find(|grant| grant.relation_name() == "parent_names")
            .expect("the view column grant is recorded");
        assert!(matches!(
            view_grant.relation(&database),
            Some(Relation::View(_))
        ));
        assert!(view_grant.table(&database).is_none(), "a view is no table");
        let materialized_grant = database
            .column_grants()
            .find(|grant| grant.relation_name() == "parent_ids")
            .expect("the materialized view column grant is recorded");
        assert!(matches!(
            materialized_grant.relation(&database),
            Some(Relation::MaterializedView(_))
        ));

        // The grant one role recorded names its grantor, and the sequence grants
        // reach the sequences they name.
        let delegated = database
            .table_grants()
            .find(|grant| {
                grant.grantee_role() == Some("app_worker")
                    && grant.relation_name() == Some("events")
            })
            .expect("the delegated grant is recorded");
        assert_eq!(delegated.granted_by(&database), Some("app_owner"));
        assert!(delegated.applies_to_role(worker));
        assert!(!delegated.applies_to_role(app_owner));
        let sequence_grant = database
            .table_grants()
            .find(|grant| {
                grant.grantee_role() == Some("app_worker") && grant.relation_name() == Some("odd")
            })
            .expect("the sequence grant is recorded");
        let relations: Vec<Relation<'_, PgDieselDatabase>> =
            sequence_grant.relations(&database).collect();
        assert_eq!(relations.len(), 1);
        assert!(matches!(
            relations
                .into_iter()
                .next()
                .expect("the grant reaches a relation"),
            Relation::Sequence(_)
        ));
        assert_eq!(
            sequence_grant.tables(&database).count(),
            0,
            "a sequence is no table"
        );
        let all = database
            .table_grants()
            .find(|grant| {
                grant.grantee_role() == Some("app_owner") && grant.relation_name() == Some("counts")
            })
            .expect("the `GRANT ALL` on the sequence is recorded");
        assert!(
            all.is_all_privileges(),
            "`GRANT ALL` reaches the sequence as the spellings the server materializes"
        );

        // A sequence answers the parameters `pg_sequence` records, and the
        // extension the database holds spells the version it was created with.
        let odd = database
            .sequences()
            .find(|sequence| sequence.name() == "odd")
            .expect("the sequence is recorded");
        assert_eq!(SequenceLike::parameters(odd), odd.parameters());
        let parameters = odd.parameters();
        assert_eq!(parameters.data_type(), SequenceType::BigInt);
        assert_eq!(parameters.increment(), 2);
        assert_eq!(parameters.min_value(), 1);
        assert_eq!(parameters.max_value(), 100);
        assert_eq!(parameters.start(), 3);
        assert_eq!(parameters.cache(), 5);
        assert!(parameters.cycles());
        let counts = database
            .sequences()
            .find(|sequence| sequence.name() == "counts")
            .expect("the sequence is recorded");
        assert_eq!(counts.parameters().cache(), 1);
        assert!(!counts.parameters().cycles());
        let plpgsql = database
            .extensions()
            .find(|extension| extension.name() == "plpgsql")
            .expect("every database holds `plpgsql`");
        assert_eq!(ExtensionLike::version(plpgsql), Some("1.0"));
        assert_eq!(plpgsql.version(), "1.0");

        // The schema names the role that owns it.
        let app_schema = DatabaseLike::schemas(&database)
            .find(|schema| SchemaLike::name(schema) == "app")
            .expect("the schema is recorded");
        assert_eq!(SchemaLike::authorization(app_schema), Some("app_owner"));

        // The table's TOAST relation holds its own storage parameters, and a role
        // that holds no privilege at all names none the table could carry.
        let docs = table(&database, "docs");
        assert_eq!(
            docs.toast_storage_parameters(),
            &[
                ("autovacuum_enabled".to_string(), "false".to_string()),
                ("vacuum_truncate".to_string(), "true".to_string()),
            ]
        );
        let toast: Vec<(String, String)> = TableLike::toast_storage_parameters(docs)
            .map(|(name, value)| (name.into_owned(), value.into_owned()))
            .collect();
        assert_eq!(toast.len(), 2);
        let privileges = table(&database, "events")
            .possible_privileges(worker, &database)
            .expect("in database");
        assert!(
            privileges.select.on_table(),
            "`GRANT SELECT` reaches the table and so every column"
        );
        assert!(!privileges.delete);

        // The trigger the catalog stores for `TRUNCATE` answers the event the
        // mask records.
        let truncated = database
            .triggers()
            .find(|trigger| TriggerLike::name(trigger) == "events_truncated")
            .expect("the trigger is recorded");
        assert_eq!(truncated.events(), &[TriggerEvent::Truncate]);

        // The dialect predicates ask about the types the catalog resolved.
        let flag = table(&database, "notes")
            .columns(&database)
            .expect("in database")
            .find(|column| column.column_name() == "flag")
            .expect("the column is recorded");
        assert_eq!(PostgresDialect.is_bool(&database, flag), TypeMatch::Yes);
        assert_eq!(PostgresDialect.is_uuid(&database, flag), TypeMatch::No);
        let stamp = table(&database, "notes")
            .columns(&database)
            .expect("in database")
            .find(|column| column.column_name() == "stamp")
            .expect("the column is recorded");
        assert_eq!(PostgresDialect.is_uuid(&database, stamp), TypeMatch::Yes);
        assert_eq!(PostgresDialect.is_bool(&database, stamp), TypeMatch::No);
        assert!(
            flag.created_from_query(&database).is_none(),
            "`PostgreSQL` records a type for every column"
        );

        // The bare `CREATE TYPE` holds a name the later definition takes over.
        let placeholder = database
            .user_defined_types()
            .find(|user_type| user_type.name() == "placeholder")
            .expect("the shell type is recorded");
        assert_eq!(placeholder.kind(), UserDefinedTypeKind::Shell);
    }
}

/// Returns how many statements a load of the `app` tables `tables` runs.
fn load_statements(conn: &mut PgConnection, database_name: &str, tables: &[&str]) -> usize {
    let statements = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&statements);
    conn.set_instrumentation(move |event: InstrumentationEvent<'_>| {
        if matches!(event, InstrumentationEvent::StartQuery { .. }) {
            counted.fetch_add(1, Ordering::Relaxed);
        }
    });
    let database: PgDieselDatabase = PgDieselDatabaseBuilder::default()
        .connection(conn)
        .catalog(database_name)
        .schema("app")
        .tables(tables.iter().map(|table| ("app", *table)))
        .try_into()
        .expect("the selected tables load");
    assert_eq!(
        database.tables().count() + database.foreign_tables().count(),
        tables.len()
    );
    statements.load(Ordering::Relaxed)
}

/// The statements a connection ran, each without its binds, and the ones
/// diesel prepared into the connection's statement cache.
#[derive(Default)]
struct StatementLog {
    executed: Vec<String>,
    cached: BTreeSet<String>,
}

/// Loads the `app` schema, only the tables `tables` when given.
fn load_app(conn: &mut PgConnection, database_name: &str, tables: Option<&[&str]>) {
    let mut builder = PgDieselDatabaseBuilder::default()
        .connection(conn)
        .catalog(database_name)
        .schema("app");
    if let Some(tables) = tables {
        builder = builder.tables(tables.iter().map(|table| ("app", *table)));
    }
    let _: PgDieselDatabase = builder.try_into().expect("the schema loads");
}

/// A load repeated on a connection prepares no statement again, so the
/// server parses and plans none of its catalog reads from scratch.
#[tokio::test]
async fn a_repeated_load_reuses_every_prepared_statement() {
    for &major in COMPILED_MAJORS {
        let database_name = "repeated_load";
        let docker = reference_docker(major, database_name)
            .await
            .expect("the database starts");
        let mut conn: PgConnection =
            establish_connection(docker.port, database_name).expect("the connection opens");
        conn.batch_execute(FIXTURE).expect("the fixture applies");
        let log = Arc::new(Mutex::new(StatementLog::default()));
        let recorded = Arc::clone(&log);
        conn.set_instrumentation(move |event: InstrumentationEvent<'_>| {
            let mut log = recorded.lock();
            match event {
                InstrumentationEvent::CacheQuery { sql, .. } => {
                    log.cached.insert(sql.to_owned());
                }
                InstrumentationEvent::StartQuery { query, .. } => {
                    let printed = query.to_string();
                    let sql = printed
                        .split_once(" -- binds: ")
                        .map_or(printed.as_str(), |(sql, _)| sql);
                    log.executed.push(sql.to_owned());
                }
                _ => {}
            }
        });

        for tables in [None, Some(&["children", "parents"][..])] {
            load_app(&mut conn, database_name, tables);
            let cached = {
                let mut log = log.lock();
                log.executed.clear();
                log.cached.clone()
            };
            load_app(&mut conn, database_name, tables);
            let log = log.lock();
            let prepared_again: Vec<&str> = log
                .executed
                .iter()
                .map(String::as_str)
                .filter(|sql| !cached.contains(*sql))
                // Transaction control runs unprepared.
                .filter(|sql| {
                    !["BEGIN", "ROLLBACK", "SAVEPOINT "]
                        .iter()
                        .any(|control| sql.starts_with(control))
                })
                .collect();
            assert!(
                prepared_again.is_empty(),
                "PostgreSQL {major} prepares again for the tables {tables:?}: {prepared_again:#?}"
            );
        }
    }
}

/// A load runs as many statements for one table as for every table with
/// their columns, keys, indexes and policies.
#[tokio::test]
async fn load_statements_do_not_grow_with_the_selection() {
    for &major in COMPILED_MAJORS {
        let database_name = "load_statements";
        let docker = reference_docker(major, database_name)
            .await
            .expect("the database starts");
        let mut conn: PgConnection =
            establish_connection(docker.port, database_name).expect("the connection opens");
        conn.batch_execute(FIXTURE).expect("the fixture applies");

        let every_table = [
            "children",
            "docs",
            "events",
            "events_north",
            "notes",
            "parents",
            "remote_lines",
            "secret_notes",
        ];
        assert_eq!(
            load_statements(&mut conn, database_name, &["notes"]),
            load_statements(&mut conn, database_name, &every_table),
            "PostgreSQL {major} runs the same statements for one table and for all"
        );
    }
}

/// The calls `expression` writes, outermost first, through the nodes the
/// reach fixture spells.
fn written_calls(expression: &Expr) -> Vec<&Function> {
    let mut calls = Vec::new();
    let mut pending = vec![expression];
    while let Some(node) = pending.pop() {
        match node {
            Expr::Function(function) => {
                calls.push(function);
                if let FunctionArguments::List(list) = &function.args {
                    pending.extend(list.args.iter().filter_map(|argument| match argument {
                        FunctionArg::Unnamed(FunctionArgExpr::Expr(inner))
                        | FunctionArg::Named {
                            arg: FunctionArgExpr::Expr(inner),
                            ..
                        } => Some(inner),
                        _ => None,
                    }));
                }
            }
            Expr::BinaryOp { left, right, .. } => pending.extend([&**left, &**right]),
            Expr::Position { expr, r#in } => pending.extend([&**expr, &**r#in]),
            Expr::Nested(inner)
            | Expr::UnaryOp { expr: inner, .. }
            | Expr::IsNull { expr: inner, .. }
            | Expr::IsNotNull { expr: inner, .. }
            | Expr::Cast { expr: inner, .. } => pending.push(inner),
            _ => {}
        }
    }
    calls
}

/// The schema, name and argument types of `function`.
fn signature(function: &PgFunction, database: &PgDieselDatabase) -> String {
    format!(
        "{}.{}({})",
        function.schema(),
        FunctionLike::name(function),
        function
            .argument_type_names(database)
            .collect::<Vec<_>>()
            .join(", ")
    )
}

/// What a consumer asks about the table `app.users` of the reach fixture,
/// one answer per line, beside the functions those answers reach.
#[allow(clippy::too_many_lines)]
fn users_answers<'db>(database: &'db PgDieselDatabase) -> Vec<String> {
    let mut answers = Vec::new();
    let mut reached_functions: Vec<&'db PgFunction> = Vec::new();
    let mut record_calls =
        |answers: &mut Vec<String>,
         owner: String,
         expression: Option<&Expr>,
         reach: &dyn Fn(&Function) -> Result<Vec<&'db PgFunction>, LookupError>| {
            for call in expression.map(written_calls).unwrap_or_default() {
                let reached = reach(call);
                if let Ok(functions) = &reached {
                    reached_functions.extend(functions.iter().copied());
                }
                let reached = reached.map(|functions| {
                    functions
                        .into_iter()
                        .map(|function| signature(function, database))
                        .collect::<Vec<_>>()
                });
                answers.push(format!("{owner} call {call} reaches {reached:?}"));
            }
        };

    let users = table(database, "users");
    for column in users.columns(database).expect("in database") {
        let name = column.column_name().to_owned();
        answers.push(format!(
            "column {name} type {:?} default {:?} generated {:?}",
            column.data_type(database),
            column.default_expression().map(ToString::to_string),
            column.generation_expression().map(ToString::to_string),
        ));
        for expression in [column.default_expression(), column.generation_expression()] {
            record_calls(
                &mut answers,
                format!("column {name}"),
                expression,
                &|call| {
                    ColumnLike::functions_reached_by(column, call, database).map(Iterator::collect)
                },
            );
        }
    }
    for check in users.check_constraints(database).expect("in database") {
        answers.push(format!("check {}", check.expression()));
        record_calls(
            &mut answers,
            "check".to_owned(),
            Some(check.expression()),
            &|call| {
                CheckConstraintLike::functions_reached_by(check, call, database)
                    .map(Iterator::collect)
            },
        );
    }
    for index in users.indices(database).expect("in database") {
        let expression = IndexLike::expression(index, database).expect("in database");
        answers.push(format!(
            "index {:?} {expression} where {:?}",
            IndexLike::name(index),
            IndexLike::predicate(index).map(ToString::to_string)
        ));
        for expression in [Some(expression), IndexLike::predicate(index)] {
            record_calls(
                &mut answers,
                format!("index {:?}", IndexLike::name(index)),
                expression,
                &|call| {
                    IndexLike::functions_reached_by(index, call, database).map(Iterator::collect)
                },
            );
        }
    }
    for policy in database.policies() {
        let using = policy.using_expression(database).expect("in database");
        let check = policy.check_expression(database).expect("in database");
        answers.push(format!(
            "policy {} roles {:?} using {:?} check {:?}",
            PolicyLike::name(policy),
            policy.roles(database).collect::<Vec<_>>(),
            using.map(ToString::to_string),
            check.map(ToString::to_string),
        ));
        for expression in [using, check] {
            record_calls(
                &mut answers,
                format!("policy {}", PolicyLike::name(policy)),
                expression,
                &|call| {
                    policy
                        .functions_reached_by(call, database)
                        .map(Iterator::collect)
                },
            );
        }
    }
    for trigger in database.triggers() {
        let function = TriggerLike::function(trigger, database);
        answers.push(format!(
            "trigger {} runs {:?}",
            TriggerLike::name(trigger),
            function.map(|function| signature(function, database))
        ));
        reached_functions.extend(function);
    }
    for grant in users.grants(database).expect("in database") {
        answers.push(format!("grant {grant:?}"));
    }
    reached_functions.push(function(database, "auth", "enroll", &["text"]));

    let mut described = BTreeSet::new();
    while let Some(function) = reached_functions.pop() {
        if !described.insert(signature(function, database)) {
            continue;
        }
        let references = function.referenced_functions(database);
        if let Ok(references) = &references {
            reached_functions.extend(references.iter().copied());
        }
        answers.push(format!(
            "function {} security {:?} doc {:?} holders {:?} calls {:?} tables {:?}",
            signature(function, database),
            function.security_mode(),
            function.function_doc(database),
            function
                .execute_holders(database)
                .map(Iterator::collect::<Vec<_>>),
            references.map(|references| {
                references
                    .into_iter()
                    .map(|reference| signature(reference, database))
                    .collect::<Vec<_>>()
            }),
            function.referenced_tables(database).map(|tables| {
                tables
                    .into_iter()
                    .map(|table| format!("{}.{}", table.schema(), table.name()))
                    .collect::<Vec<_>>()
            }),
        ));
    }
    answers
}

/// A load of one table answers what it is asked about that table as a load
/// of the whole schema does, through a policy helper in another schema that
/// calls a built-in and a `SECURITY DEFINER` function writing the table,
/// while it reads only the functions those reach.
#[tokio::test]
async fn selected_load_answers_as_the_full_load() {
    for &major in COMPILED_MAJORS {
        let database_name = "selected_load_answers";
        let docker = reference_docker(major, database_name)
            .await
            .expect("the database starts");
        let mut conn: PgConnection =
            establish_connection(docker.port, database_name).expect("the connection opens");
        conn.batch_execute(
            "
        CREATE ROLE app_reader;
        CREATE SCHEMA app;
        CREATE SCHEMA auth;
        CREATE FUNCTION auth.setting_id() RETURNS integer LANGUAGE sql STABLE
            AS $$ SELECT nullif(current_setting('app.user_id', true), '')::integer $$;
        CREATE FUNCTION auth.current_user_id() RETURNS integer LANGUAGE sql STABLE
            AS $$ SELECT auth.setting_id() $$;
        COMMENT ON FUNCTION auth.current_user_id() IS 'the signed-in user';
        REVOKE EXECUTE ON FUNCTION auth.current_user_id() FROM PUBLIC;
        GRANT EXECUTE ON FUNCTION auth.current_user_id() TO app_reader;
        CREATE TABLE app.users (
            id integer PRIMARY KEY,
            email text NOT NULL CHECK (position('@' in email) > 1),
            handle text GENERATED ALWAYS AS (lower(email)) STORED,
            created timestamptz NOT NULL DEFAULT now()
        );
        CREATE INDEX users_email ON app.users (upper(email)) WHERE length(email) > 3;
        ALTER TABLE app.users ENABLE ROW LEVEL SECURITY;
        CREATE POLICY users_own ON app.users TO app_reader
            USING (id = auth.current_user_id())
            WITH CHECK (auth.current_user_id() IS NOT NULL);
        GRANT SELECT ON app.users TO app_reader;
        CREATE FUNCTION app.touch() RETURNS trigger LANGUAGE plpgsql
            AS $$ BEGIN NEW.created := clock_timestamp(); RETURN NEW; END $$;
        CREATE TRIGGER users_touch BEFORE UPDATE ON app.users
            FOR EACH ROW EXECUTE FUNCTION app.touch();
        CREATE FUNCTION auth.enroll(address text) RETURNS void LANGUAGE sql SECURITY DEFINER
            AS $$ INSERT INTO app.users (id, email) VALUES (1, address) $$;
        CREATE TABLE app.unrelated (id integer PRIMARY KEY, word text DEFAULT md5('x'));
        ",
        )
        .expect("the reach fixture applies");

        let full: PgDieselDatabase = PgDieselDatabaseBuilder::default()
            .connection(&mut conn)
            .catalog(database_name)
            .schema("app")
            .try_into()
            .expect("the schema loads");
        let selected: PgDieselDatabase = PgDieselDatabaseBuilder::default()
            .connection(&mut conn)
            .catalog(database_name)
            .schema("app")
            .tables([("app", "users")])
            .try_into()
            .expect("the selected table loads");

        let answers = users_answers(&selected);
        assert_eq!(answers, users_answers(&full), "PostgreSQL {major}");
        assert!(
            answers
                .iter()
                .any(|answer| answer.contains("pg_catalog.current_setting(")),
            "the policy helper's helper reaches the built-in: {answers:#?}"
        );
        assert!(
            answers
                .iter()
                .any(|answer| answer.starts_with("function auth.enroll(")
                    && answer.ends_with(r#"tables Ok(["app.users"])"#)),
            "the definer function writing the table is loaded: {answers:#?}"
        );
        assert!(
            selected.functions().count() * 4 < full.functions().count(),
            "PostgreSQL {major} loads {} of {} functions",
            selected.functions().count(),
            full.functions().count()
        );
    }
}

/// A reader with partial privileges sees the schemas, tables, primary keys
/// and foreign keys the `information_schema` views show it. A schema or table
/// it holds no privilege on stays hidden, a key column it holds no privilege
/// on hides its foreign key, and a primary key stays hidden unless it holds a
/// privilege beyond `SELECT` on the table.
#[tokio::test]
async fn keys_follow_the_reader_privileges() {
    for &major in COMPILED_MAJORS {
        let database_name = "keys_follow_the_reader_privileges";
        let docker = reference_docker(major, database_name)
            .await
            .expect("the database starts");
        let mut conn: PgConnection =
            establish_connection(docker.port, database_name).expect("the connection opens");
        conn.batch_execute(
            "
        CREATE ROLE reader;
        CREATE SCHEMA app;
        GRANT USAGE ON SCHEMA app TO reader;
        CREATE TABLE app.parents (id INTEGER PRIMARY KEY, code TEXT UNIQUE);
        CREATE TABLE app.children (
            b INTEGER,
            a INTEGER,
            parent_id INTEGER REFERENCES app.parents (id),
            PRIMARY KEY (a, b)
        );
        CREATE TABLE app.hidden (id INTEGER PRIMARY KEY, parent_id INTEGER REFERENCES app.parents (id));
        CREATE TABLE app.mine (id INTEGER PRIMARY KEY, parent_id INTEGER REFERENCES app.parents (id));
        ALTER TABLE app.mine OWNER TO reader;
        GRANT SELECT (id) ON app.parents TO reader;
        GRANT SELECT ON app.children TO reader;
        GRANT REFERENCES (parent_id) ON app.children TO reader;
        GRANT SELECT (id) ON app.hidden TO reader;
        CREATE TABLE app.secret (id INTEGER PRIMARY KEY);
        CREATE SCHEMA closed;
        SET ROLE reader;
        ",
        )
        .expect("the privilege fixture applies");

        let database: PgDieselDatabase = PgDieselDatabaseBuilder::default()
            .connection(&mut conn)
            .catalog(database_name)
            .schemas(["app", "closed"])
            .try_into()
            .expect("the schema loads");
        let schemas: Vec<String> = database
            .schemas()
            .map(|(schema, ())| schema.stored_name().into_owned())
            .collect();
        for schema in ["app", "closed"] {
            assert!(
                schemas.iter().any(|listed| listed == schema),
                "{schema} on PostgreSQL {major}: {schemas:?}"
            );
        }
        let mut tables: Vec<&str> = database.tables().map(TableLike::table_name).collect();
        tables.sort_unstable();
        assert_eq!(
            tables,
            ["children", "hidden", "mine", "parents"],
            "PostgreSQL {major}"
        );
        let keys = |name: &str| {
            let loaded = table(&database, name);
            let primary: Vec<&str> = loaded
                .primary_key_columns(&database)
                .expect("in database")
                .map(ColumnLike::column_name)
                .collect();
            let foreign: Vec<Vec<&str>> = loaded
                .foreign_keys(&database)
                .expect("in database")
                .map(|key| {
                    key.host_columns(&database)
                        .expect("in database")
                        .map(ColumnLike::column_name)
                        .collect()
                })
                .collect();
            (primary, foreign)
        };
        assert_eq!(keys("parents"), (vec![], vec![]), "PostgreSQL {major}");
        assert_eq!(
            keys("children"),
            (vec!["a", "b"], vec![vec!["parent_id"]]),
            "PostgreSQL {major}"
        );
        assert_eq!(keys("hidden"), (vec![], vec![]), "PostgreSQL {major}");
        assert_eq!(
            keys("mine"),
            (vec!["id"], vec![vec!["parent_id"]]),
            "PostgreSQL {major}"
        );
    }
}

/// A reader that is not a superuser loads a schema with the role
/// memberships and the policy roles a superuser reads.
#[tokio::test]
async fn reader_without_superuser_loads_memberships_and_policy_roles() {
    for &major in COMPILED_MAJORS {
        let database_name = "reader_without_superuser_loads";
        let docker = reference_docker(major, database_name)
            .await
            .expect("the database starts");
        let mut conn: PgConnection =
            establish_connection(docker.port, database_name).expect("the connection opens");
        conn.batch_execute(
            "
        CREATE ROLE plain_reader NOINHERIT;
        CREATE ROLE plain_editors;
        GRANT plain_editors TO plain_reader;
        CREATE SCHEMA app;
        GRANT USAGE ON SCHEMA app TO plain_reader;
        CREATE TABLE app.notes (id INTEGER PRIMARY KEY);
        ALTER TABLE app.notes ENABLE ROW LEVEL SECURITY;
        CREATE POLICY notes_for_editors ON app.notes TO plain_editors USING (true);
        GRANT SELECT ON app.notes TO plain_reader;
        SET ROLE plain_reader;
        ",
        )
        .expect("the fixture applies");

        let database: PgDieselDatabase = PgDieselDatabaseBuilder::default()
            .connection(&mut conn)
            .catalog(database_name)
            .schema("app")
            .try_into()
            .expect("the schema loads");
        let membership = database
            .role_memberships()
            .find(|membership| membership.member_name() == "plain_reader")
            .expect("the membership is read");
        assert_eq!(
            (membership.role_name(), membership.inherit_option()),
            ("plain_editors", false),
            "PostgreSQL {major}"
        );
        let policy = table(&database, "notes")
            .policies(&database)
            .expect("in database")
            .next()
            .expect("the policy is read");
        let roles: Vec<String> = policy.roles(&database).map(ToString::to_string).collect();
        assert_eq!(roles, ["\"plain_editors\""], "PostgreSQL {major}");
    }
}

#[tokio::test]
async fn fetched_rows_record_the_reading_session_and_refuse_another_format() {
    for &major in COMPILED_MAJORS {
        let database_name = "fetched_rows_header";
        let docker = reference_docker(major, database_name)
            .await
            .expect("the database starts");
        let mut conn: PgConnection =
            establish_connection(docker.port, database_name).expect("the connection opens");
        conn.batch_execute(
            "
            CREATE SCHEMA app;
            CREATE TABLE app.items (id INTEGER PRIMARY KEY);
            CREATE ROLE reader;
            GRANT USAGE ON SCHEMA app TO reader;
            SET search_path TO app, public;
            SET ROLE reader;
            ",
        )
        .expect("the session fixture applies");

        let rows = PgDieselDatabaseBuilder::default()
            .connection(&mut conn)
            .catalog(database_name)
            .schemas(["app", "public"])
            .fetch()
            .expect("the schemas are fetched");
        let header = rows.header();
        assert_eq!(header.database(), database_name);
        assert_eq!(header.role(), "reader");
        assert_eq!(header.search_path(), ["app", "public"]);
        assert_eq!(header.server_version().major(), major);
        assert_eq!(header.format_version(), CATALOG_ROWS_FORMAT_VERSION);
        assert_eq!(rows.schemas(), ["app", "public"]);
        assert_eq!(rows.table_selection(), None);
        let built_from = std::process::Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .output()
            .ok()
            .filter(|output| output.status.success())
            .map(|output| {
                String::from_utf8(output.stdout)
                    .expect("git prints UTF-8")
                    .trim()
                    .to_owned()
            });
        assert_eq!(header.pg_diesel_revision(), built_from.as_deref());

        let selected = PgDieselDatabaseBuilder::default()
            .connection(&mut conn)
            .catalog(database_name)
            .schemas(["app", "public"])
            .tables([("app", "items")])
            .fetch()
            .expect("the selected table is fetched");
        assert_eq!(
            selected.table_selection(),
            Some(&[("app".to_owned(), "items".to_owned())][..])
        );

        #[cfg(feature = "serde")]
        {
            let mut serialized = serde_json::to_value(&rows).expect("the rows serialize");
            serialized["header"]["format_version"] = (CATALOG_ROWS_FORMAT_VERSION + 1).into();
            let other_format: pg_diesel::database::PgCatalogRows =
                serde_json::from_value(serialized).expect("the rows deserialize");
            let error = PgDieselDatabase::try_from(other_format)
                .expect_err("rows of another format are refused");
            assert!(
                matches!(
                    error,
                    PgDatabaseBuildError::RowFormatVersion { found, expected }
                        if found == CATALOG_ROWS_FORMAT_VERSION + 1
                            && expected == CATALOG_ROWS_FORMAT_VERSION
                ),
                "unexpected error: {error:?}"
            );
        }
    }
}
