//! Submodule providing [`PgCheckConstraint`], the check constraint a table holds.

use std::sync::Arc;

use diesel::{ExpressionMethods, PgConnection, QueryDsl, RunQueryDsl, dsl::sql, sql_types::Text};
use sql_traits::{
    structs::{
        IdentifierCase, TargetName,
        metadata::{CheckMetadata, ExpressionCalls, FunctionsByName},
    },
    utils::columns_in_expression,
};
use sqlparser::{ast::Expr, dialect::PostgreSqlDialect, parser::ParserError};

use crate::{
    database::ServerVersion,
    model_metadata::{PgFunction, PgTable, TableMetadata, parse_printed_expression},
};

/// What stopped a `pg_constraint` row from becoming a [`PgCheckConstraint`].
#[derive(Debug, thiserror::Error)]
pub enum CheckDefinitionError {
    /// A query failed.
    #[error(transparent)]
    Query(#[from] diesel::result::Error),
    /// The expression `pg_get_expr` prints for a check constraint does not
    /// parse.
    #[error(
        "the expression `{expression}` of check constraint {constraint} of table {schema}.{table} does not parse: {source}"
    )]
    UnparsableExpression {
        /// The schema of the table.
        schema: String,
        /// The name of the table.
        table: String,
        /// The name of the constraint.
        constraint: String,
        /// The expression as `PostgreSQL` printed it.
        expression: String,
        /// Why the parser rejected it, boxed to keep the error small.
        source: Box<ParserError>,
    },
}

/// A check constraint as `pg_constraint` records it for its table, with the
/// expression `pg_get_expr` prints for the row's `conbin`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PgCheckConstraint {
    /// The name the constraint is recorded under.
    name: String,
    /// The table the constraint holds.
    table: Arc<PgTable>,
    /// The expression the constraint enforces, as `PostgreSQL` prints it.
    expression: Expr,
    /// Whether the rows the table held when the check arrived have been
    /// checked against it.
    validated: bool,
    /// Whether rows are checked against the constraint at all.
    enforced: bool,
    /// Whether the constraint stops where the table's inheritance ends.
    no_inherit: bool,
}

impl PgCheckConstraint {
    /// Loads the check constraints `pg_constraint` records for the table
    /// `oid` on a server of `version`, each holding the expression
    /// `pg_get_expr` prints for it.
    ///
    /// # Errors
    ///
    /// Returns [`CheckDefinitionError::Query`] if the database query fails,
    /// and [`CheckDefinitionError::UnparsableExpression`] if the expression
    /// of a constraint does not parse.
    pub fn load(
        table: &Arc<PgTable>,
        oid: u32,
        version: ServerVersion,
        conn: &mut PgConnection,
    ) -> Result<Vec<Self>, CheckDefinitionError> {
        use crate::shared::schema::pg_catalog::pg_constraint;

        let rows = pg_constraint::table
            .filter(pg_constraint::conrelid.eq(oid))
            .filter(pg_constraint::contype.eq("c"))
            .select((
                pg_constraint::conname,
                sql::<Text>("pg_get_expr(conbin, conrelid)"),
                pg_constraint::convalidated,
                version.constraint_enforced(),
                pg_constraint::connoinherit,
            ))
            .load::<(String, String, bool, bool, bool)>(conn)?;

        let mut checks = Vec::with_capacity(rows.len());
        for (name, printed, validated, enforced, no_inherit) in rows {
            let expression = parse_printed_expression(&printed).map_err(|source| {
                CheckDefinitionError::UnparsableExpression {
                    schema: table.schema().to_owned(),
                    table: table.name().to_owned(),
                    constraint: name.clone(),
                    expression: printed,
                    source: Box::new(source),
                }
            })?;
            checks.push(Self {
                name,
                table: Arc::clone(table),
                expression,
                validated,
                enforced,
                no_inherit,
            });
        }
        Ok(checks)
    }

    /// Returns the metadata the database holds for the constraint, resolving
    /// the columns and calls the expression names.
    ///
    /// The calls the expression makes resolve against `functions` under
    /// `search_path`, the path in force where the expression was written.
    #[must_use]
    pub fn metadata(
        &self,
        table_metadata: &TableMetadata,
        functions: &FunctionsByName<PgFunction>,
        search_path: &[(&str, bool)],
    ) -> CheckMetadata<PgCheckConstraint> {
        let target =
            TargetName::new(self.table.name(), true).with_schema(self.table.schema(), true);
        let columns = columns_in_expression(
            &self.expression,
            self.table.catalog(),
            &target,
            table_metadata.column_arc_slice(),
            IdentifierCase::AsWritten,
            &PostgreSqlDialect {},
        )
        .expect("the check expression names only its table's columns");
        let calls = ExpressionCalls::resolve(
            &self.expression,
            functions,
            search_path,
            IdentifierCase::AsWritten,
        );
        CheckMetadata::new(Arc::clone(&self.table), columns, calls)
    }

    /// Returns the name the constraint is recorded under.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the table the constraint holds.
    #[must_use]
    pub fn table(&self) -> &PgTable {
        &self.table
    }

    /// Returns the expression the constraint enforces, as `PostgreSQL` prints
    /// it.
    #[must_use]
    pub fn expression(&self) -> &Expr {
        &self.expression
    }

    /// Returns whether the rows the table held when the check arrived have
    /// been checked against it.
    #[must_use]
    pub fn is_validated(&self) -> bool {
        self.validated
    }

    /// Returns whether rows are checked against the constraint at all.
    #[must_use]
    pub fn is_enforced(&self) -> bool {
        self.enforced
    }

    /// Returns whether the constraint stops where the table's inheritance
    /// ends.
    #[must_use]
    pub fn no_inherit(&self) -> bool {
        self.no_inherit
    }
}
