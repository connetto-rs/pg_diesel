//! Submodule defining the queries that read the catalog rows of the selected
//! tables, each kind of row with one statement over every table.

use std::{
    collections::{HashMap, HashSet},
    hash::Hash,
};

use diesel::sql_types::Untyped;
use diesel::{
    ExpressionMethods, JoinOnDsl, PgConnection, QueryDsl, Queryable, QueryableByName, RunQueryDsl,
    SelectableHelper,
    sql_types::{Array, Bool, Integer, Nullable, Oid, SmallInt, Text},
};
use sql_traits::structs::ConstraintDeferral;

use crate::cached_sql::{CachedSql, cached_sql, namespace_name};
use crate::{
    database::ServerVersion,
    model_metadata::{CheckRow, IndexConstraint, PgCheckConstraint, decode_deferral},
    models::{KeyColumnUsage, PgDescription, ReferentialConstraint, Table},
    shared::models::PgIndex,
};

/// Collects `rows` into the values of each key, in the order `rows` holds them.
fn grouped<K: Eq + Hash, V>(rows: impl IntoIterator<Item = (K, V)>) -> HashMap<K, Vec<V>> {
    let mut groups: HashMap<K, Vec<V>> = HashMap::new();
    for (key, value) in rows {
        groups.entry(key).or_default().push(value);
    }
    groups
}

/// The OID `pg_class` records each relation under, by schema and name.
#[derive(Debug, Default)]
pub(crate) struct RelationOids(HashMap<String, HashMap<String, u32>>);

impl RelationOids {
    /// Returns the OID of the relation `name` in `schema`.
    pub(crate) fn get(&self, schema: &str, name: &str) -> Option<u32> {
        self.0.get(schema)?.get(name).copied()
    }
}

/// The `information_schema.tables` rows of the base and foreign tables of
/// catalog `$1` and schemas `$2`, named in `$3` when it is not `NULL`,
/// computed from `pg_class` as the view computes them, privilege filter
/// included.
const TABLE_ROWS: &str = concat!(
    "SELECT current_database()::text AS table_catalog, ",
    namespace_name!("nc"),
    "::text AS table_schema, c.relname::text AS table_name, \
     CASE WHEN c.relkind = 'f' THEN 'FOREIGN' ELSE 'BASE TABLE' END AS table_type, \
     NULL::text AS self_referencing_column_name, NULL::text AS reference_generation, \
     CASE WHEN t.typname IS NOT NULL THEN current_database()::text END \
         AS user_defined_type_catalog, ",
    namespace_name!("nt"),
    "::text AS user_defined_type_schema, \
     t.typname::text AS user_defined_type_name, \
     CASE WHEN c.relkind IN ('r', 'p') OR (pg_relation_is_updatable(c.oid, false) & 8) = 8 \
         THEN 'YES' ELSE 'NO' END AS is_insertable_into, \
     CASE WHEN t.typname IS NOT NULL THEN 'YES' ELSE 'NO' END AS is_typed, \
     NULL::text AS commit_action \
     FROM pg_catalog.pg_namespace AS nc \
     JOIN pg_catalog.pg_class AS c ON nc.oid = c.relnamespace \
     LEFT JOIN (pg_catalog.pg_type AS t \
         JOIN pg_catalog.pg_namespace AS nt ON t.typnamespace = nt.oid) ON c.reloftype = t.oid \
     WHERE current_database() = $1 AND ",
    namespace_name!("nc"),
    " = ANY($2) \
         AND ($3::text[] IS NULL OR c.relname = ANY($3)) \
         AND c.relkind IN ('r', 'p', 'f') AND c.relname <> '__diesel_schema_migrations' \
         AND NOT pg_is_other_temp_schema(nc.oid) \
         AND (pg_has_role(c.relowner, 'USAGE') \
         OR has_table_privilege(c.oid, 'SELECT, INSERT, UPDATE, DELETE, TRUNCATE, REFERENCES, TRIGGER') \
         OR has_any_column_privilege(c.oid, 'SELECT, INSERT, UPDATE, REFERENCES')) \
     ORDER BY ",
    namespace_name!("nc"),
    ", c.relname"
);

/// Loads the base and foreign tables of `table_schemas`, ordered by schema
/// and name, optionally restricted to the names `table_names`.
pub(crate) fn load_all_tables(
    table_catalog: &str,
    table_schemas: &[&str],
    table_names: Option<&[&str]>,
    conn: &mut PgConnection,
) -> Result<Vec<Table>, diesel::result::Error> {
    cached_sql::<Untyped>(TABLE_ROWS)
        .bind::<Text, _>(table_catalog)
        .bind::<Array<Text>, _>(table_schemas)
        .bind::<Nullable<Array<Text>>, _>(table_names)
        .load(conn)
}

/// A key as `key_column_usage` lists it, with the columns it holds.
#[derive(Debug)]
pub(crate) struct KeyUsage {
    /// The first `key_column_usage` row of the key.
    pub(crate) usage: KeyColumnUsage,
    /// The names of the key's columns, in the order the constraint declares
    /// them.
    pub(crate) host_columns: Vec<String>,
}

/// A `key_column_usage` row beside the OID of its table and whether
/// `table_constraints` lists its key as the table's primary key.
#[derive(Debug, QueryableByName)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
struct KeyRow {
    /// The OID of the table.
    #[diesel(sql_type = Oid)]
    table_oid: u32,
    /// The row `key_column_usage` holds.
    #[diesel(embed)]
    usage: KeyColumnUsage,
    /// Whether `table_constraints` lists the key as the primary key.
    #[diesel(sql_type = Bool)]
    listed_primary_key: bool,
}

