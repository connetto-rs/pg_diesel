//! Implementation of [`ExtensionLike`] for [`PgExtensionEntry`].

use sql_traits::{
    errors::{LookupError, ObjectKind},
    traits::{DatabaseLike, ExtensionLike, Metadata},
};

use crate::{PgDieselDatabase, model_metadata::PgExtensionEntry};

/// Returns the extension `database` holds under the name `name` a member of
/// it recorded, or `None` for an object that recorded none.
///
/// # Errors
///
/// Returns [`LookupError::ObjectNotInDatabase`] when `database` does not hold
/// the extension.
pub(super) fn owning_extension<'db>(
    name: Option<&str>,
    database: &'db PgDieselDatabase,
) -> Result<Option<&'db PgExtensionEntry>, LookupError> {
    let Some(name) = name else {
        return Ok(None);
    };
    database
        .extensions()
        .find(|extension| extension.name() == name)
        .map(Some)
        .ok_or_else(|| ObjectKind::Extension.not_in_database(name))
}

impl Metadata for PgExtensionEntry {
    type Meta = ();
}

impl ExtensionLike for PgExtensionEntry {
    type DB = PgDieselDatabase;

    fn name(&self) -> &str {
        PgExtensionEntry::name(self)
    }

    fn name_is_quoted(&self) -> bool {
        // Catalog names are stored names: folding again would rename them.
        true
    }

    fn schema(&self) -> Option<&str> {
        Some(PgExtensionEntry::schema(self))
    }

    fn schema_is_quoted(&self) -> bool {
        true
    }

    fn version(&self) -> Option<&str> {
        Some(PgExtensionEntry::version(self))
    }
}
