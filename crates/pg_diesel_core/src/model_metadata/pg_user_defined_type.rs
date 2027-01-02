//! The user-defined type a `pg_type` row of type `c`, `e`, `r` or `b`, or a
//! shell, becomes, the object `CREATE TYPE` defines.
//!
//! `PostgreSQL` holds a user-defined type beside the relations of the schema
//! it names. A composite type is the one whose relation `pg_class` records
//! as a composite, so the row type of a table, view or materialized view is
//! not one. A base type is the one `pg_type` records as a base that is no
//! array type, built-in ones excluded. A range type brings a multirange of
//! its own, which names the pool but is not a type the schema lists of its
//! own. A shell is the bare `CREATE TYPE name;`, which stays undefined until
//! a later definition fills it. An enum type holds its labels in the order
//! `pg_enum` sorts them, the order every `ALTER TYPE ... ADD VALUE` leaves. A
//! composite type holds the declared type a column of it carries, whose
//! fields are its attributes.

use std::sync::Arc;

use diesel::{
    BoolExpressionMethods, ExpressionMethods, JoinOnDsl, PgConnection, QueryDsl, RunQueryDsl,
    sql_types::{Array, Bool, Text},
};
use sql_traits::traits::UserDefinedTypeKind;

use crate::cached_sql::{cached_sql, declared_schema, namespace_name};
use crate::database::{CatalogCache, FIRST_NORMAL_OBJECT_ID};
use crate::{
    model_metadata::PgDataType,
    schema::pg_catalog::{pg_namespace::pg_namespace, pg_type::pg_type},
    shared::schema::pg_catalog::pg_class,
};

/// What stopped a `pg_type` row from becoming a user-defined type.
#[derive(Debug, thiserror::Error)]
pub enum UserDefinedTypeError {
    /// The labels of the enum type are not in the catalog cache.
    #[error("the labels of the enum type {schema}.{name} are missing from the catalog cache")]
    EnumLabelsMissing {
        /// The name of the enum type.
        name: String,
        /// The schema of the enum type.
        schema: String,
    },
    /// The attributes of the composite type are not in the catalog cache.
    #[error(
        "the attributes of the composite type {schema}.{name} are missing from the catalog cache"
    )]
    CompositeAttributesMissing {
        /// The name of the composite type.
        name: String,
        /// The schema of the composite type.
        schema: String,
    },
    /// A query failed.
    #[error("Diesel error: {0}")]
    Query(#[from] diesel::result::Error),
}

/// What the catalog records about a user-defined type beyond its definition.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UserDefinedTypeMetadata {
    /// The `COMMENT ON` text documenting the type.
    description: Option<String>,
    /// The name of the extension the type is a member of.
    extension: Option<String>,
}

impl UserDefinedTypeMetadata {
    /// Creates the metadata of a type `description` documents, a member of
    /// the extension named `extension`.
    #[must_use]
    pub fn new(description: Option<String>, extension: Option<String>) -> Self {
        Self {
            description,
            extension,
        }
    }

    /// Returns the `COMMENT ON` text documenting the type, `None` when none
    /// does.
    #[must_use]
    pub fn description(&self) -> Option<&str> {
        self.description.as_deref()
    }

    /// Returns the name of the extension the type is a member of, `None` when
    /// no extension owns it.
    #[must_use]
    pub fn extension(&self) -> Option<&str> {
        self.extension.as_deref()
    }
}

/// A user-defined type read from `pg_type`, beside the form it takes.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PgUserDefinedType {
    /// The stored name of the type, in exact case.
    name: String,
    /// The stored name of the schema the type lives in, in exact case.
    schema: String,
    /// The form the type takes, as `CREATE TYPE` writes it.
    kind: UserDefinedTypeKind,
    /// The labels of an enum type in sort order, shared with the catalog
    /// cache, and `None` for every other kind.
    enum_labels: Option<Arc<[String]>>,
    /// The declared type of a composite type, whose fields are its
    /// attributes, and `None` for every other kind.
    composite: Option<PgDataType>,
    /// The OID of the type's `pg_type` row.
    oid: u32,
}

impl PgUserDefinedType {
    /// Returns the OID of the type's `pg_type` row.
    #[must_use]
    pub(crate) fn oid(&self) -> u32 {
        self.oid
    }

    /// Returns the name of the type.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the schema the type lives in.
    #[must_use]
    pub fn schema(&self) -> &str {
        &self.schema
    }

    /// Returns the form the type takes.
    #[must_use]
    pub fn kind(&self) -> UserDefinedTypeKind {
        self.kind
    }

    /// Returns the labels of an enum type in sort order, or `None` for every
    /// other kind.
    #[must_use]
    pub fn enum_labels(&self) -> Option<&[String]> {
        self.enum_labels.as_deref()
    }

    /// Returns the declared type of a composite type, whose fields are its
    /// attributes in declaration order, or `None` for every other kind.
    #[must_use]
    pub fn composite(&self) -> Option<&PgDataType> {
        self.composite.as_ref()
    }

