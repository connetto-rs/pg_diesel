//! Stored cast types, contexts, methods and exact implementing functions.

use std::sync::Arc;

use diesel::{PgConnection, RunQueryDsl, SelectableHelper};
use sql_traits::{
    structs::TargetName,
    traits::{CastContext, CastLike, CastMethod, CatalogOrigin, Metadata},
};

use crate::{PgDieselDatabase, models::PgCast};

use super::{
    PgFunction,
    catalog_identity::{CatalogIdentity, CatalogObjects},
};

/// A cast resolved by catalog type and function OIDs.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PgCastEntry {
    /// The cast's catalog OID.
    oid: u32,
    /// Whether both type OIDs belong to the system catalog.
    system_types: bool,
    /// The qualified source type stored in `pg_type`.
    source: Arc<CatalogIdentity>,
    /// The qualified target type stored in `pg_type`.
    target: Arc<CatalogIdentity>,
    /// The contexts in which the cast applies.
    context: CastContext,
    /// The conversion method recorded in `pg_cast`.
    method: CastMethod,
    /// The exact loaded function referenced by `castfunc`, when applicable.
    function: Option<Arc<PgFunction>>,
}

impl PgCastEntry {
    /// Returns the cast's catalog OID.
    #[must_use]
    pub const fn oid(&self) -> u32 {
        self.oid
    }

    /// Reads every `pg_cast` row.
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails.
    pub(crate) fn fetch_models(
        connection: &mut PgConnection,
    ) -> Result<Vec<PgCast>, diesel::result::Error> {
        use crate::schema::pg_catalog::pg_cast::pg_cast;
        use diesel::QueryDsl;

        pg_cast::table
            .select(PgCast::as_select())
            .load::<PgCast>(connection)
    }

    /// Builds casts from `models` with their stored type identities and
    /// exact loaded functions.
    ///
    /// # Errors
    ///
    /// Returns an error if a type is unavailable or a cast code is unsupported.
    pub(crate) fn from_models(
        models: Vec<PgCast>,
        objects: &mut CatalogObjects<'_>,
    ) -> Result<Vec<Self>, diesel::result::Error> {
        models
            .into_iter()
            .map(|model| {
                let context = match model.castcontext.as_str() {
                    "e" => CastContext::Explicit,
                    "a" => CastContext::Assignment,
                    "i" => CastContext::Implicit,
                    context => {
                        return Err(diesel::result::Error::DeserializationError(
                            format!("unsupported cast context {context}").into(),
                        ));
                    }
                };
                let method = match model.castmethod.as_str() {
                    "f" => CastMethod::Function,
                    "i" => CastMethod::InOut,
                    "b" => CastMethod::Binary,
                    method => {
                        return Err(diesel::result::Error::DeserializationError(
                            format!("unsupported cast method {method}").into(),
                        ));
                    }
                };
                Ok(Self {
                    oid: model.oid,
                    system_types: (1..16384).contains(&model.castsource)
                        && (1..16384).contains(&model.casttarget),
                    source: objects
                        .type_identity(model.castsource)
                        .ok_or(diesel::result::Error::NotFound)?,
                    target: objects
                        .type_identity(model.casttarget)
                        .ok_or(diesel::result::Error::NotFound)?,
                    context,
                    method,
                    function: if method == CastMethod::Function {
                        objects.function(model.castfunc)
                    } else {
                        None
                    },
                })
            })
            .collect()
    }
}

impl Metadata for PgCastEntry {
    type Meta = ();
}

impl CastLike for PgCastEntry {
    type DB = PgDieselDatabase;

    fn origin(&self, _database: &Self::DB) -> CatalogOrigin {
        if (1..16384).contains(&self.oid)
            && self.system_types
            && self.source.schema.as_ref() == "pg_catalog"
            && self.target.schema.as_ref() == "pg_catalog"
        {
            CatalogOrigin::Builtin
        } else {
            CatalogOrigin::Declared
        }
    }

    fn source_type<'db>(&'db self, _database: &'db Self::DB) -> TargetName<'db> {
        self.source.target()
    }

    fn target_type<'db>(&'db self, _database: &'db Self::DB) -> TargetName<'db> {
        self.target.target()
    }

    fn context(&self) -> CastContext {
        self.context
    }

    fn method(&self) -> CastMethod {
        self.method
    }

    fn function<'db>(&'db self, _database: &'db Self::DB) -> Option<&'db PgFunction> {
        self.function.as_deref()
    }
}
