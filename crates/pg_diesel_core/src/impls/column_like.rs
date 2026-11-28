//! Implementation of [`ColumnLike`] for [`PgColumn`].

use std::borrow::Cow;

use sql_traits::{
    errors::{LookupError, ObjectKind},
    structs::{TargetName, WrittenCall},
    traits::{
        ColumnCollation, ColumnLike, CreatedFromQuery, DatabaseLike, IdentityGeneration, Metadata,
        NamedColumnCollation,
    },
};
use sqlparser::ast::{Expr, GeneratedExpressionMode};

use crate::{
    PgDieselDatabase,
    impls::table_like,
    model_metadata::{ColumnMetadata, PgColumn},
};

impl Metadata for PgColumn {
    type Meta = ColumnMetadata;
}

/// Returns the metadata `database` holds for `column`.
fn metadata<'db>(
    column: &PgColumn,
    database: &'db PgDieselDatabase,
) -> Result<&'db ColumnMetadata, LookupError> {
    let model = column.model();
    database
        .column_metadata(column)
        .ok_or_else(|| LookupError::ObjectNotInDatabase {
            object_kind: ObjectKind::Column,
            object: format!(
                "{}.{}.{}",
                model.table_schema, model.table_name, model.column_name
            ),
        })
}

impl ColumnLike for PgColumn {
    type DB = PgDieselDatabase;

    fn expression_bindings<'db>(
        &'db self,
        database: &'db Self::DB,
    ) -> Result<Option<sql_traits::structs::ExpressionBindings<'db, Self::DB>>, LookupError> {
        metadata(self, database)?;
        let Some(catalog) = database.ingestion() else {
            return Ok(None);
        };
        let model = self.model();
        let Some(tree) =
            catalog
                .stored
                .column(&model.table_schema, &model.table_name, &model.column_name)
        else {
            return Ok(None);
        };
        let Some(expression) = self
            .generation_expression()
            .or_else(|| self.default_expression())
        else {
            return Ok(None);
        };
        let mut bindings = sql_traits::structs::ExpressionBindings::new();
        catalog.stored.bind(
            expression,
            tree,
            sql_traits::traits::DataTypeLike::typmod(self.declared_type(), database)
                .map(|modifier| modifier.value().unwrap_or(-1)),
            database,
            &mut bindings,
        );
        Ok(Some(bindings))
    }

    fn column_name(&self) -> &str {
        self.column_name()
    }

    fn column_name_is_quoted(&self) -> bool {
        // Catalog names are stored names: folding again would rename them.
        true
    }

    fn column_doc<'db>(&'db self, database: &'db Self::DB) -> Result<Option<&'db str>, LookupError>
    where
        Self: 'db,
    {
        Ok(metadata(self, database)?
            .description()
            .map(|desc| desc.description.as_str()))
    }

    fn table<'db>(&'db self, database: &'db Self::DB) -> &'db <Self::DB as DatabaseLike>::Table
    where
        Self: 'db,
    {
        database
            .column_metadata(self)
            .expect("Column must exist in database")
            .table()
    }

    fn data_type<'db>(
        &'db self,
        _database: &'db Self::DB,
    ) -> &'db <Self::DB as DatabaseLike>::DataType {
        self.declared_type()
    }

    fn collation<'db>(
        &'db self,
        database: &'db Self::DB,
    ) -> Result<ColumnCollation<'db>, LookupError> {
        let model = self.model();
        let Some(name) = model.collation_name.as_deref() else {
            // Empty collation columns mean the database default.
            return Ok(ColumnCollation::DatabaseDefault);
        };
        let mut target = TargetName::new(name, true);
        if let Some(schema) = model.collation_schema.as_deref() {
            target = target.with_schema(schema, true);
        }
        let deterministic = metadata(self, database)?.collation_is_deterministic();
        Ok(ColumnCollation::Named(
            NamedColumnCollation::new(target).with_postgres_deterministic(deterministic),
        ))
    }

    fn identity_generation(&self, _database: &Self::DB) -> Option<IdentityGeneration> {
        match self.model().identity_generation.as_deref() {
            Some("ALWAYS") => Some(IdentityGeneration::Always),
            Some("BY DEFAULT") => Some(IdentityGeneration::ByDefault),
            _ => None,
        }
    }

    // `PostgreSQL` records a type for every column a `CREATE TABLE … AS`
    // creates, in `pg_attribute.atttypid`, so no column is left untyped.
    fn created_from_query<'db>(
        &'db self,
        _database: &'db Self::DB,
    ) -> Option<CreatedFromQuery<'db, Self::DB>> {
        None
    }

    fn is_serial(&self, _database: &Self::DB) -> bool {
        self.is_serial()
    }

    fn is_nullable(&self, _database: &Self::DB) -> Result<bool, LookupError> {
        Ok(self.model().__is_nullable == "YES")
    }

    fn not_null_constraint_name<'db>(
        &'db self,
        database: &'db Self::DB,
    ) -> Result<Option<Cow<'db, str>>, LookupError> {
        metadata(self, database)?;
        Ok(PgColumn::not_null_constraint_name(self).map(Cow::Borrowed))
    }

    fn not_null_constraint_doc<'db>(
        &'db self,
        database: &'db Self::DB,
    ) -> Result<Option<&'db str>, LookupError>
    where
        Self: 'db,
    {
        let table = table_like::metadata(metadata(self, database)?.table(), database)?;
        Ok(PgColumn::not_null_constraint_name(self)
            .and_then(|name| table.constraint_description(name)))
    }

    fn default_expression(&self) -> Option<&Expr> {
        PgColumn::default_expression(self)
    }

    fn drawn_sequences<'db>(
        &'db self,
        database: &'db Self::DB,
    ) -> impl Iterator<Item = &'db <Self::DB as DatabaseLike>::Sequence> + 'db {
        database
            .column_metadata(self)
            .expect("Column must exist in database")
            .drawn_sequences()
    }

    fn generation_expression(&self) -> Option<&Expr> {
        PgColumn::generation_expression(self)
    }

    fn generation_storage(&self, _database: &Self::DB) -> Option<GeneratedExpressionMode> {
        PgColumn::generation_storage(self)
    }

    fn functions_reached_by<'db, 'call>(
        &'db self,
        call: impl Into<WrittenCall<'call>>,
        database: &'db Self::DB,
    ) -> Result<impl Iterator<Item = &'db <Self::DB as DatabaseLike>::Function> + 'db, LookupError>
    {
        let call = call.into();
        let metadata = metadata(self, database)?;
        PgColumn::default_expression(self)
            .and_then(|default| metadata.default_calls().reached_by(default, call))
            .or_else(|| {
                PgColumn::generation_expression(self)
                    .and_then(|generation| metadata.generation_calls().reached_by(generation, call))
            })
            .ok_or_else(|| LookupError::CallNotInExpression {
                call: call.to_string(),
            })
    }

    fn foreign_options(&self) -> impl Iterator<Item = (Cow<'_, str>, &str)> {
        self.foreign_options()
            .map(|(key, value)| (Cow::Borrowed(key), value))
    }
}
