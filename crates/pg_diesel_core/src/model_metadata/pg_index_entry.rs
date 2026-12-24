//! Submodule providing [`PgIndexEntry`], the index a `PgDieselDatabase` holds.

use std::{marker::PhantomData, sync::Arc};

use sql_traits::structs::{ConstraintDeferral, IndexKey};
use sqlparser::{
    ast::{Expr, Ident, IndexColumn, IndexType, ObjectName, OrderByOptions},
    dialect::PostgreSqlDialect,
    keywords::Keyword,
    parser::{Parser, ParserError},
    tokenizer::Token,
};

use crate::{
    database::PgSharedObjects,
    model_metadata::{OnTable, parse_printed_expression},
    models::{AttributeFacts, IndexRow},
    shared::models::PgIndex,
};

/// What stopped a `pg_index` row from becoming a [`PgIndexEntry`].
#[derive(Debug, thiserror::Error)]
pub enum IndexDefinitionError {
    /// The `CREATE INDEX` statement `pg_get_indexdef` prints for an index
    /// does not yield its keys.
    #[error(
        "the keys of the definition `{definition}` of index {schema}.{index} do not parse: {source}"
    )]
    UnparsableKey {
        /// The schema of the index.
        schema: String,
        /// The name of the index.
        index: String,
        /// The definition as `PostgreSQL` printed it.
        definition: String,
        /// Why the parser rejected it, boxed to keep the error small.
        source: Box<ParserError>,
    },
    /// The predicate `pg_get_expr` prints for a partial index does not
    /// parse.
    #[error("the predicate `{expression}` of index {schema}.{index} does not parse: {source}")]
    UnparsablePredicate {
        /// The schema of the index.
        schema: String,
        /// The name of the index.
        index: String,
        /// The predicate as `PostgreSQL` printed it.
        expression: String,
        /// Why the parser rejected it, boxed to keep the error small.
        source: Box<ParserError>,
    },
}

/// What an index is beyond its key and predicate, as `pg_class.relam` and
/// `pg_index` record it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct IndexShape {
    /// The access method of the index.
    access_method: IndexType,
    /// The names of the columns the `INCLUDE` list carries, in the order
    /// written.
    include_column_names: Vec<String>,
    /// Whether the index treats nulls as distinct from one another.
    nulls_distinct: bool,
}

impl IndexShape {
    /// Creates the shape of an index whose access method `pg_am.amname`
    /// names `access_method`.
    #[must_use]
    pub(crate) fn new(
        access_method: &str,
        include_column_names: Vec<String>,
        nulls_distinct: bool,
    ) -> Self {
        let access_method = match access_method {
            "btree" => IndexType::BTree,
            "hash" => IndexType::Hash,
            "gin" => IndexType::GIN,
            "gist" => IndexType::GiST,
            "spgist" => IndexType::SPGiST,
            "brin" => IndexType::BRIN,
            "bloom" => IndexType::Bloom,
            other => IndexType::Custom(Ident::new(other)),
        };
        Self {
            access_method,
            include_column_names,
            nulls_distinct,
        }
    }
}

/// The sort direction, null ordering and operator class of one key of an
/// index, each `None` where the key keeps its default.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct KeyOptions {
    /// The sort direction and null ordering of the key.
    order: OrderByOptions,
    /// The operator class of the key.
    operator_class: Option<ObjectName>,
}

impl KeyOptions {
    /// Returns `key` carrying these options.
    fn apply<'a>(&'a self, mut key: IndexKey<'a>) -> IndexKey<'a> {
        if let Some(order) = &self.order.sort {
            key = key.with_order(order);
        }
        if let Some(nulls_first) = self.order.nulls_first {
            key = key.with_nulls_first(nulls_first);
        }
        if let Some(operator_class) = &self.operator_class {
            key = key.with_operator_class(operator_class);
        }
        key
    }
}

/// The keys of an index, their expressions apart from their options.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct IndexKeys {
    /// The expression of the single key in parentheses, or the tuple of the
    /// expressions of several keys in the order `indkey` lists them.
    expression: Expr,
    /// The options of each key, in the order of the expressions.
    options: Vec<KeyOptions>,
}

