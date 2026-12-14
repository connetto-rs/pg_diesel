//! Submodule defining the queries that read the catalog rows of the selected
//! tables, each kind of row with one statement over every table.

use std::{
    collections::{HashMap, HashSet},
    hash::Hash,
};

use diesel::{
    BoolExpressionMethods, ExpressionMethods, JoinOnDsl, NullableExpressionMethods, PgConnection,
    QueryDsl, Queryable, RunQueryDsl, SelectableHelper,
    dsl::sql,
    sql_types::{Array, Bool, Nullable, Oid, Text},
};
use sql_traits::structs::ConstraintDeferral;

use crate::{
    database::ServerVersion,
    model_metadata::{CheckRow, IndexConstraint, PgCheckConstraint, decode_deferral},
    models::{Column, KeyColumnUsage, PgDescription, PgPolicyTable, ReferentialConstraint, Table},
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

    /// Collects `rows` into the values of each relation an
    /// `information_schema` row names by `schema_and_name`, dropping the
    /// rows of relations this map does not hold.
    fn grouped<V>(
        &self,
        rows: impl IntoIterator<Item = V>,
        schema_and_name: impl Fn(&V) -> (&str, &str),
    ) -> HashMap<u32, Vec<V>> {
        grouped(rows.into_iter().filter_map(|row| {
            let (schema, name) = schema_and_name(&row);
            Some((self.get(schema, name)?, row))
        }))
    }
}

/// Loads the base and foreign tables of `table_schemas`, ordered by schema
/// and name, optionally restricted to the names `table_names`.
pub(crate) fn load_all_tables(
    table_catalog: &str,
    table_schemas: &[&str],
    table_names: Option<&[&str]>,
    conn: &mut PgConnection,
) -> Result<Vec<Table>, diesel::result::Error> {
    use crate::schema::information_schema::tables::tables;
    let query = tables::table
        .filter(tables::table_catalog.eq(table_catalog))
        .filter(tables::table_schema.eq_any(table_schemas))
        .filter(tables::table_type.eq_any(["BASE TABLE", "FOREIGN"]))
        .filter(tables::table_name.ne("__diesel_schema_migrations"))
        .order_by((tables::table_schema, tables::table_name))
        .select(Table::as_select());
    match table_names {
        Some(names) => query.filter(tables::table_name.eq_any(names)).load(conn),
        None => query.load(conn),
    }
}

/// Returns the columns of the tables named `table_names` in `table_schemas`,
/// by the OID `oids` holds for their table, each in declaration order.
pub(crate) fn columns(
    table_catalog: &str,
    table_schemas: &[&str],
    table_names: &[&str],
    oids: &RelationOids,
    conn: &mut PgConnection,
) -> Result<HashMap<u32, Vec<Column>>, diesel::result::Error> {
    use crate::schema::information_schema::columns::columns;
    let rows = columns::table
        .filter(columns::table_catalog.eq(table_catalog))
        .filter(columns::table_schema.eq_any(table_schemas))
        .filter(columns::table_name.eq_any(table_names))
        .order_by((
            columns::table_schema,
            columns::table_name,
            columns::ordinal_position,
        ))
        .load::<Column>(conn)?;
    Ok(oids.grouped(rows, |column| {
        (column.table_schema.as_str(), column.table_name.as_str())
    }))
}

