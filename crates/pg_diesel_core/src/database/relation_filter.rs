//! Which relations a catalog query answers for.

use diesel::sql_types::{Array, Bool, Nullable, Oid, Text};

use crate::cached_sql::{CachedSql, cached_sql, namespace_name};

/// Which relations a catalog query of some schemas answers for.
#[derive(Debug, Clone, Copy)]
pub(crate) enum RelationFilter<'a> {
    /// Every relation of the schemas.
    Every,
    /// Every relation of the schemas that is no table, beside the relations
    /// of these OIDs in any schema.
    Selected(&'a [u32]),
    /// The relations of these OIDs in the schemas.
    Only(&'a [u32]),
}

impl<'a> RelationFilter<'a> {
    /// Returns the filter for the relations `relations` a selection reads,
    /// or for every relation when `None`.
    pub(crate) fn selection(relations: Option<&'a [u32]>) -> Self {
        relations.map_or(Self::Every, Self::Selected)
    }

    /// Returns the OIDs [`Self::condition`] compares with.
    pub(crate) fn oids(self) -> Option<&'a [u32]> {
        match self {
            Self::Every => None,
            Self::Selected(oids) | Self::Only(oids) => Some(oids),
        }
    }

    /// Returns the SQL condition the `pg_class` row aliased `class` in the
    /// schema the SQL `schema` names meets, with the schemas bound as `$1`
    /// and [`Self::oids`] as `$2`.
    pub(crate) fn condition(self, class: &str, schema: &str) -> String {
        match self {
            Self::Every => format!("({schema} = ANY($1) AND $2::oid[] IS NULL)"),
            Self::Selected(_) => format!(
                "(({schema} = ANY($1) AND {class}.relkind NOT IN ('r', 'p', 'f')) \
                 OR {class}.oid = ANY($2::oid[]))"
            ),
            Self::Only(_) => format!("({schema} = ANY($1) AND {class}.oid = ANY($2::oid[]))"),
        }
    }

    /// Returns [`Self::condition`] for a query over `pg_class` joined with
    /// `pg_namespace`, reading the schemas `schemas`.
    pub(crate) fn matches<'query>(self, schemas: &'query [String]) -> CachedSql<'query, Bool>
    where
        'a: 'query,
    {
        cached_sql(self.condition("pg_class", namespace_name!("pg_namespace")))
            .bind::<Array<Text>, _>(schemas)
            .bind::<Nullable<Array<Oid>>, _>(self.oids())
    }
}
