//! The domain a `pg_type` row of type `d` becomes.
//!
//! A domain's declared type is the base type the domain was declared over,
//! one step: the base may itself be a domain, and it is the base type's own
//! `base_type` that reaches the final non-domain type. The catalog holds the
//! base by OID, and the typmod the declaration wrote is the domain's own
//! `typtypmod`.

use std::{collections::HashMap, sync::Arc};

use diesel::{
    ExpressionMethods, JoinOnDsl, PgConnection, QueryDsl, RunQueryDsl,
    sql_types::{Nullable, Text},
};
use sqlparser::{ast::Expr, parser::ParserError};

use crate::cached_sql::{cached_sql, namespace_name};
use crate::{
    database::{CatalogCache, ParsedTexts},
    model_metadata::{PgDataType, parse_printed_expression},
    schema::pg_catalog::{pg_namespace::pg_namespace, pg_type::pg_type},
    shared::schema::pg_catalog::pg_constraint,
};

/// What stopped a domain row from becoming an entry.
#[derive(Debug, thiserror::Error)]
pub enum DomainDefinitionError {
    /// The base type the domain declares over is not in the catalog cache.
    #[error("the base type of the domain {schema}.{name} is missing from the catalog cache")]
    BaseTypeMissing {
        /// The name of the domain.
        name: String,
        /// The schema of the domain.
        schema: String,
    },
    /// The base type the domain declares over could not be read.
    #[error("the base type of the domain {schema}.{name} could not be read")]
    BaseTypeUnreadable {
        /// The name of the domain.
        name: String,
        /// The schema of the domain.
        schema: String,
    },
    /// A query failed.
    #[error("Diesel error: {0}")]
    Query(#[from] diesel::result::Error),
    /// The default or a check expression of the domain, as `pg_get_expr`
    /// prints it, does not parse.
    #[error("the expression `{expression}` of the domain {schema}.{name} does not parse: {source}")]
    UnparsableExpression {
        /// The name of the domain.
        name: String,
        /// The schema of the domain.
        schema: String,
        /// The expression as `PostgreSQL` printed it.
        expression: String,
        /// Why the parser rejected it.
        source: ParserError,
    },
}

/// A domain read from `pg_type`, beside the type it declares over and the
/// expressions it holds.
#[derive(Debug, Clone, PartialEq)]
pub struct PgDomainEntry {
    /// The OID of the domain's `pg_type` row.
    oid: u32,
    /// The stored name of the domain, in exact case.
    name: String,
    /// The stored name of the schema the domain lives in, in exact case.
    schema: String,
    /// The type the domain declares over, with the typmod the declaration
    /// wrote and the base it reaches.
    data_type: PgDataType,
    /// The expression the domain defaults to, as `pg_get_expr` prints it.
    default_expression: Option<Arc<Expr>>,
    /// The `CHECK` constraints of the domain, in creation order.
    checks: Vec<PgDomainCheck>,
}

/// A `CHECK` constraint of a domain, read from `pg_constraint`.
#[derive(Debug, Clone, PartialEq)]
pub struct PgDomainCheck {
    /// The OID of the constraint's `pg_constraint` row.
    oid: u32,
    /// The stored name of the constraint, in exact case.
    name: String,
    /// The checked expression, as `pg_get_expr` prints it.
    expression: Arc<Expr>,
}

impl PgDomainCheck {
    /// Returns the OID of the constraint's `pg_constraint` row.
    #[must_use]
    pub(crate) fn oid(&self) -> u32 {
        self.oid
    }

    /// Returns the name of the constraint.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the checked expression.
    #[must_use]
    pub fn expression(&self) -> &Expr {
        &self.expression
    }
}

impl PgDomainEntry {
    /// Returns the OID of the domain's `pg_type` row.
    #[must_use]
    pub(crate) fn oid(&self) -> u32 {
        self.oid
    }

    /// Returns the name of the domain.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the schema the domain lives in.
    #[must_use]
    pub fn schema(&self) -> &str {
        &self.schema
    }

    /// Returns the type the domain declares over.
    #[must_use]
    pub fn data_type(&self) -> &PgDataType {
        &self.data_type
    }

    /// Returns the expression the domain defaults to, if any.
    #[must_use]
    pub fn default_expression(&self) -> Option<&Expr> {
        self.default_expression.as_deref()
    }

    /// Returns the `CHECK` constraints of the domain, in the order they were
    /// created.
    #[must_use]
    pub fn checks(&self) -> &[PgDomainCheck] {
        &self.checks
    }

    /// Builds the domains `rows` holds, reading base types from `cache` and
    /// parsing only the expressions `expressions` does not hold.
    ///
    /// A domain outside `schemas` whose base type the read left out is
    /// skipped, since no type can be built over it either.
    ///
    /// # Errors
    ///
    /// Returns [`DomainDefinitionError`] if the base type of a domain of
    /// `schemas` cannot be read from the cache or an expression of any domain
    /// does not parse.
    pub(crate) fn from_rows(
        rows: DomainRows,
        cache: &CatalogCache,
        schemas: &[String],
        expressions: &mut ParsedTexts<String, Expr>,
    ) -> Result<Vec<Self>, DomainDefinitionError> {
        let mut checks: HashMap<u32, Vec<(u32, String, String)>> = HashMap::new();
        for (domain, oid, name, printed) in rows.checks {
            checks.entry(domain).or_default().push((oid, name, printed));
        }
        rows.domains
            .into_iter()
            .filter_map(|(oid, name, schema, base, typmod, ndims, default)| {
                let Some(base_type) = cache.pg_type(base) else {
                    return Some(Err(DomainDefinitionError::BaseTypeMissing { name, schema }));
                };
                let Some(data_type) = PgDataType::from_type(base_type, typmod, cache, ndims) else {
                    return schemas.contains(&schema).then_some(Err(
                        DomainDefinitionError::BaseTypeUnreadable { name, schema },
                    ));
                };
                let checks = checks.remove(&oid).unwrap_or_default();
                Some(Self::from_row(
                    (oid, name, schema),
                    data_type,
                    default,
                    checks,
                    expressions,
                ))
            })
            .collect()
    }

