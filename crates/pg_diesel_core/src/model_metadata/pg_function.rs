//! Submodule providing [`PgFunction`], the function a `PgDieselDatabase` holds.

use std::{borrow::Cow, sync::Arc};

use sqlparser::{
    ast::{
        ArgMode, CreateFunctionBody, Expr, FunctionDefinitionSetParam, FunctionSetValue, Ident,
        ObjectName, ObjectNamePart, Statement, Value,
    },
    dialect::PostgreSqlDialect,
    parser::Parser,
};

use super::{PrintedDefinition, printed_identifier::printed_identifier};
use crate::models::PgProc;

/// A body `PostgreSQL` bound at creation, read from the `CREATE FUNCTION`
/// statement `pg_get_functiondef` prints for it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum BoundBody {
    /// The expression of a `RETURN` body.
    Return(Box<Expr>),
    /// The statements of a `BEGIN ATOMIC` block.
    Atomic(Vec<Statement>),
    /// A definition the parser reads no bound body from.
    Unread {
        /// The definition as printed.
        definition: String,
        /// Why no bound body was read from it.
        error: BoundBodyError,
    },
}

/// Why no bound body was read from a printed definition.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, thiserror::Error)]
pub(crate) enum BoundBodyError {
    /// `sqlparser` could not read the definition, with its complaint.
    #[error("{0}")]
    Unparsable(String),
    /// The definition is no single `CREATE FUNCTION` statement.
    #[error("the definition is not one CREATE FUNCTION statement")]
    NotOneFunction,
    /// The function's body is written as a string.
    #[error("the definition holds no body bound at creation")]
    NoBoundBody,
}

impl BoundBody {
    /// Reads the bound body of the `CREATE FUNCTION` statement `printed`
    /// holds, naming the schema of each relation it reads or writes.
    pub(crate) fn read(printed: &PrintedDefinition) -> Self {
        let unread = |error| Self::Unread {
            definition: printed.text.clone(),
            error,
        };
        let statements = match Parser::parse_sql(&PostgreSqlDialect {}, &printed.text) {
            Ok(statements) => statements,
            Err(error) => return unread(BoundBodyError::Unparsable(error.to_string())),
        };
        let Ok([Statement::CreateFunction(create)]) = <[Statement; 1]>::try_from(statements) else {
            return unread(BoundBodyError::NotOneFunction);
        };
        match create.function_body {
            Some(CreateFunctionBody::Return(mut expression)) => {
                printed.qualify(&mut expression);
                Self::Return(Box::new(expression))
            }
            Some(CreateFunctionBody::BeginAtomic(block)) => {
                let mut statements = block.statements;
                printed.qualify(&mut statements);
                Self::Atomic(statements)
            }
            _ => unread(BoundBodyError::NoBoundBody),
        }
    }
}

/// A `pg_proc` row paired with the schema, language and `SET` clauses it
/// records only as OIDs or raw text.
///
/// `FunctionLike` asks for all three without handing over a database.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PgFunction {
    /// The `pg_catalog.pg_proc` row describing the function.
    model: PgProc,
    /// The schema the function lives in, from `pg_namespace`.
    schema: String,
    /// The language the function is written in, from `pg_language`.
    language: Option<String>,
    /// The `SET` clauses attached to the function, from `proconfig`.
    configuration: Vec<FunctionDefinitionSetParam>,
    /// The body `PostgreSQL` bound at creation, a `RETURN` expression or a
    /// `BEGIN ATOMIC` block.
    bound_body: Option<Arc<BoundBody>>,
    /// The defaults of the trailing input arguments, from `proargdefaults`.
    argument_defaults: Option<Arc<Vec<Expr>>>,
}

/// The settings `PostgreSQL` flags `GUC_LIST_QUOTE`, whose `proconfig` value
/// lists entries each quoted like an identifier.
const LIST_QUOTED_SETTINGS: [&str; 5] = [
    "search_path",
    "temp_tablespaces",
    "session_preload_libraries",
    "shared_preload_libraries",
    "local_preload_libraries",
];

