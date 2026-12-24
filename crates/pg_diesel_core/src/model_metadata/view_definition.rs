//! The relation kind a `pg_views` or `pg_matviews` row becomes.

use std::sync::Arc;

use sql_traits::structs::ViewCheckOption;
use sqlparser::{
    ast::{Action, Ident, Query},
    dialect::PostgreSqlDialect,
    parser::Parser,
};

use super::{PgExtensionGrant, PrintedDefinition};
use crate::{
    database::ParsedTexts,
    models::{PgMatview, PgView},
};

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
    /// The name of the extension the view is a member of.
    extension: Option<String>,
    /// The privileges each holder had once the extension was installed, empty
    /// for a view no extension owns.
    extension_grants: Vec<PgExtensionGrant>,
    /// The parsed defining query.
    definition: Arc<Query>,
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
    /// The name of the extension the view is a member of.
    pub extension: Option<String>,
    /// The privileges each holder had once the extension was installed, empty
    /// for a view no extension owns.
    pub extension_grants: Vec<PgExtensionGrant>,
    /// Each relation the definition reads that the path it was printed
    /// under makes visible, which `pg_get_viewdef` may name without its
    /// schema, as a `(name, schema)` pair.
    pub unqualified_sources: Vec<(String, Ident)>,
    /// The name of the reading session's temporary schema, which servers
    /// before `PostgreSQL` 15 print where `pg_temp` qualifies a relation.
    pub temporary_schema: Option<Arc<str>>,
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

/// Reads the single query `printed`, the definition of the view `name` of
/// `schema`, consists of, naming the schema of each relation it reads, unless
/// `queries` holds it.
fn parse_definition(
    schema: &str,
    name: &str,
    printed: PrintedDefinition,
    queries: &mut ParsedTexts<PrintedDefinition, Query>,
) -> Result<Arc<Query>, ViewDefinitionError> {
    queries
        .parsed(printed, |printed| {
            let mut query = Parser::new(&PostgreSqlDialect {})
                .try_with_sql(&printed.text)?
                .parse_query()?;
            printed.qualify(&mut *query);
            Ok(*query)
        })
        .map_err(|(_, source)| ViewDefinitionError::Unparsable {
            schema: schema.to_owned(),
            name: name.to_owned(),
            source,
        })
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
        Self::plain_from_row(view, facts, &mut ParsedTexts::default())
    }

    /// Reads a plain view as [`Self::plain`] does, parsing only a definition
    /// `queries` does not hold.
    ///
    /// # Errors
    ///
    /// Returns the errors [`Self::plain`] does.
    pub(crate) fn plain_from_row(
        view: PgView,
        facts: ViewFacts,
        queries: &mut ParsedTexts<PrintedDefinition, Query>,
    ) -> Result<Self, ViewDefinitionError> {
        let schema = required(view.schemaname, "pg_views", "schemaname")?;
        let name = required(view.viewname, "pg_views", "viewname")?;
        let printed = PrintedDefinition {
            text: required(view.definition, "pg_views", "definition")?,
            sources: facts.unqualified_sources,
            temporary_schema: facts.temporary_schema,
        };
        let definition = parse_definition(&schema, &name, printed, queries)?;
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
            extension: facts.extension,
            extension_grants: facts.extension_grants,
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
        Self::materialized_from_row(view, facts, &mut ParsedTexts::default())
    }

    /// Reads a materialized view as [`Self::materialized`] does, parsing only
    /// a definition `queries` does not hold.
    ///
    /// # Errors
    ///
    /// Returns the errors [`Self::materialized`] does.
    pub(crate) fn materialized_from_row(
        view: PgMatview,
        facts: ViewFacts,
        queries: &mut ParsedTexts<PrintedDefinition, Query>,
    ) -> Result<Self, ViewDefinitionError> {
        let schema = required(view.schemaname, "pg_matviews", "schemaname")?;
        let name = required(view.matviewname, "pg_matviews", "matviewname")?;
        let printed = PrintedDefinition {
            text: required(view.definition, "pg_matviews", "definition")?,
            sources: facts.unqualified_sources,
            temporary_schema: facts.temporary_schema,
        };
        let definition = parse_definition(&schema, &name, printed, queries)?;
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
            extension: facts.extension,
            extension_grants: facts.extension_grants,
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

    /// Returns the name of the extension the view is a member of, `None` when
    /// no extension owns it.
    #[must_use]
    pub fn extension_name(&self) -> Option<&str> {
        self.extension.as_deref()
    }

    /// Returns the privileges each holder had once the extension owning the
    /// view was installed, none for a view no extension owns.
    #[must_use]
    pub fn extension_grants(&self) -> &[PgExtensionGrant] {
        &self.extension_grants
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

#[cfg(test)]
mod tests {
    use super::*;

    /// The view `app.titles` printed as reading a bare `notes`, which
    /// `schema` holds.
    fn titles(schema: &str, queries: &mut ParsedTexts<PrintedDefinition, Query>) -> Arc<Query> {
        let view = PgView {
            schemaname: Some("app".to_owned()),
            viewname: Some("titles".to_owned()),
            viewowner: None,
            definition: Some("SELECT body FROM notes".to_owned()),
        };
        let facts = ViewFacts {
            unqualified_sources: vec![("notes".to_owned(), Ident::new(schema))],
            ..ViewFacts::default()
        };
        PgViewDefinition::plain_from_row(view, facts, queries)
            .expect("the definition parses")
            .definition
    }

    #[test]
    fn one_text_over_relations_of_other_schemas_parses_apart() {
        let mut queries = ParsedTexts::default();
        let first = titles("first", &mut queries);
        let second = titles("second", &mut queries);
        assert_eq!(first.to_string(), "SELECT body FROM first.notes");
        assert_eq!(second.to_string(), "SELECT body FROM second.notes");
        assert!(Arc::ptr_eq(&first, &titles("first", &mut queries)));
    }

    #[test]
    fn a_materialized_view_reads_its_definition_or_names_itself() {
        let snapshot = |definition: &str| PgMatview {
            schemaname: Some("app".to_owned()),
            matviewname: Some("snapshot".to_owned()),
            matviewowner: None,
            tablespace: None,
            hasindexes: None,
            ispopulated: None,
            definition: Some(definition.to_owned()),
        };
        let view = PgViewDefinition::materialized(
            snapshot("SELECT body FROM app.notes"),
            ViewFacts::default(),
        )
        .expect("the definition parses");
        assert!(view.is_materialized());
        assert_eq!(view.definition().to_string(), "SELECT body FROM app.notes");

        for unread in ["SELECT 'cut", "SELECT body FROM"] {
            let error = PgViewDefinition::materialized(snapshot(unread), ViewFacts::default())
                .expect_err("the definition is cut short");
            assert!(matches!(
                error,
                ViewDefinitionError::Unparsable { schema, name, .. }
                    if schema == "app" && name == "snapshot"
            ));
        }
    }
}
