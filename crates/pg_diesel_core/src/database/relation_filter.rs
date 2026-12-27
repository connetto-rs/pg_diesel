//! Which relations a catalog query answers for.

/// Which relations a catalog query answers for.
#[derive(Debug, Clone, Copy)]
pub(crate) enum RelationFilter<'a> {
    /// Every relation.
    Every,
    /// The tables of these OIDs, beside every relation that is no table.
    Tables(&'a [u32]),
    /// The relations of these OIDs.
    Only(&'a [u32]),
}

impl<'a> RelationFilter<'a> {
    /// Returns the filter for the tables `tables`, or for every relation
    /// when `None`.
    pub(crate) fn tables(tables: Option<&'a [u32]>) -> Self {
        tables.map_or(Self::Every, Self::Tables)
    }

    /// Returns the OIDs [`Self::condition`] compares with.
    pub(crate) fn oids(self) -> Option<&'a [u32]> {
        match self {
            Self::Every => None,
            Self::Tables(oids) | Self::Only(oids) => Some(oids),
        }
    }

    /// Returns the SQL condition a `pg_class` row aliased `class` meets, with
    /// [`Self::oids`] bound as `$2`.
    pub(crate) fn condition(self) -> &'static str {
        match self {
            Self::Every => "$2::oid[] IS NULL",
            Self::Tables(_) => {
                "(class.relkind NOT IN ('r', 'p', 'f') OR class.oid = ANY($2::oid[]))"
            }
            Self::Only(_) => "class.oid = ANY($2::oid[])",
        }
    }
}
