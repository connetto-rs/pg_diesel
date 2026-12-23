//! The extension a `pg_extension` row becomes.

use diesel::{
    ExpressionMethods, JoinOnDsl, PgConnection, QueryDsl, RunQueryDsl,
    sql_types::{Oid, Text},
};

use crate::cached_sql::{cached_sql, namespace_name};
use crate::schema::pg_catalog::{
    pg_depend::pg_depend, pg_extension::pg_extension, pg_namespace::pg_namespace,
};

/// An extension read from `pg_extension`, beside the schema it landed in.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct PgExtensionEntry {
    /// The stored name of the extension, in exact case.
    name: String,
    /// The stored name of the schema the extension's objects landed in.
    schema: String,
    /// The version the extension was created with, from `pg_extension`.
    version: String,
}

impl PgExtensionEntry {
    /// Returns the name of the extension.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the schema the extension's objects landed in.
    #[must_use]
    pub fn schema(&self) -> &str {
        &self.schema
    }

    /// Returns the version the extension was created with.
    #[must_use]
    pub fn version(&self) -> &str {
        &self.version
    }

    /// Loads the extension each member among `objects`, or every member when
    /// `None`, of the system catalog `catalog` belongs to, as
    /// `(object OID, extension name)` pairs.
    ///
    /// A member carries an `e` dependency on its extension, and `PostgreSQL`
    /// lets an object be a member of one extension at most.
    ///
    /// # Errors
    ///
    /// Returns a `diesel::result::Error` if the query fails.
    pub(crate) fn load_members(
        catalog: &'static str,
        objects: Option<&[u32]>,
        conn: &mut PgConnection,
    ) -> Result<Vec<(u32, String)>, diesel::result::Error> {
        let mut query = pg_depend::table
            .inner_join(pg_extension::table.on(pg_extension::oid.eq(pg_depend::refobjid)))
            .filter(pg_depend::classid.eq(cached_sql::<Oid>(format!(
                "'pg_catalog.{catalog}'::regclass"
            ))))
            .filter(
                pg_depend::refclassid.eq(cached_sql::<Oid>("'pg_catalog.pg_extension'::regclass")),
            )
            .filter(pg_depend::deptype.eq("e"))
            .select((pg_depend::objid, pg_extension::extname))
            .into_boxed();
        if let Some(objects) = objects {
            query = query.filter(pg_depend::objid.eq_any(objects));
        }
        query.load(conn)
    }

    /// Loads every extension the database holds.
    ///
    /// An extension is a database-wide object, so no schema filter applies,
    /// and the `plpgsql` row every database carries is among the rows.
    ///
    /// # Errors
    ///
    /// Returns a `diesel::result::Error` if the query fails.
    pub fn load_all(conn: &mut PgConnection) -> Result<Vec<Self>, diesel::result::Error> {
        pg_extension::table
            .inner_join(pg_namespace::table.on(pg_extension::extnamespace.eq(pg_namespace::oid)))
            .select((
                pg_extension::extname,
                cached_sql::<Text>(namespace_name!("pg_namespace")),
                pg_extension::extversion,
            ))
            .load::<(String, String, String)>(conn)
            .map(|rows| {
                rows.into_iter()
                    .map(|(name, schema, version)| Self {
                        name,
                        schema,
                        version,
                    })
                    .collect()
            })
    }
}
