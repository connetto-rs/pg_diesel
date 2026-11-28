//! Implementation of [`DomainLike`] for [`PgDomainEntry`].

use sql_traits::{
    errors::{LookupError, ObjectKind},
    structs::WrittenCall,
    traits::{DatabaseLike, DomainLike, Metadata},
};
use sqlparser::ast::Expr;

use crate::{
    PgDieselDatabase,
    model_metadata::{DomainMetadata, PgDomainEntry},
};

impl Metadata for PgDomainEntry {
    type Meta = DomainMetadata;
}

impl DomainLike for PgDomainEntry {
    type DB = PgDieselDatabase;

    fn expression_bindings<'db>(
        &'db self,
        database: &'db Self::DB,
    ) -> Result<Option<sql_traits::structs::ExpressionBindings<'db, Self::DB>>, LookupError> {
        database
            .domain_metadata(self)
            .ok_or_else(|| ObjectKind::Domain.not_in_database(self.name()))?;
        let Some(catalog) = database.ingestion() else {
            return Ok(None);
        };
        let Some((checks, default)) = catalog.stored.domain(self.schema(), self.name()) else {
            return Ok(None);
        };
        if checks.len() != self.check_expressions().len() {
            return Ok(None);
        }
        let mut bindings = sql_traits::structs::ExpressionBindings::new();
        for (expression, tree) in self.check_expressions().iter().zip(checks) {
            catalog
                .stored
                .bind(expression, tree, None, database, &mut bindings);
        }
        if let Some((expression, tree)) = self.default_expression().zip(default) {
            catalog.stored.bind(
                expression,
                tree,
                sql_traits::traits::DataTypeLike::typmod(self.data_type(), database)
                    .map(|modifier| modifier.value().unwrap_or(-1)),
                database,
                &mut bindings,
            );
        }
        Ok(Some(bindings))
    }

    fn name(&self) -> &str {
        PgDomainEntry::name(self)
    }

    fn name_is_quoted(&self) -> bool {
        // Catalog names are stored names: folding again would rename them.
        true
    }

    fn schema(&self) -> Option<&str> {
        Some(PgDomainEntry::schema(self))
    }

    fn schema_is_quoted(&self) -> bool {
        true
    }

    /// The type the domain declares over, held beside it since the build
    /// resolved it from the catalog.
    fn data_type<'db>(
        &'db self,
        _database: &'db Self::DB,
    ) -> &'db <Self::DB as DatabaseLike>::DataType {
        PgDomainEntry::data_type(self)
    }

    fn default_expression(&self) -> Option<&Expr> {
        PgDomainEntry::default_expression(self)
    }

    fn check_expressions(&self) -> impl Iterator<Item = &Expr> {
        PgDomainEntry::check_expressions(self).iter()
    }

    fn functions_reached_by<'db, 'call>(
        &'db self,
        call: impl Into<WrittenCall<'call>>,
        database: &'db Self::DB,
    ) -> Result<impl Iterator<Item = &'db <Self::DB as DatabaseLike>::Function> + 'db, LookupError>
    {
        let call = call.into();
        let metadata = database
            .domain_metadata(self)
            .ok_or_else(|| ObjectKind::Domain.not_in_database(PgDomainEntry::name(self)))?;
        PgDomainEntry::default_expression(self)
            .and_then(|default| metadata.default_calls().reached_by(default, call))
            .or_else(|| {
                PgDomainEntry::check_expressions(self)
                    .iter()
                    .zip(metadata.check_calls())
                    .find_map(|(check, calls)| calls.reached_by(check, call))
            })
            .ok_or_else(|| LookupError::CallNotInExpression {
                call: call.to_string(),
            })
    }
}