/// Reads one `name=value` `proconfig` entry the way `pg_get_functiondef`
/// prints it back.
///
/// A list-quoted setting such as `search_path` holds identifier-quoted
/// entries, each unquoted to the name the catalog stored. Every other
/// setting holds its value verbatim, read as one string literal so that
/// `64MB` keeps its case.
fn configuration_parameter(entry: &str) -> Option<FunctionDefinitionSetParam> {
    let (name, value) = entry.split_once('=')?;
    let name = name.trim();
    let values = if LIST_QUOTED_SETTINGS
        .iter()
        .any(|listed| listed.eq_ignore_ascii_case(name))
    {
        value
            .split(',')
            .map(|part| Expr::Identifier(printed_identifier(part.trim())))
            .collect::<Vec<Expr>>()
    } else {
        vec![Expr::Value(
            Value::SingleQuotedString(value.to_owned()).with_empty_span(),
        )]
    };
    Some(FunctionDefinitionSetParam {
        name: ObjectName(vec![ObjectNamePart::Identifier(Ident::new(name))]),
        value: FunctionSetValue::Values(values),
    })
}

impl PgFunction {
    /// Pairs a `pg_proc` row with the names its OIDs point at.
    #[must_use]
    pub fn new(model: PgProc, schema: String, language: Option<String>) -> Self {
        let configuration = model
            .proconfig
            .iter()
            .flatten()
            .filter_map(|entry| configuration_parameter(entry))
            .collect();
        Self {
            model,
            schema,
            language,
            configuration,
            bound_body: None,
            argument_defaults: None,
        }
    }

    /// Attaches the defaults of the trailing input arguments, as
    /// `pg_get_expr` prints `proargdefaults`.
    #[must_use]
    pub fn with_argument_defaults(self, defaults: Vec<Expr>) -> Self {
        self.with_shared_argument_defaults(Arc::new(defaults))
    }

    /// Attaches the defaults [`Self::with_argument_defaults`] does, held
    /// once by every read that shares them.
    #[must_use]
    pub(crate) fn with_shared_argument_defaults(mut self, defaults: Arc<Vec<Expr>>) -> Self {
        self.argument_defaults = Some(defaults);
        self
    }

    /// Returns the defaults of the trailing input arguments, one per
    /// argument `pronargdefaults` counts.
    #[must_use]
    pub(crate) fn trailing_argument_defaults(&self) -> &[Expr] {
        self.argument_defaults
            .as_ref()
            .map_or(&[], |defaults| defaults.as_slice())
    }

    /// Attaches the definition `pg_get_functiondef` prints for a body
    /// `PostgreSQL` bound at creation, naming the schema of every relation.
    #[must_use]
    pub fn with_bound_definition(self, definition: String) -> Self {
        self.with_bound_body(Arc::new(BoundBody::read(&PrintedDefinition {
            text: definition,
            sources: Vec::new(),
            temporary_schema: None,
        })))
    }

    /// Attaches the body `PostgreSQL` bound at creation.
    #[must_use]
    pub(crate) fn with_bound_body(mut self, body: Arc<BoundBody>) -> Self {
        self.bound_body = Some(body);
        self
    }

    /// Returns the body `PostgreSQL` bound at creation, if it bound one.
    #[must_use]
    pub(crate) fn bound_body(&self) -> Option<&BoundBody> {
        self.bound_body.as_deref()
    }

    /// Returns the `pg_catalog.pg_proc` row describing the function.
    #[must_use]
    pub fn model(&self) -> &PgProc {
        &self.model
    }

    /// Returns the schema the function lives in.
    #[must_use]
    pub fn schema(&self) -> &str {
        &self.schema
    }

    /// Returns the language the function is written in.
    #[must_use]
    pub fn language(&self) -> Option<&str> {
        self.language.as_deref()
    }

    /// Returns the configuration settings stored on the function.
    #[must_use]
    pub fn configuration(&self) -> &[FunctionDefinitionSetParam] {
        &self.configuration
    }

    /// Returns the OID the catalog records the function under.
    #[must_use]
    pub fn oid(&self) -> u32 {
        self.model.oid
    }

