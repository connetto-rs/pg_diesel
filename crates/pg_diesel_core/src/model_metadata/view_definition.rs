//! The relation kind a `pg_views` or `pg_matviews` row becomes.

use core::ops::ControlFlow;
use std::sync::Arc;

use sql_traits::structs::ViewCheckOption;
use sqlparser::{
    ast::{Action, Ident, ObjectNamePart, Query, TableFactor, VisitMut, VisitorMut},
    dialect::PostgreSqlDialect,
    parser::Parser,
};

use crate::models::{PgMatview, PgView};

/// A view with the [`Query`] its `pg_get_viewdef` text parses into.
///
/// One struct stands for both kinds; the collection a view is added to, not its
/// type, keeps plain and materialized apart.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PgViewDefinition {
    /// The schema the view lives in.
    schema: String,
    /// The name of the view.
    name: String,
    /// The role owning the view.
    owner: Option<String>,
    /// Whether the view holds a stored snapshot of its definition's output.
    materialized: bool,
    /// Whether the view is a security barrier, from its `pg_class.reloptions`.
    security_barrier: bool,
    /// Whether the view runs with the rights of its reader, from its
    /// `pg_class.reloptions`.
    security_invoker: bool,
    /// The check option of the view, from its `pg_class.reloptions`, which a
    /// materialized view never carries.
    check_option: Option<ViewCheckOption>,
    /// The relation-level privileges the owner's own `pg_class.relacl`
    /// entry holds.
    owner_privileges: Vec<Action>,
    /// The `COMMENT ON` text documenting the view.
    description: Option<String>,
    /// The parsed defining query, boxed to keep the struct small.
    definition: Box<Query>,
}

/// What `pg_class` and `pg_description` record about a view beyond its
/// definition.
#[derive(Debug, Clone, Default)]
pub struct ViewFacts {
    /// The relation options `pg_class.reloptions` records, each as
    /// `PostgreSQL` stores the `name=value` pair.
    pub options: Vec<String>,
    /// The relation-level privileges the owner's own `pg_class.relacl`
    /// entry holds, every one of them while the ACL is left implicit.
    pub owner_privileges: Vec<Action>,
    /// The `COMMENT ON` text documenting the view.
    pub description: Option<String>,
    /// Each relation the definition reads that the path it was printed
    /// under makes visible, which `pg_get_viewdef` may name without its
    /// schema, as a `(name, schema)` pair.
    pub unqualified_sources: Vec<(String, Ident)>,
    /// The name of the reading session's temporary schema, which servers
    /// before `PostgreSQL` 15 print where `pg_temp` qualifies a relation.
    pub temporary_schema: Option<Arc<str>>,
}

/// Names each relation a definition reads with its schema, spelt as every
/// other read of the catalog spells it.
///
/// `pg_get_viewdef` writes the schema of a relation unless the relation is
/// visible on the path and no `WITH` in scope binds its name, so a bare name
/// a `WITH` in scope binds is that `WITH` and every other bare name is the
/// visible relation of that name.
struct SourceQualifier<'facts> {
    /// The visible relations, as `(name, schema)` pairs.
    sources: &'facts [(String, Ident)],
    /// The name the server printed for the session's temporary schema.
    temporary_schema: Option<&'facts str>,
    /// The names each enclosing `WITH` binds, innermost last.
    common_tables: Vec<Vec<String>>,
}