/// The `key_column_usage` rows of the tables with the OIDs `$1`, computed
/// as the view computes them on `PostgreSQL` 14 to 18, privilege filter
/// included, with the `table_constraints` privilege filter of a primary key.
///
/// The position in the referenced unique index is read from its `indkey`
/// in place of the per-row `_pg_index_position` call the view makes, and
/// the rows come ordered by table OID, each table's keys by constraint OID,
/// which is creation order, and column position.
const KEY_ROWS: &str = concat!(
    "SELECT ss.roid AS table_oid, \
     current_database()::text AS constraint_catalog, \
     ss.nc_nspname::text AS constraint_schema, \
     ss.conname::text AS constraint_name, \
     current_database()::text AS table_catalog, \
     ss.nr_nspname::text AS table_schema, \
     ss.relname::text AS table_name, \
     a.attname::text AS column_name, \
     (ss.x).n AS ordinal_position, \
     CASE WHEN ss.contype = 'f' \
         THEN (SELECT array_position(unique_index.indkey::int2[], ss.confkey[(ss.x).n]) \
             + 1 - array_lower(unique_index.indkey::int2[], 1) \
             FROM pg_catalog.pg_index AS unique_index \
             WHERE unique_index.indexrelid = ss.conindid) \
     END AS position_in_unique_constraint, \
     ss.contype = 'p' AND (pg_has_role(ss.relowner, 'USAGE') \
         OR has_table_privilege(ss.roid, 'INSERT, UPDATE, DELETE, TRUNCATE, REFERENCES, TRIGGER') \
         OR has_any_column_privilege(ss.roid, 'INSERT, UPDATE, REFERENCES')) AS listed_primary_key \
     FROM pg_catalog.pg_attribute AS a, \
     (SELECT r.oid AS roid, r.relname, r.relowner, ",
    namespace_name!("nc"),
    " AS nc_nspname, ",
    namespace_name!("nr"),
    " AS nr_nspname, c.oid AS coid, c.conname, c.contype, c.conindid, c.confkey, \
         information_schema._pg_expandarray(c.conkey) AS x \
      FROM pg_catalog.pg_namespace AS nr, pg_catalog.pg_class AS r, \
         pg_catalog.pg_namespace AS nc, pg_catalog.pg_constraint AS c \
      WHERE nr.oid = r.relnamespace AND r.oid = c.conrelid AND nc.oid = c.connamespace \
         AND c.contype IN ('p', 'u', 'f') AND r.relkind IN ('r', 'p') \
         AND NOT pg_is_other_temp_schema(nr.oid) AND r.oid = ANY($1)) AS ss \
     WHERE ss.roid = a.attrelid AND a.attnum = (ss.x).x AND NOT a.attisdropped \
         AND (pg_has_role(ss.relowner, 'USAGE') \
         OR has_column_privilege(ss.roid, a.attnum, 'SELECT, INSERT, UPDATE, REFERENCES')) \
     ORDER BY ss.roid, ss.coid, (ss.x).n"
);

/// The primary, unique and foreign keys of each table, each table's in
/// creation order, and the names of each table's primary key columns in
/// key order, as the `information_schema` views show them to the reader.
type Keys = (HashMap<u32, Vec<KeyUsage>>, HashMap<u32, Vec<String>>);

/// Fetches the `key_column_usage` rows of the tables `table_oids` names.
fn fetch_keys(
    table_oids: &[u32],
    conn: &mut PgConnection,
) -> Result<Vec<KeyRow>, diesel::result::Error> {
    cached_sql::<Untyped>(KEY_ROWS)
        .bind::<Array<Oid>, _>(table_oids)
        .load::<KeyRow>(conn)
}

/// Groups keys and primary-key columns by table.
fn group_keys(rows: Vec<KeyRow>) -> Keys {
    let mut keys: HashMap<u32, Vec<KeyUsage>> = HashMap::new();
    let mut primary_key_columns: HashMap<u32, Vec<String>> = HashMap::new();
    for KeyRow {
        table_oid,
        usage,
        listed_primary_key,
    } in rows
    {
        if listed_primary_key {
            primary_key_columns
                .entry(table_oid)
                .or_default()
                .push(usage.column_name.clone());
        }
        let table_keys = keys.entry(table_oid).or_default();
        match table_keys.last_mut() {
            Some(key)
                if key.usage.constraint_name == usage.constraint_name
                    && key.usage.constraint_schema == usage.constraint_schema =>
            {
                key.host_columns.push(usage.column_name);
            }
            _ => table_keys.push(KeyUsage {
                host_columns: vec![usage.column_name.clone()],
                usage,
            }),
        }
    }
    (keys, primary_key_columns)
}

/// An index row with the name `pg_class` records the index relation under,
/// the name of its access method, whether it treats nulls as equal to one
/// another, the statement `pg_get_indexdef` prints for it, the predicate
/// `pg_get_expr` prints for a partial index, and whether a constraint created
/// it.
#[derive(Debug, Queryable)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub(crate) struct IndexRow {
    /// The `pg_index` row.
    pub(crate) index: PgIndex,
    /// The name of the index relation.
    pub(crate) name: String,
    /// The `pg_am.amname` of the index's access method.
    pub(crate) access_method: String,
    /// Whether the index was created `NULLS NOT DISTINCT`.
    pub(crate) nulls_not_distinct: bool,
    /// The `CREATE INDEX` statement `pg_get_indexdef` prints for the index.
    pub(crate) definition: String,
    /// The predicate of a partial index as `pg_get_expr` prints it.
    pub(crate) predicate: Option<String>,
    /// Whether a primary key, unique or exclusion constraint of the
    /// relation created the index.
    pub(crate) constraint_backed: bool,
}

/// The `CREATE INDEX` statement of the selected `pg_index` row as
/// `pg_get_indexdef` prints it, each key with the collation, operator class,
/// sort direction and null ordering that differ from their defaults.
///
/// The pretty print wraps an expression key in the one pair of parentheses
/// `CREATE INDEX` asks for, where the plain print adds a second pair around
/// an operator expression.
fn printed_definition() -> CachedSql<'static, Text> {
    cached_sql::<Text>("pg_get_indexdef(pg_index.indexrelid, 0, true)")
}

/// The predicate of the selected `pg_index` row as `pg_get_expr` prints it,
/// `NULL` for an index over every row.
fn printed_predicate() -> CachedSql<'static, Nullable<Text>> {
    cached_sql::<Nullable<Text>>("pg_get_expr(indpred, indrelid)")
}

/// Whether the selected `pg_index` row treats nulls as equal to one another,
/// which a server of `version` records only from `PostgreSQL` 15 on.
fn nulls_not_distinct(version: ServerVersion) -> CachedSql<'static, Bool> {
    cached_sql::<Bool>(if version.records_nulls_not_distinct() {
        "indnullsnotdistinct"
    } else {
        "false"
    })
}

/// The `pg_constraint.contype` of the primary key, unique and exclusion
/// constraints, which an index of their own table enforces.
///
/// A foreign key's `conindid` names the index the referenced columns hold,
/// on another table, so a foreign key says nothing about what that index
/// enforces.
const INDEX_BACKED_CONSTRAINT_TYPES: [&str; 3] = ["p", "u", "x"];

/// Fetches the index rows of the relations `relation_oids` names from a
/// server of `version`.
fn fetch_indices(
    relation_oids: &[u32],
    version: ServerVersion,
    conn: &mut PgConnection,
) -> Result<Vec<IndexRow>, diesel::result::Error> {
    use crate::{
        schema::pg_catalog::pg_am::pg_am,
        shared::schema::pg_catalog::{pg_class, pg_constraint, pg_index},
    };

    pg_index::table
        .inner_join(pg_class::table.on(pg_class::oid.eq(pg_index::indexrelid)))
        .inner_join(pg_am::table.on(pg_am::oid.eq(pg_class::relam)))
        .filter(pg_index::indrelid.eq_any(relation_oids))
        .order_by((pg_index::indrelid, pg_index::indexrelid))
        .select((
            PgIndex::as_select(),
            pg_class::relname,
            pg_am::amname,
            nulls_not_distinct(version),
            printed_definition(),
            printed_predicate(),
            diesel::dsl::exists(
                pg_constraint::table
                    .select(pg_constraint::oid)
                    .filter(pg_constraint::conindid.eq(pg_index::indexrelid))
                    .filter(pg_constraint::contype.eq_any(INDEX_BACKED_CONSTRAINT_TYPES)),
            ),
        ))
        .load::<IndexRow>(conn)
}