impl IndexKeys {
    /// Splits the keys `key` of a definition.
    pub(crate) fn new(key: Vec<IndexColumn>) -> Self {
        let (expressions, options): (Vec<Expr>, Vec<KeyOptions>) = key
            .into_iter()
            .map(|key| {
                (
                    key.column.expr,
                    KeyOptions {
                        order: key.column.options,
                        operator_class: key.operator_class,
                    },
                )
            })
            .unzip();
        let expression = match <[Expr; 1]>::try_from(expressions) {
            Ok([single]) => Expr::Nested(Box::new(single)),
            Err(expressions) => Expr::Tuple(expressions),
        };
        Self {
            expression,
            options,
        }
    }
}

/// Returns the keys of `definition`, a `CREATE INDEX` statement as
/// `pg_get_indexdef` prints it, each with the collation, operator class,
/// sort direction and null ordering the print gives it.
///
/// Only the head and the key are read. The print of an index on a
/// partitioned table names the table `ON ONLY`, and what follows the key
/// the catalog columns already answer.
///
/// # Errors
///
/// Returns the parser's error when `definition` does not open with the head
/// and the key of a `CREATE INDEX` statement.
pub(crate) fn printed_key(definition: &str) -> Result<Vec<IndexColumn>, ParserError> {
    let mut parser = Parser::new(&PostgreSqlDialect {}).try_with_sql(definition)?;
    parser.expect_keyword_is(Keyword::CREATE)?;
    let _ = parser.parse_keyword(Keyword::UNIQUE);
    parser.expect_keyword_is(Keyword::INDEX)?;
    parser.parse_identifier()?;
    parser.expect_keyword_is(Keyword::ON)?;
    let _ = parser.parse_keyword(Keyword::ONLY);
    parser.parse_object_name(false)?;
    parser.expect_keyword_is(Keyword::USING)?;
    parser.parse_identifier()?;
    parser.expect_token(&Token::LParen)?;
    let key = parser.parse_comma_separated(Parser::parse_create_index_expr)?;
    parser.expect_token(&Token::RParen)?;
    Ok(key)
}

/// The primary key, unique or exclusion constraint an index enforces.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct IndexConstraint {
    /// The name the constraint holds.
    name: String,
    /// When the constraint is checked, as `condeferrable` and `condeferred`
    /// record it.
    deferral: ConstraintDeferral,
}

impl IndexConstraint {
    /// Pairs the name a constraint holds with when it is checked.
    pub(crate) fn new(name: String, deferral: ConstraintDeferral) -> Self {
        Self { name, deferral }
    }
}

/// A `pg_index` row paired with the name and schema its `indexrelid` names,
/// the name of the relation it is on, its access method, the columns of its
/// `INCLUDE` list, its keys and the predicate of a partial index.
///
/// `On` marks the kind of relation `indrelid` names, [`OnTable`] or
/// [`OnMaterializedView`](crate::model_metadata::OnMaterializedView), which
/// decides the collection the database lists the index in.
///
/// `IndexLike` asks for these without handing over a database.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PgIndexEntry<On = OnTable> {
    /// The `pg_catalog.pg_index` row describing the index.
    model: PgIndex,
    /// The schema the index and its relation live in.
    schema: String,
    /// The name of the index.
    name: String,
    /// The name of the relation the index is on.
    relation_name: String,
    /// The access method, `INCLUDE` list and null treatment of the index.
    shape: IndexShape,
    /// The primary key, unique or exclusion constraint the index enforces,
    /// when it enforces one.
    constraint: Option<IndexConstraint>,
    /// The keys of the index.
    keys: Arc<IndexKeys>,
    /// The predicate `pg_get_expr` prints for a partial index.
    predicate: Option<Arc<Expr>>,
    /// The kind of relation the index is built on.
    relation: PhantomData<On>,
}