    /// Loads every user-defined type, a temporary one only when `schemas`
    /// names its schema, from the rows `pg_type` holds, with the labels of
    /// each enum type and the attributes of each composite type as `cache`
    /// holds them.
    ///
    /// # Errors
    ///
    /// Returns [`UserDefinedTypeError::Query`] if the query fails,
    /// [`UserDefinedTypeError::EnumLabelsMissing`] if `cache` holds no labels
    /// for an enum type, and
    /// [`UserDefinedTypeError::CompositeAttributesMissing`] if `cache` holds
    /// no complete attributes for a composite type. Either happens to a type
    /// created after the cache was loaded.
    pub fn load_all(
        schemas: &[String],
        cache: &CatalogCache,
        conn: &mut PgConnection,
    ) -> Result<Vec<Self>, UserDefinedTypeError> {
        Self::from_rows(Self::fetch_rows(schemas, conn)?, cache)
    }

    /// Reads the OID, name, schema and `typtype` of every user-defined type,
    /// a temporary one only when `schemas` names its schema.
    ///
    /// # Errors
    ///
    /// Returns a `diesel::result::Error` if the query fails.
    pub(crate) fn fetch_rows(
        schemas: &[String],
        conn: &mut PgConnection,
    ) -> Result<Vec<UserDefinedTypeRow>, diesel::result::Error> {
        // A composite type is one whose relation `pg_class` records as a
        // composite, so a table row type is not.
        let composite = pg_type::typtype.eq("c").and(
            pg_type::typrelid.eq_any(
                pg_class::table
                    .filter(pg_class::relkind.eq("c"))
                    .select(pg_class::oid),
            ),
        );
        // A base type is no array type, which `pg_type` marks with the
        // element it holds.
        let base = pg_type::typtype.eq("b").and(pg_type::typelem.eq(0));
        // A shell is an undefined pseudo type, the bare `CREATE TYPE name;`,
        // every built-in pseudo type excluded by the OID filter.
        let shell = pg_type::typtype
            .eq("p")
            .and(pg_type::typisdefined.eq(false));

        let schema = || cached_sql::<Text>(namespace_name!("pg_namespace"));
        pg_type::table
            .inner_join(pg_namespace::table.on(pg_type::typnamespace.eq(pg_namespace::oid)))
            .filter(
                cached_sql::<Bool>(declared_schema!("pg_namespace", "$1"))
                    .bind::<Array<Text>, _>(schemas),
            )
            .filter(
                pg_type::oid.ge(FIRST_NORMAL_OBJECT_ID).and(
                    pg_type::typtype
                        .eq("e")
                        .or(pg_type::typtype.eq("r"))
                        .or(composite)
                        .or(base)
                        .or(shell),
                ),
            )
            .select((pg_type::oid, pg_type::typname, schema(), pg_type::typtype))
            .load::<UserDefinedTypeRow>(conn)
    }

    /// Builds the user-defined types of `rows`, with the labels of each enum
    /// type and the attributes of each composite type as `cache` holds them.
    ///
    /// # Errors
    ///
    /// Returns [`UserDefinedTypeError::EnumLabelsMissing`] if `cache` holds
    /// no labels for an enum type, and
    /// [`UserDefinedTypeError::CompositeAttributesMissing`] if `cache` holds
    /// no complete attributes for a composite type.
    pub(crate) fn from_rows(
        rows: Vec<UserDefinedTypeRow>,
        cache: &CatalogCache,
    ) -> Result<Vec<Self>, UserDefinedTypeError> {
        rows.into_iter()
            .map(|(oid, name, schema, typtype)| {
                let kind = match typtype.as_str() {
                    "c" => UserDefinedTypeKind::Composite,
                    "e" => UserDefinedTypeKind::Enum,
                    "r" => UserDefinedTypeKind::Range,
                    "b" => UserDefinedTypeKind::Base,
                    _ => UserDefinedTypeKind::Shell,
                };
                let enum_labels = if kind == UserDefinedTypeKind::Enum {
                    let Some(labels) = cache.enum_labels(oid) else {
                        return Err(UserDefinedTypeError::EnumLabelsMissing { name, schema });
                    };
                    Some(Arc::clone(labels))
                } else {
                    None
                };
                let composite = if kind == UserDefinedTypeKind::Composite {
                    let Some(composite) = cache
                        .pg_type(oid)
                        .and_then(|pg_type| PgDataType::from_type(pg_type, -1, cache, 0))
                    else {
                        return Err(UserDefinedTypeError::CompositeAttributesMissing {
                            name,
                            schema,
                        });
                    };
                    Some(composite)
                } else {
                    None
                };
                Ok(Self {
                    name,
                    schema,
                    kind,
                    enum_labels,
                    composite,
                    oid,
                })
            })
            .collect()
    }
}

/// The `pg_type` columns a user-defined type reads, its OID, name, schema
/// and `typtype`.
pub(crate) type UserDefinedTypeRow = (u32, String, String, String);