/// Fetches index-backed constraint rows.
fn fetch_index_constraints(
    table_oids: &[u32],
    conn: &mut PgConnection,
) -> Result<Vec<(u32, String, bool, bool)>, diesel::result::Error> {
    use crate::shared::schema::pg_catalog::{pg_constraint, pg_index};

    pg_constraint::table
        .inner_join(pg_index::table.on(pg_constraint::conindid.eq(pg_index::indexrelid)))
        .filter(pg_index::indrelid.eq_any(table_oids))
        .filter(pg_constraint::contype.eq_any(INDEX_BACKED_CONSTRAINT_TYPES))
        .select((
            pg_constraint::conindid,
            pg_constraint::conname,
            pg_constraint::condeferrable,
            pg_constraint::condeferred,
        ))
        .load::<(u32, String, bool, bool)>(conn)
}

/// A not-null constraint's table OID, `conkey` and name.
type NotNullConstraintRow = (u32, Option<Vec<i16>>, String);

/// Fetches the not-null constraints of the tables `table_oids` names.
fn fetch_not_null_constraint_names(
    table_oids: &[u32],
    conn: &mut PgConnection,
) -> Result<Vec<NotNullConstraintRow>, diesel::result::Error> {
    use crate::shared::schema::pg_catalog::pg_constraint;

    pg_constraint::table
        .filter(pg_constraint::conrelid.eq_any(table_oids))
        .filter(pg_constraint::contype.eq("n"))
        .select((
            pg_constraint::conrelid,
            pg_constraint::conkey,
            pg_constraint::conname,
        ))
        .load::<NotNullConstraintRow>(conn)
}

/// Fetches constraint comment rows.
fn fetch_constraint_descriptions(
    table_oids: &[u32],
    conn: &mut PgConnection,
) -> Result<Vec<(u32, String, String)>, diesel::result::Error> {
    use crate::{
        schema::pg_catalog::pg_description::pg_description,
        shared::schema::pg_catalog::pg_constraint,
    };

    pg_description::table
        .inner_join(pg_constraint::table.on(pg_description::objoid.eq(pg_constraint::oid)))
        .filter(
            pg_description::classoid.eq(cached_sql::<Oid>("'pg_catalog.pg_constraint'::regclass")),
        )
        .filter(pg_constraint::conrelid.eq_any(table_oids))
        .select((
            pg_constraint::conrelid,
            pg_constraint::conname,
            pg_description::description,
        ))
        .load::<(u32, String, String)>(conn)
}

/// What `pg_constraint` records for a foreign key beyond the first
/// `key_column_usage` row.
pub(crate) struct ForeignKeyConstraint {
    /// The row `information_schema.referential_constraints` holds for the
    /// key.
    pub(crate) referential_constraint: ReferentialConstraint,
    /// The schema of the referenced relation.
    pub(crate) referenced_schema: String,
    /// The name of the referenced relation.
    pub(crate) referenced_name: String,
    /// The `attname` of each referenced column, in the order of `confkey`.
    pub(crate) referenced_attnames: Vec<String>,
    /// Whether the rows the table held when the key arrived have been
    /// checked against it.
    pub(crate) validated: bool,
    /// Whether rows are checked against the key at all.
    pub(crate) enforced: bool,
    /// When the key is checked within a transaction.
    pub(crate) deferral: ConstraintDeferral,
}

/// A foreign key row of `pg_constraint` with what
/// `information_schema.referential_constraints` derives from it.
#[derive(Debug, QueryableByName)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
struct ForeignKeyRow {
    /// The OID of the referencing table.
    #[diesel(sql_type = Oid)]
    table_oid: u32,
    /// The name of the constraint.
    #[diesel(sql_type = Text)]
    name: String,
    /// The schema of the referenced relation.
    #[diesel(sql_type = Text)]
    referenced_schema: String,
    /// The name of the referenced relation.
    #[diesel(sql_type = Text)]
    referenced_name: String,
    /// The `attname` of each referenced column, in the order of `confkey`.
    #[diesel(sql_type = Array<Text>)]
    referenced_attnames: Vec<String>,
    /// Whether the key has been validated.
    #[diesel(sql_type = Bool)]
    validated: bool,
    /// Whether the key is enforced.
    #[diesel(sql_type = Bool)]
    enforced: bool,
    /// Whether the key is deferrable.
    #[diesel(sql_type = Bool)]
    deferrable: bool,
    /// Whether the key is initially deferred.
    #[diesel(sql_type = Bool)]
    initially_deferred: bool,
    /// The current database.
    #[diesel(sql_type = Text)]
    constraint_catalog: String,
    /// The schema of the constraint.
    #[diesel(sql_type = Text)]
    constraint_schema: String,
    /// The schema of the unique constraint the key references.
    #[diesel(sql_type = Nullable<Text>)]
    unique_constraint_schema: Option<String>,
    /// The name of the unique constraint the key references.
    #[diesel(sql_type = Nullable<Text>)]
    unique_constraint_name: Option<String>,
    /// The match option, as `referential_constraints` spells it.
    #[diesel(sql_type = Text)]
    match_option: String,
    /// The update rule, as `referential_constraints` spells it.
    #[diesel(sql_type = Text)]
    update_rule: String,
    /// The delete rule, as `referential_constraints` spells it.
    #[diesel(sql_type = Text)]
    delete_rule: String,
}

/// The words `information_schema.referential_constraints` spells the
/// referential action in the `pg_constraint` column `action` with.
fn referential_rule(action: &str) -> String {
    format!(
        "CASE foreign_key.{action} \
         WHEN 'c' THEN 'CASCADE' WHEN 'n' THEN 'SET NULL' WHEN 'd' THEN 'SET DEFAULT' \
         WHEN 'r' THEN 'RESTRICT' WHEN 'a' THEN 'NO ACTION' END"
    )
}

