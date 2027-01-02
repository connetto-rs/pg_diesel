//! Partial reads, which read again only what a statement changed, against
//! whole reads of the same state.

use std::{collections::HashSet, fs, ptr};

use diesel::connection::{AnsiTransactionManager, TransactionManager};
use pg_diesel::{
    database::PgSharedObjects,
    model_metadata::{IndexMetadata, IndexedRelation, PgFunction},
    sql_traits::traits::{FunctionLike, PolicyLike, TableLike, ViewLike},
    sqlparser::{
        keywords::Keyword,
        tokenizer::{Token, Tokenizer},
    },
};

use super::{
    AlreadyStored, COMPILED_MAJORS, DatabaseLike, MAINTENANCE, PgConnection, PgDieselDatabase,
    PgDieselDatabaseBuilder, PostgreSqlDialect, SimpleConnection, corpus, describe, differences,
    document_scope, drop_document_roles, establish_connection, minimum_server, quoted,
    reference_docker,
};

/// Returns the statements of `ddl`, each with its own text.
fn statements(ddl: &str) -> Vec<String> {
    let tokens = Tokenizer::new(&PostgreSqlDialect {}, ddl)
        .tokenize()
        .expect("the document tokenizes");
    let mut statements = Vec::new();
    let mut statement = String::new();
    // The `BEGIN ATOMIC` bodies, the `CASE` expressions within them and the
    // parentheses, whose semicolons end no statement.
    let mut blocks = 0_usize;
    let mut parentheses = 0_usize;
    let mut previous: Option<Keyword> = None;
    for token in tokens {
        if let Token::Word(word) = &token {
            match word.keyword {
                Keyword::ATOMIC if previous == Some(Keyword::BEGIN) => blocks += 1,
                Keyword::CASE if blocks > 0 => blocks += 1,
                Keyword::END if blocks > 0 => blocks -= 1,
                _ => {}
            }
            previous = Some(word.keyword);
        } else if !matches!(token, Token::Whitespace(_)) {
            previous = None;
        }
        match token {
            Token::LParen => parentheses += 1,
            Token::RParen => parentheses = parentheses.saturating_sub(1),
            _ => {}
        }
        if token == Token::SemiColon && blocks == 0 && parentheses == 0 {
            if !statement.trim().is_empty() {
                statements.push(std::mem::take(&mut statement));
            }
            statement.clear();
        } else {
            statement.push_str(&token.to_string());
        }
    }
    if !statement.trim().is_empty() {
        statements.push(statement);
    }
    statements
}

/// Applies `statement`, beginning and ending transactions through the
/// transaction manager of `connection`, so the savepoints of a read stay
/// within them.
fn apply(connection: &mut PgConnection, statement: &str) {
    let applied = match statement {
        "BEGIN" => AnsiTransactionManager::begin_transaction(connection),
        "COMMIT" => AnsiTransactionManager::commit_transaction(connection),
        "ROLLBACK" => AnsiTransactionManager::rollback_transaction(connection),
        _ => connection.batch_execute(statement),
    };
    applied.unwrap_or_else(|error| panic!("{statement} applies: {error}"));
}

/// Adds each function of `reached` to `held` under `holder`.
fn hold<'database>(
    held: &mut Vec<(String, &'database PgFunction)>,
    holder: &str,
    reached: impl Iterator<Item = &'database PgFunction>,
) {
    held.extend(reached.map(|function| (holder.to_owned(), function)));
}

/// An index by its name, its comment and the functions its metadata holds.
type IndexFacts<'database> = (
    &'database str,
    Option<&'database str>,
    Vec<&'database PgFunction>,
);

/// Returns what `metadata` holds of the index `name`.
fn index_facts<'database, Relation: IndexedRelation>(
    name: &'database str,
    metadata: Option<&'database IndexMetadata<Relation>>,
) -> IndexFacts<'database> {
    let metadata = metadata.expect("the index carries metadata");
    let functions = metadata.expression_calls().functions();
    let functions = functions.chain(metadata.predicate_calls().functions());
    (name, metadata.description(), functions.collect())
}

