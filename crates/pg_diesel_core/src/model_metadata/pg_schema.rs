//! Submodule providing [`PgSchema`], the schema a `PgDieselDatabase` holds.

use diesel::sql_types::Untyped;
use diesel::{
    PgConnection, QueryableByName, RunQueryDsl,
    sql_types::{Array, Bool, Text},
};

use crate::cached_sql::{cached_sql, declared_schema, namespace_name};
use crate::models::Schemata;

/// The `information_schema.schemata` row of a schema, computed from
/// `pg_namespace` as the view computes it, without its privilege filter.
const SCHEMA_ROWS: &str = concat!(
    "SELECT current_database()::text AS catalog_name, ",
    namespace_name!("n"),
    "::text AS schema_name, u.rolname::text AS schema_owner, \
     NULL::text AS default_character_set_catalog, \
     NULL::text AS default_character_set_schema, \
     NULL::text AS default_character_set_name, NULL::text AS sql_path, \
     (n.oid = 2200 AND (n.nspacl IS NULL OR EXISTS ( \
         SELECT 1 FROM aclexplode(n.nspacl) AS entry \
         WHERE entry.grantee = 0 AND entry.privilege_type = 'USAGE' \
     ))) AS public_usage, \
     (n.nspacl IS NULL OR EXISTS ( \
         SELECT 1 FROM aclexplode(n.nspacl) AS entry \
         WHERE entry.grantee = n.nspowner AND entry.privilege_type = 'USAGE' \
     )) AS owner_usage \
     FROM pg_catalog.pg_namespace AS n \
     JOIN pg_catalog.pg_roles AS u ON u.oid = n.nspowner \
     WHERE current_database() = $1 AND ",
    declared_schema!("n", "$2"),
    " ORDER BY ",
    namespace_name!("n")
);

/// The `information_schema.schemata` row of a schema beside the `USAGE` its
/// `pg_namespace.nspacl` records for `PUBLIC` and for the owner.
#[derive(QueryableByName)]
struct SchemaRow {
    /// The `information_schema.schemata` row describing the schema.
    #[diesel(embed)]
    model: Schemata,
    /// Whether `PUBLIC` holds the `USAGE` the schema was created with.
    #[diesel(sql_type = Bool)]
    public_usage: bool,
    /// Whether the owner's own entry holds `USAGE`.
    #[diesel(sql_type = Bool)]
    owner_usage: bool,
}

/// An `information_schema.schemata` row with the `USAGE` facts
/// `pg_namespace.nspacl` records for it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct PgSchema {
    /// The `information_schema.schemata` row describing the schema.
    model: Schemata,
    /// Whether `PUBLIC` holds the `USAGE` the schema was created with.
    public_usage: bool,
    /// Whether the owner's own entry holds `USAGE`.
    owner_usage: bool,
}

impl PgSchema {
    /// Loads every schema of the given catalog with its `USAGE` facts, those
    /// `PostgreSQL` provides and temporary ones only when `schemas` names
    /// them.
    ///
    /// A schema the reading role may not use is loaded too.
    ///
    /// Only the built-in `public` schema, OID 2200, gives `PUBLIC` `USAGE`
    /// from creation. A `NULL` `nspacl` is the state a schema is created in,
    /// where the owner holds `USAGE`, and a set `nspacl` holds exactly the
    /// entries `aclexplode` lists, so an owner whose entry a `REVOKE` removed
    /// holds none.
    ///
    /// # Errors
    ///
    /// Returns an error if a database query fails.
    pub fn load_all(
        catalog: &str,
        schemas: &[String],
        conn: &mut PgConnection,
    ) -> Result<Vec<Self>, diesel::result::Error> {
        let rows: Vec<SchemaRow> = cached_sql::<Untyped>(SCHEMA_ROWS)
            .bind::<Text, _>(catalog)
            .bind::<Array<Text>, _>(schemas)
            .load(conn)?;
        Ok(rows
            .into_iter()
            .map(|row| Self {
                model: row.model,
                public_usage: row.public_usage,
                owner_usage: row.owner_usage,
            })
            .collect())
    }

    /// Returns the `information_schema.schemata` row describing the schema.
    #[must_use]
    pub fn model(&self) -> &Schemata {
        &self.model
    }

    /// Returns whether `PUBLIC` holds the `USAGE` the schema was created with.
    #[must_use]
    pub fn public_usage(&self) -> bool {
        self.public_usage
    }

    /// Returns whether the owner's own entry holds `USAGE`.
    #[must_use]
    pub fn owner_usage(&self) -> bool {
        self.owner_usage
    }
}