/// The foreign keys of the tables with the OIDs `$1` from a server of
/// `version`, each with what `information_schema.referential_constraints`
/// derives from it.
///
/// The unique constraint the view pairs with a key, through the index the
/// key depends on, is looked up once per key and joined.
fn foreign_key_rows(version: ServerVersion) -> String {
    format!(
        "SELECT foreign_key.conrelid AS table_oid, foreign_key.conname::text AS name, \
         {referenced_schema}::text AS referenced_schema, \
         referenced.relname::text AS referenced_name, \
         ARRAY(SELECT referenced_column.attname::text \
             FROM unnest(foreign_key.confkey) WITH ORDINALITY AS key (attnum, position) \
             INNER JOIN pg_catalog.pg_attribute AS referenced_column \
             ON referenced_column.attrelid = foreign_key.confrelid \
             AND referenced_column.attnum = key.attnum \
             ORDER BY key.position) AS referenced_attnames, \
         foreign_key.convalidated AS validated, {enforced} AS enforced, \
         foreign_key.condeferrable AS deferrable, foreign_key.condeferred AS initially_deferred, \
         current_database()::text AS constraint_catalog, \
         {constraint_schema}::text AS constraint_schema, \
         paired.schema AS unique_constraint_schema, paired.name AS unique_constraint_name, \
         CASE foreign_key.confmatchtype \
             WHEN 'f' THEN 'FULL' WHEN 'p' THEN 'PARTIAL' WHEN 's' THEN 'NONE' END AS match_option, \
         {update_rule} AS update_rule, {delete_rule} AS delete_rule \
         FROM pg_catalog.pg_constraint AS foreign_key \
         INNER JOIN pg_catalog.pg_class AS referenced ON referenced.oid = foreign_key.confrelid \
         INNER JOIN pg_catalog.pg_namespace AS referenced_namespace \
         ON referenced_namespace.oid = referenced.relnamespace \
         INNER JOIN pg_catalog.pg_namespace AS constraint_namespace \
         ON constraint_namespace.oid = foreign_key.connamespace \
         LEFT JOIN LATERAL (SELECT {unique_schema}::text AS schema, \
             unique_constraint.conname::text AS name \
             FROM pg_catalog.pg_constraint AS unique_constraint \
             INNER JOIN pg_catalog.pg_namespace AS unique_namespace \
             ON unique_namespace.oid = unique_constraint.connamespace \
             WHERE unique_constraint.oid = (SELECT min(candidate.oid) \
                 FROM pg_catalog.pg_depend AS key_dependency \
                 INNER JOIN pg_catalog.pg_depend AS index_dependency \
                 ON index_dependency.refclassid = 'pg_catalog.pg_constraint'::regclass \
                 AND index_dependency.classid = 'pg_catalog.pg_class'::regclass \
                 AND index_dependency.objid = key_dependency.refobjid \
                 AND index_dependency.objsubid = 0 \
                 AND index_dependency.deptype = 'i' \
                 INNER JOIN pg_catalog.pg_constraint AS candidate \
                 ON candidate.oid = index_dependency.refobjid \
                 AND candidate.contype IN ('p', 'u') \
                 AND candidate.conrelid = foreign_key.confrelid \
                 WHERE key_dependency.objid = foreign_key.oid \
                 AND key_dependency.classid = 'pg_catalog.pg_constraint'::regclass \
                 AND key_dependency.refclassid = 'pg_catalog.pg_class'::regclass \
                 AND key_dependency.refobjsubid = 0)) AS paired ON true \
         WHERE foreign_key.conrelid = ANY($1) AND foreign_key.contype = 'f'",
        referenced_schema = namespace_name!("referenced_namespace"),
        constraint_schema = namespace_name!("constraint_namespace"),
        unique_schema = namespace_name!("unique_namespace"),
        enforced = version.constraint_enforced_sql(),
        update_rule = referential_rule("confupdtype"),
        delete_rule = referential_rule("confdeltype"),
    )
}

/// Fetches the foreign key rows of the tables `table_oids` names from a
/// server of `version`.
fn fetch_foreign_key_constraints(
    table_oids: &[u32],
    version: ServerVersion,
    conn: &mut PgConnection,
) -> Result<Vec<ForeignKeyRow>, diesel::result::Error> {
    cached_sql::<Untyped>(foreign_key_rows(version))
        .bind::<Array<Oid>, _>(table_oids)
        .load::<ForeignKeyRow>(conn)
}

/// Groups foreign-key metadata by table and constraint name.
fn group_foreign_keys(
    rows: Vec<ForeignKeyRow>,
) -> HashMap<u32, HashMap<String, ForeignKeyConstraint>> {
    let mut constraints: HashMap<u32, HashMap<String, ForeignKeyConstraint>> = HashMap::new();
    for row in rows {
        let referential_constraint = ReferentialConstraint {
            unique_constraint_catalog: row
                .unique_constraint_schema
                .as_ref()
                .map(|_| row.constraint_catalog.clone()),
            constraint_catalog: row.constraint_catalog,
            constraint_schema: row.constraint_schema,
            constraint_name: row.name.clone(),
            unique_constraint_schema: row.unique_constraint_schema,
            unique_constraint_name: row.unique_constraint_name,
            match_option: row.match_option,
            update_rule: row.update_rule,
            delete_rule: row.delete_rule,
        };
        constraints.entry(row.table_oid).or_default().insert(
            row.name,
            ForeignKeyConstraint {
                referential_constraint,
                referenced_schema: row.referenced_schema,
                referenced_name: row.referenced_name,
                referenced_attnames: row.referenced_attnames,
                validated: row.validated,
                enforced: row.enforced,
                deferral: decode_deferral(row.deferrable, row.initially_deferred),
            },
        );
    }
    constraints
}

/// The `pg_policy` columns of a policy with the `USING` and `WITH CHECK`
/// expressions `pg_get_expr` prints for it.
#[derive(Debug, Queryable)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub(crate) struct PolicyRow {
    /// `pg_policy.oid`.
    pub(crate) oid: u32,
    /// `pg_policy.polname`.
    pub(crate) name: String,
    /// `pg_policy.polrelid`.
    pub(crate) table_oid: u32,
    /// `pg_policy.polcmd`.
    pub(crate) command: String,
    /// `pg_policy.polpermissive`.
    pub(crate) permissive: bool,
    /// `pg_policy.polroles`.
    pub(crate) roles: Vec<u32>,
    /// The `USING` expression, as SQL.
    pub(crate) using: Option<String>,
    /// The `WITH CHECK` expression, as SQL.
    pub(crate) check: Option<String>,
}

/// Fetches the `pg_policy` rows of the tables `table_oids` names.
fn fetch_policies(
    table_oids: &[u32],
    conn: &mut PgConnection,
) -> Result<Vec<PolicyRow>, diesel::result::Error> {
    use crate::schema::pg_catalog::pg_policy::pg_policy;

    pg_policy::table
        .filter(pg_policy::polrelid.eq_any(table_oids))
        .order((pg_policy::polrelid, pg_policy::polname))
        .select((
            pg_policy::oid,
            pg_policy::polname,
            pg_policy::polrelid,
            pg_policy::polcmd,
            pg_policy::polpermissive,
            pg_policy::polroles,
            cached_sql::<Nullable<Text>>("pg_get_expr(polqual, polrelid)"),
            cached_sql::<Nullable<Text>>("pg_get_expr(polwithcheck, polrelid)"),
        ))
        .load::<PolicyRow>(conn)
}