impl VisitorMut for SourceQualifier<'_> {
    type Break = core::convert::Infallible;

    fn pre_visit_query(&mut self, query: &mut Query) -> ControlFlow<Self::Break> {
        self.common_tables
            .push(query.with.as_ref().map_or_else(Vec::new, |with| {
                with.cte_tables
                    .iter()
                    .map(|table| table.alias.name.value.clone())
                    .collect()
            }));
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, _query: &mut Query) -> ControlFlow<Self::Break> {
        self.common_tables.pop();
        ControlFlow::Continue(())
    }

    fn pre_visit_table_factor(
        &mut self,
        table_factor: &mut TableFactor,
    ) -> ControlFlow<Self::Break> {
        let TableFactor::Table {
            name, args: None, ..
        } = table_factor
        else {
            return ControlFlow::Continue(());
        };
        let relation = match name.0.as_mut_slice() {
            [ObjectNamePart::Identifier(relation)] => relation,
            [
                ObjectNamePart::Identifier(schema),
                ObjectNamePart::Identifier(_),
            ] => {
                if self.temporary_schema == Some(schema.value.as_str()) {
                    "pg_temp".clone_into(&mut schema.value);
                }
                return ControlFlow::Continue(());
            }
            _ => return ControlFlow::Continue(()),
        };
        if self
            .common_tables
            .iter()
            .flatten()
            .any(|common_table| *common_table == relation.value)
        {
            return ControlFlow::Continue(());
        }
        if let Some((_, schema)) = self
            .sources
            .iter()
            .find(|(source, _)| *source == relation.value)
        {
            name.0.insert(0, ObjectNamePart::Identifier(schema.clone()));
        }
        ControlFlow::Continue(())
    }
}

/// What stopped a catalog row from becoming a [`PgViewDefinition`].
#[derive(Debug, thiserror::Error)]
pub enum ViewDefinitionError {
    /// The row left one of the columns the view is identified by empty.
    #[error("the {column} column of a {catalog} row is empty")]
    MissingColumn {
        /// The catalog view the row came from.
        catalog: &'static str,
        /// The column that carried no value.
        column: &'static str,
    },
    /// `sqlparser` could not read the definition the catalog reconstructed.
    #[error("the definition of the view {schema}.{name} does not parse: {source}")]
    Unparsable {
        /// The schema of the view whose definition failed to parse.
        schema: String,
        /// The name of the view whose definition failed to parse.
        name: String,
        /// The failure `sqlparser` reported.
        #[source]
        source: sqlparser::parser::ParserError,
    },
}

/// Reads the single query a view definition consists of, naming the schema
/// of each relation it reads as [`SourceQualifier`] does with `facts`.
fn parse_definition(
    schema: &str,
    name: &str,
    definition: &str,
    facts: &ViewFacts,
) -> Result<Box<Query>, ViewDefinitionError> {
    let mut query = Parser::new(&PostgreSqlDialect {})
        .try_with_sql(definition)
        .and_then(|mut parser| parser.parse_query())
        .map_err(|source| ViewDefinitionError::Unparsable {
            schema: schema.to_owned(),
            name: name.to_owned(),
            source,
        })?;
    if !facts.unqualified_sources.is_empty() || facts.temporary_schema.is_some() {
        let ControlFlow::Continue(()) = query.visit(&mut SourceQualifier {
            sources: &facts.unqualified_sources,
            temporary_schema: facts.temporary_schema.as_deref(),
            common_tables: Vec::new(),
        });
    }
    Ok(query)
}

/// Returns `value`, or reports the column of `catalog` that carried nothing.
fn required(
    value: Option<String>,
    catalog: &'static str,
    column: &'static str,
) -> Result<String, ViewDefinitionError> {
    value.ok_or(ViewDefinitionError::MissingColumn { catalog, column })
}

/// Returns whether `options` sets the relation option `name`, a bare name or
/// a `true` or `on` value counting as set.
fn relation_option_is_set(options: &[String], name: &str) -> bool {
    options.iter().any(|entry| match entry.split_once('=') {
        Some((option, value)) => {
            option == name
                && (value.eq_ignore_ascii_case("true") || value.eq_ignore_ascii_case("on"))
        }
        None => entry == name,
    })
}

/// Returns the check option `options` records, whose value `PostgreSQL`
/// matches in any case.
fn recorded_check_option(options: &[String]) -> Option<ViewCheckOption> {
    options.iter().find_map(|entry| {
        let value = entry.strip_prefix("check_option=")?;
        if value.eq_ignore_ascii_case("local") {
            Some(ViewCheckOption::Local)
        } else if value.eq_ignore_ascii_case("cascaded") {
            Some(ViewCheckOption::Cascaded)
        } else {
            None
        }
    })
}