/// Returns every index of `database`.
fn every_index(database: &PgDieselDatabase) -> Vec<IndexFacts<'_>> {
    let mut found = Vec::new();
    for table in database.tables() {
        for index in table
            .unique_indices(database)
            .expect("the table is in the database")
        {
            found.push(index_facts(
                index.name(),
                database.unique_index_metadata(index),
            ));
        }
        for index in table
            .exclusion_indices(database)
            .expect("the table is in the database")
        {
            found.push(index_facts(
                index.name(),
                database.exclusion_index_metadata(index),
            ));
        }
    }
    for index in database.indexes() {
        found.push(index_facts(index.name(), database.index_metadata(index)));
    }
    for index in database.materialized_view_indexes() {
        found.push(index_facts(
            index.name(),
            database.materialized_view_index_metadata(index),
        ));
    }
    found
}

/// Returns the comments on the indexes, the domains and the domain checks of
/// `database`.
fn descriptions(database: &PgDieselDatabase) -> Vec<String> {
    let mut found: Vec<String> = every_index(database)
        .into_iter()
        .map(|(name, description, _)| format!("index {name} {description:?}"))
        .collect();
    for domain in database.domains() {
        let metadata = database
            .domain_metadata(domain)
            .expect("the domain carries metadata");
        found.push(format!(
            "domain {} {:?}",
            domain.name(),
            metadata.description()
        ));
        found.extend((0..metadata.check_calls().len()).map(|position| {
            format!(
                "check {position} of domain {} {:?}",
                domain.name(),
                metadata.check_description(position)
            )
        }));
    }
    found.sort_unstable();
    found
}

/// Returns every function a metadata of `database` holds that is not the
/// one the database lists, and every policy a role holds that is not.
fn unlisted_held_objects(database: &PgDieselDatabase) -> Vec<String> {
    let functions: HashSet<*const PgFunction> = database.functions().map(ptr::from_ref).collect();
    let mut held: Vec<(String, &PgFunction)> = Vec::new();
    for table in database.tables_and_foreign_tables() {
        for column in table
            .columns(database)
            .expect("the table is in the database")
        {
            let metadata = database
                .column_metadata(column)
                .expect("the column carries metadata");
            let holder = format!("column {}.{}", table.table_name(), column.column_name());
            hold(&mut held, &holder, metadata.default_calls().functions());
            hold(&mut held, &holder, metadata.generation_calls().functions());
        }
        for check in table
            .check_constraints(database)
            .expect("the table is in the database")
        {
            let metadata = database
                .check_constraint_metadata(check)
                .expect("the check carries metadata");
            hold(
                &mut held,
                &format!("check {}", check.name()),
                metadata.functions(),
            );
        }
    }
    for (index, _, functions) in every_index(database) {
        hold(&mut held, &format!("index {index}"), functions.into_iter());
    }
    for policy in database.policies() {
        let metadata = database
            .policy_metadata(policy)
            .expect("the policy carries metadata");
        let holder = format!("policy {}", policy.name());
        hold(&mut held, &holder, metadata.using_functions());
        hold(&mut held, &holder, metadata.check_functions());
    }
    for domain in database.domains() {
        let metadata = database
            .domain_metadata(domain)
            .expect("the domain carries metadata");
        let holder = format!("domain {}", domain.name());
        hold(&mut held, &holder, metadata.default_calls().functions());
        for calls in metadata.check_calls() {
            hold(&mut held, &holder, calls.functions());
        }
    }
    let mut unlisted: Vec<String> = held
        .into_iter()
        .filter(|(_, function)| !functions.contains(&ptr::from_ref(*function)))
        .map(|(holder, function)| format!("{holder} holds an unlisted {}", function.name()))
        .collect();
    let policies: Vec<_> = database.policies().map(ptr::from_ref).collect();
    for role in database.roles() {
        let metadata = database
            .role_metadata(role)
            .expect("the role carries metadata");
        unlisted.extend(
            metadata
                .policies()
                .filter(|policy| !policies.contains(&ptr::from_ref(policy.as_ref())))
                .map(|policy| format!("role {} holds an unlisted {}", role.name(), policy.name())),
        );
    }
    unlisted
}

/// Returns the privileges an extension installed on each relation of
/// `database`.
fn installed_privileges(database: &PgDieselDatabase) -> Vec<String> {
    let tables = database.tables().flat_map(|table| {
        table
            .extension_privileges(database)
            .expect("the table is in the database")
            .map(|grant| format!("{} {grant:?}", table.table_name()))
    });
    let views = database
        .views()
        .chain(database.materialized_views())
        .flat_map(|view| {
            view.extension_privileges(database)
                .expect("the view is in the database")
                .map(|grant| format!("{} {grant:?}", view.view_name()))
        });
    tables.chain(views).collect()
}