/// What a table's `pg_attribute` row says about one of its columns.
#[derive(Debug, Clone, QueryableByName)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub(crate) struct AttributeFacts {
    /// The name of the column.
    #[diesel(sql_type = Text)]
    pub(crate) name: String,
    /// The position the column holds, which a description refers to.
    #[diesel(sql_type = SmallInt)]
    pub(crate) number: i16,
    /// The OID of the column's type.
    #[diesel(sql_type = Oid)]
    pub(crate) type_oid: u32,
    /// The type modifier the column carries, `-1` when the type stores none.
    #[diesel(sql_type = Integer)]
    pub(crate) typmod: i32,
    /// The array dimensions the column declares, `0` when it is not an array.
    #[diesel(sql_type = Integer)]
    pub(crate) ndims: i32,
    /// The foreign data wrapper options the column declares.
    #[diesel(sql_type = Nullable<Array<Text>>)]
    pub(crate) fdw_options: Option<Vec<String>>,
    /// Whether the column comes from a parent rather than this table.
    #[diesel(sql_type = Bool)]
    pub(crate) inherited: bool,
    /// The `attgenerated` letter, `s` for a stored generated column, `v`
    /// for a virtual one, and empty for a column that is not generated.
    #[diesel(sql_type = Text)]
    pub(crate) generation: String,
    /// The expression `pg_attrdef` records for the column, as `pg_get_expr`
    /// prints it, the generation expression of a generated column and the
    /// default of any other.
    #[diesel(sql_type = Nullable<Text>)]
    pub(crate) expression: Option<String>,
    /// Whether the column or the domain it is declared with refuses nulls.
    #[diesel(sql_type = Bool)]
    pub(crate) not_null: bool,
    /// The schema of the collation the column declares, absent for the
    /// database default.
    #[diesel(sql_type = Nullable<Text>)]
    pub(crate) collation_schema: Option<String>,
    /// The name of the collation the column declares, absent for the
    /// database default.
    #[diesel(sql_type = Nullable<Text>)]
    pub(crate) collation_name: Option<String>,
    /// The `attidentity` letter, `a` for `ALWAYS`, `d` for `BY DEFAULT`, and
    /// empty for a column that is not an identity.
    #[diesel(sql_type = Text)]
    pub(crate) identity: String,
    /// Whether the reader owns the relation or holds a privilege on the
    /// column, the filter `information_schema.columns` applies.
    #[diesel(sql_type = Bool)]
    pub(crate) readable: bool,
}

/// An [`AttributeFacts`] beside the OID of its relation.
#[derive(Debug, QueryableByName)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
struct AttributeRow {
    /// The OID of the relation.
    #[diesel(sql_type = Oid)]
    relation: u32,
    /// What the `pg_attribute` row records.
    #[diesel(embed)]
    facts: AttributeFacts,
}

/// The live columns of the relations with the OIDs `$1`, in column order.
///
/// `attndims` is an `integer` before `PostgreSQL` 16 and a `smallint` from
/// it on, so the cast reads both widths alike. A collation is named only
/// when it is not the database default, as `information_schema.columns`
/// names it.
const ATTRIBUTE_ROWS: &str = concat!(
    "SELECT a.attrelid AS relation, a.attname::text AS name, \
     a.attnum AS number, a.atttypid AS type_oid, a.atttypmod AS typmod, \
     a.attndims::integer AS ndims, a.attfdwoptions AS fdw_options, \
     NOT a.attislocal AS inherited, a.attgenerated::text AS generation, \
     pg_get_expr(ad.adbin, ad.adrelid) AS expression, \
     a.attnotnull OR (t.typtype = 'd' AND t.typnotnull) AS not_null, \
     ",
    namespace_name!("nco"),
    "::text AS collation_schema, co.collname::text AS collation_name, \
     a.attidentity::text AS identity, \
     pg_has_role(c.relowner, 'USAGE') \
         OR has_column_privilege(c.oid, a.attnum, 'SELECT, INSERT, UPDATE, REFERENCES') \
         AS readable \
     FROM pg_catalog.pg_attribute AS a \
     JOIN pg_catalog.pg_class AS c ON c.oid = a.attrelid \
     JOIN pg_catalog.pg_type AS t ON t.oid = a.atttypid \
     LEFT JOIN pg_catalog.pg_attrdef AS ad ON ad.adrelid = a.attrelid AND ad.adnum = a.attnum \
     LEFT JOIN (pg_catalog.pg_collation AS co \
         JOIN pg_catalog.pg_namespace AS nco ON nco.oid = co.collnamespace) \
         ON co.oid = a.attcollation \
         AND (nco.nspname <> 'pg_catalog' OR co.collname <> 'default') \
     WHERE a.attrelid = ANY($1) AND a.attnum > 0 AND NOT a.attisdropped \
     ORDER BY a.attrelid, a.attnum"
);

/// The raw `pg_class` row of one table, named like its `SELECT` aliases.
#[derive(diesel::QueryableByName, Debug)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
struct TableFactsRow {
    /// The schema of the table.
    #[diesel(sql_type = diesel::sql_types::Text)]
    schema: String,
    /// The name of the table.
    #[diesel(sql_type = diesel::sql_types::Text)]
    name: String,
    /// The OID of the table.
    #[diesel(sql_type = diesel::sql_types::Oid)]
    oid: u32,
    /// Whether Row Level Security is enabled on the table.
    #[diesel(sql_type = diesel::sql_types::Bool)]
    row_security: bool,
    /// Whether Row Level Security applies to the table's owner too.
    #[diesel(sql_type = diesel::sql_types::Bool)]
    forced_row_security: bool,
    /// The replica identity `pg_class.relreplident` records, one letter.
    #[diesel(sql_type = diesel::sql_types::Text)]
    replica_identity: String,
    /// The OID of the role owning the table.
    #[diesel(sql_type = diesel::sql_types::Oid)]
    owner: u32,
    /// Whether the table is a partition of another one.
    #[diesel(sql_type = diesel::sql_types::Bool)]
    is_partition: bool,
    /// Whether the table is `UNLOGGED`.
    #[diesel(sql_type = diesel::sql_types::Bool)]
    unlogged: bool,
    /// The storage parameters `pg_class.reloptions` records, each a
    /// `name=value` pair.
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Array<diesel::sql_types::Text>>)]
    reloptions: Option<Vec<String>>,
    /// The storage parameters the table's TOAST relation records, each a
    /// `name=value` pair.
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Array<diesel::sql_types::Text>>)]
    toast_reloptions: Option<Vec<String>>,
    /// The partition bound, as `pg_get_expr` writes it.
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Text>)]
    partition_bound: Option<String>,
    /// The name of the server a foreign table reads through.
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Text>)]
    server_name: Option<String>,
    /// The table-level options the foreign server records, each a
    /// `name=value` pair.
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Array<diesel::sql_types::Text>>)]
    server_options: Option<Vec<String>>,
    /// Whether `pg_class.relacl` holds no ACL at all.
    #[diesel(sql_type = diesel::sql_types::Bool)]
    acl_is_null: bool,
    /// The `pg_partitioned_table.partstrat` of a partitioned table.
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Text>)]
    partition_strategy: Option<String>,
}