impl PgViewDefinition {
    /// Reads a plain view from a `pg_catalog.pg_views` row, of which
    /// `pg_class` records `facts`.
    ///
    /// # Errors
    ///
    /// * [`ViewDefinitionError::MissingColumn`] when the row identifies no
    ///   schema, name or definition.
    /// * [`ViewDefinitionError::Unparsable`] when `sqlparser` refuses the
    ///   definition the catalog reconstructed.
    pub fn plain(view: PgView, facts: ViewFacts) -> Result<Self, ViewDefinitionError> {
        let schema = required(view.schemaname, "pg_views", "schemaname")?;
        let name = required(view.viewname, "pg_views", "viewname")?;
        let definition = required(view.definition, "pg_views", "definition")?;
        let definition = parse_definition(&schema, &name, &definition, &facts)?;
        Ok(Self {
            schema,
            name,
            owner: view.viewowner,
            materialized: false,
            security_barrier: relation_option_is_set(&facts.options, "security_barrier"),
            security_invoker: relation_option_is_set(&facts.options, "security_invoker"),
            check_option: recorded_check_option(&facts.options),
            owner_privileges: facts.owner_privileges,
            description: facts.description,
            definition,
        })
    }

    /// Reads a materialized view from a `pg_catalog.pg_matviews` row, of
    /// which `pg_class` records `facts`.
    ///
    /// # Errors
    ///
    /// * [`ViewDefinitionError::MissingColumn`] when the row identifies no
    ///   schema, name or definition.
    /// * [`ViewDefinitionError::Unparsable`] when `sqlparser` refuses the
    ///   definition the catalog reconstructed.
    pub fn materialized(view: PgMatview, facts: ViewFacts) -> Result<Self, ViewDefinitionError> {
        let schema = required(view.schemaname, "pg_matviews", "schemaname")?;
        let name = required(view.matviewname, "pg_matviews", "matviewname")?;
        let definition = required(view.definition, "pg_matviews", "definition")?;
        let definition = parse_definition(&schema, &name, &definition, &facts)?;
        Ok(Self {
            schema,
            name,
            owner: view.matviewowner,
            materialized: true,
            security_barrier: relation_option_is_set(&facts.options, "security_barrier"),
            security_invoker: relation_option_is_set(&facts.options, "security_invoker"),
            check_option: None,
            owner_privileges: facts.owner_privileges,
            description: facts.description,
            definition,
        })
    }

    /// Returns the schema the view lives in.
    #[must_use]
    pub fn schema(&self) -> &str {
        &self.schema
    }

    /// Returns the name of the view.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the role owning the view.
    #[must_use]
    pub fn owner(&self) -> Option<&str> {
        self.owner.as_deref()
    }

    /// Returns the relation-level privileges the owner's own entry holds.
    #[must_use]
    pub fn owner_privileges(&self) -> &[Action] {
        &self.owner_privileges
    }

    /// Returns the `COMMENT ON` text documenting the view, `None` when none
    /// does.
    #[must_use]
    pub fn description(&self) -> Option<&str> {
        self.description.as_deref()
    }

    /// Returns whether the view holds a stored snapshot.
    #[must_use]
    pub fn is_materialized(&self) -> bool {
        self.materialized
    }

    /// Returns whether the view is a security barrier.
    #[must_use]
    pub fn is_security_barrier(&self) -> bool {
        self.security_barrier
    }

    /// Returns whether the view runs with the rights of its reader.
    #[must_use]
    pub fn is_security_invoker(&self) -> bool {
        self.security_invoker
    }

    /// Returns the check option writes through the view are held to.
    #[must_use]
    pub fn check_option(&self) -> Option<ViewCheckOption> {
        self.check_option
    }

    /// Returns the query defining the view.
    #[must_use]
    pub fn definition(&self) -> &Query {
        &self.definition
    }
}