/// Returns the functions, the grants and the policies of each role of
/// `database` in the order it lists them, its [`descriptions`] and its
/// [`installed_privileges`], by kind.
fn listings(database: &PgDieselDatabase) -> [(&'static str, Vec<String>); 6] {
    [
        ("description", descriptions(database)),
        ("installed privilege", installed_privileges(database)),
        (
            "function",
            database
                .functions()
                .map(|function| function.oid().to_string())
                .collect(),
        ),
        (
            "table grant",
            database
                .table_grants()
                .map(|grant| format!("{grant:?}"))
                .collect(),
        ),
        (
            "column grant",
            database
                .column_grants()
                .map(|grant| format!("{grant:?}"))
                .collect(),
        ),
        (
            "role policy",
            database
                .roles()
                .flat_map(|role| {
                    database
                        .role_metadata(role)
                        .expect("the role carries metadata")
                        .policies()
                        .map(|policy| format!("{} {}", role.name(), policy.name()))
                })
                .collect(),
        ),
    ]
}

/// Reads the database `database` behind `connection` through `shared` and
/// whole, answering how the first differs from the second.
fn partial_against_whole(
    connection: &mut PgConnection,
    database: &str,
    shared: &mut PgSharedObjects,
) -> Vec<String> {
    let schemas = document_scope(connection).schemas;
    partial_against_whole_of(&schemas, connection, database, shared)
}

/// As [`partial_against_whole`], the reads naming the schemas `schemas`.
fn partial_against_whole_of(
    schemas: &[String],
    connection: &mut PgConnection,
    database: &str,
    shared: &mut PgSharedObjects,
) -> Vec<String> {
    let scope = document_scope(connection);
    let partial = PgDieselDatabaseBuilder::default()
        .connection(connection)
        .catalog(database)
        .schemas(schemas)
        .read_shared(shared);
    let partial = match partial {
        Ok(partial) => partial,
        Err(error) => return vec![format!("the shared read failed: {error}")],
    };
    let whole: PgDieselDatabase = PgDieselDatabaseBuilder::default()
        .connection(connection)
        .catalog(database)
        .schemas(schemas)
        .try_into()
        .expect("the whole read succeeds");
    let whole_facts = match describe(&whole, &scope, &mut AlreadyStored) {
        Ok(facts) => facts,
        Err(error) => return vec![format!("describing the whole read failed: {error}")],
    };
    let partial_facts = match describe(&partial, &scope, &mut AlreadyStored) {
        Ok(facts) => facts,
        Err(error) => return vec![format!("describing the partial read failed: {error}")],
    };
    let mut found: Vec<String> = differences(&whole_facts, &partial_facts)
        .iter()
        .map(|difference| difference.labelled("whole", "partial").to_string())
        .collect();
    found.extend(unlisted_held_objects(&partial));
    for ((kind, whole), (_, partial)) in listings(&whole).into_iter().zip(listings(&partial)) {
        if let Some(position) = (0..whole.len().max(partial.len()))
            .find(|position| whole.get(*position) != partial.get(*position))
        {
            found.push(format!(
                "the {kind} at {position} is {:?} in the whole read and {:?} in the partial one",
                whole.get(position),
                partial.get(position)
            ));
        }
    }
    found
}

#[tokio::test]
async fn partial_reads_answer_as_whole_ones_after_every_corpus_statement() {
    for &major in COMPILED_MAJORS {
        let docker = reference_docker(major, MAINTENANCE)
            .await
            .expect("the container starts");
        let mut maintenance: PgConnection = establish_connection(docker.port, MAINTENANCE)
            .expect("the maintenance database accepts connections");
        let mut report = Vec::new();
        for (number, document) in corpus().iter().enumerate() {
            let ddl = fs::read_to_string(document).expect("the document is readable");
            if minimum_server(&ddl).is_some_and(|minimum| major < minimum) {
                continue;
            }
            let database = format!("partial_{number}");
            maintenance
                .batch_execute(&format!("CREATE DATABASE {};", quoted(&database)))
                .expect("the document database is created");
            {
                let mut connection: PgConnection = establish_connection(docker.port, &database)
                    .expect("the document database accepts connections");
                let mut shared = PgSharedObjects::default();
                for statement in statements(&ddl) {
                    apply(&mut connection, &statement);
                    for difference in partial_against_whole(&mut connection, &database, &mut shared)
                    {
                        report.push(format!(
                            "{}: after {}: {difference}",
                            document.display(),
                            statement.trim()
                        ));
                    }
                }
            }
            maintenance
                .batch_execute(&format!(
                    "DROP DATABASE {} WITH (FORCE);",
                    quoted(&database)
                ))
                .expect("the document database drops");
            drop_document_roles(&mut maintenance);
        }
        assert!(
            report.is_empty(),
            "the partial reads differ on PostgreSQL {major}:\n{}",
            report.join("\n")
        );
    }
}

/// The objects each case changes.
const FIXTURE: &str = "
    CREATE SCHEMA app;
    CREATE SCHEMA extra;
    CREATE ROLE reader;
    CREATE TYPE app.mood AS ENUM ('sad', 'happy');
    CREATE DOMAIN app.positive AS int CHECK (value > 0);
    CREATE FUNCTION app.double(amount int) RETURNS int LANGUAGE sql IMMUTABLE
        RETURN amount * 2;
    CREATE FUNCTION app.moods(app.mood[]) RETURNS int LANGUAGE sql
        RETURN cardinality($1);
    CREATE TABLE app.items (
        id int PRIMARY KEY,
        amount int DEFAULT app.double(1) CHECK (app.double(amount) > 0),
        mood app.mood,
        label text);
    CREATE INDEX items_double ON app.items (app.double(amount));
    CREATE TABLE app.notes (id serial PRIMARY KEY, item int REFERENCES app.items, body text);
    CREATE POLICY readers ON app.items TO reader USING (app.double(amount) > 1);
    CREATE VIEW app.item_view AS SELECT id, app.double(amount) AS doubled FROM app.items;
    CREATE FUNCTION app.counted() RETURNS bigint LANGUAGE sql
        BEGIN ATOMIC SELECT count(*) FROM app.items; END;
    CREATE FUNCTION app.fires() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RETURN new; END';
    CREATE TABLE app.events (at date, amount int) PARTITION BY RANGE (at);
    CREATE TABLE app.events_2026 (at date, amount int);
    CREATE SEQUENCE app.counter;
    SET search_path = app, extra, public;";

/// One case per row of the statement table of the design, each a list of
/// statements applied in order with a read after each.
const CASES: &[(&str, &[&str])] = &[
    (
        "rows",
        &[
            "INSERT INTO app.items VALUES (1, 2, 'sad', 'a')",
            "UPDATE app.items SET label = 'b'",
            "DELETE FROM app.items",
        ],
    ),
    (
        "comments",
        &[
            "COMMENT ON TABLE app.items IS 'Items'",
            "COMMENT ON COLUMN app.items.label IS 'Label'",
            "COMMENT ON FUNCTION app.double(int) IS 'Twice'",
            "COMMENT ON TYPE app.mood IS 'Mood'",
            "COMMENT ON TABLE app.items IS NULL",
        ],
    ),
    (
        "policies",
        &[
            "ALTER POLICY readers ON app.items USING (amount > 3)",
            "CREATE POLICY writers ON app.notes TO reader USING (true)",
            "DROP POLICY writers ON app.notes",
        ],
    ),
    (
        "triggers",
        &[
            "CREATE TRIGGER fired AFTER INSERT ON app.items FOR EACH ROW EXECUTE FUNCTION app.fires()",
            "ALTER TABLE app.items DISABLE TRIGGER fired",
            "DROP TRIGGER fired ON app.items",
        ],
    ),
    (
        "triggers beside other changes",
        &[
            "CREATE TRIGGER fired AFTER INSERT ON app.items FOR EACH ROW EXECUTE FUNCTION app.fires();
             ALTER TABLE app.items ADD COLUMN extra int",
            "CREATE CONSTRAINT TRIGGER late AFTER INSERT ON app.items DEFERRABLE \
             FOR EACH ROW EXECUTE FUNCTION app.fires()",
            "COMMENT ON TRIGGER fired ON app.items IS 'Fired'",
            "ALTER TRIGGER late ON app.items RENAME TO later",
            "ALTER FUNCTION app.fires() RENAME TO shoots",
            "ALTER TABLE app.items RENAME TO goods",
            "DROP TRIGGER later ON app.goods;
             ALTER TABLE app.goods ADD CONSTRAINT later CHECK (id > 0)",
        ],
    ),
    (
        "functions",
        &[
            "CREATE FUNCTION app.triple(int) RETURNS int LANGUAGE sql RETURN $1 * 3",
            "CREATE OR REPLACE FUNCTION app.double(amount int) RETURNS int LANGUAGE sql IMMUTABLE \
             RETURN amount + amount",
            "DROP FUNCTION app.triple(int)",
        ],
    ),
    (
        "function owner and options",
        &[
            "ALTER FUNCTION app.double(int) OWNER TO reader",
            "ALTER FUNCTION app.double(int) COST 5",
        ],
    ),
    (
        "function rename and schema",
        &[
            "ALTER FUNCTION app.double(int) RENAME TO twice",
            "ALTER FUNCTION app.twice(int) SET SCHEMA extra",
            "ALTER FUNCTION extra.twice(int) SET SCHEMA app",
            "ALTER FUNCTION app.twice(int) RENAME TO double",
        ],
    ),
    (
        "function grants",
        &[
            "GRANT EXECUTE ON FUNCTION app.double(int) TO reader",
            "REVOKE EXECUTE ON ALL FUNCTIONS IN SCHEMA app FROM PUBLIC",
        ],
    ),
    (
        "table grants",
        &[
            "GRANT SELECT ON app.items TO reader",
            "GRANT USAGE ON SEQUENCE app.counter TO reader",
            "REVOKE ALL ON app.items FROM reader",
        ],
    ),
    (
        "column grants",
        &[
            "GRANT SELECT (label) ON app.items TO reader",
            "GRANT UPDATE (body) ON app.notes TO reader",
            "REVOKE SELECT (label) ON app.items FROM reader",
        ],
    ),
    (
        "indexes",
        &[
            "CREATE INDEX items_label ON app.items (label)",
            "REINDEX INDEX app.items_label",
            "ALTER INDEX app.items_label RENAME TO items_title",
            "DROP INDEX app.items_title",
        ],
    ),
    (
        "tables",
        &[
            "CREATE TABLE app.links (id int PRIMARY KEY, item int REFERENCES app.items, \
             serial_id serial)",
            "DROP TABLE app.links",
        ],
    ),
    (
        "row security and replica identity",
        &[
            "ALTER TABLE app.items ENABLE ROW LEVEL SECURITY",
            "ALTER TABLE app.items REPLICA IDENTITY FULL",
        ],
    ),
    ("table owner", &["ALTER TABLE app.notes OWNER TO reader"]),
    (
        "columns",
        &[
            "ALTER TABLE app.items ADD COLUMN extra int",
            "ALTER TABLE app.items RENAME COLUMN label TO title",
            "ALTER TABLE app.notes ALTER COLUMN body TYPE varchar(20)",
            "ALTER TABLE app.items DROP COLUMN extra",
        ],
    ),
    (
        "constraints",
        &[
            "ALTER TABLE app.notes ADD CONSTRAINT body_set CHECK (body <> '') NOT VALID",
            "ALTER TABLE app.notes VALIDATE CONSTRAINT body_set",
            "ALTER TABLE app.notes DROP CONSTRAINT body_set",
            "ALTER TABLE app.notes DROP CONSTRAINT notes_item_fkey",
        ],
    ),
    (
        "table rename and schema",
        &[
            "ALTER TABLE app.items RENAME TO goods",
            "ALTER TABLE app.goods SET SCHEMA extra",
            "ALTER TABLE extra.goods SET SCHEMA app",
            "ALTER TABLE app.goods RENAME TO items",
        ],
    ),
    (
        "partitions",
        &[
            "ALTER TABLE app.events ATTACH PARTITION app.events_2026 \
             FOR VALUES FROM ('2026-01-01') TO ('2027-01-01')",
            "ALTER TABLE app.events DETACH PARTITION app.events_2026",
        ],
    ),
    (
        "views and rules",
        &[
            "CREATE VIEW app.labels AS SELECT label FROM app.items",
            "CREATE OR REPLACE VIEW app.labels AS SELECT label FROM app.items WHERE id > 1",
            "ALTER VIEW app.labels RENAME TO tags",
            "CREATE MATERIALIZED VIEW app.snapshot AS SELECT id, app.double(id) AS doubled \
             FROM app.items",
            "CREATE INDEX snapshot_id ON app.snapshot (id)",
            "REFRESH MATERIALIZED VIEW app.snapshot",
            "CREATE RULE quiet AS ON DELETE TO app.notes DO INSTEAD NOTHING",
            "DROP RULE quiet ON app.notes",
            "DROP VIEW app.tags",
        ],
    ),
    (
        "functions called by indexes and domains",
        &[
            "CREATE DOMAIN app.even AS int DEFAULT app.double(1) \
             CONSTRAINT doubled CHECK (app.double(value) > 0)",
            "COMMENT ON DOMAIN app.even IS 'Even'",
            "COMMENT ON CONSTRAINT doubled ON DOMAIN app.even IS 'Doubled'",
            "CREATE MATERIALIZED VIEW app.snapshot AS SELECT id, amount FROM app.items",
            "CREATE INDEX snapshot_double ON app.snapshot (app.double(id)) \
             WHERE app.double(amount) > 0",
            "COMMENT ON INDEX app.snapshot_double IS 'Snapshot'",
            "CREATE UNIQUE INDEX items_unique ON app.items (app.double(id))",
            "COMMENT ON INDEX app.items_unique IS 'Unique'",
            "ALTER TABLE app.items ADD CONSTRAINT items_excluded \
             EXCLUDE USING btree (app.double(id) WITH =)",
            "COMMENT ON INDEX app.items_excluded IS 'Excluded'",
            "COMMENT ON INDEX app.items_double IS 'Plain'",
            "ALTER FUNCTION app.double(int) COST 7",
            "ALTER FUNCTION app.double(int) OWNER TO reader",
            "CREATE OR REPLACE FUNCTION app.double(amount int) RETURNS int LANGUAGE sql IMMUTABLE \
             RETURN amount + amount",
            "CREATE FUNCTION app.double(amount bigint) RETURNS bigint LANGUAGE sql IMMUTABLE \
             RETURN amount * 2",
        ],
    ),
    (
        "sequences",
        &[
            "ALTER SEQUENCE app.counter OWNED BY app.notes.item",
            "ALTER TABLE app.notes ALTER COLUMN item SET DEFAULT nextval('app.counter')",
            "ALTER SEQUENCE app.counter INCREMENT BY 2",
            "ALTER SEQUENCE app.counter RENAME TO tally",
            "ALTER SEQUENCE app.tally OWNED BY NONE",
            "CREATE SEQUENCE app.other_counter",
        ],
    ),
    (
        "sequence grants",
        &[
            "GRANT USAGE ON SEQUENCE app.counter, app.notes_id_seq TO reader",
            "ALTER SEQUENCE app.counter RENAME TO tally",
            "ALTER TABLE app.notes RENAME COLUMN id TO number",
            "DROP SEQUENCE app.tally",
            "DROP TABLE app.notes",
        ],
    ),
    (
        "types",
        &[
            "CREATE TYPE app.pair AS (low int, high int)",
            "ALTER TYPE app.mood ADD VALUE 'calm'",
            "ALTER TYPE app.mood RENAME TO feeling",
            "ALTER DOMAIN app.positive SET DEFAULT 1",
            "ALTER TYPE app.feeling SET SCHEMA extra",
            "ALTER TYPE extra.feeling SET SCHEMA app",
            "ALTER TYPE app.feeling RENAME TO mood",
        ],
    ),
    (
        "name clashes",
        &[
            "CREATE FUNCTION extra.double(amount int) RETURNS int LANGUAGE sql RETURN amount",
            "CREATE TABLE extra.items (id int)",
            "CREATE TYPE extra.mood AS ENUM ('calm')",
            "DROP FUNCTION extra.double(int)",
            "DROP TABLE extra.items",
            "DROP TYPE extra.mood",
            "CREATE FUNCTION app.abs(int) RETURNS int LANGUAGE sql RETURN $1",
            "DROP FUNCTION app.abs(int)",
        ],
    ),
    (
        "cascade",
        &[
            "CREATE TYPE app.pair AS (low int, high int)",
            "CREATE FUNCTION app.low(app.pair) RETURNS int LANGUAGE sql RETURN ($1).low",
            "DROP TYPE app.pair CASCADE",
            "DROP FUNCTION app.double(int) CASCADE",
        ],
    ),
    (
        "do and a select calling ddl",
        &[
            "DO $$ BEGIN EXECUTE 'CREATE TABLE app.done (id int)'; END $$",
            "CREATE FUNCTION app.make() RETURNS void LANGUAGE plpgsql \
             AS $$ BEGIN CREATE TABLE app.made (id int); END $$",
            "SELECT app.make()",
        ],
    ),
    (
        "rollback",
        &[
            "BEGIN",
            "CREATE TABLE app.gone (id int)",
            "ALTER TABLE app.items ADD COLUMN gone int",
            "ROLLBACK",
        ],
    ),
    (
        "rollback to a savepoint",
        &[
            "BEGIN",
            "SAVEPOINT kept",
            "DROP VIEW app.item_view",
            "ALTER TABLE app.notes RENAME TO papers",
            "ROLLBACK TO SAVEPOINT kept",
            "COMMIT",
        ],
    ),
    (
        "rollback to a savepoint beside another change",
        &[
            "BEGIN",
            "SAVEPOINT kept",
            "DROP SEQUENCE app.counter",
            "ROLLBACK TO SAVEPOINT kept; CREATE SEQUENCE app.other; DROP TABLE app.events_2026",
            "ALTER TABLE app.items RENAME TO goods",
            "ROLLBACK",
        ],
    ),
    (
        "an object replaced by another",
        &["DROP TABLE app.events_2026; CREATE TABLE app.events_2027 (at date, amount int)"],
    ),
    (
        "default privileges",
        &["ALTER DEFAULT PRIVILEGES IN SCHEMA app GRANT SELECT ON TABLES TO reader"],
    ),
    (
        "extension",
        &[
            "CREATE EXTENSION \"uuid-ossp\" SCHEMA extra",
            "ALTER EXTENSION \"uuid-ossp\" DROP FUNCTION extra.uuid_nil()",
            "DROP EXTENSION \"uuid-ossp\"",
        ],
    ),
    (
        "relations of an extension",
        &[
            "CREATE EXTENSION pg_stat_statements SCHEMA extra;
             CREATE TABLE app.member (id int);
             GRANT SELECT ON app.member TO reader;
             ALTER EXTENSION pg_stat_statements ADD TABLE app.member",
            "ALTER TABLE app.member ADD COLUMN label text",
            "GRANT INSERT ON app.member TO reader",
            "ALTER TABLE app.member RENAME TO renamed",
            "GRANT DELETE ON extra.pg_stat_statements TO reader",
        ],
    ),
    (
        "schemas and schema grants",
        &[
            "CREATE SCHEMA more",
            "GRANT USAGE ON SCHEMA app TO reader",
            "ALTER SCHEMA more RENAME TO most",
            "DROP SCHEMA most",
        ],
    ),
    (
        "roles",
        &[
            "CREATE ROLE writer",
            "GRANT reader TO writer",
            "ALTER ROLE writer SET work_mem = '8MB'",
            "DROP ROLE writer",
        ],
    ),
    (
        "operators and collations",
        &[
            "CREATE OPERATOR app.### (LEFTARG = int, RIGHTARG = int, FUNCTION = int4pl)",
            "CREATE COLLATION app.plain FROM \"C\"",
        ],
    ),
    (
        "built-in objects",
        &[
            "ALTER FUNCTION pg_catalog.abs(int) COST 7",
            "COMMENT ON FUNCTION pg_catalog.abs(int) IS 'Magnitude'",
            "REVOKE EXECUTE ON FUNCTION pg_catalog.abs(int) FROM PUBLIC",
        ],
    ),
    (
        "session",
        &[
            "SET search_path = extra, app",
            "GRANT USAGE ON SCHEMA app, extra TO reader",
            "GRANT SELECT ON ALL TABLES IN SCHEMA app TO reader",
            "SET ROLE reader",
            "RESET ROLE",
            "CREATE TEMPORARY TABLE scratch (id int)",
        ],
    ),
];

#[tokio::test]
async fn partial_reads_answer_as_whole_ones_after_each_kind_of_statement() {
    for &major in COMPILED_MAJORS {
        let docker = reference_docker(major, MAINTENANCE)
            .await
            .expect("the container starts");
        let mut maintenance: PgConnection = establish_connection(docker.port, MAINTENANCE)
            .expect("the maintenance database accepts connections");
        let mut report = Vec::new();
        for (number, (case, statements)) in CASES.iter().enumerate() {
            let database = format!("case_{number}");
            maintenance
                .batch_execute(&format!("CREATE DATABASE {};", quoted(&database)))
                .expect("the case database is created");
            {
                let mut connection: PgConnection = establish_connection(docker.port, &database)
                    .expect("the case database accepts connections");
                connection
                    .batch_execute(FIXTURE)
                    .expect("the fixture is created");
                let mut shared = PgSharedObjects::default();
                for statement in ["SELECT 1"].iter().chain(*statements) {
                    apply(&mut connection, statement);
                    for difference in partial_against_whole(&mut connection, &database, &mut shared)
                    {
                        report.push(format!("{case}: after {statement}: {difference}"));
                    }
                }
            }
            maintenance
                .batch_execute(&format!(
                    "DROP DATABASE {} WITH (FORCE);",
                    quoted(&database)
                ))
                .expect("the case database drops");
            drop_document_roles(&mut maintenance);
        }
        assert!(
            report.is_empty(),
            "the partial reads differ on PostgreSQL {major}:\n{}",
            report.join("\n")
        );
    }
}

#[tokio::test]
async fn partial_reads_see_a_transaction_open_during_the_read_before() {
    for &major in COMPILED_MAJORS {
        let docker = reference_docker(major, MAINTENANCE)
            .await
            .expect("the container starts");
        let [mut connection, mut other]: [PgConnection; 2] = [(); 2].map(|()| {
            establish_connection(docker.port, MAINTENANCE)
                .expect("the database accepts connections")
        });
        connection
            .batch_execute(FIXTURE)
            .expect("the fixture is created");
        // A read waiting for a lock of the open transaction fails.
        apply(&mut connection, "SET statement_timeout = '30s'");
        let mut shared = PgSharedObjects::default();
        let mut report = Vec::new();
        let mut read = |connection: &mut PgConnection, moment: &str| {
            for difference in partial_against_whole(connection, MAINTENANCE, &mut shared) {
                report.push(format!("{moment}: {difference}"));
            }
        };
        apply(&mut other, "BEGIN");
        apply(&mut other, "CREATE TABLE app.late (id int PRIMARY KEY)");
        apply(&mut other, "DROP FUNCTION app.counted()");
        read(&mut connection, "before");
        apply(&mut connection, "CREATE TABLE app.early (id int)");
        read(&mut connection, "with the other transaction open");
        apply(&mut other, "COMMIT");
        read(&mut connection, "after the other transaction");
        assert!(
            report.is_empty(),
            "the partial reads differ on PostgreSQL {major}:\n{}",
            report.join("\n")
        );
    }
}

/// A partial read follows the sequences and types of a schema the read does
/// not name as a whole read does.
#[tokio::test]
async fn partial_reads_follow_objects_of_schemas_not_named() {
    const STATEMENTS: &[&str] = &[
        "SELECT 1",
        "ALTER TABLE app.items ALTER COLUMN amount SET DEFAULT nextval('extra.drawn')",
        "GRANT SELECT ON SEQUENCE extra.drawn TO reader",
        "COMMENT ON SEQUENCE extra.drawn IS 'Counted'",
        "ALTER SEQUENCE extra.drawn INCREMENT BY 2",
        "ALTER SEQUENCE extra.drawn RENAME TO pulled",
        "ALTER SEQUENCE extra.pulled SET SCHEMA app",
        "ALTER SEQUENCE app.pulled SET SCHEMA extra",
        "GRANT USAGE ON SEQUENCE extra.undrawn TO reader",
        "ALTER TABLE app.items ALTER COLUMN amount SET DEFAULT nextval('extra.undrawn')",
        "ALTER TABLE app.items ALTER COLUMN amount DROP DEFAULT",
        "CREATE TYPE extra.size AS ENUM ('small')",
        "ALTER TYPE extra.size ADD VALUE 'large'",
        "CREATE TABLE app.sized (size extra.size)",
        "DROP TYPE extra.size CASCADE",
        "GRANT USAGE ON SCHEMA extra TO reader",
    ];
    for &major in COMPILED_MAJORS {
        let docker = reference_docker(major, MAINTENANCE)
            .await
            .expect("the container starts");
        let mut connection: PgConnection = establish_connection(docker.port, MAINTENANCE)
            .expect("the database accepts connections");
        connection
            .batch_execute(FIXTURE)
            .expect("the fixture is created");
        connection
            .batch_execute(
                "CREATE SEQUENCE extra.drawn; CREATE SEQUENCE extra.undrawn;
                 GRANT USAGE ON SEQUENCE extra.drawn TO reader;
                 COMMENT ON SEQUENCE extra.drawn IS 'Drawn'",
            )
            .expect("the sequences are created");
        let mut shared = PgSharedObjects::default();
        let mut report = Vec::new();
        for statement in STATEMENTS {
            apply(&mut connection, statement);
            for difference in partial_against_whole_of(
                &["app".to_owned()],
                &mut connection,
                MAINTENANCE,
                &mut shared,
            ) {
                report.push(format!("after {statement}: {difference}"));
            }
        }
        assert!(
            report.is_empty(),
            "the partial reads differ on PostgreSQL {major}:\n{}",
            report.join("\n")
        );
    }
}
