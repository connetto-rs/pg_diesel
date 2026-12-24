//! Implementation of [`TriggerLike`] for [`TriggerMetadata`].

use sql_traits::{
    errors::{LookupError, ObjectKind},
    structs::{ConstraintDeferral, TargetName, TransitionTable, TriggerEnablement, TriggerRow},
    traits::{DatabaseLike, Metadata, Relation, TableLike, TriggerLike},
};
use sqlparser::ast::{Expr, Statement, TriggerEvent, TriggerObjectKind, TriggerPeriod};

use crate::{PgDieselDatabase, model_metadata::TriggerMetadata};

/// The `COMMENT ON TRIGGER` text is what the database keeps for a trigger.
impl Metadata for TriggerMetadata {
    type Meta = Option<String>;
}

impl TriggerLike for TriggerMetadata {
    type DB = PgDieselDatabase;

    fn name(&self) -> &str {
        &self.name
    }

    fn name_is_quoted(&self) -> bool {
        true
    }

    /// The relation is read by the stored name the catalog bound it to, the
    /// kind `pg_class` records deciding the store it lives in.
    fn relation<'db>(
        &'db self,
        database: &'db Self::DB,
    ) -> Result<Relation<'db, Self::DB>, LookupError>
    where
        Self: 'db,
    {
        self.target.resolve(database)
    }

    fn target_relation_name(&self) -> TargetName<'_> {
        self.target.target_name()
    }

    fn events(&self) -> &[TriggerEvent] {
        &self.events
    }

    fn timing(&self) -> Option<TriggerPeriod> {
        self.timing
    }

    fn orientation(&self) -> Option<TriggerObjectKind> {
        self.orientation
    }

    fn condition(&self) -> Option<&Expr> {
        self.condition.as_deref()
    }

    /// The catalog keeps no written order, so the old table comes first as
    /// `pg_get_triggerdef` prints it, each name the stored one.
    fn transition_tables(&self) -> impl Iterator<Item = TransitionTable<'_>> {
        [
            (TriggerRow::Old, &self.old_table),
            (TriggerRow::New, &self.new_table),
        ]
        .into_iter()
        .filter_map(|(rows, name)| Some(TransitionTable::new(rows, name.as_deref()?, true)))
    }

    /// Only a partition's copy of a trigger records a parent, and a partition
    /// is a table or a foreign table.
    fn parent_trigger<'db>(
        &'db self,
        database: &'db Self::DB,
    ) -> Result<Option<&'db <Self::DB as DatabaseLike>::Trigger>, LookupError>
    where
        Self: 'db,
    {
        let Some(parent) = self.parent else {
            return Ok(None);
        };
        let (Relation::Table(table) | Relation::ForeignTable(table)) = self.relation(database)?
        else {
            return Ok(None);
        };
        TableLike::partition_root(table, database)?
            .map(|parent_table| TableLike::triggers(parent_table, database))
            .transpose()
            .map(|triggers| triggers?.find(|trigger| trigger.oid == parent))
    }

    fn enablement(&self, _database: &Self::DB) -> Result<TriggerEnablement, LookupError> {
        Ok(self.enablement)
    }

    fn trigger_doc<'db>(&self, database: &'db Self::DB) -> Result<Option<&'db str>, LookupError> {
        database
            .trigger_metadata(self)
            .map(Option::as_deref)
            .ok_or_else(|| ObjectKind::Trigger.not_in_database(self.name()))
    }

    fn deferral(&self) -> Option<ConstraintDeferral> {
        self.deferral
    }

    /// The function is searched among those sharing its name, which the
    /// database indexes.
    fn function<'db>(
        &'db self,
        database: &'db Self::DB,
    ) -> Option<&'db <Self::DB as DatabaseLike>::Function>
    where
        Self: 'db,
    {
        database
            .functions_named(&self.function_name)
            .find(|function| function.oid() == self.function_oid)
    }

    fn function_name(&self) -> Option<&str> {
        Some(&self.function_name)
    }

    /// A `PostgreSQL` trigger always executes a function and runs no
    /// statement inline.
    fn statements(&self) -> &[Statement] {
        &[]
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::{
        database::{CatalogCache, PgProcMetadata},
        dialect::PostgresDialect,
        model_metadata::{PgFunction, TargetRelation},
        models::PgProc,
    };

    /// Returns the trigger `audit` on `app.notes`, executing the function
    /// `function_oid` identifies, named `func`.
    fn audit(function_oid: u32) -> TriggerMetadata {
        TriggerMetadata {
            oid: 1,
            name: "audit".to_string(),
            parent: None,
            deferral: None,
            old_table: None,
            new_table: None,
            target: TargetRelation::new("app".to_string(), "notes".to_string(), "r"),
            events: vec![TriggerEvent::Insert],
            timing: Some(TriggerPeriod::After),
            orientation: Some(TriggerObjectKind::ForEach(
                sqlparser::ast::TriggerObject::Row,
            )),
            function_oid,
            function_name: "func".to_string(),
            condition: None,
            enablement: TriggerEnablement::Origin,
        }
    }

    #[test]
    fn a_trigger_the_database_does_not_hold_reports_it_missing() {
        let database: PgDieselDatabase =
            PgDieselDatabase::new("catalog".to_string(), PostgresDialect).into();
        assert_eq!(
            audit(3).trigger_doc(&database),
            Err(ObjectKind::Trigger.not_in_database("audit"))
        );
    }

    #[test]
    fn a_trigger_resolves_its_function_among_those_sharing_the_name() {
        let mut builder = PgDieselDatabase::new("catalog".to_string(), PostgresDialect);
        for (oid, schema) in [(2, "app"), (3, "audit"), (4, "public")] {
            let function = PgFunction::new(PgProc::fixture(oid), schema.to_string(), None);
            let metadata = PgProcMetadata::new(function.model(), &CatalogCache::default(), None);
            builder = builder.add_function(Arc::new(function), metadata);
        }
        let database: PgDieselDatabase = builder.into();
        for oid in [2, 3, 4] {
            assert_eq!(
                audit(oid).function(&database).map(PgFunction::oid),
                Some(oid)
            );
        }
        assert!(audit(5).function(&database).is_none());
    }
}
