//! Raw SQL that diesel keeps in a connection's prepared statement cache.

use std::{borrow::Cow, marker::PhantomData, sync::Arc};

use diesel::{
    expression::{
        AppearsOnTable, AsExpression, Expression, SelectableExpression, TypedExpressionType,
        ValidGrouping, is_aggregate,
    },
    pg::Pg,
    query_builder::{AstPass, Query, QueryFragment, QueryId},
    query_dsl::RunQueryDslSupport,
    result::{Error, QueryResult},
    sql_types::SqlType,
};

/// SQL text naming the schema of the `pg_namespace` row aliased `$alias`,
/// `pg_temp` for the reading session's own temporary schema as `PostgreSQL`
/// prints it in definitions, and its stored name for every other schema,
/// typed `name` so it compares and sorts as `nspname` does.
macro_rules! namespace_name {
    ($alias:literal) => {
        concat!(
            "(CASE WHEN ",
            $alias,
            ".oid = pg_catalog.pg_my_temp_schema() THEN 'pg_temp'::name ELSE ",
            $alias,
            ".nspname END)"
        )
    };
}
pub(crate) use namespace_name;

/// SQL text telling whether the `pg_namespace` row `$alias` aliases is one of
/// the schemas bound as `$schemas` or one `PostgreSQL` neither provides nor
/// keeps temporary or `TOAST` relations in.
macro_rules! declared_schema {
    ($alias:literal, $schemas:literal) => {
        concat!(
            "(",
            namespace_name!($alias),
            " = ANY(",
            $schemas,
            ") OR (",
            $alias,
            ".nspname !~ '^pg_' AND ",
            $alias,
            ".nspname <> 'information_schema'))"
        )
    };
}
pub(crate) use declared_schema;

/// SQL text telling whether the reading role owns the relation `$class`
/// aliases or holds a privilege on its column `$attribute` aliases, the
/// filter `information_schema.columns` applies.
macro_rules! column_readable {
    ($class:literal, $attribute:literal) => {
        concat!(
            "(pg_has_role(",
            $class,
            ".relowner, 'USAGE') OR has_column_privilege(",
            $class,
            ".oid, ",
            $attribute,
            ".attnum, 'SELECT, INSERT, UPDATE, REFERENCES'))"
        )
    };
}
pub(crate) use column_readable;

/// SQL text building the array of `$column` over the relations the object
/// `$depender` selects among `pg_depend` rows aliased `dependency` reads
/// through a normal dependency that `pg_table_is_visible` reports visible,
/// in OID order, `source` being each relation and `source_namespace` its
/// schema.
macro_rules! visible_sources {
    ($depender:expr; $($column:tt)+) => {
        concat!(
            "ARRAY(SELECT ",
            $($column)+,
            " FROM pg_catalog.pg_class AS source \
             JOIN pg_catalog.pg_namespace AS source_namespace \
             ON source_namespace.oid = source.relnamespace \
             WHERE source.oid IN (SELECT dependency.refobjid \
             FROM pg_catalog.pg_depend AS dependency \
             WHERE ",
            $depender,
            " AND dependency.refclassid = 'pg_catalog.pg_class'::regclass \
             AND dependency.deptype = 'n') \
             AND pg_catalog.pg_table_is_visible(source.oid) \
             ORDER BY source.oid)"
        )
    };
}

/// SQL text building the array of the names [`visible_sources`] lists.
macro_rules! visible_source_names {
    ($depender:expr) => {
        $crate::cached_sql::visible_sources!($depender; "source.relname::text")
    };
}
pub(crate) use visible_source_names;

/// SQL text building the array of the schemas of the relations
/// [`visible_sources`] lists, each as `quote_ident` prints it.
macro_rules! visible_source_schemas {
    ($depender:expr) => {
        $crate::cached_sql::visible_sources!(
            $depender;
            "pg_catalog.quote_ident(",
            $crate::cached_sql::namespace_name!("source_namespace"),
            ")"
        )
    };
}
pub(crate) use visible_source_schemas;
pub(crate) use visible_sources;