    /// Builds the domain of the given OID, name and schema over `data_type`,
    /// parsing its printed default and checks unless `expressions` holds
    /// them.
    fn from_row(
        (oid, name, schema): (u32, String, String),
        data_type: PgDataType,
        default: Option<String>,
        checks: Vec<(u32, String, String)>,
        expressions: &mut ParsedTexts<String, Expr>,
    ) -> Result<Self, DomainDefinitionError> {
        let mut parse = |printed: String| {
            expressions
                .parsed(printed, |printed| parse_printed_expression(printed))
                .map_err(
                    |(expression, source)| DomainDefinitionError::UnparsableExpression {
                        name: name.clone(),
                        schema: schema.clone(),
                        expression,
                        source,
                    },
                )
        };
        let default_expression = default.map(&mut parse).transpose()?;
        let checks = checks
            .into_iter()
            .map(|(oid, name, printed)| {
                Ok::<_, DomainDefinitionError>(PgDomainCheck {
                    oid,
                    name,
                    expression: parse(printed)?,
                })
            })
            .collect::<Result<_, _>>()?;
        Ok(Self {
            oid,
            name,
            schema,
            data_type,
            default_expression,
            checks,
        })
    }
}

/// The `pg_type` columns a domain reads, the OID, name, schema, base type,
/// type modifier, array dimensions and the default `pg_get_expr` prints.
type DomainRow = (u32, String, String, u32, i32, i32, Option<String>);

/// The catalog rows the domains are built from, as the server returned them.
#[derive(Debug, Clone, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub(crate) struct DomainRows {
    /// Each domain's `pg_type` row.
    domains: Vec<DomainRow>,
    /// Each domain check's domain, OID, name and the expression
    /// `pg_get_expr` prints, in OID order.
    checks: Vec<(u32, u32, String, String)>,
}

impl DomainRows {
    /// Reads every domain of every schema, since a type of a read schema may
    /// name any, with the default and checks `pg_get_expr` prints under the
    /// reading session's search path.
    ///
    /// # Errors
    ///
    /// Returns a `diesel::result::Error` if a query fails.
    pub(crate) fn fetch(conn: &mut PgConnection) -> Result<Self, diesel::result::Error> {
        let domains = pg_type::table
            .inner_join(pg_namespace::table.on(pg_type::typnamespace.eq(pg_namespace::oid)))
            .filter(pg_type::typtype.eq("d"))
            .select((
                pg_type::oid,
                pg_type::typname,
                cached_sql::<Text>(namespace_name!("pg_namespace")),
                pg_type::typbasetype,
                pg_type::typtypmod,
                pg_type::typndims,
                cached_sql::<Nullable<Text>>("pg_get_expr(typdefaultbin, 0)"),
            ))
            .load::<DomainRow>(conn)?;
        let checks = pg_constraint::table
            .filter(pg_constraint::contypid.eq_any(domains.iter().map(|row| row.0)))
            .filter(pg_constraint::contype.eq("c"))
            .order_by(pg_constraint::oid)
            .select((
                pg_constraint::contypid,
                pg_constraint::oid,
                pg_constraint::conname,
                cached_sql::<Text>("pg_get_expr(conbin, 0)"),
            ))
            .load::<(u32, u32, String, String)>(conn)?;
        Ok(Self { domains, checks })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::PgType;

    /// The rows of a domain `shared.tag` over the type stored under OID 25,
    /// with the check `check` prints.
    fn tag_rows(check: &str) -> DomainRows {
        DomainRows {
            domains: vec![(1, "tag".to_owned(), "shared".to_owned(), 25, -1, 0, None)],
            checks: vec![(1, 2, "tag_check".to_owned(), check.to_owned())],
        }
    }

    #[test]
    fn an_unparsable_check_outside_the_read_schemas_names_its_domain() {
        let cache = CatalogCache::default().with_type(PgType::fixture(25, "text"));
        let error = PgDomainEntry::from_rows(
            tag_rows("(VALUE <>"),
            &cache,
            &["app".to_owned()],
            &mut ParsedTexts::default(),
        )
        .expect_err("the check does not parse");
        assert!(
            matches!(
                &error,
                DomainDefinitionError::UnparsableExpression { name, schema, expression, .. }
                    if name == "tag" && schema == "shared" && expression == "(VALUE <>"
            ),
            "unexpected error: {error:?}"
        );
    }

    #[test]
    fn a_domain_over_a_type_the_catalog_lacks_is_refused() {
        let error = PgDomainEntry::from_rows(
            tag_rows("(VALUE <> 'none')"),
            &CatalogCache::default(),
            &["app".to_owned()],
            &mut ParsedTexts::default(),
        )
        .expect_err("the base type is missing");
        assert!(
            matches!(
                &error,
                DomainDefinitionError::BaseTypeMissing { name, schema }
                    if name == "tag" && schema == "shared"
            ),
            "unexpected error: {error:?}"
        );
    }
}
