//! Submodule providing the `PgColumn` type, a table column as its
//! `pg_attribute` row records it.

use std::sync::Arc;

use sql_traits::traits::IdentityGeneration;
use sqlparser::ast::{Expr, GeneratedExpressionMode};

use crate::{
    model_metadata::PgDataType,
    models::{AttributeFacts, Table},
};

/// The expression `pg_attrdef` records for a column, which a column holds
/// either as its default or as its generation expression, never both.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum ColumnExpression {
    /// The expression the column defaults to.
    Default(Arc<Expr>),
    /// The expression a generated column derives its value from, and
    /// whether the row stores the value.
    Generated(Arc<Expr>, GeneratedExpressionMode),
}

/// A table column with the declared type and foreign data wrapper options
/// the engine records for it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PgColumn {
    /// The schema of the column's table.
    schema: String,
    /// The name of the column's table.
    table: String,
    /// The name of the column.
    name: String,
    /// The position the column holds in its table, counted from one.
    position: i16,
    /// The declared type the column's `pg_attribute` row records.
    data_type: PgDataType,
    /// Whether the column accepts nulls.
    nullable: bool,
    /// The schema and name of the collation the column declares, absent for
    /// the database default.
    collation: Option<(String, String)>,
    /// Which values of an identity column the engine supplies.
    identity: Option<IdentityGeneration>,
    /// The foreign data wrapper options the column declares, each key first,
    /// split at the first `=` of the stored `key=value` since a key never
    /// holds one.
    foreign_options: Vec<(String, String)>,
    /// The name the not-null constraint of the column holds, when the engine
    /// records one.
    not_null_constraint_name: Option<String>,
    /// Whether the engine numbers the column with a sequence the column owns.
    serial: bool,
    /// The default or generation expression, as `PostgreSQL` prints it.
    expression: Option<ColumnExpression>,
}

impl PgColumn {
    /// Creates the column `attribute` records in `table`.
    pub(crate) fn new(
        table: &Table,
        attribute: &AttributeFacts,
        data_type: PgDataType,
        not_null_constraint_name: Option<String>,
        serial: bool,
        identity: Option<IdentityGeneration>,
        expression: Option<ColumnExpression>,
    ) -> Self {
        Self {
            schema: table.table_schema.clone(),
            table: table.table_name.clone(),
            name: attribute.name.clone(),
            position: attribute.number,
            data_type,
            nullable: !attribute.not_null,
            collation: attribute
                .collation_schema
                .clone()
                .zip(attribute.collation_name.clone()),
            identity,
            foreign_options: attribute
                .fdw_options
                .iter()
                .flatten()
                .filter_map(|option| option.split_once('='))
                .map(|(key, value)| (key.to_owned(), value.to_owned()))
                .collect(),
            not_null_constraint_name,
            serial,
            expression,
        }
    }

    /// The schema of the column's table.
    #[must_use]
    pub fn table_schema(&self) -> &str {
        &self.schema
    }

    /// The name of the column's table.
    #[must_use]
    pub fn table_name(&self) -> &str {
        &self.table
    }

    /// The name of the column.
    #[must_use]
    pub fn column_name(&self) -> &str {
        &self.name
    }

    /// The position the column holds in its table, counted from one, with
    /// the positions of dropped columns left unused.
    #[must_use]
    pub fn ordinal_position(&self) -> i16 {
        self.position
    }

    /// The declared type of the column.
    #[must_use]
    pub fn declared_type(&self) -> &PgDataType {
        &self.data_type
    }

    /// Whether the column accepts nulls, which neither the column nor the
    /// domain it is declared with refuses.
    #[must_use]
    pub fn nullable(&self) -> bool {
        self.nullable
    }

    /// The schema and name of the collation the column declares, absent for
    /// the database default.
    #[must_use]
    pub fn named_collation(&self) -> Option<(&str, &str)> {
        self.collation
            .as_ref()
            .map(|(schema, name)| (schema.as_str(), name.as_str()))
    }

    /// Which values of an identity column the engine supplies.
    #[must_use]
    pub fn identity(&self) -> Option<IdentityGeneration> {
        self.identity
    }

    /// The name the not-null constraint of the column holds, when the engine
    /// records one.
    #[must_use = "the name may be absent, so the caller decides how to answer"]
    pub fn not_null_constraint_name(&self) -> Option<&str> {
        self.not_null_constraint_name.as_deref()
    }

    /// Whether the engine numbers the column with a sequence the column owns.
    #[must_use]
    pub fn is_serial(&self) -> bool {
        self.serial
    }

    /// The expression the column defaults to, as `PostgreSQL` prints it.
    #[must_use]
    pub fn default_expression(&self) -> Option<&Expr> {
        match &self.expression {
            Some(ColumnExpression::Default(expression)) => Some(expression),
            _ => None,
        }
    }

    /// The expression a generated column derives its value from, as
    /// `PostgreSQL` prints it.
    #[must_use]
    pub fn generation_expression(&self) -> Option<&Expr> {
        match &self.expression {
            Some(ColumnExpression::Generated(expression, _)) => Some(expression),
            _ => None,
        }
    }

    /// Whether a generated column keeps its value in the row or derives it on
    /// every read, as `pg_attribute.attgenerated` records it.
    #[must_use]
    pub fn generation_storage(&self) -> Option<GeneratedExpressionMode> {
        match &self.expression {
            Some(ColumnExpression::Generated(_, storage)) => Some(*storage),
            _ => None,
        }
    }

    /// The foreign data wrapper options the column declares, each key first.
    pub fn foreign_options(&self) -> impl Iterator<Item = (&str, &str)> {
        self.foreign_options
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str()))
    }
}
