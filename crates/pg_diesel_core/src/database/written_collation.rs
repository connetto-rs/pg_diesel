//! The collation statement text names in a `COLLATE`, resolved against the
//! `pg_collation` rows a read keeps.

use sql_traits::{
    structs::TargetName,
    traits::{ColumnCollation, DatabaseLike, NamedColumnCollation},
};
use sqlparser::ast::ObjectName;

use super::PgCatalogMetadata;
use crate::PgDieselDatabase;

/// Returns the collation `name` names in `database`, with the identity and
/// determinism of the row `catalog` holds for it along the database's search
/// path.
pub(super) fn collation_named<'a>(
    database: &'a PgDieselDatabase,
    catalog: Option<&'a PgCatalogMetadata>,
    name: &'a ObjectName,
) -> ColumnCollation<'a> {
    let Some(written) = written_name(name) else {
        return ColumnCollation::Unknown;
    };
    let resolved = catalog.and_then(|catalog| {
        catalog
            .cache
            .collation_on_path(&written, || database.search_path())
    });
    let named = NamedColumnCollation::new(written);
    ColumnCollation::Named(match resolved {
        None => named,
        // The database's default rule carries no stored identity, as a
        // column without a `COLLATE` carries none.
        Some(("pg_catalog", "default", deterministic)) => {
            named.with_postgres_deterministic(Some(deterministic))
        }
        Some((schema, name, deterministic)) => named
            .with_postgres_deterministic(Some(deterministic))
            .with_postgres_resolution(Some(TargetName::new(name, true).with_schema(schema, true))),
    })
}

/// The name a `COLLATE` writes, its last part qualified by the part before
/// it, or `None` when either is no identifier.
fn written_name(name: &ObjectName) -> Option<TargetName<'_>> {
    let mut parts = name.0.iter().rev();
    let collation = parts.next()?.as_ident()?;
    let target = TargetName::new(collation.value.as_str(), collation.quote_style.is_some());
    Some(match parts.next() {
        None => target,
        Some(schema) => {
            let schema = schema.as_ident()?;
            target.with_schema(schema.value.as_str(), schema.quote_style.is_some())
        }
    })
}