    /// Returns the mode of each argument, in declaration order, `OUT`
    /// included.
    ///
    /// `proargmodes` stores one code per argument and per `RETURNS TABLE`
    /// column, and is `NULL` for a function every argument of which is `IN`,
    /// whose arguments `proargtypes` alone lists.
    pub fn argument_modes(&self) -> impl Iterator<Item = ArgMode> {
        let modes = self.model.proargmodes.as_deref().unwrap_or_default();
        let declared = self.model.proargtypes.len();
        modes
            .iter()
            .filter(|mode| *mode != RETURNED_COLUMN_MODE)
            .map(|mode| argument_mode(mode))
            .chain((modes.len()..declared).map(|_| ArgMode::In))
    }

    /// Returns the `proargnames` entry of each argument, in declaration
    /// order, `OUT` included, or `None` when no argument has a name.
    ///
    /// An unnamed argument holds an empty string.
    pub(crate) fn argument_name_entries(&self) -> Option<impl Iterator<Item = &str>> {
        let modes = self.model.proargmodes.as_deref().unwrap_or_default();
        let names = self.model.proargnames.as_deref()?;
        Some(
            names
                .iter()
                .enumerate()
                .filter(move |(position, _)| {
                    modes.get(*position).map(String::as_str) != Some(RETURNED_COLUMN_MODE)
                })
                .map(|(_, name)| name.as_str()),
        )
    }

    /// Returns the schemas the function's `search_path` setting names, in
    /// order, or `None` when the function sets no `search_path` of its own
    /// and its body runs under the caller's path.
    ///
    /// Each schema is the name the catalog stored, unquoted from the server's
    /// quoting, with whether the server stored it quoted, which includes the
    /// one zero-length entry a `SET search_path = ''` records.
    #[must_use]
    pub fn own_search_path(&self) -> Option<Vec<(Cow<'_, str>, bool)>> {
        let parameter = self
            .configuration()
            .iter()
            .rev()
            .find(|parameter| is_search_path_parameter(&parameter.name))?;
        let FunctionSetValue::Values(values) = &parameter.value else {
            return None;
        };

        Some(
            values
                .iter()
                .filter_map(|value| match value {
                    Expr::Identifier(ident) => Some((
                        Cow::Borrowed(ident.value.as_str()),
                        ident.quote_style.is_some(),
                    )),
                    _ => None,
                })
                .collect(),
        )
    }
}

/// The `proargmodes` code of a column a `RETURNS TABLE` clause declares,
/// which `pg_proc` stores after the arguments.
pub(crate) const RETURNED_COLUMN_MODE: &str = "t";

/// The mode one `proargmodes` code names.
fn argument_mode(code: &str) -> ArgMode {
    match code {
        "o" => ArgMode::Out,
        "b" => ArgMode::InOut,
        "v" => ArgMode::Variadic,
        _ => ArgMode::In,
    }
}