/// What `pg_catalog.pg_class` records about a table beyond its columns.
#[derive(Debug, Clone)]
pub(crate) struct TableFacts {
    /// Whether Row Level Security is enabled on the table.
    pub(crate) row_security: bool,
    /// Whether Row Level Security applies to the table's owner too.
    pub(crate) forced_row_security: bool,
    /// The replica identity `pg_class.relreplident` records: `d` for
    /// `DEFAULT`, `n` for `NOTHING`, `f` for `FULL` and `i` for
    /// `USING INDEX`.
    pub(crate) replica_identity: String,
    /// The OID of the role owning the table.
    pub(crate) owner: u32,
    /// Whether the table is a partition of another one, as opposed to an
    /// `INHERITS` child.
    pub(crate) is_partition: bool,
    /// Whether the table is `UNLOGGED`.
    pub(crate) unlogged: bool,
    /// The storage parameters `pg_class.reloptions` records, each as
    /// `PostgreSQL` stores the `name=value` pair.
    pub(crate) reloptions: Vec<String>,
    /// The storage parameters the table's TOAST relation records.
    pub(crate) toast_reloptions: Vec<String>,
    /// The bound the table takes as a partition, as `pg_get_expr` writes it.
    pub(crate) partition_bound: Option<String>,
    /// The server the table reads through, when it is a foreign table.
    pub(crate) server_name: Option<String>,
    /// The table-level options the foreign server recorded.
    pub(crate) server_options: Vec<String>,
    /// Whether `pg_class.relacl` holds no ACL at all, so the owner's entry
    /// stands implicit rather than recorded.
    pub(crate) acl_is_null: bool,
    /// The `pg_partitioned_table.partstrat` of a partitioned table, `None`
    /// for a table that is not partitioned.
    pub(crate) partition_strategy: Option<String>,
}

/// Fetches the `pg_class` rows whose schema is in `table_schemas` and whose
/// name is in `table_names`.
fn fetch_table_facts(
    table_schemas: &[&str],
    table_names: &[&str],
    conn: &mut PgConnection,
) -> Result<Vec<TableFactsRow>, diesel::result::Error> {
    // Raw query: `diesel` refuses to join plain tables once an `Alias` of
    // `pg_class` is in the from clause, and the TOAST row needs exactly that
    // self-join next to `pg_get_expr` on the node-tree bound.
    cached_sql::<Untyped>(concat!(
        "
        SELECT
            ",
        namespace_name!("nsp"),
        " AS schema,
            cls.relname AS name,
            cls.oid AS oid,
            cls.relrowsecurity AS row_security,
            cls.relforcerowsecurity AS forced_row_security,
            cls.relreplident::text AS replica_identity,
            cls.relowner AS owner,
            cls.relispartition AS is_partition,
            cls.relpersistence = 'u' AS unlogged,
            cls.reloptions AS reloptions,
            toast.reloptions AS toast_reloptions,
            pg_get_expr(cls.relpartbound, cls.oid) AS partition_bound,
            srv.srvname AS server_name,
            ft.ftoptions AS server_options,
            cls.relacl IS NULL AS acl_is_null,
            part.partstrat::text AS partition_strategy
        FROM pg_catalog.pg_class AS cls
        INNER JOIN pg_catalog.pg_namespace AS nsp
            ON nsp.oid = cls.relnamespace
        LEFT JOIN pg_catalog.pg_foreign_table AS ft
            ON ft.ftrelid = cls.oid
        LEFT JOIN pg_catalog.pg_foreign_server AS srv
            ON srv.oid = ft.ftserver
        LEFT JOIN pg_catalog.pg_class AS toast
            ON toast.oid = cls.reltoastrelid
        LEFT JOIN pg_catalog.pg_partitioned_table AS part
            ON part.partrelid = cls.oid
        WHERE ",
        namespace_name!("nsp"),
        " = ANY($1)
          AND cls.relname = ANY($2)
        ",
    ))
    .bind::<Array<Text>, _>(table_schemas)
    .bind::<Array<Text>, _>(table_names)
    .load::<TableFactsRow>(conn)
}

/// Builds relation identities and table metadata.
fn group_table_facts(rows: Vec<TableFactsRow>) -> (RelationOids, HashMap<u32, TableFacts>) {
    let mut oids = RelationOids::default();
    let mut facts = HashMap::with_capacity(rows.len());
    for row in rows {
        oids.0
            .entry(row.schema)
            .or_default()
            .insert(row.name, row.oid);
        facts.insert(
            row.oid,
            TableFacts {
                row_security: row.row_security,
                forced_row_security: row.forced_row_security,
                replica_identity: row.replica_identity,
                owner: row.owner,
                is_partition: row.is_partition,
                unlogged: row.unlogged,
                reloptions: row.reloptions.unwrap_or_default(),
                toast_reloptions: row.toast_reloptions.unwrap_or_default(),
                partition_bound: row.partition_bound,
                server_name: row.server_name,
                server_options: row.server_options.unwrap_or_default(),
                acl_is_null: row.acl_is_null,
                partition_strategy: row.partition_strategy,
            },
        );
    }
    (oids, facts)
}

/// One entry of a table's access privileges, as `aclexplode` reads
/// `pg_class.relacl`.
#[derive(diesel::QueryableByName, Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub(crate) struct TableAclEntry {
    /// The OID of the relation whose ACL holds the entry.
    #[diesel(sql_type = diesel::sql_types::Oid)]
    pub(crate) relation: u32,
    /// The OID of the role holding the privilege.
    #[diesel(sql_type = diesel::sql_types::Oid)]
    pub(crate) grantee: u32,
    /// The privilege `PostgreSQL` names for the entry.
    #[diesel(sql_type = diesel::sql_types::Text)]
    pub(crate) privilege_type: String,
}

/// Fetches the access privilege entries of the tables `table_oids` names.
fn fetch_table_acl_entries(
    table_oids: &[u32],
    conn: &mut PgConnection,
) -> Result<Vec<TableAclEntry>, diesel::result::Error> {
    cached_sql::<Untyped>(
        r"
        SELECT
            cls.oid AS relation,
            acl.grantee AS grantee,
            acl.privilege_type AS privilege_type
        FROM pg_catalog.pg_class AS cls
        CROSS JOIN LATERAL aclexplode(cls.relacl) AS acl (
            grantor,
            grantee,
            privilege_type,
            is_grantable
        )
        WHERE cls.oid = ANY($1)
        ",
    )
    .bind::<Array<Oid>, _>(table_oids)
    .load::<TableAclEntry>(conn)
}

/// Fetches the live `pg_attribute` rows of the relations `relation_oids`
/// names.
fn fetch_attributes(
    relation_oids: &[u32],
    conn: &mut PgConnection,
) -> Result<Vec<AttributeRow>, diesel::result::Error> {
    cached_sql::<Untyped>(ATTRIBUTE_ROWS)
        .bind::<Array<Oid>, _>(relation_oids)
        .load::<AttributeRow>(conn)
}

