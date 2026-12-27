//! The `DatabaseLike` catalog a `PostgreSQL` connection is read into.

use std::{borrow::Cow, collections::HashMap, sync::Arc};

use sql_traits::structs::{GenericDB, SchemaProfile, generic_db::OwnedObject};

use crate::dialect::PostgresDialect;
use crate::model_metadata::{
    DomainMetadata, OnMaterializedView, PgCastEntry, PgCheckConstraint, PgColumn, PgColumnGrant,
    PgDataType, PgDomainEntry, PgExtensionEntry, PgForeignKey, PgFunction, PgIndexEntry,
    PgOperatorEntry, PgPolicy, PgRoleMembership, PgRuleEntry, PgSchema, PgSequenceEntry, PgTable,
    PgTableGrant, PgUserDefinedType, PgViewDefinition, TableMetadata, TriggerMetadata,
};
use crate::models::PgRole;
mod key_column_usage_metadata;
pub use key_column_usage_metadata::KeyColumnUsageMetadata;
mod pg_proc_metadata;
pub use pg_proc_metadata::{ExecuteHolder, PgProcMetadata};
mod acl_column_grant;
pub use acl_column_grant::AclColumnGrant;
mod acl_extension_grant;
pub use acl_extension_grant::AclExtensionGrant;
mod acl_schema_grant;
pub use acl_schema_grant::AclSchemaGrant;
mod acl_table_grant;
pub use acl_table_grant::AclTableGrant;
mod builtin_rows;
pub(crate) use builtin_rows::RowScope;
mod assembly;
mod catalog_cache;
mod catalog_reach;
mod catalog_versions;
mod partial_read;
pub(crate) use catalog_cache::catalog_origin;
pub use catalog_cache::{CatalogCache, CompositeAttribute, FIRST_NORMAL_OBJECT_ID};
mod extension_grant_rows;
mod server_version;
mod shared_objects;
pub(crate) use shared_objects::ParsedTexts;
pub use shared_objects::PgSharedObjects;
mod relation_filter;
pub(crate) use relation_filter::RelationFilter;
mod type_facts;
mod written_collation;
mod written_type;
pub use server_version::ServerVersion;
mod version_catalog;
pub use version_catalog::VersionCatalog;

mod builder;
pub use builder::{PgDatabaseBuildError, PgDieselDatabaseBuilder};
mod catalog_rows;
pub use catalog_rows::{CATALOG_ROWS_FORMAT_VERSION, PgCatalogRows, PgCatalogRowsHeader};

/// Loaded operator, cast and type catalogs, including an explicitly loaded empty catalog.
#[derive(Debug, Default)]
pub struct PgCatalogMetadata {
    /// The functions `initdb` creates, by OID.
    builtin_functions: Arc<HashMap<u32, Arc<PgFunction>>>,
    /// Every other function the database lists, by OID.
    functions: Arc<HashMap<u32, Arc<PgFunction>>>,
    /// The operator signatures loaded from `pg_operator`.
    operators: Arc<Vec<PgOperatorEntry>>,
    /// The casts loaded from `pg_cast`.
    casts: Arc<Vec<PgCastEntry>>,
    /// The conversion facts loaded from `pg_type`.
    types: type_facts::PgTypeCatalog,
    /// Every domain a type may name, sorted by schema and name.
    domains: Arc<[CatalogDomain]>,
    /// The node trees and identities captured for stored expressions.
    pub(crate) stored: Arc<crate::model_metadata::StoredExpressions>,
    /// The catalog rows the read built its data types from, which types
    /// written in statement text are built from too.
    cache: CatalogCache,
    /// The version of the server the catalog was read from, `None` for a
    /// catalog read from none.
    server: Option<ServerVersion>,
}

/// A domain of the catalog, of any schema.
#[derive(Debug)]
struct CatalogDomain {
    /// The domain, the one the database lists when its schema was read.
    entry: Arc<PgDomainEntry>,
    /// What the catalog records about a domain the database does not list,
    /// as its schema was not read.
    unlisted: Option<DomainMetadata>,
}

impl PgCatalogMetadata {
    /// Returns the function `oid` identifies, the one the database lists.
    pub(crate) fn function(&self, oid: u32) -> Option<&PgFunction> {
        self.functions
            .get(&oid)
            .or_else(|| self.builtin_functions.get(&oid))
            .map(Arc::as_ref)
    }

    /// Returns the domain stored under `schema` and `name`.
    pub(crate) fn domain(&self, schema: &str, name: &str) -> Option<&PgDomainEntry> {
        self.catalog_domain(schema, name)
            .map(|domain| domain.entry.as_ref())
    }

    /// Returns what the catalog records about `domain`, or `None` for a
    /// domain the database lists or a copy of one.
    pub(crate) fn unlisted_domain_metadata(
        &self,
        domain: &PgDomainEntry,
    ) -> Option<&DomainMetadata> {
        self.catalog_domain(domain.schema(), domain.name())
            .filter(|held| std::ptr::eq(held.entry.as_ref(), domain))?
            .unlisted
            .as_ref()
    }

    /// Finds the domain stored under `schema` and `name`.
    fn catalog_domain(&self, schema: &str, name: &str) -> Option<&CatalogDomain> {
        self.domains
            .binary_search_by(|domain| {
                (domain.entry.schema(), domain.entry.name()).cmp(&(schema, name))
            })
            .ok()
            .map(|index| &self.domains[index])
    }
}

/// The kinds of schema object a database read through `pg_catalog` holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PgDieselProfile;

