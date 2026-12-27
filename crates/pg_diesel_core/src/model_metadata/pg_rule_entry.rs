//! The rule a `pg_rewrite` row becomes, with its definition parsed.
//!
//! A rule's condition and action live in `pg_rewrite` only as node trees,
//! which no catalog column spells as SQL. The engine's own rendering of the
//! rule, `pg_get_ruledef`, is a `CREATE RULE` statement, so it parses back
//! into the `CreateRule` the trait answers from. The statement renders
//! identifiers in canonical form, so an `ALSO` action comes back as a bare
//! `DO`, which reports `is_instead` as `false`, as `ALSO` asks.
//!
//! The rows are read under an empty `search_path`, so a definition names the
//! schema of every relation it reads or writes but the temporary ones, which
//! the rule's `pg_depend` rows place.

use std::sync::Arc;

use diesel::{
    BoolExpressionMethods, ExpressionMethods, JoinOnDsl, PgConnection, QueryDsl, RunQueryDsl,
    sql_types::{Array, Text},
};
use sqlparser::{
    ast::{CreateRule, CreateRuleAction, CreateRuleDoKind, CreateRuleEvent, Expr, Statement},
    dialect::PostgreSqlDialect,
    parser::Parser,
};

use crate::cached_sql::{cached_sql, namespace_name, visible_source_names, visible_source_schemas};
use crate::{
    database::{ParsedTexts, RelationFilter},
    model_metadata::{PrintedDefinition, TargetRelation, visible_sources},
    schema::pg_catalog::{pg_namespace::pg_namespace, pg_rewrite::pg_rewrite},
    shared::schema::pg_catalog::pg_class,
};

/// The catalog facts a rule row loads, the definition rendered by
/// `pg_get_ruledef`.
#[derive(Debug, diesel::Queryable)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct RuleRow {
    /// The OID of the rule.
    oid: u32,
    /// The stored name of the rule.
    rulename: String,
    /// The stored name of the relation the rule is defined on.
    relname: String,
    /// The stored name of the schema the relation lives in.
    nspname: String,
    /// The kind of the relation the rule is defined on.
    relkind: String,
    /// The rule's definition, rendered by `pg_get_ruledef`.
    definition: String,
    /// The relations the definition names that the path it was printed
    /// under makes visible.
    source_names: Vec<String>,
    /// The schema of each relation in `source_names`, as `quote_ident`
    /// prints it.
    source_schemas: Vec<String>,
}

impl RuleRow {
    /// Returns the schema and the name of the relation the rule is on.
    pub(crate) fn relation(&self) -> (&str, &str) {
        (&self.nspname, &self.relname)
    }
}

/// The `pg_depend` rows of the `pg_rewrite` row.
macro_rules! rule_dependencies {
    () => {
        "dependency.classid = 'pg_catalog.pg_rewrite'::regclass \
         AND dependency.objid = pg_rewrite.oid"
    };
}

/// What stopped a rule definition from parsing back into a `CreateRule`.
#[derive(Debug, thiserror::Error)]
pub enum RuleDefinitionError {
    /// `sqlparser` could not read the definition the catalog rendered.
    #[error("the definition of the rule {name} does not parse: {source}")]
    Unparsable {
        /// The name of the rule.
        name: String,
        /// The parse error.
        source: sqlparser::parser::ParserError,
    },
    /// The definition is not one `CREATE RULE` statement.
    #[error("the definition of the rule {name} is not one CREATE RULE statement")]
    UnexpectedShape {
        /// The name of the rule.
        name: String,
    },
}

/// A rewrite rule read from `pg_rewrite`, beside the parsed definition.
#[derive(Debug, Clone, PartialEq)]
pub struct PgRuleEntry {
    /// The OID of the rule.
    oid: u32,
    /// The stored name of the rule, in exact case.
    name: String,
    /// The relation the rule is defined on.
    target: TargetRelation,
    /// The parsed definition the trait answers from.
    rule: Arc<CreateRule>,
}

impl PgRuleEntry {
    /// Returns the OID of the rule.
    #[must_use]
    pub(crate) fn oid(&self) -> u32 {
        self.oid
    }

    /// Returns the name of the rule.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the relation the rule is defined on.
    #[must_use]
    pub fn target(&self) -> &TargetRelation {
        &self.target
    }

    /// Returns the command the rule fires on.
    #[must_use]
    pub fn event(&self) -> CreateRuleEvent {
        self.rule.event
    }

    /// Returns whether the action replaces the original command.
    #[must_use]
    pub fn is_instead(&self) -> bool {
        matches!(self.rule.do_kind, Some(CreateRuleDoKind::Instead))
    }

    /// Returns the `WHERE` condition the rule fires under, if it has one.
    #[must_use]
    pub fn condition(&self) -> Option<&Expr> {
        self.rule.condition.as_ref()
    }

    /// Returns the action the rule performs.
    #[must_use]
    pub fn action(&self) -> &CreateRuleAction {
        &self.rule.action
    }

    /// Loads the rule rows of the relations the schemas `schemas` hold.
    ///
    /// A view's `_RETURN` rule is how the view stores its query and is not a
    /// rule a statement wrote, so it is left out.
    ///
    /// # Errors
    ///
    /// Returns a `diesel::result::Error` if the query fails.
    pub fn load_rows(
        schemas: &[String],
        conn: &mut PgConnection,
    ) -> Result<Vec<RuleRow>, diesel::result::Error> {
        Self::load_filtered(schemas, RelationFilter::Every, conn)
    }