/// Whether a configuration parameter name is `search_path`, which
/// `PostgreSQL` matches without regard to case.
fn is_search_path_parameter(name: &ObjectName) -> bool {
    matches!(
        name.0.as_slice(),
        [ObjectNamePart::Identifier(ident)] if ident.value.eq_ignore_ascii_case("search_path")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_pg_proc() -> PgProc {
        PgProc::fixture(1)
    }

    fn function(proconfig: &[&str]) -> PgFunction {
        let mut model = dummy_pg_proc();
        model.proconfig = Some(proconfig.iter().map(ToString::to_string).collect());
        PgFunction::new(model, "app".to_string(), Some("sql".to_string()))
    }

    fn entries(function: &PgFunction) -> Option<Vec<(String, bool)>> {
        function.own_search_path().map(|path| {
            path.into_iter()
                .map(|(schema, quoted)| (schema.into_owned(), quoted))
                .collect()
        })
    }

    #[test]
    fn test_own_search_path_reads_the_setting() {
        let function = function(&["search_path=app, pg_temp"]);
        assert_eq!(
            entries(&function),
            Some(vec![
                ("app".to_string(), false),
                ("pg_temp".to_string(), false),
            ])
        );
    }

    #[test]
    fn test_own_search_path_keeps_the_empty_entry() {
        // `SET search_path = ''` stores the one zero-length quoted entry.
        let function = function(&["search_path=\"\""]);
        assert_eq!(entries(&function), Some(vec![(String::new(), true)]));
    }

    #[test]
    fn test_own_search_path_unquotes_stored_names() {
        let function = function(&["search_path=\"My Schema\",app"]);
        assert_eq!(
            entries(&function),
            Some(vec![
                ("My Schema".to_string(), true),
                ("app".to_string(), false)
            ])
        );
    }

    #[test]
    fn test_own_search_path_unescapes_doubled_quotes() {
        let function = function(&["search_path=\"My\"\"Schema\""]);
        assert_eq!(
            entries(&function),
            Some(vec![("My\"Schema".to_string(), true)])
        );
    }

    #[test]
    fn test_own_search_path_without_the_setting() {
        let function = function(&["timezone=UTC"]);
        assert_eq!(function.own_search_path(), None);
    }

    #[test]
    fn test_own_search_path_reads_the_last_setting() {
        let function = function(&["search_path=app", "search_path=admin"]);
        assert_eq!(entries(&function), Some(vec![("admin".to_string(), false)]));
    }

    #[test]
    fn test_configuration_keeps_a_plain_value_verbatim() {
        let function = function(&["work_mem=64MB", "datestyle=ISO, MDY"]);
        let printed: Vec<String> = function
            .configuration()
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(
            printed,
            ["SET work_mem = '64MB'", "SET datestyle = 'ISO, MDY'"]
        );
    }

    #[test]
    fn test_argument_modes() {
        let mut model = dummy_pg_proc();
        model.proargtypes = vec![1, 2, 3, 4];
        model.proargmodes = Some(vec![
            "i".to_string(),
            "o".to_string(),
            "b".to_string(),
            "v".to_string(),
        ]);
        let function = PgFunction::new(model, "app".to_string(), Some("sql".to_string()));
        let collected: Vec<ArgMode> = function.argument_modes().collect();
        assert_eq!(
            collected,
            vec![ArgMode::In, ArgMode::Out, ArgMode::InOut, ArgMode::Variadic]
        );

        // `NULL` stores a function every argument of which is `IN`.
        let mut unnamed = dummy_pg_proc();
        unnamed.proargtypes = vec![1, 2];
        let unnamed = PgFunction::new(unnamed, "app".to_string(), Some("sql".to_string()));
        let collected: Vec<ArgMode> = unnamed.argument_modes().collect();
        assert_eq!(collected, vec![ArgMode::In, ArgMode::In]);
    }

    #[test]
    fn a_search_path_set_to_default_names_no_schema() {
        let mut function =
            PgFunction::new(dummy_pg_proc(), "app".to_string(), Some("sql".to_string()));
        function.configuration = vec![FunctionDefinitionSetParam {
            name: ObjectName(vec![ObjectNamePart::Identifier(Ident::new("search_path"))]),
            value: FunctionSetValue::Default,
        }];
        assert_eq!(function.own_search_path(), None);
    }

    #[test]
    fn a_search_path_value_that_is_no_identifier_keeps_no_schema() {
        let mut function =
            PgFunction::new(dummy_pg_proc(), "app".to_string(), Some("sql".to_string()));
        function.configuration = vec![FunctionDefinitionSetParam {
            name: ObjectName(vec![ObjectNamePart::Identifier(Ident::new("search_path"))]),
            value: FunctionSetValue::Values(vec![Expr::CompoundIdentifier(vec![Ident::new("x")])]),
        }];
        assert_eq!(function.own_search_path(), Some(Vec::new()));
    }

    #[test]
    fn a_definition_without_a_bound_body_is_kept_beside_the_reason() {
        for (definition, reason) in [
            ("SELECT 1", BoundBodyError::NotOneFunction),
            (
                "CREATE FUNCTION app.func() RETURNS int LANGUAGE sql AS 'SELECT 1'",
                BoundBodyError::NoBoundBody,
            ),
        ] {
            let function = function(&[]).with_bound_definition(definition.to_owned());
            assert_eq!(
                function.bound_body(),
                Some(&BoundBody::Unread {
                    definition: definition.to_owned(),
                    error: reason,
                })
            );
        }
    }

    #[test]
    fn a_function_lists_the_defaults_it_is_given() {
        let defaults = vec![Expr::Identifier(Ident::new("a"))];
        let function = function(&[]).with_argument_defaults(defaults.clone());
        assert_eq!(function.trailing_argument_defaults(), defaults);
    }
}