/// Fetches sequence ownership dependencies.
fn fetch_serial_owned(
    table_oids: &[u32],
    conn: &mut PgConnection,
) -> Result<Vec<(u32, u32, i32)>, diesel::result::Error> {
    use crate::{schema::pg_catalog::pg_depend::pg_depend, shared::schema::pg_catalog::pg_class};
    pg_depend::table
        .inner_join(pg_class::table.on(pg_depend::objid.eq(pg_class::oid)))
        .filter(pg_depend::classid.eq(cached_sql::<diesel::sql_types::Oid>("'pg_class'::regclass")))
        .filter(pg_depend::objsubid.eq(0))
        .filter(
            pg_depend::refclassid.eq(cached_sql::<diesel::sql_types::Oid>("'pg_class'::regclass")),
        )
        .filter(pg_depend::refobjid.eq_any(table_oids))
        .filter(pg_depend::deptype.eq("a"))
        .filter(pg_class::relkind.eq("S"))
        .select((
            pg_depend::refobjid,
            pg_depend::objid,
            pg_depend::refobjsubid,
        ))
        .load::<(u32, u32, i32)>(conn)
}

/// Fetches column default dependencies.
fn fetch_serial_defaulted(
    table_oids: &[u32],
    conn: &mut PgConnection,
) -> Result<Vec<(u32, i16, u32)>, diesel::result::Error> {
    use crate::schema::pg_catalog::{pg_attrdef::pg_attrdef, pg_depend::pg_depend};
    pg_attrdef::table
        .inner_join(pg_depend::table.on(pg_attrdef::oid.eq(pg_depend::objid)))
        .filter(pg_attrdef::adrelid.eq_any(table_oids))
        .filter(pg_depend::classid.eq(cached_sql::<diesel::sql_types::Oid>(
            "'pg_attrdef'::regclass",
        )))
        .filter(pg_depend::deptype.eq("n"))
        .filter(
            pg_depend::refclassid.eq(cached_sql::<diesel::sql_types::Oid>("'pg_class'::regclass")),
        )
        .select((pg_attrdef::adrelid, pg_attrdef::adnum, pg_depend::refobjid))
        .load::<(u32, i16, u32)>(conn)
}

/// Fetches the `pg_description` rows of the tables `table_oids` names.
fn fetch_descriptions(
    table_oids: &[u32],
    conn: &mut PgConnection,
) -> Result<Vec<PgDescription>, diesel::result::Error> {
    use crate::{
        schema::pg_catalog::pg_description::pg_description, shared::schema::pg_catalog::pg_class,
    };

    pg_description::table
        .inner_join(pg_class::table.on(pg_description::classoid.eq(pg_class::oid)))
        .filter(pg_description::objoid.eq_any(table_oids))
        .filter(pg_class::relname.eq("pg_class"))
        .select(PgDescription::as_select())
        .load::<PgDescription>(conn)
}

/// Fetches the OID of each table `table_oids` names beside the schema and
/// name of each of its parents, in inheritance order.
fn fetch_parents(
    table_oids: &[u32],
    conn: &mut PgConnection,
) -> Result<Vec<(u32, String, String)>, diesel::result::Error> {
    use crate::schema::pg_catalog::pg_inherits::pg_inherits;

    pg_inherits::table
        .filter(pg_inherits::inhrelid.eq_any(table_oids))
        .order_by((pg_inherits::inhrelid, pg_inherits::inhseqno))
        .select((
            pg_inherits::inhrelid,
            cached_sql::<Text>(concat!(
                "(SELECT ",
                namespace_name!("parent_namespace"),
                " FROM pg_catalog.pg_class AS parent \
                 INNER JOIN pg_catalog.pg_namespace AS parent_namespace \
                 ON parent_namespace.oid = parent.relnamespace \
                 WHERE parent.oid = pg_inherits.inhparent)",
            )),
            cached_sql::<Text>(
                "(SELECT parent.relname FROM pg_catalog.pg_class AS parent \
                 WHERE parent.oid = pg_inherits.inhparent)",
            ),
        ))
        .load::<(u32, String, String)>(conn)
}

/// Raw catalog query results for a set of tables.
#[derive(Debug, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub(crate) struct TableCatalogRows {
    /// Table identities and storage metadata.
    facts: Vec<TableFactsRow>,
    /// Column catalog rows.
    attributes: Vec<AttributeRow>,
    /// Table and column comments.
    descriptions: Vec<PgDescription>,
    /// Constraint comments.
    constraint_descriptions: Vec<(u32, String, String)>,
    /// Sequence ownership dependencies.
    serial_owned: Vec<(u32, u32, i32)>,
    /// Column default dependencies.
    serial_defaulted: Vec<(u32, i16, u32)>,
    /// Not-null constraint rows.
    not_null_constraint_names: Vec<NotNullConstraintRow>,
    /// Check constraint rows.
    check_constraints: Vec<crate::model_metadata::CheckSourceRow>,
    /// Key column usage rows.
    key_usages: Vec<KeyRow>,
    /// Foreign-key constraint rows.
    foreign_key_constraints: Vec<ForeignKeyRow>,
    /// Index-backed constraint rows.
    index_constraints: Vec<(u32, String, bool, bool)>,
    /// Index catalog rows.
    indices: Vec<IndexRow>,
    /// Row security policy rows.
    policies: Vec<PolicyRow>,
    /// Parent relation identities.
    parents: Vec<(u32, String, String)>,
    /// Explicit relation privileges.
    acl_entries: Vec<TableAclEntry>,
}

impl TableCatalogRows {
    /// Fetches the catalog rows of `tables` from a server of `version`.
    pub(crate) fn fetch(
        tables: &[Table],
        version: ServerVersion,
        conn: &mut PgConnection,
    ) -> Result<Self, diesel::result::Error> {
        if tables.is_empty() {
            return Ok(Self::default());
        }
        let mut schemas: Vec<&str> = tables
            .iter()
            .map(|table| table.table_schema.as_str())
            .collect();
        schemas.sort_unstable();
        schemas.dedup();
        let names: Vec<&str> = tables
            .iter()
            .map(|table| table.table_name.as_str())
            .collect();
        let facts = fetch_table_facts(&schemas, &names, conn)?;
        let table_oids = {
            let identities: HashMap<_, _> = facts
                .iter()
                .map(|row| ((row.schema.as_str(), row.name.as_str()), row.oid))
                .collect();
            tables
                .iter()
                .filter_map(|table| {
                    identities
                        .get(&(table.table_schema.as_str(), table.table_name.as_str()))
                        .copied()
                })
                .collect::<Vec<_>>()
        };
        let key_usages = fetch_keys(&table_oids, conn)?;
        Ok(Self {
            facts,
            attributes: fetch_attributes(&table_oids, conn)?,
            descriptions: fetch_descriptions(&table_oids, conn)?,
            constraint_descriptions: fetch_constraint_descriptions(&table_oids, conn)?,
            serial_owned: fetch_serial_owned(&table_oids, conn)?,
            serial_defaulted: fetch_serial_defaulted(&table_oids, conn)?,
            not_null_constraint_names: fetch_not_null_constraint_names(&table_oids, conn)?,
            check_constraints: PgCheckConstraint::fetch_rows(&table_oids, version, conn)?,
            key_usages,
            foreign_key_constraints: fetch_foreign_key_constraints(&table_oids, version, conn)?,
            index_constraints: fetch_index_constraints(&table_oids, conn)?,
            indices: fetch_indices(&table_oids, version, conn)?,
            policies: fetch_policies(&table_oids, conn)?,
            parents: fetch_parents(&table_oids, conn)?,
            acl_entries: fetch_table_acl_entries(&table_oids, conn)?,
        })
    }

