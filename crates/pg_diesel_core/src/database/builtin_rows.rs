//! The rows of the objects `initdb` creates, which one read hands to the
//! next.

use diesel::{PgConnection, sql_types::Bool};

use super::{
    FIRST_NORMAL_OBJECT_ID,
    catalog_cache::{BuiltinCacheRows, CatalogCacheRows},
};
use crate::cached_sql::{CachedSql, cached_sql};
use crate::{
    model_metadata::{PgOperatorEntry, StoredExpressionRows, StoredTypeRow},
    models::{PgOperator, PgProc},
};

/// Which rows of a catalog a query reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RowScope {
    /// Every row.
    All,
    /// The rows of the objects `initdb` creates.
    Builtin,
    /// The rows of every other object.
    Declared,
}

impl RowScope {
    /// Returns the scope of a read that takes the built-in rows from
    /// `builtin` when given.
    pub(super) fn beside<T>(builtin: Option<&T>) -> Self {
        if builtin.is_some() {
            Self::Declared
        } else {
            Self::All
        }
    }

    /// Returns the condition holding for the rows of this scope, `oid`
    /// naming the column with the OID of the object a row describes.
    pub(crate) fn holds(self, oid: &'static str) -> CachedSql<'static, Bool> {
        match self {
            Self::All => cached_sql("true"),
            Self::Builtin => cached_sql(format!("{oid} < {FIRST_NORMAL_OBJECT_ID}")),
            Self::Declared => cached_sql(format!("{oid} >= {FIRST_NORMAL_OBJECT_ID}")),
        }
    }
}

/// The rows of the objects `initdb` creates, as one server's database held
/// them at one time.
///
/// A name or an expression the server prints stays out, since it follows the
/// session's path and the objects of other schemas too.
#[derive(Debug)]
pub(super) struct BuiltinRows {
    /// What tells these rows from those of another time or place.
    pub(super) fingerprint: String,
    /// The functions, ordered by name and OID.
    pub(super) functions: Vec<PgProc>,
    /// One `(function, description)` pair per documented function.
    pub(super) function_descriptions: Vec<(u32, String)>,
    /// The operators, ordered by OID.
    pub(super) operators: Vec<PgOperator>,
    /// The rows of the catalog cache.
    pub(super) cache: BuiltinCacheRows,
    /// The identity row of each type.
    pub(super) stored_types: Vec<StoredTypeRow>,
}

impl BuiltinRows {
    /// Returns the rows `held` keeps when they carry `fingerprint`, which
    /// tells the rows the server behind `connection` holds, and reads them
    /// into it otherwise.
    ///
    /// The fingerprint is read ahead of the rows, so a change made between
    /// the two makes the next read differ from it.
    ///
    /// # Errors
    ///
    /// Returns a `diesel::result::Error` if a query fails.
    pub(super) fn refresh<'held>(
        held: &'held mut Option<Self>,
        fingerprint: String,
        connection: &mut PgConnection,
    ) -> Result<&'held Self, diesel::result::Error> {
        let rows = match held.take() {
            Some(rows) if rows.fingerprint == fingerprint => rows,
            _ => Self {
                fingerprint,
                functions: PgProc::load_scope(connection, RowScope::Builtin)?,
                function_descriptions: PgProc::load_scope_descriptions(
                    connection,
                    RowScope::Builtin,
                )?,
                operators: PgOperatorEntry::fetch_models(connection, RowScope::Builtin)?,
                cache: CatalogCacheRows::fetch_builtin(connection)?,
                stored_types: StoredExpressionRows::fetch_types(connection, RowScope::Builtin)?,
            },
        };
        Ok(held.insert(rows))
    }
}

/// Returns the rows of every object from the `declared` ones and the ones
/// `builtin` keeps, which hold the lower OIDs and come first.
pub(super) fn with_builtin<T: Clone>(builtin: Option<&Vec<T>>, declared: Vec<T>) -> Vec<T> {
    match builtin {
        None => declared,
        Some(builtin) => {
            let mut rows = Vec::with_capacity(builtin.len() + declared.len());
            rows.extend_from_slice(builtin);
            rows.extend(declared);
            rows
        }
    }
}