/// Returns the names of the primary key columns of the tables named
/// `table_names` in `table_schemas`, by the OID `oids` holds for their
/// table, each in key order.
pub(crate) fn primary_key_columns(
    table_catalog: &str,
    table_schemas: &[&str],
    table_names: &[&str],
    oids: &RelationOids,
    conn: &mut PgConnection,
) -> Result<HashMap<u32, Vec<String>>, diesel::result::Error> {
    use crate::{
        schema::information_schema::{columns::columns, key_column_usage::key_column_usage},
        shared::schema::information_schema::table_constraints,
    };
    let rows = key_column_usage::table
        .inner_join(
            columns::table.on(key_column_usage::table_name
                .nullable()
                .eq(columns::table_name.nullable())
                .and(
                    key_column_usage::table_schema
                        .nullable()
                        .eq(columns::table_schema.nullable()),
                )
                .and(
                    key_column_usage::table_catalog
                        .nullable()
                        .eq(columns::table_catalog.nullable()),
                )
                .and(
                    key_column_usage::column_name
                        .nullable()
                        .eq(columns::column_name.nullable()),
                )),
        )
        .inner_join(
            table_constraints::table.on(key_column_usage::constraint_name
                .nullable()
                .eq(table_constraints::constraint_name.nullable())
                .and(
                    key_column_usage::constraint_schema
                        .nullable()
                        .eq(table_constraints::constraint_schema.nullable()),
                )
                .and(
                    key_column_usage::constraint_catalog
                        .nullable()
                        .eq(table_constraints::constraint_catalog.nullable()),
                )
                .and(
                    key_column_usage::table_name
                        .nullable()
                        .eq(table_constraints::table_name.nullable()),
                )
                .and(
                    key_column_usage::table_schema
                        .nullable()
                        .eq(table_constraints::table_schema.nullable()),
                )
                .and(
                    key_column_usage::table_catalog
                        .nullable()
                        .eq(table_constraints::table_catalog.nullable()),
                )),
        )
        .filter(key_column_usage::table_name.eq_any(table_names))
        .filter(key_column_usage::table_schema.eq_any(table_schemas))
        .filter(key_column_usage::table_catalog.eq(table_catalog))
        .filter(table_constraints::constraint_type.eq("PRIMARY KEY"))
        .order_by((
            key_column_usage::table_schema,
            key_column_usage::table_name,
            key_column_usage::ordinal_position,
        ))
        .select((
            key_column_usage::table_schema,
            key_column_usage::table_name,
            columns::column_name,
        ))
        .load::<(String, String, String)>(conn)?;
    Ok(oids
        .grouped(rows, |(schema, name, _)| (schema.as_str(), name.as_str()))
        .into_iter()
        .map(|(oid, rows)| (oid, rows.into_iter().map(|(_, _, column)| column).collect()))
        .collect())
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

/// Returns the primary, unique and foreign keys of the tables named
/// `table_names` in `table_schemas`, by the OID `oids` holds for their table,
/// each table's ordered by constraint name.
pub(crate) fn key_usages(
    table_catalog: &str,
    table_schemas: &[&str],
    table_names: &[&str],
    oids: &RelationOids,
    conn: &mut PgConnection,
) -> Result<HashMap<u32, Vec<KeyUsage>>, diesel::result::Error> {
    use crate::schema::information_schema::key_column_usage::key_column_usage;
    let rows = key_column_usage::table
        .filter(key_column_usage::table_name.eq_any(table_names))
        .filter(key_column_usage::table_schema.eq_any(table_schemas))
        .filter(key_column_usage::table_catalog.eq(table_catalog))
        .order_by((
            key_column_usage::table_schema,
            key_column_usage::table_name,
            key_column_usage::constraint_catalog,
            key_column_usage::constraint_schema,
            key_column_usage::constraint_name,
            key_column_usage::ordinal_position,
        ))
        .select(KeyColumnUsage::as_select())
        .load::<KeyColumnUsage>(conn)?;

    let mut keys: HashMap<u32, Vec<KeyUsage>> = HashMap::new();
    for usage in rows {
        let Some(oid) = oids.get(&usage.table_schema, &usage.table_name) else {
            continue;
        };
        let table_keys = keys.entry(oid).or_default();
        match table_keys.last_mut() {
            Some(key)
                if key.usage.constraint_name == usage.constraint_name
                    && key.usage.constraint_schema == usage.constraint_schema
                    && key.usage.constraint_catalog == usage.constraint_catalog =>
            {
                key.host_columns.push(usage.column_name);
            }
            _ => table_keys.push(KeyUsage {
                host_columns: vec![usage.column_name.clone()],
                usage,
            }),
        }
    }
    Ok(keys)
}

/// An index row with the name `pg_class` records the index relation under,
/// the name of its access method, whether it treats nulls as equal to one
/// another, the statement `pg_get_indexdef` prints for it, the predicate
/// `pg_get_expr` prints for a partial index, and whether a constraint created
/// it.
#[derive(Queryable)]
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
fn printed_definition() -> diesel::expression::SqlLiteral<Text> {
    sql::<Text>("pg_get_indexdef(pg_index.indexrelid, 0, true)")
}

/// The predicate of the selected `pg_index` row as `pg_get_expr` prints it,
/// `NULL` for an index over every row.
fn printed_predicate() -> diesel::expression::SqlLiteral<Nullable<Text>> {
    sql::<Nullable<Text>>("pg_get_expr(indpred, indrelid)")
}

/// Whether the selected `pg_index` row treats nulls as equal to one another,
/// which a server of `version` records only from `PostgreSQL` 15 on.
fn nulls_not_distinct(version: ServerVersion) -> diesel::expression::SqlLiteral<Bool> {
    sql::<Bool>(if version.records_nulls_not_distinct() {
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

/// Returns the indices of the tables or materialized views with the OIDs
/// `relation_oids`, read from a server of `version`, by the OID of their
/// relation, each relation's in the order the engine created them.
pub(crate) fn indices(
    relation_oids: &[u32],
    version: ServerVersion,
    conn: &mut PgConnection,
) -> Result<HashMap<u32, Vec<IndexRow>>, diesel::result::Error> {
    use crate::{
        schema::pg_catalog::pg_am::pg_am,
        shared::schema::pg_catalog::{pg_class, pg_constraint, pg_index},
    };

    let rows = pg_index::table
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
        .load::<IndexRow>(conn)?;
    Ok(grouped(
        rows.into_iter().map(|row| (row.index.indrelid, row)),
    ))
}

/// Returns the primary key, unique or exclusion constraint each index of
/// the tables with the OIDs `table_oids` enforces, by the OID the engine
/// gives the index.
pub(crate) fn index_constraints(
    table_oids: &[u32],
    conn: &mut PgConnection,
) -> Result<HashMap<u32, IndexConstraint>, diesel::result::Error> {
    use crate::shared::schema::pg_catalog::{pg_constraint, pg_index};

    Ok(pg_constraint::table
        .inner_join(pg_index::table.on(pg_constraint::conindid.eq(pg_index::indexrelid)))
        .filter(pg_index::indrelid.eq_any(table_oids))
        .filter(pg_constraint::contype.eq_any(INDEX_BACKED_CONSTRAINT_TYPES))
        .select((
            pg_constraint::conindid,
            pg_constraint::conname,
            pg_constraint::condeferrable,
            pg_constraint::condeferred,
        ))
        .load::<(u32, String, bool, bool)>(conn)?
        .into_iter()
        .map(|(index, name, deferrable, initially_deferred)| {
            (
                index,
                IndexConstraint::new(name, decode_deferral(deferrable, initially_deferred)),
            )
        })
        .collect())
}

/// Returns the name each not-null constraint of the tables with the OIDs
/// `table_oids` holds, by the number the engine gives the column it applies
/// to, by the OID of the table.
///
/// The engine records such constraints as `pg_constraint` rows only from
/// `PostgreSQL` 18 on, so an older server returns none.
pub(crate) fn not_null_constraint_names(
    table_oids: &[u32],
    conn: &mut PgConnection,
) -> Result<HashMap<u32, Vec<(i32, String)>>, diesel::result::Error> {
    use crate::shared::schema::pg_catalog::pg_constraint;

    let rows = pg_constraint::table
        .filter(pg_constraint::conrelid.eq_any(table_oids))
        .filter(pg_constraint::contype.eq("n"))
        .select((
            pg_constraint::conrelid,
            pg_constraint::conkey,
            pg_constraint::conname,
        ))
        .load::<(u32, Option<Vec<i16>>, String)>(conn)?;

    Ok(grouped(rows.into_iter().filter_map(
        |(table, key, name)| {
            key.as_deref()?
                .first()
                .map(|attnum| (table, (i32::from(*attnum), name)))
        },
    )))
}

/// Returns the comment `COMMENT ON CONSTRAINT` gave each constraint of the
/// tables with the OIDs `table_oids`, by the name the constraint is recorded
/// under, which `PostgreSQL` keeps unique within the table, by the OID of
/// the table.
pub(crate) fn constraint_descriptions(
    table_oids: &[u32],
    conn: &mut PgConnection,
) -> Result<HashMap<u32, HashMap<String, String>>, diesel::result::Error> {
    use crate::{
        schema::pg_catalog::pg_description::pg_description,
        shared::schema::pg_catalog::pg_constraint,
    };

    let mut descriptions: HashMap<u32, HashMap<String, String>> = HashMap::new();
    for (table, name, description) in pg_description::table
        .inner_join(pg_constraint::table.on(pg_description::objoid.eq(pg_constraint::oid)))
        .filter(pg_description::classoid.eq(sql::<Oid>("'pg_catalog.pg_constraint'::regclass")))
        .filter(pg_constraint::conrelid.eq_any(table_oids))
        .select((
            pg_constraint::conrelid,
            pg_constraint::conname,
            pg_description::description,
        ))
        .load::<(u32, String, String)>(conn)?
    {
        descriptions
            .entry(table)
            .or_default()
            .insert(name, description);
    }
    Ok(descriptions)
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
#[derive(Queryable)]
struct ForeignKeyRow {
    /// The OID of the referencing table.
    table: u32,
    /// The name of the constraint.
    name: String,
    /// The schema of the referenced relation.
    referenced_schema: String,
    /// The name of the referenced relation.
    referenced_name: String,
    /// The `attname` of each referenced column, in the order of `confkey`.
    referenced_attnames: Vec<String>,
    /// Whether the key has been validated.
    validated: bool,
    /// Whether the key is enforced.
    enforced: bool,
    /// Whether the key is deferrable.
    deferrable: bool,
    /// Whether the key is initially deferred.
    initially_deferred: bool,
    /// The current database.
    constraint_catalog: String,
    /// The schema of the constraint.
    constraint_schema: String,
    /// The schema of the unique constraint the key references.
    unique_constraint_schema: Option<String>,
    /// The name of the unique constraint the key references.
    unique_constraint_name: Option<String>,
    /// The match option, as `referential_constraints` spells it.
    match_option: String,
    /// The update rule, as `referential_constraints` spells it.
    update_rule: String,
    /// The delete rule, as `referential_constraints` spells it.
    delete_rule: String,
}

/// The OID of the unique constraint `information_schema.referential_constraints`
/// pairs with the foreign key `pg_constraint` stands for, through the index the
/// key depends on.
const UNIQUE_CONSTRAINT: &str = "(SELECT min(unique_constraint.oid) \
     FROM pg_catalog.pg_depend AS key_dependency \
     INNER JOIN pg_catalog.pg_depend AS index_dependency \
     ON index_dependency.refclassid = 'pg_catalog.pg_constraint'::regclass \
     AND index_dependency.classid = 'pg_catalog.pg_class'::regclass \
     AND index_dependency.objid = key_dependency.refobjid \
     AND index_dependency.objsubid = 0 \
     AND index_dependency.deptype = 'i' \
     INNER JOIN pg_catalog.pg_constraint AS unique_constraint \
     ON unique_constraint.oid = index_dependency.refobjid \
     AND unique_constraint.contype IN ('p', 'u') \
     AND unique_constraint.conrelid = pg_constraint.confrelid \
     WHERE key_dependency.objid = pg_constraint.oid \
     AND key_dependency.classid = 'pg_catalog.pg_constraint'::regclass \
     AND key_dependency.refclassid = 'pg_catalog.pg_class'::regclass \
     AND key_dependency.refobjsubid = 0)";

/// The words `information_schema.referential_constraints` spells the
/// referential action `action` with.
fn referential_rule(action: &str) -> String {
    format!(
        "CASE pg_constraint.{action} \
         WHEN 'c' THEN 'CASCADE' WHEN 'n' THEN 'SET NULL' WHEN 'd' THEN 'SET DEFAULT' \
         WHEN 'r' THEN 'RESTRICT' WHEN 'a' THEN 'NO ACTION' END"
    )
}

/// Returns what `pg_constraint` records for each foreign key of the tables
/// with the OIDs `table_oids`, read from a server of `version`, by the
/// constraint's name, by the OID of the table.
pub(crate) fn foreign_key_constraints(
    table_oids: &[u32],
    version: ServerVersion,
    conn: &mut PgConnection,
) -> Result<HashMap<u32, HashMap<String, ForeignKeyConstraint>>, diesel::result::Error> {
    use crate::shared::schema::pg_catalog::pg_constraint;

    let rows = pg_constraint::table
        .filter(pg_constraint::conrelid.eq_any(table_oids))
        .filter(pg_constraint::contype.eq("f"))
        .select((
            pg_constraint::conrelid,
            pg_constraint::conname,
            sql::<Text>(
                "(SELECT referenced_namespace.nspname \
                 FROM pg_catalog.pg_class AS referenced \
                 INNER JOIN pg_catalog.pg_namespace AS referenced_namespace \
                 ON referenced_namespace.oid = referenced.relnamespace \
                 WHERE referenced.oid = pg_constraint.confrelid)",
            ),
            sql::<Text>(
                "(SELECT referenced.relname FROM pg_catalog.pg_class AS referenced \
                 WHERE referenced.oid = pg_constraint.confrelid)",
            ),
            sql::<Array<Text>>(
                "ARRAY(SELECT referenced_column.attname::text \
                 FROM unnest(pg_constraint.confkey) WITH ORDINALITY AS key (attnum, position) \
                 INNER JOIN pg_catalog.pg_attribute AS referenced_column \
                 ON referenced_column.attrelid = pg_constraint.confrelid \
                 AND referenced_column.attnum = key.attnum \
                 ORDER BY key.position)",
            ),
            pg_constraint::convalidated,
            version.constraint_enforced(),
            pg_constraint::condeferrable,
            pg_constraint::condeferred,
            sql::<Text>("current_database()::text"),
            sql::<Text>(
                "(SELECT constraint_namespace.nspname::text \
                 FROM pg_catalog.pg_namespace AS constraint_namespace \
                 WHERE constraint_namespace.oid = pg_constraint.connamespace)",
            ),
            sql::<Nullable<Text>>(&format!(
                "(SELECT unique_namespace.nspname::text \
                 FROM pg_catalog.pg_constraint AS paired \
                 INNER JOIN pg_catalog.pg_namespace AS unique_namespace \
                 ON unique_namespace.oid = paired.connamespace \
                 WHERE paired.oid = {UNIQUE_CONSTRAINT})"
            )),
            sql::<Nullable<Text>>(&format!(
                "(SELECT paired.conname::text FROM pg_catalog.pg_constraint AS paired \
                 WHERE paired.oid = {UNIQUE_CONSTRAINT})"
            )),
            sql::<Text>(
                "CASE pg_constraint.confmatchtype \
                 WHEN 'f' THEN 'FULL' WHEN 'p' THEN 'PARTIAL' WHEN 's' THEN 'NONE' END",
            ),
            sql::<Text>(&referential_rule("confupdtype")),
            sql::<Text>(&referential_rule("confdeltype")),
        ))
        .load::<ForeignKeyRow>(conn)?;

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
        constraints.entry(row.table).or_default().insert(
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
    Ok(constraints)
}

/// A `pg_policy` row with the `USING` and `WITH CHECK` expressions
/// `pg_get_expr` prints for it and the names of the roles it applies to.
#[derive(Queryable)]
pub(crate) struct PolicyRow {
    /// The `pg_policy` row.
    pub(crate) policy: PgPolicyTable,
    /// The `USING` expression, as SQL.
    pub(crate) using: Option<String>,
    /// The `WITH CHECK` expression, as SQL.
    pub(crate) check: Option<String>,
    /// The `pg_authid.rolname` of each role `polroles` lists.
    pub(crate) roles: Vec<String>,
}

/// Returns the policies of the tables with the OIDs `table_oids`, by the
/// OID of the table, each table's ordered by name, the order `PostgreSQL`
/// applies them in.
///
/// `polqual` and `polwithcheck` hold the node tree `nodeToString` writes,
/// which is not SQL, and `pg_get_expr` is the only way back to the text.
pub(crate) fn policies(
    table_oids: &[u32],
    conn: &mut PgConnection,
) -> Result<HashMap<u32, Vec<PolicyRow>>, diesel::result::Error> {
    use crate::schema::pg_catalog::pg_policy::pg_policy;

    let rows = pg_policy::table
        .filter(pg_policy::polrelid.eq_any(table_oids))
        .order((pg_policy::polrelid, pg_policy::polname))
        .select((
            PgPolicyTable::as_select(),
            sql::<Nullable<Text>>("pg_get_expr(polqual, polrelid)"),
            sql::<Nullable<Text>>("pg_get_expr(polwithcheck, polrelid)"),
            sql::<Array<Text>>(
                "ARRAY(SELECT pg_authid.rolname::text FROM pg_catalog.pg_authid \
                 WHERE pg_authid.oid = ANY(pg_policy.polroles))",
            ),
        ))
        .load::<PolicyRow>(conn)?;
    Ok(grouped(
        rows.into_iter().map(|row| (row.policy.polrelid, row)),
    ))
}

/// What a table's `pg_attribute` row says about one of its columns.
#[derive(Debug, Clone)]
pub(crate) struct AttributeFacts {
    /// The name of the column.
    pub(crate) name: String,
    /// The position the column holds, which a description refers to.
    pub(crate) number: i16,
    /// The OID of the column's type.
    pub(crate) type_oid: u32,
    /// The type modifier the column carries, `-1` when the type stores none.
    pub(crate) typmod: i32,
    /// The array dimensions the column declares, `0` when it is not an array.
    pub(crate) ndims: i32,
    /// The foreign data wrapper options the column declares.
    pub(crate) fdw_options: Option<Vec<String>>,
    /// Whether the column comes from a parent rather than this table.
    pub(crate) inherited: bool,
    /// The `attgenerated` letter: `s` for a stored generated column, `v`
    /// for a virtual one, and empty for a column that is not generated.
    pub(crate) generation: String,
}

/// The raw row `table_facts` reads, named like its `SELECT` aliases.
#[derive(diesel::QueryableByName, Debug)]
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

/// Returns what `pg_catalog` records about the relations named `table_names`
/// in `table_schemas` beyond their columns, by their OID, with the OID of
/// each by schema and name: their identity, row security settings, replica
/// identity, owner, partition status, strategy and bound, their storage
/// parameters, the server a foreign table reads through, and whether an
/// explicit ACL was written.
pub(crate) fn table_facts(
    table_schemas: &[&str],
    table_names: &[&str],
    conn: &mut PgConnection,
) -> Result<(RelationOids, HashMap<u32, TableFacts>), diesel::result::Error> {
    // Raw query: `diesel` refuses to join plain tables once an `Alias` of
    // `pg_class` is in the from clause, and the TOAST row needs exactly that
    // self-join next to `pg_get_expr` on the node-tree bound.
    let rows = diesel::sql_query(
        r"
        SELECT
            nsp.nspname AS schema,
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
        WHERE nsp.nspname = ANY($1)
          AND cls.relname = ANY($2)
        ",
    )
    .bind::<Array<Text>, _>(table_schemas)
    .bind::<Array<Text>, _>(table_names)
    .load::<TableFactsRow>(conn)?;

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
    Ok((oids, facts))
}

/// One entry of a table's access privileges, as `aclexplode` reads
/// `pg_class.relacl`.
#[derive(diesel::QueryableByName, Debug, Clone, PartialEq, Eq)]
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

/// One row per privilege the `pg_class.relacl` of the tables with the OIDs
/// `table_oids` records, by the OID of the table, read raw because
/// `aclexplode` is a table function the typed DSL cannot put in a `FROM`
/// clause, the way `pg_proc`'s `proacl` grants are read.
///
/// An implicit ACL holds no entry, so a table whose `relacl` is `NULL` has
/// none.
pub(crate) fn table_acl_entries(
    table_oids: &[u32],
    conn: &mut PgConnection,
) -> Result<HashMap<u32, Vec<TableAclEntry>>, diesel::result::Error> {
    let rows = diesel::sql_query(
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
    .load::<TableAclEntry>(conn)?;
    Ok(grouped(
        rows.into_iter().map(|entry| (entry.relation, entry)),
    ))
}

/// Returns what `pg_attribute` records for every live column of the tables
/// or materialized views with the OIDs `relation_oids`, by the OID of the
/// relation, each relation's in column order.
pub(crate) fn attributes(
    relation_oids: &[u32],
    conn: &mut PgConnection,
) -> Result<HashMap<u32, Vec<AttributeFacts>>, diesel::result::Error> {
    use crate::shared::schema::pg_catalog::pg_attribute;

    // `attndims` is an `integer` before `PostgreSQL` 16 and a `smallint`
    // from it on, so the cast reads both widths alike. `attgenerated` is a
    // `"char"`, whose empty value reads as an empty `text`.
    let rows = pg_attribute::table
        .filter(pg_attribute::attrelid.eq_any(relation_oids))
        .filter(pg_attribute::attnum.gt(0))
        .filter(pg_attribute::attisdropped.eq(false))
        .order_by((pg_attribute::attrelid, pg_attribute::attnum))
        .select((
            pg_attribute::attrelid,
            pg_attribute::attname,
            pg_attribute::attnum,
            pg_attribute::atttypid,
            pg_attribute::atttypmod,
            diesel::dsl::sql::<diesel::sql_types::Integer>("attndims::integer"),
            pg_attribute::attfdwoptions,
            pg_attribute::attislocal,
            diesel::dsl::sql::<diesel::sql_types::Text>("attgenerated::text"),
        ))
        .load::<(
            u32,
            String,
            i16,
            u32,
            i32,
            i32,
            Option<Vec<String>>,
            bool,
            String,
        )>(conn)?;
    Ok(grouped(rows.into_iter().map(
        |(relation, name, number, type_oid, typmod, ndims, fdw_options, local, generation)| {
            (
                relation,
                AttributeFacts {
                    name,
                    number,
                    type_oid,
                    typmod,
                    ndims,
                    fdw_options,
                    inherited: !local,
                    generation,
                },
            )
        },
    )))
}

/// Returns the position of every column of the tables with the OIDs
/// `table_oids` whose default draws from a sequence the column owns, the
/// columns declared with a serial pseudo-type, by the OID of the table.
///
/// `PostgreSQL` records the ownership as an automatic dependency from the
/// sequence on the column, and the default as a normal dependency from the
/// column's `pg_attrdef` row on the same sequence. A column is serial when
/// both rows name one sequence.
pub(crate) fn serial_attributes(
    table_oids: &[u32],
    conn: &mut PgConnection,
) -> Result<HashMap<u32, Vec<i32>>, diesel::result::Error> {
    use crate::{
        schema::pg_catalog::{pg_attrdef::pg_attrdef, pg_depend::pg_depend},
        shared::schema::pg_catalog::pg_class,
    };

    let owned: HashSet<(u32, u32, i32)> = pg_depend::table
        .inner_join(pg_class::table.on(pg_depend::objid.eq(pg_class::oid)))
        .filter(
            pg_depend::classid.eq(diesel::dsl::sql::<diesel::sql_types::Oid>(
                "'pg_class'::regclass",
            )),
        )
        .filter(pg_depend::objsubid.eq(0))
        .filter(
            pg_depend::refclassid.eq(diesel::dsl::sql::<diesel::sql_types::Oid>(
                "'pg_class'::regclass",
            )),
        )
        .filter(pg_depend::refobjid.eq_any(table_oids))
        .filter(pg_depend::deptype.eq("a"))
        .filter(pg_class::relkind.eq("S"))
        .select((
            pg_depend::refobjid,
            pg_depend::objid,
            pg_depend::refobjsubid,
        ))
        .load::<(u32, u32, i32)>(conn)?
        .into_iter()
        .collect();
    let defaulted = pg_attrdef::table
        .inner_join(pg_depend::table.on(pg_attrdef::oid.eq(pg_depend::objid)))
        .filter(pg_attrdef::adrelid.eq_any(table_oids))
        .filter(
            pg_depend::classid.eq(diesel::dsl::sql::<diesel::sql_types::Oid>(
                "'pg_attrdef'::regclass",
            )),
        )
        .filter(pg_depend::deptype.eq("n"))
        .filter(
            pg_depend::refclassid.eq(diesel::dsl::sql::<diesel::sql_types::Oid>(
                "'pg_class'::regclass",
            )),
        )
        .select((pg_attrdef::adrelid, pg_attrdef::adnum, pg_depend::refobjid))
        .load::<(u32, i16, u32)>(conn)?;
    Ok(grouped(defaulted.into_iter().filter_map(
        |(table, adnum, sequence)| {
            let attnum = i32::from(adnum);
            owned
                .contains(&(table, sequence, attnum))
                .then_some((table, attnum))
        },
    )))
}

/// Returns every comment recorded against the tables with the OIDs
/// `table_oids`, their own and their columns', by the OID of the table.
///
/// A comment on the table itself carries `objsubid` zero, and a comment on a
/// column carries that column's `attnum`.
pub(crate) fn descriptions(
    table_oids: &[u32],
    conn: &mut PgConnection,
) -> Result<HashMap<u32, Vec<PgDescription>>, diesel::result::Error> {
    use crate::{
        schema::pg_catalog::pg_description::pg_description, shared::schema::pg_catalog::pg_class,
    };

    let rows = pg_description::table
        .inner_join(pg_class::table.on(pg_description::classoid.eq(pg_class::oid)))
        .filter(pg_description::objoid.eq_any(table_oids))
        .filter(pg_class::relname.eq("pg_class"))
        .select(PgDescription::as_select())
        .load::<PgDescription>(conn)?;
    Ok(grouped(
        rows.into_iter()
            .map(|description| (description.objoid, description)),
    ))
}

/// Returns the schema and name of every relation each of the tables with
/// the OIDs `table_oids` descends from, by the OID of the table, each in
/// `inhseqno` order.
pub(crate) fn parents(
    table_oids: &[u32],
    conn: &mut PgConnection,
) -> Result<HashMap<u32, Vec<(String, String)>>, diesel::result::Error> {
    use crate::schema::pg_catalog::pg_inherits::pg_inherits;

    let rows = pg_inherits::table
        .filter(pg_inherits::inhrelid.eq_any(table_oids))
        .order_by((pg_inherits::inhrelid, pg_inherits::inhseqno))
        .select((
            pg_inherits::inhrelid,
            sql::<Text>(
                "(SELECT parent_namespace.nspname \
                 FROM pg_catalog.pg_class AS parent \
                 INNER JOIN pg_catalog.pg_namespace AS parent_namespace \
                 ON parent_namespace.oid = parent.relnamespace \
                 WHERE parent.oid = pg_inherits.inhparent)",
            ),
            sql::<Text>(
                "(SELECT parent.relname FROM pg_catalog.pg_class AS parent \
                 WHERE parent.oid = pg_inherits.inhparent)",
            ),
        ))
        .load::<(u32, String, String)>(conn)?;
    Ok(grouped(
        rows.into_iter()
            .map(|(table, schema, name)| (table, (schema, name))),
    ))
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
    /// The `information_schema.columns` rows of each table.
    pub(crate) columns: HashMap<u32, Vec<Column>>,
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
    /// Reads the catalog rows of `tables` from a server of `version`.
    ///
    /// # Errors
    ///
    /// Returns a `diesel::result::Error` if a query fails.
    pub(crate) fn load(
        tables: &[Table],
        table_catalog: &str,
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
        let (oids, facts) = table_facts(&schemas, &names, conn)?;
        let table_oids: Vec<u32> = tables
            .iter()
            .filter_map(|table| oids.get(&table.table_schema, &table.table_name))
            .collect();
        Ok(Self {
            facts,
            attributes: attributes(&table_oids, conn)?,
            descriptions: descriptions(&table_oids, conn)?,
            constraint_descriptions: constraint_descriptions(&table_oids, conn)?,
            serial_attributes: serial_attributes(&table_oids, conn)?,
            not_null_constraint_names: not_null_constraint_names(&table_oids, conn)?,
            columns: columns(table_catalog, &schemas, &names, &oids, conn)?,
            check_constraints: PgCheckConstraint::load_rows(&table_oids, version, conn)?,
            key_usages: key_usages(table_catalog, &schemas, &names, &oids, conn)?,
            foreign_key_constraints: foreign_key_constraints(&table_oids, version, conn)?,
            index_constraints: index_constraints(&table_oids, conn)?,
            indices: indices(&table_oids, version, conn)?,
            primary_key_columns: primary_key_columns(table_catalog, &schemas, &names, &oids, conn)?,
            policies: policies(&table_oids, conn)?,
            parents: parents(&table_oids, conn)?,
            acl_entries: table_acl_entries(&table_oids, conn)?,
            oids,
        })
    }

    /// Returns the OID `pg_class` records `table` under, `None` when the
    /// catalogs hold no such relation.
    pub(crate) fn oid(&self, table: &Table) -> Option<u32> {
        self.oids.get(&table.table_schema, &table.table_name)
    }
}