impl<On> PgIndexEntry<On> {
    /// Reads the index `row` describes, which lives in `schema` on the
    /// relation `relation_name` whose columns are `attributes`, naming the
    /// columns of its `INCLUDE` list from them and parsing only the texts
    /// `shared` does not hold.
    ///
    /// # Errors
    ///
    /// Returns [`IndexDefinitionError::UnparsableKey`] when the printed
    /// definition yields no keys, and
    /// [`IndexDefinitionError::UnparsablePredicate`] when the printed
    /// predicate does not parse.
    pub(crate) fn from_catalog(
        row: IndexRow,
        schema: String,
        relation_name: String,
        attributes: &[AttributeFacts],
        constraint: Option<IndexConstraint>,
        shared: &mut PgSharedObjects,
    ) -> Result<Self, IndexDefinitionError> {
        let IndexRow {
            index,
            name,
            access_method,
            nulls_not_distinct,
            definition,
            predicate,
            constraint_backed: _,
        } = row;
        let keys = shared
            .index_keys
            .parsed(definition, |definition| {
                printed_key(definition).map(IndexKeys::new)
            })
            .map_err(|(definition, source)| IndexDefinitionError::UnparsableKey {
                schema: schema.clone(),
                index: name.clone(),
                definition,
                source: Box::new(source),
            })?;
        let predicate = predicate
            .map(|printed| {
                shared
                    .expressions
                    .parsed(printed, |printed| parse_printed_expression(printed))
                    .map_err(
                        |(expression, source)| IndexDefinitionError::UnparsablePredicate {
                            schema: schema.clone(),
                            index: name.clone(),
                            expression,
                            source: Box::new(source),
                        },
                    )
            })
            .transpose()?;
        let include_column_names = index
            .included_attributes()
            .iter()
            .filter_map(|number| {
                attributes
                    .iter()
                    .find(|attribute| attribute.number == *number)
                    .map(|attribute| attribute.name.clone())
            })
            .collect();
        Ok(Self::new(
            index,
            schema,
            name,
            relation_name,
            IndexShape::new(&access_method, include_column_names, !nulls_not_distinct),
            constraint,
            keys,
            predicate,
        ))
    }