    /// Returns the OID recorded for `table`.
    pub(crate) fn oid(&self, table: &Table) -> Option<u32> {
        self.facts
            .iter()
            .rev()
            .find(|row| row.schema == table.table_schema && row.name == table.table_name)
            .map(|row| row.oid)
    }

    /// Returns the OIDs of the fetched relations.
    pub(crate) fn relation_oids(&self) -> impl Iterator<Item = u32> + '_ {
        self.facts.iter().map(|row| row.oid)
    }

    /// Returns the type OID of each fetched attribute.
    pub(crate) fn attribute_type_oids(&self) -> impl Iterator<Item = u32> + '_ {
        self.attributes.iter().map(|row| row.facts.type_oid)
    }
}

/// Raw attribute and index query results for relations.
#[derive(Debug, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub(crate) struct RelationIndexRows {
    /// Column catalog rows.
    attributes: Vec<AttributeRow>,
    /// Index catalog rows.
    indices: Vec<IndexRow>,
}

impl RelationIndexRows {
    /// Fetches attribute and index rows from a server of `version`.
    pub(crate) fn fetch(
        oids: &[u32],
        version: ServerVersion,
        conn: &mut PgConnection,
    ) -> Result<Self, diesel::result::Error> {
        if oids.is_empty() {
            return Ok(Self::default());
        }
        Ok(Self {
            attributes: fetch_attributes(oids, conn)?,
            indices: fetch_indices(oids, version, conn)?,
        })
    }

    /// Groups attributes and indices by relation OID.
    pub(crate) fn into_maps(
        self,
    ) -> (
        HashMap<u32, Vec<AttributeFacts>>,
        HashMap<u32, Vec<IndexRow>>,
    ) {
        (
            grouped(
                self.attributes
                    .into_iter()
                    .map(|row| (row.relation, row.facts)),
            ),
            grouped(
                self.indices
                    .into_iter()
                    .map(|row| (row.index.indrelid, row)),
            ),
        )
    }
}

/// The catalog rows of a set of tables, each kind read with one statement
/// over every table, by the OID of the table each row belongs to.
#[derive(Default)]
pub(crate) struct TableRows {
    /// The OID of each table by schema and name.
    oids: RelationOids,
    /// What `pg_class` records about each table.
    pub(crate) facts: HashMap<u32, TableFacts>,
    /// The `pg_attribute` rows of each table.
    pub(crate) attributes: HashMap<u32, Vec<AttributeFacts>>,
    /// The comments on each table and its columns.
    pub(crate) descriptions: HashMap<u32, Vec<PgDescription>>,
    /// The comments on each table's constraints, by constraint name.
    pub(crate) constraint_descriptions: HashMap<u32, HashMap<String, String>>,
    /// The positions of each table's serial columns.
    pub(crate) serial_attributes: HashMap<u32, Vec<i32>>,
    /// The names of each table's not-null constraints, by column position.
    pub(crate) not_null_constraint_names: HashMap<u32, Vec<(i32, String)>>,
    /// The check constraints of each table.
    pub(crate) check_constraints: HashMap<u32, Vec<CheckRow>>,
    /// The primary, unique and foreign keys of each table, as
    /// `key_column_usage` lists them.
    pub(crate) key_usages: HashMap<u32, Vec<KeyUsage>>,
    /// What `pg_constraint` records for each table's foreign keys.
    pub(crate) foreign_key_constraints: HashMap<u32, HashMap<String, ForeignKeyConstraint>>,
    /// The constraint each constraint-backed index enforces, by index OID.
    pub(crate) index_constraints: HashMap<u32, IndexConstraint>,
    /// The indices of each table.
    pub(crate) indices: HashMap<u32, Vec<IndexRow>>,
    /// The names of each table's primary key columns.
    pub(crate) primary_key_columns: HashMap<u32, Vec<String>>,
    /// The policies of each table.
    pub(crate) policies: HashMap<u32, Vec<PolicyRow>>,
    /// The relations each table descends from.
    pub(crate) parents: HashMap<u32, Vec<(String, String)>>,
    /// The entries of each table's explicit ACL.
    pub(crate) acl_entries: HashMap<u32, Vec<TableAclEntry>>,
}

impl TableRows {
    /// Assembles table metadata from raw catalog rows.
    pub(crate) fn from_rows(rows: TableCatalogRows) -> Self {
        let (oids, facts) = group_table_facts(rows.facts);
        let (key_usages, primary_key_columns) = group_keys(rows.key_usages);
        let owned: HashSet<_> = rows.serial_owned.into_iter().collect();
        let mut constraint_descriptions: HashMap<u32, HashMap<String, String>> = HashMap::new();
        for (table, name, description) in rows.constraint_descriptions {
            constraint_descriptions
                .entry(table)
                .or_default()
                .insert(name, description);
        }
        Self {
            oids,
            facts,
            attributes: grouped(
                rows.attributes
                    .into_iter()
                    .map(|row| (row.relation, row.facts)),
            ),
            descriptions: grouped(rows.descriptions.into_iter().map(|row| (row.objoid, row))),
            constraint_descriptions,
            serial_attributes: grouped(rows.serial_defaulted.into_iter().filter_map(
                |(table, number, sequence)| {
                    let number = i32::from(number);
                    owned
                        .contains(&(table, sequence, number))
                        .then_some((table, number))
                },
            )),
            not_null_constraint_names: grouped(
                rows.not_null_constraint_names
                    .into_iter()
                    .filter_map(|(table, key, name)| {
                        key.as_deref()?
                            .first()
                            .map(|number| (table, (i32::from(*number), name)))
                    }),
            ),
            check_constraints: PgCheckConstraint::group_rows(rows.check_constraints),
            key_usages,
            foreign_key_constraints: group_foreign_keys(rows.foreign_key_constraints),
            index_constraints: rows
                .index_constraints
                .into_iter()
                .map(|(index, name, deferrable, initially_deferred)| {
                    (
                        index,
                        IndexConstraint::new(name, decode_deferral(deferrable, initially_deferred)),
                    )
                })
                .collect(),
            indices: grouped(
                rows.indices
                    .into_iter()
                    .map(|row| (row.index.indrelid, row)),
            ),
            primary_key_columns,
            policies: grouped(rows.policies.into_iter().map(|row| (row.table_oid, row))),
            parents: grouped(
                rows.parents
                    .into_iter()
                    .map(|(table, schema, name)| (table, (schema, name))),
            ),
            acl_entries: grouped(rows.acl_entries.into_iter().map(|row| (row.relation, row))),
        }
    }
    /// Returns the OID `pg_class` records `table` under, `None` when the
    /// catalogs hold no such relation.
    pub(crate) fn oid(&self, table: &Table) -> Option<u32> {
        self.oids.get(&table.table_schema, &table.table_name)
    }
}
