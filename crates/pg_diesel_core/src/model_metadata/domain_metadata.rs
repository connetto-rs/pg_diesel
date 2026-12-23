//! Submodule providing the `DomainMetadata` struct for a
//! [`PgDomainEntry`](crate::model_metadata::PgDomainEntry).

use sql_traits::structs::metadata::ExpressionCalls;

use crate::model_metadata::PgFunction;

/// The functions the calls of a domain's default and checks may reach,
/// resolved under the search path `pg_get_expr` printed them under, and the
/// `COMMENT ON` text documenting the domain and each check.
#[derive(Debug, Clone, PartialEq)]
pub struct DomainMetadata {
    /// The call record of the default expression.
    default_calls: ExpressionCalls<PgFunction>,
    /// The call record of each check expression, in the order the domain
    /// holds the checks.
    check_calls: Vec<ExpressionCalls<PgFunction>>,
    /// The `COMMENT ON DOMAIN` text documenting the domain.
    description: Option<String>,
    /// The `COMMENT ON CONSTRAINT ... ON DOMAIN` text documenting each check,
    /// in the order the domain holds the checks.
    check_descriptions: Vec<Option<String>>,
}

impl DomainMetadata {
    /// Creates the metadata from the call records of the default and of each
    /// check, in the order the domain holds the checks.
    #[must_use]
    pub fn new(
        default_calls: ExpressionCalls<PgFunction>,
        check_calls: Vec<ExpressionCalls<PgFunction>>,
    ) -> Self {
        Self {
            default_calls,
            check_calls,
            description: None,
            check_descriptions: Vec::new(),
        }
    }

    /// Records the `COMMENT ON` text documenting the domain, and the text
    /// documenting each check in the order the domain holds the checks.
    #[must_use]
    pub fn with_descriptions(
        mut self,
        description: Option<String>,
        check_descriptions: Vec<Option<String>>,
    ) -> Self {
        self.description = description;
        self.check_descriptions = check_descriptions;
        self
    }

    /// Returns the `COMMENT ON` text documenting the domain, `None` when
    /// none does.
    #[must_use]
    pub fn description(&self) -> Option<&str> {
        self.description.as_deref()
    }

    /// Returns the `COMMENT ON` text documenting the check at `position` in
    /// the order the domain holds the checks, `None` when none does.
    #[must_use]
    pub fn check_description(&self, position: usize) -> Option<&str> {
        self.check_descriptions
            .get(position)
            .and_then(Option::as_deref)
    }

    /// Returns the call record of the default expression.
    #[must_use]
    pub fn default_calls(&self) -> &ExpressionCalls<PgFunction> {
        &self.default_calls
    }

    /// Returns the call record of each check expression, in the order the
    /// domain holds the checks.
    #[must_use]
    pub fn check_calls(&self) -> &[ExpressionCalls<PgFunction>] {
        &self.check_calls
    }
}