    /// Pairs a `pg_index` row with the names its `indexrelid` and `indrelid`
    /// name and the keys its printed definition holds.
    #[must_use]
    #[expect(
        clippy::too_many_arguments,
        reason = "each argument is one part of the index"
    )]
    pub(crate) fn new(
        model: PgIndex,
        schema: String,
        name: String,
        relation_name: String,
        shape: IndexShape,
        constraint: Option<IndexConstraint>,
        keys: Arc<IndexKeys>,
        predicate: Option<Arc<Expr>>,
    ) -> Self {
        Self {
            model,
            schema,
            name,
            relation_name,
            shape,
            constraint,
            keys,
            predicate,
            relation: PhantomData,
        }
    }

    /// Returns the name of the relation the index is on, which lives in the
    /// schema of the index.
    #[must_use]
    pub(crate) fn relation_name(&self) -> &str {
        &self.relation_name
    }

    /// Returns the access method of the index.
    #[must_use]
    pub fn access_method(&self) -> &IndexType {
        &self.shape.access_method
    }

    /// Returns the names of the columns the `INCLUDE` list of the index
    /// carries, in the order written.
    #[must_use]
    pub fn include_column_names(&self) -> &[String] {
        &self.shape.include_column_names
    }

    /// Returns whether the index treats nulls as distinct from one another,
    /// `false` for an index created `NULLS NOT DISTINCT`.
    #[must_use]
    pub fn nulls_distinct(&self) -> bool {
        self.shape.nulls_distinct
    }

    /// Returns whether the index enforces uniqueness.
    #[must_use]
    pub fn is_unique(&self) -> bool {
        self.model.indisunique
    }

    /// Returns whether the index is valid, `false` for one whose concurrent
    /// build failed and for one on a partitioned table that a partition has
    /// no index attached to.
    #[must_use]
    pub(crate) fn is_valid(&self) -> bool {
        self.model.indisvalid
    }

    /// Returns whether the index is its table's replica identity, as
    /// `ALTER TABLE ... REPLICA IDENTITY USING INDEX` chose it.
    #[must_use]
    pub fn is_replica_identity(&self) -> bool {
        self.model.indisreplident
    }

    /// Returns the OID of the index.
    #[must_use]
    pub(crate) fn oid(&self) -> u32 {
        self.model.indexrelid
    }

    /// Returns the schema the index lives in.
    #[must_use]
    pub fn schema(&self) -> &str {
        &self.schema
    }

    /// Returns the name of the index.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the name the constraint the index enforces holds, when one
    /// does.
    #[must_use = "the index may enforce no constraint, so the caller decides"]
    pub fn constraint_name(&self) -> Option<&str> {
        self.constraint
            .as_ref()
            .map(|constraint| constraint.name.as_str())
    }

    /// Returns when the constraint the index enforces is checked,
    /// [`ConstraintDeferral::NotDeferrable`] for an index enforcing none.
    #[must_use]
    pub fn constraint_deferral(&self) -> ConstraintDeferral {
        self.constraint
            .as_ref()
            .map_or(ConstraintDeferral::NotDeferrable, |constraint| {
                constraint.deferral
            })
    }

    /// Returns the predicate of a partial index, `None` for an index over
    /// every row.
    #[must_use]
    pub fn predicate(&self) -> Option<&Expr> {
        self.predicate.as_deref()
    }

    /// Returns the expression the index is defined over, its single key in
    /// parentheses or the tuple of its keys, as `ParserDB` holds the key of
    /// a `CREATE INDEX` statement.
    #[must_use]
    pub fn expression(&self) -> &Expr {
        &self.keys.expression
    }

    /// Returns the keys of the index in the order `indkey` lists them, each
    /// borrowing its expression from [`Self::expression`] and carrying the
    /// options that differ from their defaults.
    pub fn keys(&self) -> impl Iterator<Item = IndexKey<'_>> {
        let expressions = match &self.keys.expression {
            Expr::Nested(key) => std::slice::from_ref(key.as_ref()),
            Expr::Tuple(keys) => keys.as_slice(),
            key => std::slice::from_ref(key),
        };
        expressions
            .iter()
            .zip(&self.keys.options)
            .map(|(expression, options)| options.apply(IndexKey::new(expression)))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use sql_traits::{
        errors::LookupError, prelude::ParserDB, traits::DatabaseLike, traits::IndexLike,
    };
    use sqlparser::{
        ast::{Expr, Ident, IndexColumn, OrderByExpr, OrderByOptions},
        dialect::PostgreSqlDialect,
    };

    use super::{IndexDefinitionError, IndexKeys, IndexShape, PgIndexEntry, printed_key};
    use crate::{
        PgDieselDatabase, database::PgSharedObjects, dialect::PostgresDialect,
        model_metadata::OnTable, models::IndexRow, shared::models::PgIndex,
    };

    #[test]
    fn an_index_the_database_does_not_hold_is_reported_not_in_the_database() {
        let index: PgIndexEntry = PgIndexEntry::new(
            PgIndex {
                indexrelid: 1,
                indrelid: 2,
                indisunique: false,
                indisexclusion: false,
                indisvalid: true,
                indisreplident: false,
                indkey: vec![1],
                indnkeyatts: 1,
            },
            "app".to_string(),
            "absent".to_string(),
            "docs".to_string(),
            IndexShape::new("btree", Vec::new(), true),
            None,
            Arc::new(IndexKeys::new(vec![IndexColumn {
                column: OrderByExpr {
                    expr: Expr::Identifier(Ident::new("body")),
                    options: OrderByOptions::default(),
                    with_fill: None,
                },
                operator_class: None,
            }])),
            None,
        );
        let database = PgDieselDatabase::new("catalog".to_string(), PostgresDialect).into();
        let error =
            IndexLike::constraint_name(&index, &database).expect_err("the database holds no index");
        assert!(matches!(error, LookupError::ObjectNotInDatabase { .. }));
    }

    #[test]
    fn an_access_method_answers_what_parser_db_answers_for_its_using_clause() {
        for (method, key_type) in [
            ("btree", "text"),
            ("hash", "text"),
            ("gin", "text[]"),
            ("gist", "int4range"),
            ("spgist", "text"),
            ("brin", "text"),
            ("bloom", "text"),
            ("hnsw", "text"),
        ] {
            let database = ParserDB::parse(
                &PostgreSqlDialect {},
                &format!(
                    "CREATE TABLE docs (body {key_type});
                 CREATE INDEX probe ON docs USING {method} (body);"
                ),
            )
            .expect("the schema parses");
            let index = database
                .indexes()
                .next()
                .expect("the schema holds one index");
            assert_eq!(
                Some(&IndexShape::new(method, Vec::new(), true).access_method),
                index.access_method(),
                "{method}"
            );
        }
    }

    #[test]
    fn printed_keys_answer_what_parser_db_answers_for_the_written_keys() {
        for (written, printed) in [
            (
                "(title)",
                "CREATE INDEX probe ON app.docs USING btree (title)",
            ),
            (
                "(title DESC NULLS LAST)",
                "CREATE INDEX probe ON app.docs USING btree (title DESC NULLS LAST)",
            ),
            (
                "(a, lower(title))",
                "CREATE INDEX probe ON app.docs USING btree (a, lower(title))",
            ),
            (
                "(lower(title), upper(body))",
                "CREATE INDEX probe ON app.docs USING btree (lower(title), upper(body))",
            ),
            (
                "((a + 1))",
                "CREATE INDEX probe ON app.docs USING btree ((a + 1))",
            ),
            (
                "(lower(title) COLLATE \"C\" text_pattern_ops DESC, a NULLS FIRST)",
                "CREATE UNIQUE INDEX probe ON ONLY app.docs USING btree \
                 (lower(title) COLLATE \"C\" text_pattern_ops DESC, a NULLS FIRST) \
                 INCLUDE (body) WHERE a > 0",
            ),
        ] {
            let database = ParserDB::parse(
                &PostgreSqlDialect {},
                &format!(
                    "CREATE TABLE docs (a int, title text, body text);
                 CREATE INDEX probe ON docs {written};"
                ),
            )
            .expect("the schema parses");
            let parsed = database
                .indexes()
                .next()
                .expect("the schema holds one index");
            let live: PgIndexEntry = PgIndexEntry::new(
                PgIndex {
                    indexrelid: 1,
                    indrelid: 2,
                    indisunique: false,
                    indisexclusion: false,
                    indisvalid: true,
                    indisreplident: false,
                    indkey: vec![1],
                    indnkeyatts: 1,
                },
                "app".to_owned(),
                "probe".to_owned(),
                "docs".to_owned(),
                IndexShape::new("btree", Vec::new(), true),
                None,
                Arc::new(IndexKeys::new(
                    printed_key(printed).expect("the print parses"),
                )),
                None,
            );
            assert_eq!(
                parsed.expression(&database).expect("in database"),
                live.expression(),
                "{written}"
            );
            assert_eq!(
                parsed
                    .keys(&database)
                    .expect("in database")
                    .collect::<Vec<_>>(),
                live.keys().collect::<Vec<_>>(),
                "{written}"
            );
        }
    }

    #[test]
    fn an_unparsable_predicate_names_its_index() {
        let error = PgIndexEntry::<OnTable>::from_catalog(
            IndexRow {
                index: PgIndex {
                    indexrelid: 1,
                    indrelid: 2,
                    indisunique: false,
                    indisexclusion: false,
                    indisvalid: true,
                    indisreplident: false,
                    indkey: vec![1],
                    indnkeyatts: 1,
                },
                name: "probe".to_owned(),
                access_method: "btree".to_owned(),
                nulls_not_distinct: false,
                definition: "CREATE INDEX probe ON app.docs USING btree (a)".to_owned(),
                predicate: Some("(a >".to_owned()),
                constraint_backed: false,
            },
            "app".to_owned(),
            "docs".to_owned(),
            &[],
            None,
            &mut PgSharedObjects::default(),
        )
        .expect_err("the predicate is cut short");
        assert!(matches!(
            error,
            IndexDefinitionError::UnparsablePredicate { schema, index, expression, .. }
                if schema == "app" && index == "probe" && expression == "(a >"
        ));
    }
}