    /// Loads relation rules, for the relations `filter` names.
    pub(crate) fn load_filtered(
        schemas: &[String],
        filter: RelationFilter<'_>,
        conn: &mut PgConnection,
    ) -> Result<Vec<RuleRow>, diesel::result::Error> {
        let schema = || cached_sql::<Text>(namespace_name!("pg_namespace"));
        let query = pg_rewrite::table
            .inner_join(pg_class::table.on(pg_rewrite::ev_class.eq(pg_class::oid)))
            .inner_join(pg_namespace::table.on(pg_class::relnamespace.eq(pg_namespace::oid)))
            .filter(pg_rewrite::rulename.ne("_RETURN"))
            .filter(pg_class::relkind.eq_any(&["r", "v", "f", "p"]))
            .filter(schema().eq_any(schemas))
            .select((
                pg_rewrite::oid,
                pg_rewrite::rulename,
                pg_class::relname,
                schema(),
                pg_class::relkind,
                cached_sql::<Text>("pg_get_ruledef(pg_rewrite.oid)"),
                cached_sql::<Array<Text>>(visible_source_names!(rule_dependencies!())),
                cached_sql::<Array<Text>>(visible_source_schemas!(rule_dependencies!())),
            ));
        match filter {
            RelationFilter::Tables(oids) => query
                .filter(pg_class::relkind.eq("v").or(pg_class::oid.eq_any(oids)))
                .load(conn),
            RelationFilter::Only(oids) => query.filter(pg_class::oid.eq_any(oids)).load(conn),
            RelationFilter::Every => query.load(conn),
        }
    }

    /// Reads one rule row into an entry, parsing the definition it carries,
    /// printed by a session whose temporary schema servers before
    /// `PostgreSQL` 15 print as `temporary_schema`.
    ///
    /// # Errors
    ///
    /// Returns [`RuleDefinitionError::Unparsable`] when `sqlparser` cannot
    /// read the definition, and [`RuleDefinitionError::UnexpectedShape`]
    /// when it is not one `CREATE RULE` statement.
    pub fn new(row: RuleRow, temporary_schema: Option<&str>) -> Result<Self, RuleDefinitionError> {
        Self::from_row(
            row,
            temporary_schema.map(Arc::from),
            &mut ParsedTexts::default(),
        )
    }

    /// Reads one rule row as [`Self::new`] does, parsing only a definition
    /// `rules` does not hold.
    ///
    /// # Errors
    ///
    /// Returns the errors [`Self::new`] does.
    pub(crate) fn from_row(
        row: RuleRow,
        temporary_schema: Option<Arc<str>>,
        rules: &mut ParsedTexts<PrintedDefinition, CreateRule>,
    ) -> Result<Self, RuleDefinitionError> {
        let printed = PrintedDefinition {
            text: row.definition,
            sources: visible_sources(row.source_names, &row.source_schemas),
            temporary_schema,
        };
        let rule =
            rules.parsed_or_error(printed, |printed| {
                let mut statements = Parser::parse_sql(&PostgreSqlDialect {}, &printed.text)
                    .map_err(|source| RuleDefinitionError::Unparsable {
                        name: row.rulename.clone(),
                        source,
                    })?;
                match statements.pop() {
                    Some(Statement::CreateRule(mut rule)) if statements.is_empty() => {
                        printed.qualify(&mut rule);
                        Ok(rule)
                    }
                    _ => Err(RuleDefinitionError::UnexpectedShape {
                        name: row.rulename.clone(),
                    }),
                }
            })?;
        Ok(Self {
            oid: row.oid,
            name: row.rulename,
            target: TargetRelation::new(row.nspname, row.relname, &row.relkind),
            rule,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(definition: &str) -> RuleRow {
        RuleRow {
            oid: 1,
            rulename: "rule".to_string(),
            relname: "relation".to_string(),
            nspname: "app".to_string(),
            relkind: "v".to_string(),
            definition: definition.to_string(),
            source_names: Vec::new(),
            source_schemas: Vec::new(),
        }
    }

    #[test]
    fn a_definition_the_parser_refuses_is_reported_with_the_complaint() {
        let error =
            PgRuleEntry::new(row("not a statement"), None).expect_err("the text does not parse");
        assert!(matches!(error, RuleDefinitionError::Unparsable { .. }));
    }

    #[test]
    fn a_statement_that_is_no_rule_is_reported_as_the_wrong_shape() {
        let error = PgRuleEntry::new(row("SELECT 1"), None).expect_err("the statement is no rule");
        assert!(matches!(error, RuleDefinitionError::UnexpectedShape { .. }));
    }

    #[test]
    fn the_target_keeps_the_stored_names_quoted() {
        use sql_traits::traits::RuleLike;

        let row = RuleRow {
            relname: "Notes".to_string(),
            ..row("CREATE RULE keep AS ON DELETE TO app.\"Notes\" DO INSTEAD NOTHING")
        };
        let entry = PgRuleEntry::new(row, None).expect("the definition parses back");
        let target = RuleLike::target_relation_name(&entry);
        assert_eq!((target.schema(), target.name()), (Some("app"), "Notes"),);
        assert!(target.name_is_quoted() && target.schema_is_quoted());
    }
}
