//! Submodule providing [`PgCheckConstraint`], the check constraint a table holds.

use std::{collections::HashMap, sync::Arc};

use diesel::{ExpressionMethods, PgConnection, QueryDsl, RunQueryDsl, sql_types::Text};
use sql_traits::{
    structs::{
        IdentifierCase, TargetName,
        metadata::{CheckMetadata, ExpressionCalls, FunctionsByName},
    },
    utils::columns_in_expression,
};
use sqlparser::{ast::Expr, dialect::PostgreSqlDialect, parser::ParserError};

use crate::cached_sql::cached_sql;
use crate::{
    database::{ParsedTexts, ServerVersion},
    model_metadata::{PgFunction, PgTable, TableMetadata, parse_printed_expression},
};

/// What stopped a `pg_constraint` row from becoming a [`PgCheckConstraint`].
#[derive(Debug, thiserror::Error)]
pub enum CheckDefinitionError {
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

/// A `pg_constraint` row of a check constraint, with the expression
/// `pg_get_expr` prints for its `conbin`.
#[derive(Debug)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub(crate) struct CheckRow {
    /// The name the constraint is recorded under.
    name: String,
    /// The expression as `PostgreSQL` prints it.
    printed: String,
    /// Whether the rows the table held when the check arrived have been
    /// checked against it.
    validated: bool,
    /// Whether rows are checked against the constraint at all.
    enforced: bool,
    /// Whether the constraint stops where the table's inheritance ends.
    no_inherit: bool,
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
    expression: Arc<Expr>,
    /// Whether the rows the table held when the check arrived have been
    /// checked against it.
    validated: bool,
    /// Whether rows are checked against the constraint at all.
    enforced: bool,
    /// Whether the constraint stops where the table's inheritance ends.
    no_inherit: bool,
}

/// A check constraint's table OID, name, the expression `pg_get_expr`
/// prints, and whether it is validated, enforced and `NO INHERIT`.
pub(crate) type CheckSourceRow = (u32, String, String, bool, bool, bool);

impl PgCheckConstraint {
    /// Fetches check constraint rows ordered by table, each table's in
    /// creation order.
    pub(crate) fn fetch_rows(
        table_oids: &[u32],
        version: ServerVersion,
        conn: &mut PgConnection,
    ) -> Result<Vec<CheckSourceRow>, diesel::result::Error> {
        use crate::shared::schema::pg_catalog::pg_constraint;

        pg_constraint::table
            .filter(pg_constraint::conrelid.eq_any(table_oids))
            .filter(pg_constraint::contype.eq("c"))
            .order_by((pg_constraint::conrelid, pg_constraint::oid))
            .select((
                pg_constraint::conrelid,
                pg_constraint::conname,
                cached_sql::<Text>("pg_get_expr(conbin, conrelid)"),
                pg_constraint::convalidated,
                version.constraint_enforced(),
                pg_constraint::connoinherit,
            ))
            .load::<CheckSourceRow>(conn)
    }

    /// Groups check constraint rows by table OID.
    pub(crate) fn group_rows(rows: Vec<CheckSourceRow>) -> HashMap<u32, Vec<CheckRow>> {
        let mut checks: HashMap<u32, Vec<CheckRow>> = HashMap::new();
        for (table, name, printed, validated, enforced, no_inherit) in rows {
            checks.entry(table).or_default().push(CheckRow {
                name,
                printed,
                validated,
                enforced,
                no_inherit,
            });
        }
        checks
    }

    /// Reads the check constraints `rows` of `table`, parsing only the
    /// expressions `expressions` does not hold.
    ///
    /// # Errors
    ///
    /// Returns [`CheckDefinitionError::UnparsableExpression`] if the
    /// expression of a constraint does not parse.
    pub(crate) fn from_rows(
        table: &Arc<PgTable>,
        rows: Vec<CheckRow>,
        expressions: &mut ParsedTexts<String, Expr>,
    ) -> Result<Vec<Self>, CheckDefinitionError> {
        let mut checks = Vec::with_capacity(rows.len());
        for CheckRow {
            name,
            printed,
            validated,
            enforced,
            no_inherit,
        } in rows
        {
            let expression = expressions
                .parsed(printed, |printed| parse_printed_expression(printed))
                .map_err(
                    |(expression, source)| CheckDefinitionError::UnparsableExpression {
                        schema: table.schema().to_owned(),
                        table: table.name().to_owned(),
                        constraint: name.clone(),
                        expression,
                        source: Box::new(source),
                    },
                )?;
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
            self.expression(),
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{Table, TableFacts};

    #[test]
    fn an_unparsable_check_names_its_table_and_constraint() {
        let table = PgTable::new(
            Table {
                table_catalog: "db".to_owned(),
                table_schema: "app".to_owned(),
                table_name: "goods".to_owned(),
                table_type: "BASE TABLE".to_owned(),
                self_referencing_column_name: None,
                reference_generation: None,
                user_defined_type_catalog: None,
                user_defined_type_schema: None,
                user_defined_type_name: None,
                is_insertable_into: "YES".to_owned(),
                is_typed: "NO".to_owned(),
                commit_action: None,
            },
            &TableFacts {
                row_security: false,
                forced_row_security: false,
                replica_identity: "d".to_owned(),
                owner: 1,
                is_partition: false,
                unlogged: false,
                reloptions: Vec::new(),
                toast_reloptions: Vec::new(),
                partition_bound: None,
                server_name: None,
                server_options: Vec::new(),
                acl_is_null: true,
                partition_strategy: None,
            },
        )
        .expect("a table without partitions is accepted");
        let error = PgCheckConstraint::from_rows(
            &Arc::new(table),
            vec![CheckRow {
                name: "positive".to_owned(),
                printed: "(price >".to_owned(),
                validated: true,
                enforced: true,
                no_inherit: false,
            }],
            &mut ParsedTexts::default(),
        )
        .expect_err("the expression is cut short");
        assert!(error.to_string().starts_with(
            "the expression `(price >` of check constraint positive of table app.goods does not parse: "
        ));
    }
}
