//! Implementation of [`ViewLike`] for [`PgViewDefinition`].

use sql_traits::{
    errors::{LookupError, ObjectKind},
    structs::{ExtensionGrant, ViewCheckOption},
    traits::{DatabaseLike, Metadata, ViewLike},
};
use sqlparser::ast::{Action, Query};

use super::extension_like::owning_extension;
use crate::{
    PgDieselDatabase,
    model_metadata::{PgExtensionEntry, PgExtensionGrant, PgViewDefinition},
};

impl Metadata for PgViewDefinition {
    type Meta = ();
}

impl ViewLike for PgViewDefinition {
    type DB = PgDieselDatabase;

    fn view_name(&self) -> &str {
        self.name()
    }

    fn view_name_is_quoted(&self) -> bool {
        // Catalog names are stored names: folding again would rename them.
        true
    }

    fn view_schema(&self) -> Option<&str> {
        Some(self.schema())
    }

    fn view_schema_is_quoted(&self) -> bool {
        true
    }

    fn is_materialized(&self) -> bool {
        PgViewDefinition::is_materialized(self)
    }

    fn is_security_invoker(&self) -> bool {
        PgViewDefinition::is_security_invoker(self)
    }

    fn is_security_barrier(&self) -> bool {
        PgViewDefinition::is_security_barrier(self)
    }

    fn check_option(&self) -> Option<ViewCheckOption> {
        PgViewDefinition::check_option(self)
    }

    fn owner<'db>(&self, database: &'db Self::DB) -> Result<Option<&'db str>, LookupError> {
        Ok(held(self, database)?.owner())
    }

    fn view_doc<'db>(&self, database: &'db Self::DB) -> Result<Option<&'db str>, LookupError> {
        Ok(held(self, database)?.description())
    }

    fn extension<'db>(
        &self,
        database: &'db Self::DB,
    ) -> Result<Option<&'db PgExtensionEntry>, LookupError> {
        owning_extension(held(self, database)?.extension_name(), database)
    }

    fn extension_privileges<'db>(
        &'db self,
        database: &'db Self::DB,
    ) -> Result<impl Iterator<Item = ExtensionGrant<'db>>, LookupError> {
        let grants = held(self, database)?.extension_grants();
        Ok(grants.iter().map(PgExtensionGrant::as_extension_grant))
    }

    fn owner_privileges<'db>(
        &'db self,
        database: &'db Self::DB,
    ) -> Result<impl Iterator<Item = &'db Action>, LookupError> {
        Ok(held(self, database)?.owner_privileges().iter())
    }

    fn definition(&self) -> &Query {
        PgViewDefinition::definition(self)
    }

    fn declared_column_names(&self) -> &[(String, bool)] {
        // `pg_get_viewdef` does not reconstruct the declared column list.
        &[]
    }
}

/// Returns the view `database` holds as `view`.
fn held<'db>(
    view: &PgViewDefinition,
    database: &'db PgDieselDatabase,
) -> Result<&'db PgViewDefinition, LookupError> {
    let held = if view.is_materialized() {
        database.materialized_views().find(|held| *held == view)
    } else {
        database.views().find(|held| *held == view)
    };
    held.ok_or_else(|| LookupError::ObjectNotInDatabase {
        object_kind: ObjectKind::View,
        object: format!("{}.{}", view.schema(), view.name()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{dialect::PostgresDialect, model_metadata::ViewFacts, models::PgView};

    #[test]
    fn a_view_the_database_does_not_hold_reports_it() {
        let view = PgViewDefinition::plain(
            PgView {
                schemaname: Some("app".to_owned()),
                viewname: Some("absent".to_owned()),
                viewowner: Some("app_owner".to_owned()),
                definition: Some("SELECT 1".to_owned()),
            },
            ViewFacts::default(),
        )
        .expect("the definition parses");
        let database: PgDieselDatabase =
            PgDieselDatabase::new("catalog".to_owned(), PostgresDialect).into();
        let absent = LookupError::ObjectNotInDatabase {
            object_kind: ObjectKind::View,
            object: "app.absent".to_owned(),
        };
        assert_eq!(view.view_doc(&database).as_ref().err(), Some(&absent));
        assert_eq!(
            ViewLike::owner_privileges(&view, &database).err(),
            Some(absent)
        );
    }
}
