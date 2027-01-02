//! Submodule providing the `PgMatview` struct representing a row of the
//! `pg_matviews` view in `PostgreSQL`.

use diesel::{
    Queryable, QueryableByName, Selectable,
    sql_types::{Array, Bool, Nullable, Oid, Text},
};

use crate::{
    cached_sql::{cached_sql, namespace_name},
    database::RelationFilter,
};

/// Represents a row from the `pg_matviews` view.
#[derive(Queryable, QueryableByName, Selectable, Debug, PartialEq, Eq, Clone, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[diesel(table_name = crate::schema::pg_catalog::pg_matviews::pg_matviews)]
pub struct PgMatview {
    /// Schema name.
    pub schemaname: Option<String>,
    /// Materialized view name.
    pub matviewname: Option<String>,
    /// Owner name.
    pub matviewowner: Option<String>,
    /// Tablespace name.
    pub tablespace: Option<String>,
    /// Whether the materialized view has indexes.
    pub hasindexes: Option<bool>,
    /// Whether the materialized view is populated.
    pub ispopulated: Option<bool>,
    /// SQL definition of the materialized view.
    pub definition: Option<String>,
}

impl PgMatview {
    /// Loads every materialized view declared in the given schemas.
    ///
    /// # Errors
    ///
    /// Returns an error if the database query fails.
    pub fn load_all(
        schemas: &[String],
        conn: &mut diesel::PgConnection,
    ) -> Result<Vec<Self>, diesel::result::Error> {
        Self::load_filtered(schemas, RelationFilter::Every, conn)
    }

    /// Loads the materialized views `filter` names.
    ///
    /// # Errors
    ///
    /// Returns an error if the database query fails.
    pub(crate) fn load_filtered(
        schemas: &[String],
        filter: RelationFilter<'_>,
        conn: &mut diesel::PgConnection,
    ) -> Result<Vec<Self>, diesel::result::Error> {
        use crate::schema::pg_catalog::pg_matviews::pg_matviews;
        use diesel::{QueryDsl, RunQueryDsl, SelectableHelper};

        pg_matviews::table
            .filter(
                cached_sql::<Bool>(format!(
                    "(pg_matviews.schemaname, pg_matviews.matviewname) IN (\
                     SELECT namespace.nspname, class.relname \
                     FROM pg_catalog.pg_class AS class \
                     JOIN pg_catalog.pg_namespace AS namespace \
                     ON namespace.oid = class.relnamespace \
                     WHERE {})",
                    filter.condition("class", namespace_name!("namespace"))
                ))
                .bind::<Array<Text>, _>(schemas)
                .bind::<Nullable<Array<Oid>>, _>(filter.oids()),
            )
            .order_by(pg_matviews::matviewname)
            .select(Self::as_select())
            .load::<Self>(conn)
    }
}