/// Raw SQL of type `ST` whose `$N` placeholders take its `N`th bound value,
/// which diesel prepares once per connection, unlike `sql_query` and `sql`.
///
/// Each text must come from a closed set, since every distinct text stays
/// prepared on the connection.
pub(crate) struct CachedSql<'a, ST> {
    /// The text, `$N` marking where the `N`th bound value goes.
    sql: Cow<'static, str>,
    /// The bound values, in placeholder order, shared so that a join
    /// condition can be cloned.
    binds: Vec<Arc<dyn QueryFragment<Pg> + Send + Sync + 'a>>,
    /// The SQL type the text evaluates to.
    sql_type: PhantomData<ST>,
}

impl<ST> Clone for CachedSql<'_, ST> {
    fn clone(&self) -> Self {
        Self {
            sql: self.sql.clone(),
            binds: self.binds.clone(),
            sql_type: PhantomData,
        }
    }
}

/// Returns `sql` as a cached expression or query of type `ST`.
pub(crate) fn cached_sql<'a, ST>(sql: impl Into<Cow<'static, str>>) -> CachedSql<'a, ST> {
    CachedSql {
        sql: sql.into(),
        binds: Vec::new(),
        sql_type: PhantomData,
    }
}

impl<'a, ST> CachedSql<'a, ST> {
    /// Binds `value`, read as the SQL type `BT`, to the next placeholder
    /// number.
    pub(crate) fn bind<BT, V>(mut self, value: V) -> Self
    where
        BT: SqlType + TypedExpressionType,
        V: AsExpression<BT>,
        V::Expression: QueryFragment<Pg> + Send + Sync + 'a,
    {
        self.binds.push(Arc::new(value.as_expression()));
        self
    }
}

impl<ST> QueryFragment<Pg> for CachedSql<'_, ST> {
    fn walk_ast<'b>(&'b self, mut out: AstPass<'_, 'b, Pg>) -> QueryResult<()> {
        let mut rest: &str = &self.sql;
        while let Some(at) = rest.find('$') {
            let digits = rest[at + 1..]
                .bytes()
                .take_while(u8::is_ascii_digit)
                .count();
            if digits == 0 {
                out.push_sql(&rest[..=at]);
                rest = &rest[at + 1..];
                continue;
            }
            out.push_sql(&rest[..at]);
            let placeholder = &rest[at..=at + digits];
            let bind = rest[at + 1..=at + digits]
                .parse::<usize>()
                .ok()
                .and_then(|number| number.checked_sub(1))
                .and_then(|index| self.binds.get(index))
                .ok_or_else(|| {
                    Error::QueryBuilderError(
                        format!("the placeholder {placeholder} has no bound value").into(),
                    )
                })?;
            bind.walk_ast(out.reborrow())?;
            rest = &rest[at + 1 + digits..];
        }
        out.push_sql(rest);
        Ok(())
    }
}

impl<ST> QueryId for CachedSql<'_, ST> {
    type QueryId = ();

    const HAS_STATIC_QUERY_ID: bool = false;
}

impl<ST: TypedExpressionType> Expression for CachedSql<'_, ST> {
    type SqlType = ST;
}

impl<ST> Query for CachedSql<'_, ST> {
    type SqlType = ST;
}

impl<ST> RunQueryDslSupport for CachedSql<'_, ST> {}

impl<QS, ST> SelectableExpression<QS> for CachedSql<'_, ST> where Self: Expression {}

impl<QS, ST> AppearsOnTable<QS> for CachedSql<'_, ST> where Self: Expression {}

impl<ST, GB> ValidGrouping<GB> for CachedSql<'_, ST> {
    type IsAggregate = is_aggregate::Never;
}

#[cfg(test)]
mod tests {
    use diesel::{
        debug_query,
        pg::Pg,
        sql_types::{Integer, Text, Untyped},
    };

    use super::cached_sql;

    #[test]
    fn each_placeholder_takes_its_bound_value_however_often_and_in_whatever_order() {
        let query = cached_sql::<Untyped>("SELECT $2, $1, $2, '$', $$x$$")
            .bind::<Integer, _>(7)
            .bind::<Text, _>("seven");
        assert_eq!(
            debug_query::<Pg, _>(&query).to_string(),
            r#"SELECT $1, $2, $3, '$', $$x$$ -- binds: ["seven", 7, "seven"]"#
        );
    }
}
