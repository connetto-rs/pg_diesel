//! Model for `pg_catalog.pg_views` view.

use diesel::{
    prelude::*,
    sql_types::{Array, Nullable, Oid, Text, Untyped},
};

use crate::{
    cached_sql::{cached_sql, namespace_name},
    database::RelationFilter,
};

#[derive(
    Queryable, QueryableByName, Selectable, Identifiable, Debug, PartialEq, Eq, Clone, Hash,
)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[diesel(table_name = crate::schema::pg_catalog::pg_views::pg_views)]
#[diesel(primary_key(schemaname, viewname))]
/// Represents a row from the `pg_views` view.
pub struct PgView {
    /// Name of schema containing the view
    pub schemaname: Option<String>,
    /// Name of the view
    pub viewname: Option<String>,
    /// Name of the view's owner
    pub viewowner: Option<String>,
    /// View definition (SELECT statement)
    pub definition: Option<String>,
}

impl PgView {
    /// Loads every view declared in the given schemas.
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

    /// Loads the views `filter` names.
    ///
    /// # Errors
    ///
    /// Returns an error if the database query fails.
    pub(crate) fn load_filtered(
        schemas: &[String],
        filter: RelationFilter<'_>,
        conn: &mut diesel::PgConnection,
    ) -> Result<Vec<Self>, diesel::result::Error> {
        // The rows `pg_views` computes, with the schema named as every other
        // read of the catalog names it.
        let sql = format!(
            concat!(
                "SELECT ",
                namespace_name!("namespace"),
                "::text AS schemaname, class.relname::text AS viewname, \
             pg_get_userbyid(class.relowner)::text AS viewowner, \
             pg_get_viewdef(class.oid) AS definition \
             FROM pg_catalog.pg_class AS class \
             LEFT JOIN pg_catalog.pg_namespace AS namespace ON namespace.oid = class.relnamespace \
             WHERE class.relkind = 'v' AND {condition} \
             ORDER BY class.relname"
            ),
            condition = filter.condition("class", namespace_name!("namespace"))
        );
        cached_sql::<Untyped>(sql)
            .bind::<Array<Text>, _>(schemas)
            .bind::<Nullable<Array<Oid>>, _>(filter.oids())
            .load::<Self>(conn)
    }
}