impl SchemaProfile for PgDieselProfile {
    type Cast = PgCastEntry;
    type CheckConstraint = PgCheckConstraint;
    type Column = PgColumn;
    type ColumnGrant = PgColumnGrant;
    type DataType = PgDataType;
    type Dialect = PostgresDialect;
    type Domain = PgDomainEntry;
    type ExclusionIndex = PgIndexEntry;
    type Extension = PgExtensionEntry;
    type ForeignKey = PgForeignKey;
    type Function = PgFunction;
    type Index = PgIndexEntry;
    type Ingestion = Option<Arc<PgCatalogMetadata>>;
    type MaterializedView = PgViewDefinition;
    type MaterializedViewIndex = PgIndexEntry<OnMaterializedView>;
    type Operator = PgOperatorEntry;
    type Policy = PgPolicy;
    type Role = PgRole;
    type RoleMembership = PgRoleMembership;
    type Rule = PgRuleEntry;
    type Schema = PgSchema;
    type Sequence = PgSequenceEntry;
    type Table = PgTable;
    type TableGrant = PgTableGrant;
    type Trigger = TriggerMetadata;
    type UniqueIndex = PgIndexEntry;
    type UserDefinedType = PgUserDefinedType;
    type View = PgViewDefinition;

    fn default_ingestion(_dialect: &Self::Dialect) -> Self::Ingestion {
        None
    }

    fn operators<'a>(
        _dialect: &'a Self::Dialect,
        ingestion: &'a Self::Ingestion,
    ) -> Option<impl Iterator<Item = &'a Self::Operator>>
    where
        Self::Operator: 'a,
    {
        ingestion.as_ref().map(|catalog| catalog.operators.iter())
    }

    fn casts<'a>(
        _dialect: &'a Self::Dialect,
        ingestion: &'a Self::Ingestion,
    ) -> Option<impl Iterator<Item = &'a Self::Cast>>
    where
        Self::Cast: 'a,
    {
        ingestion.as_ref().map(|catalog| catalog.casts.iter())
    }

    fn type_facts<'a>(
        database: &'a GenericDB<Self>,
        ingestion: &'a Self::Ingestion,
        type_name: sql_traits::structs::TargetName<'_>,
    ) -> Option<sql_traits::structs::TypeFacts<'a>> {
        ingestion.as_ref()?.types.find(database, &type_name)
    }

    /// Builds the type `written` names along `search_path` as a column's
    /// declared type is built.
    fn written_data_type<'a, S: AsRef<str>>(
        database: &'a GenericDB<Self>,
        written: &'a sqlparser::ast::DataType,
        search_path: &[(S, bool)],
    ) -> Cow<'a, Self::DataType> {
        Cow::Owned(written_type::written_data_type(
            database,
            written,
            search_path,
        ))
    }

    /// Resolves `name` along the database's search path to the
    /// `pg_collation` row the read kept.
    fn collation_named<'a>(
        database: &'a GenericDB<Self>,
        ingestion: &'a Self::Ingestion,
        name: &'a sqlparser::ast::ObjectName,
    ) -> sql_traits::traits::ColumnCollation<'a> {
        written_collation::collation_named(database, ingestion.as_deref(), name)
    }

    /// The schemas a fresh read of this profile starts with, none, since the
    /// catalog read adds every schema `pg_namespace` holds.
    fn initial_schemas(
        _dialect: &Self::Dialect,
    ) -> impl IntoIterator<Item = (Arc<Self::Schema>, ())> {
        core::iter::empty()
    }

    fn is_foreign_table(metadata: &TableMetadata) -> bool {
        metadata.foreign_source().is_some()
    }

    fn owner_names(object: OwnedObject<'_, Self>, sink: &mut dyn FnMut(&str)) {
        match object {
            OwnedObject::TableGrant(grant) => {
                if let Some(name) = grant.relation_name() {
                    sink(name);
                }
            }
            OwnedObject::ColumnGrant(grant) => sink(grant.relation_name()),
            OwnedObject::Column(column) => sink(column.table_name()),
            OwnedObject::Index(index)
            | OwnedObject::UniqueIndex(index)
            | OwnedObject::ExclusionIndex(index) => {
                sink(index.name());
                sink(index.relation_name());
            }
            OwnedObject::MaterializedViewIndex(index) => {
                sink(index.name());
                sink(index.relation_name());
            }
            OwnedObject::ForeignKey(key) => sink(&key.model().table_name),
            OwnedObject::CheckConstraint(constraint) => sink(constraint.table().name()),
        }
    }

    fn owner(object: OwnedObject<'_, Self>) -> Option<(Option<&str>, &str)> {
        let (schema, name) = match object {
            OwnedObject::Column(column) => (column.table_schema(), column.table_name()),
            OwnedObject::Index(index)
            | OwnedObject::UniqueIndex(index)
            | OwnedObject::ExclusionIndex(index) => (index.schema(), index.relation_name()),
            OwnedObject::MaterializedViewIndex(index) => (index.schema(), index.relation_name()),
            OwnedObject::ForeignKey(key) => {
                let model = key.model();
                (model.table_schema.as_str(), model.table_name.as_str())
            }
            OwnedObject::CheckConstraint(constraint) => {
                (constraint.table().schema(), constraint.table().name())
            }
            OwnedObject::TableGrant(_) | OwnedObject::ColumnGrant(_) => return None,
        };
        Some((Some(schema), name))
    }
}

/// Type alias representing a `PostgreSQL` database with loaded metadata.
pub type PgDieselDatabase = GenericDB<PgDieselProfile>;
