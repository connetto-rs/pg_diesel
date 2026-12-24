//! The rows a catalog read fetches, which assemble into a
//! [`PgDieselDatabase`] with no connection.

use std::{collections::HashMap, convert::Infallible, sync::Arc};

use diesel::{
    PgConnection, RunQueryDsl,
    sql_types::{Array, Nullable, Text},
};
use sql_traits::structs::{
    AggregateKind, IdentifierCase,
    generic_db::GenericDBBuilder,
    metadata::{ExpressionCalls, FunctionsByName},
};
use sqlparser::{
    ast::{Action, Expr, Ident, Owner},
    dialect::PostgreSqlDialect,
    parser::Parser,
};

use crate::cached_sql::{cached_sql, namespace_name};
use crate::{
    PgDieselDatabase,
    database::{
        AclColumnGrant, AclExtensionGrant, AclSchemaGrant, AclTableGrant, CatalogCache,
        CatalogDomain, FIRST_NORMAL_OBJECT_ID, PgCatalogMetadata, PgDatabaseBuildError,
        PgSharedObjects, ServerVersion,
        catalog_cache::CatalogCacheRows,
        type_facts::{PgTypeCatalog, TypeFactsRows},
    },
    dialect::PostgresDialect,
    impls::string_to_action,
    model_metadata::{
        BoundBody, BoundBodyError, DomainMetadata, DomainRows, IndexMetadata, IndexedRelation,
        MembershipGrant, PgCastEntry, PgColumnGrant, PgDomainEntry, PgExtensionEntry,
        PgExtensionGrant, PgFunction, PgIndexEntry, PgOperatorEntry, PgPolicy, PgRoleMembership,
        PgRuleEntry, PgSchema, PgSequenceEntry, PgTable, PgTableGrant, PgUserDefinedType,
        PgViewDefinition, PrintedDefinition, RuleRow, SequenceRows, StoredExpressionRows,
        TriggerMetadata, TriggerRow, UserDefinedTypeMetadata, UserDefinedTypeRow, ViewFacts,
        catalog_identity::CatalogObjects, parse_printed_expressions, visible_sources,
    },
    models::{
        BoundDefinitionRow, LoadedTable, PgCast, PgDbRoleSetting, PgMatview, PgOperator, PgProc,
        PgRole, PgView, ProcAclEntry, RelationIndexRows, Table, TableCatalogRows, TableRows,
        aggregate_kind,
    },
};

/// The version of the shape of [`PgCatalogRows`], which a row set carries in
/// its header and assembly requires to match.
pub const CATALOG_ROWS_FORMAT_VERSION: u32 = 12;

/// Where a row set was read from and in which shape.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct PgCatalogRowsHeader {
    /// The [`CATALOG_ROWS_FORMAT_VERSION`] of the build that fetched the rows.
    format_version: u32,
    /// The git revision of the `pg_diesel` build that fetched the rows,
    /// `None` when it was built from sources without git metadata.
    pg_diesel_revision: Option<String>,
    /// The version of the server the rows were read from.
    server_version: ServerVersion,
    /// The schemas the reading session resolved unqualified names in, which
    /// is the path `pg_get_expr` left names unqualified under.
    search_path: Vec<String>,
    /// The database the reading session was connected to.
    database: String,
    /// The role the reading session ran as.
    role: String,
    /// The name of the reading session's temporary schema, `None` when the
    /// session had none.
    temporary_schema: Option<String>,
}

impl PgCatalogRowsHeader {
    /// Reads the header of a row set from the session behind `connection`,
    /// a server of `server_version`.
    ///
    /// # Errors
    ///
    /// Returns a `diesel::result::Error` if a query fails.
    pub(super) fn fetch(
        connection: &mut PgConnection,
        server_version: ServerVersion,
    ) -> Result<Self, diesel::result::Error> {
        let search_path: Vec<String> = diesel::select(cached_sql::<Array<Text>>(concat!(
            "ARRAY(SELECT ",
            namespace_name!("namespace"),
            "::text FROM unnest(current_schemas(false)) WITH ORDINALITY AS path (schema, ordinal) \
             INNER JOIN pg_catalog.pg_namespace AS namespace ON namespace.nspname = path.schema \
             ORDER BY path.ordinal)"
        )))
        .get_result(connection)?;
        let (database, role, temporary_schema): (String, String, Option<String>) =
            diesel::select((
                cached_sql::<Text>("current_database()::text"),
                cached_sql::<Text>("current_user::text"),
                cached_sql::<Nullable<Text>>(
                    "(SELECT namespace.nspname::text FROM pg_catalog.pg_namespace AS namespace \
                     WHERE namespace.oid = pg_catalog.pg_my_temp_schema())",
                ),
            ))
            .get_result(connection)?;
        Ok(Self {
            format_version: CATALOG_ROWS_FORMAT_VERSION,
            pg_diesel_revision: option_env!("PG_DIESEL_REVISION").map(ToOwned::to_owned),
            server_version,
            search_path,
            database,
            role,
            temporary_schema,
        })
    }

    /// Returns the [`CATALOG_ROWS_FORMAT_VERSION`] of the build that fetched
    /// the rows.
    #[must_use]
    pub fn format_version(&self) -> u32 {
        self.format_version
    }

    /// Returns the git revision of the `pg_diesel` build that fetched the
    /// rows, `None` when it was built from sources without git metadata.
    #[must_use]
    pub fn pg_diesel_revision(&self) -> Option<&str> {
        self.pg_diesel_revision.as_deref()
    }

    /// Returns the version of the server the rows were read from.
    #[must_use]
    pub fn server_version(&self) -> ServerVersion {
        self.server_version
    }

    /// Returns the schemas the reading session resolved unqualified names
    /// in, in path order.
    #[must_use]
    pub fn search_path(&self) -> &[String] {
        &self.search_path
    }

    /// Returns the database the reading session was connected to.
    #[must_use]
    pub fn database(&self) -> &str {
        &self.database
    }

    /// Returns the name of the reading session's temporary schema, `None`
    /// when the session had none.
    #[must_use]
    pub fn temporary_schema(&self) -> Option<&str> {
        self.temporary_schema.as_deref()
    }

    /// Returns the role the reading session ran as.
    #[must_use]
    pub fn role(&self) -> &str {
        &self.role
    }
}

/// What a builder was asked to read.
#[derive(Debug, Clone)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub(super) struct RowSelection {
    /// The catalog (database) name the database is built under.
    pub(super) catalog: String,
    /// The schemas read.
    pub(super) schemas: Vec<String>,
    /// The `(schema, table)` names a table selection restricted the read
    /// to, sorted, `None` when every table was read.
    pub(super) tables: Option<Vec<(String, String)>>,
    /// The types whose columns are left out.
    pub(super) denylist_types: Vec<String>,
}

/// The `pg_proc` rows and the rows describing them, as fetched.
#[derive(Debug)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub(super) struct FunctionRows {
    /// The functions read.
    pub(super) functions: Vec<PgProc>,
    /// One entry per `EXECUTE` grant their `proacl` records.
    pub(super) execute_grants: Vec<ProcAclEntry>,
    /// The definition `pg_get_functiondef` prints for each function whose
    /// body `PostgreSQL` bound at creation, beside its OID and the relations
    /// it names that the path it was printed under makes visible.
    pub(super) bound_definitions: Vec<BoundDefinitionRow>,
    /// The argument defaults `pg_get_expr` prints, beside the function's OID.
    pub(super) argument_defaults: Vec<(u32, String)>,
    /// One `(function, reached)` OID pair per function a bound body reached.
    pub(super) bound_dependencies: Vec<(u32, u32)>,
    /// Each aggregate's OID, `aggkind` and `aggnumdirectargs`.
    pub(super) aggregate_kinds: Vec<(u32, String, i16)>,
    /// One `(function, extension name)` pair per function an extension's
    /// install script created.
    pub(super) extension_memberships: Vec<(u32, String)>,
    /// The privileges each holder had on an extension's function once the
    /// extension was installed.
    pub(super) extension_grants: Vec<AclExtensionGrant>,
    /// One `(function, description)` pair per documented function.
    pub(super) descriptions: Vec<(u32, String)>,
}

/// One view or materialized view's OID, schema, name, `reloptions`, the
/// privileges its owner's own ACL entry holds, its `COMMENT ON` text, and
/// the names of the relations its definition reads that are visible on the
/// path it was printed under and their schemas as `quote_ident` prints
/// them, pairwise.
pub(super) type ViewFactsRow = (
    u32,
    String,
    String,
    Option<Vec<String>>,
    Vec<String>,
    Option<String>,
    Vec<String>,
    Vec<String>,
);

/// Every catalog row a [`PgDieselDatabase`] is assembled from, beside the
/// header saying where it was read.
///
/// [`PgDieselDatabaseBuilder::fetch`](super::PgDieselDatabaseBuilder::fetch)
/// reads it, and [`PgDieselDatabase::try_from`] assembles it with no
/// connection. With the `serde` feature it serializes in any serde format,
/// each collection being a list of rows in the order the server returned
/// them.
#[derive(Debug)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct PgCatalogRows {
    /// Where the rows were read from and in which shape.
    pub(super) header: PgCatalogRowsHeader,
    /// What the builder was asked to read.
    pub(super) selection: RowSelection,
    /// The schemas read.
    pub(super) schemas: Vec<PgSchema>,
    /// The tables read.
    pub(super) tables: Vec<Table>,
    /// The catalog rows of the tables read.
    pub(super) table_rows: TableCatalogRows,
    /// What `pg_class` records about each view and materialized view.
    pub(super) view_facts: Vec<ViewFactsRow>,
    /// The rows the catalog cache answers from.
    pub(super) cache: CatalogCacheRows,
    /// Every role.
    pub(super) roles: Vec<PgRole>,
    /// The functions read and the rows describing them.
    pub(super) functions: FunctionRows,
    /// The operators read, ordered by OID.
    pub(super) operators: Vec<PgOperator>,
    /// Every cast.
    pub(super) casts: Vec<PgCast>,
    /// The server facts type conversion reads.
    pub(super) type_facts: TypeFactsRows,
    /// The sequences of the schemas read.
    pub(super) sequences: SequenceRows,
    /// The `COMMENT ON` text of each relation, by OID.
    pub(super) relation_descriptions: Vec<(u32, String)>,
    /// The `COMMENT ON` text of each type, by OID.
    pub(super) type_descriptions: Vec<(u32, String)>,
    /// The `COMMENT ON` text of each constraint, by OID.
    pub(super) constraint_descriptions: Vec<(u32, String)>,
    /// The name of the extension each member relation belongs to, by the
    /// relation's OID.
    pub(super) relation_extensions: Vec<(u32, String)>,
    /// The privileges each holder had on an extension's table or view, or on
    /// a column of it, once the extension was installed.
    pub(super) relation_extension_grants: Vec<AclExtensionGrant>,
    /// The name of the extension each member type belongs to, by the type's
    /// OID.
    pub(super) type_extensions: Vec<(u32, String)>,
    /// The views of the schemas read.
    pub(super) views: Vec<PgView>,
    /// The materialized views of the schemas read.
    pub(super) materialized_views: Vec<PgMatview>,
    /// The attributes and indexes of the materialized views.
    pub(super) materialized_view_indexes: RelationIndexRows,
    /// The rules of the relations read.
    pub(super) rules: Vec<RuleRow>,
    /// The triggers of the relations read.
    pub(super) triggers: Vec<TriggerRow>,
    /// Every extension.
    pub(super) extensions: Vec<PgExtensionEntry>,
    /// The domains of every schema.
    pub(super) domains: DomainRows,
    /// The user-defined types of the schemas read.
    pub(super) user_defined_types: Vec<UserDefinedTypeRow>,
    /// One `(member, role)` OID pair per role membership.
    pub(super) memberships: Vec<(u32, u32)>,
    /// One row per membership grant.
    pub(super) membership_grants: Vec<MembershipGrant>,
    /// The role settings reaching the database read.
    pub(super) role_settings: Vec<PgDbRoleSetting>,
    /// The privileges the relations' ACLs grant.
    pub(super) table_grants: Vec<AclTableGrant>,
    /// The privileges the schemas' ACLs grant.
    pub(super) schema_grants: Vec<AclSchemaGrant>,
    /// The privileges the columns' ACLs grant.
    pub(super) column_grants: Vec<AclColumnGrant>,
    /// The node trees and identities of stored expressions.
    pub(super) stored: StoredExpressionRows,
}

impl PgCatalogRows {
    /// Returns where the rows were read from and in which shape.
    #[must_use]
    pub fn header(&self) -> &PgCatalogRowsHeader {
        &self.header
    }

    /// Returns the schemas the read was restricted to.
    #[must_use]
    pub fn schemas(&self) -> &[String] {
        &self.selection.schemas
    }

    /// Returns the `(schema, table)` names a table selection restricted the
    /// read to, sorted, or `None` when every table of the schemas was read.
    #[must_use]
    pub fn table_selection(&self) -> Option<&[(String, String)]> {
        self.selection.tables.as_deref()
    }
}

/// The full privilege set a `GRANT ALL` on a relation of kind `relkind`
/// materializes on a server of `version`, empty when the kind is no relation
/// the grant reaches.
fn all_privileges_for(relkind: &str, version: ServerVersion) -> &'static [&'static str] {
    match relkind {
        "r" | "p" | "v" | "m" | "f" => version.table_privileges(),
        "S" => &PgSequenceEntry::ALL_PRIVILEGES,
        _ => &[],
    }
}

/// The action a schema privilege `aclexplode` lists names, or `None` for one
/// the AST has no action for.
fn schema_action(privilege: &str) -> Option<Action> {
    match privilege {
        "USAGE" => Some(Action::Usage),
        "CREATE" => Some(Action::Create { obj_type: None }),
        _ => None,
    }
}

/// Returns `expression`'s calls resolved against `functions` under
/// `search_path`, or no calls for an absent expression.
fn expression_calls(
    expression: Option<&Expr>,
    functions: &FunctionsByName<PgFunction>,
    search_path: &[(&str, bool)],
) -> ExpressionCalls<PgFunction> {
    expression.map_or_else(ExpressionCalls::default, |expression| {
        ExpressionCalls::resolve(
            expression,
            functions,
            search_path,
            IdentifierCase::AsWritten,
        )
    })
}

/// Returns the metadata of `index`, defined on `relation` and documented by
/// `description`, with the calls of its key and predicate resolved against
/// `functions` under `search_path`.
fn index_metadata<On: IndexedRelation>(
    index: &PgIndexEntry<On>,
    relation: &Arc<On::Relation>,
    description: Option<String>,
    functions: &FunctionsByName<PgFunction>,
    search_path: &[(&str, bool)],
) -> IndexMetadata<On> {
    let key_calls = expression_calls(Some(index.expression()), functions, search_path);
    let predicate_calls = expression_calls(index.predicate(), functions, search_path);
    IndexMetadata::new(Arc::clone(relation))
        .with_calls(key_calls, predicate_calls)
        .with_description(description)
}

/// Returns the pinned functions the calls of the bound body `body` reach,
/// resolved against `functions` under the empty path `pg_get_functiondef`
/// printed its definition under.
///
/// # Errors
///
/// Returns why no body was read from a definition that holds none.
fn bound_calls(
    body: &BoundBody,
    functions: &FunctionsByName<PgFunction>,
) -> Result<Vec<u32>, BoundBodyError> {
    let calls = match body {
        BoundBody::Return(expression) => {
            ExpressionCalls::resolve(&**expression, functions, &[], IdentifierCase::AsWritten)
        }
        BoundBody::Atomic(statements) => {
            ExpressionCalls::resolve(statements, functions, &[], IdentifierCase::AsWritten)
        }
        BoundBody::Unread { error, .. } => return Err(error.clone()),
    };
    let mut pinned: Vec<u32> = Vec::new();
    for function in calls.functions() {
        if function.oid() < FIRST_NORMAL_OBJECT_ID && !pinned.contains(&function.oid()) {
            pinned.push(function.oid());
        }
    }
    Ok(pinned)
}

/// Returns the defaults of `function`'s trailing input arguments from
/// `printed`, the list `pg_get_expr` prints for its `proargdefaults`.
///
/// # Errors
///
/// Returns [`PgDatabaseBuildError::UnparsableArgumentDefaults`] when
/// `printed` is no comma-separated list of expressions.
fn parse_argument_defaults(
    function: &PgFunction,
    printed: impl AsRef<str> + Into<String>,
) -> Result<Vec<Expr>, PgDatabaseBuildError> {
    parse_printed_expressions(printed.as_ref()).map_err(|source| {
        PgDatabaseBuildError::UnparsableArgumentDefaults {
            function: format!("{}.{}", function.schema(), function.model().proname),
            printed: printed.into(),
            source,
        }
    })
}

/// The OID and the facts of each view and materialized view, by the schema
/// and name `pg_class` records the relation under.
type ViewFactsByName = HashMap<(String, String), (u32, ViewFacts)>;

/// Indexes the view facts `rows` by the schema and name `pg_class` records
/// each relation under, with the owner's privileges in the order a server
/// of `version` lists table privileges, read by a session whose temporary
/// schema is `temporary_schema`. The extension of each member view is taken
/// out of `extensions`, and the privileges it was installed with out of
/// `extension_grants`.
fn view_facts_by_name(
    rows: Vec<ViewFactsRow>,
    extensions: &mut HashMap<u32, String>,
    extension_grants: &mut HashMap<u32, Vec<PgExtensionGrant>>,
    version: ServerVersion,
    temporary_schema: Option<&Arc<str>>,
) -> ViewFactsByName {
    rows.into_iter()
        .map(
            |(oid, schema, name, options, held, description, source_names, source_schemas)| {
                let owner_privileges = version
                    .table_privileges()
                    .iter()
                    .filter(|privilege| held.iter().any(|entry| entry == *privilege))
                    .filter_map(|privilege| string_to_action(privilege))
                    .collect();
                let facts = ViewFacts {
                    options: options.unwrap_or_default(),
                    owner_privileges,
                    description,
                    extension: extensions.remove(&oid),
                    extension_grants: extension_grants.remove(&oid).unwrap_or_default(),
                    unqualified_sources: visible_sources(source_names, &source_schemas),
                    temporary_schema: temporary_schema.map(Arc::clone),
                };
                ((schema, name), (oid, facts))
            },
        )
        .collect()
}

/// Takes the OID and what `pg_class` records about the relation of the
/// given schema and name out of `facts`, no OID and no facts when it
/// recorded no such relation.
fn view_facts_for(
    facts: &mut ViewFactsByName,
    schema: Option<&str>,
    name: Option<&str>,
) -> (Option<u32>, ViewFacts) {
    schema
        .zip(name)
        .and_then(|(schema, name)| facts.remove(&(schema.to_owned(), name.to_owned())))
        .map_or_else(Default::default, |(oid, facts)| (Some(oid), facts))
}

impl TryFrom<PgCatalogRows> for PgDieselDatabase {
    type Error = PgDatabaseBuildError;

    fn try_from(rows: PgCatalogRows) -> Result<Self, Self::Error> {
        rows.assemble(&mut PgSharedObjects::default())
    }
}

impl PgCatalogRows {
    /// Assembles the database these rows describe, with no connection,
    /// holding every object `shared` holds unchanged from the last read
    /// assembled with it.
    ///
    /// The database is the one [`PgDieselDatabase::try_from`] answers.
    ///
    /// # Errors
    ///
    /// Returns [`PgDatabaseBuildError::RowFormatVersion`] when the rows have
    /// another format than [`CATALOG_ROWS_FORMAT_VERSION`], and another
    /// [`PgDatabaseBuildError`] when a row cannot be represented.
    #[expect(
        clippy::too_many_lines,
        reason = "assembly adds every kind of catalog object to one builder in dependency order"
    )]
    pub fn assemble(
        self,
        shared: &mut PgSharedObjects,
    ) -> Result<PgDieselDatabase, PgDatabaseBuildError> {
        let PgCatalogRows {
            header,
            selection,
            schemas,
            tables,
            table_rows,
            view_facts,
            cache,
            roles,
            functions,
            operators,
            casts,
            type_facts,
            sequences,
            relation_descriptions,
            type_descriptions,
            constraint_descriptions,
            relation_extensions,
            relation_extension_grants,
            type_extensions,
            views,
            materialized_views,
            materialized_view_indexes,
            rules,
            triggers,
            extensions,
            domains,
            user_defined_types,
            memberships,
            membership_grants,
            role_settings,
            table_grants,
            schema_grants,
            column_grants,
            stored,
        } = self;
        if header.format_version != CATALOG_ROWS_FORMAT_VERSION {
            return Err(PgDatabaseBuildError::RowFormatVersion {
                found: header.format_version,
                expected: CATALOG_ROWS_FORMAT_VERSION,
            });
        }
        shared.begin_read();
        let version = header.server_version;
        let temporary_schema: Option<Arc<str>> = header.temporary_schema.map(Arc::from);
        let mut generic_builder = GenericDBBuilder::new(selection.catalog.clone(), PostgresDialect);
        for schema in schemas {
            generic_builder = generic_builder.add_schema(Arc::new(schema), ());
        }
        let mut table_rows = TableRows::from_rows(table_rows);
        let mut relation_extensions: HashMap<u32, String> =
            relation_extensions.into_iter().collect();
        let mut relation_extension_grants = PgExtensionGrant::by_object(relation_extension_grants)?;
        let mut type_extensions: HashMap<u32, String> = type_extensions.into_iter().collect();
        let mut view_facts = view_facts_by_name(
            view_facts,
            &mut relation_extensions,
            &mut relation_extension_grants,
            version,
            temporary_schema.as_ref(),
        );
        let cache = CatalogCache::from_rows(cache, shared);

        let owned_search_path: Vec<(String, bool)> = header
            .search_path
            .into_iter()
            .map(|schema| (schema, true))
            .collect();
        let search_path: Vec<(&str, bool)> = owned_search_path
            .iter()
            .map(|(schema, quoted)| (schema.as_str(), *quoted))
            .collect();

        let roles: Vec<Arc<PgRole>> = roles
            .into_iter()
            .map(|role| shared.share(role.oid, role))
            .collect();

        // Functions come first: other objects reference them.
        let mut function_acls = functions.execute_grants.into_iter().fold(
            HashMap::<u32, Vec<crate::models::ProcAclEntry>>::new(),
            |mut acls, entry| {
                acls.entry(entry.function_oid).or_default().push(entry);
                acls
            },
        );
        let mut bound_definitions: HashMap<u32, (String, Vec<String>, Vec<String>)> = functions
            .bound_definitions
            .into_iter()
            .map(|(function, definition, names, schemas)| (function, (definition, names, schemas)))
            .collect();
        let mut argument_defaults: HashMap<u32, String> =
            functions.argument_defaults.into_iter().collect();
        let mut bound_dependencies = functions.bound_dependencies.into_iter().fold(
            HashMap::<u32, Vec<u32>>::new(),
            |mut reached, (function, called)| {
                reached.entry(function).or_default().push(called);
                reached
            },
        );
        let mut aggregate_kinds: HashMap<u32, AggregateKind> = functions
            .aggregate_kinds
            .into_iter()
            .map(|(function, kind, direct_arguments)| {
                (function, aggregate_kind(&kind, direct_arguments))
            })
            .collect();
        // PostgreSQL lets a function belong to one extension at most.
        let mut extension_memberships: HashMap<u32, String> =
            functions.extension_memberships.into_iter().collect();
        let mut function_extension_grants =
            PgExtensionGrant::by_object(functions.extension_grants)?;
        let mut descriptions: HashMap<u32, String> = functions.descriptions.into_iter().collect();
        let mut loaded = Vec::with_capacity(functions.functions.len());
        for function in functions.functions {
            let acls = function_acls.remove(&function.oid);
            let metadata = crate::database::PgProcMetadata::new(&function, &cache, acls.as_deref())
                .with_aggregate_kind(aggregate_kinds.remove(&function.oid))
                .with_extension(extension_memberships.remove(&function.oid))
                .with_extension_grants(
                    function_extension_grants
                        .remove(&function.oid)
                        .unwrap_or_default(),
                )
                .with_description(descriptions.remove(&function.oid));
            let schema = cache
                .namespace(function.pronamespace)
                .unwrap_or_default()
                .to_owned();
            let language = cache.language(function.prolang).map(ToOwned::to_owned);
            let definition = bound_definitions.remove(&function.oid);
            let defaults = argument_defaults.remove(&function.oid);
            let mut pg_function = PgFunction::new(function, schema, language);
            if let Some((definition, names, schemas)) = definition {
                let printed = PrintedDefinition {
                    text: definition,
                    sources: visible_sources(names, &schemas),
                    temporary_schema: temporary_schema.clone(),
                };
                let Ok(body) = shared.bound_bodies.parsed(printed, |printed| {
                    Ok::<_, Infallible>(BoundBody::read(printed))
                });
                pg_function = pg_function.with_bound_body(body);
            }
            if let Some(printed) = defaults {
                let parsed = shared
                    .argument_defaults
                    .parsed(printed, |printed| {
                        parse_argument_defaults(&pg_function, printed.as_str())
                    })
                    .map_err(|(_, error)| error)?;
                pg_function = pg_function.with_shared_argument_defaults(parsed);
            }
            loaded.push((shared.share(pg_function.oid(), pg_function), metadata));
        }
        let functions = shared.share(
            (),
            loaded
                .iter()
                .map(|(function, _)| (function.oid(), Arc::clone(function)))
                .collect::<HashMap<u32, Arc<PgFunction>>>(),
        );
        let functions_by_name: FunctionsByName<PgFunction> = loaded
            .iter()
            .map(|(function, _)| Arc::clone(function))
            .collect();
        for (function, metadata) in loaded {
            let recorded = bound_dependencies
                .remove(&function.oid())
                .unwrap_or_default();
            let metadata = match function.bound_body() {
                Some(body) => metadata.with_bound_functions(
                    bound_calls(body, &functions_by_name)
                        .map(|pinned| {
                            let mut reached = recorded;
                            for oid in pinned {
                                if !reached.contains(&oid) {
                                    reached.push(oid);
                                }
                            }
                            reached
                        })
                        .map_err(|error| error.to_string()),
                ),
                None => metadata,
            };
            let metadata = shared.share(function.oid(), metadata);
            generic_builder = generic_builder.add_function(function, metadata);
        }
        let (operators, casts, types) = {
            let mut objects = CatalogObjects::new(&cache, &functions, shared);
            (
                PgOperatorEntry::from_models(operators, &mut objects)?,
                PgCastEntry::from_models(casts, &mut objects)?,
                PgTypeCatalog::from_rows(type_facts, &cache, &mut objects)?,
            )
        };
        let sequences: Vec<Arc<PgSequenceEntry>> = PgSequenceEntry::from_rows(sequences)
            .into_iter()
            .map(|sequence| shared.share(sequence.oid(), sequence))
            .collect();
        let identity_sequences = PgSequenceEntry::identity_sequences(&sequences);
        let mut relation_descriptions: HashMap<u32, String> =
            relation_descriptions.into_iter().collect();
        let mut type_descriptions: HashMap<u32, String> = type_descriptions.into_iter().collect();
        let mut constraint_descriptions: HashMap<u32, String> =
            constraint_descriptions.into_iter().collect();

        let mut loaded_tables = Vec::with_capacity(tables.len());
        for row in tables {
            let oid = table_rows
                .oid(&row)
                .ok_or(diesel::result::Error::NotFound)?;
            let facts = table_rows
                .facts
                .get(&oid)
                .ok_or(diesel::result::Error::NotFound)?;
            loaded_tables.push((oid, shared.share(oid, PgTable::new(row, facts)?)));
        }

        loaded_tables.sort_by(|(_, left), (_, right)| {
            (left.schema(), left.name()).cmp(&(right.schema(), right.name()))
        });

        let mut policies_by_role: HashMap<String, Vec<Arc<PgPolicy>>> = HashMap::new();

        for (table_oid, table) in loaded_tables {
            let LoadedTable {
                metadata: table_metadata,
                foreign_keys,
                policies,
            } = table.metadata(
                &mut table_rows,
                version,
                &selection.denylist_types,
                &cache,
                shared,
            )?;

            for column in table_metadata.column_arcs() {
                let metadata = table_metadata
                    .column_metadata(column.column_name())
                    .expect("a column of the table carries the metadata read with it")
                    .clone()
                    .with_calls(
                        expression_calls(
                            column.default_expression(),
                            &functions_by_name,
                            &search_path,
                        ),
                        expression_calls(
                            column.generation_expression(),
                            &functions_by_name,
                            &search_path,
                        ),
                    )
                    .with_drawn_sequences(PgSequenceEntry::drawn_by(
                        column.default_expression(),
                        &sequences,
                    ))
                    .with_identity_sequence(
                        identity_sequences
                            .get(&(
                                column.table_schema(),
                                column.table_name(),
                                column.column_name(),
                            ))
                            .map(|sequence| Arc::clone(sequence)),
                    );
                let metadata = shared.share((table_oid, column.column_name()), metadata);
                generic_builder = generic_builder.add_column(Arc::clone(column), metadata);
            }

            for check_constraint in table_metadata.check_constraint_arcs() {
                let metadata =
                    check_constraint.metadata(&table_metadata, &functions_by_name, &search_path);
                let metadata = shared.share((table_oid, check_constraint.name()), metadata);
                generic_builder =
                    generic_builder.add_check_constraint(Arc::clone(check_constraint), metadata);
            }

            for (foreign_key, metadata) in foreign_keys {
                let metadata =
                    shared.share((table_oid, &foreign_key.model().constraint_name), metadata);
                generic_builder = generic_builder.add_foreign_key(foreign_key, metadata);
            }

            for index in table_metadata.unique_index_arcs() {
                let description = relation_descriptions.remove(&index.oid());
                let metadata =
                    index_metadata(index, &table, description, &functions_by_name, &search_path);
                let metadata = shared.share(index.oid(), metadata);
                generic_builder = generic_builder.add_unique_index(Arc::clone(index), metadata);
            }

            for index in table_metadata.exclusion_index_arcs() {
                let description = relation_descriptions.remove(&index.oid());
                let metadata =
                    index_metadata(index, &table, description, &functions_by_name, &search_path);
                let metadata = shared.share(index.oid(), metadata);
                generic_builder = generic_builder.add_exclusion_index(Arc::clone(index), metadata);
            }

            for index in table_metadata.index_arcs() {
                let description = relation_descriptions.remove(&index.oid());
                let metadata =
                    index_metadata(index, &table, description, &functions_by_name, &search_path);
                let metadata = shared.share(index.oid(), metadata);
                generic_builder = generic_builder.add_index(Arc::clone(index), metadata);
            }

            for (policy, definition) in policies {
                let mut parse_expr = |printed: Option<String>| {
                    shared
                        .policy_expressions
                        .parsed(printed?, |sql| {
                            Parser::new(&PostgreSqlDialect {})
                                .try_with_sql(sql)?
                                .parse_expr()
                        })
                        .ok()
                };

                let using_expression = parse_expr(definition.using);
                let check_expression = parse_expr(definition.check);

                let mut roles = Vec::with_capacity(definition.roles.len());
                for role in definition.roles {
                    policies_by_role
                        .entry(role.clone())
                        .or_default()
                        .push(Arc::clone(&policy));
                    // A stored name, quoted so that folding cannot rename it.
                    roles.push(Owner::Ident(Ident::with_quote('"', role)));
                }

                let metadata = crate::model_metadata::PolicyMetadata::new(
                    expression_calls(
                        using_expression.as_deref(),
                        &functions_by_name,
                        &search_path,
                    ),
                    expression_calls(
                        check_expression.as_deref(),
                        &functions_by_name,
                        &search_path,
                    ),
                    using_expression,
                    check_expression,
                    roles,
                );

                let metadata = shared.share(policy.oid(), metadata);
                generic_builder = generic_builder.add_policy(policy, metadata);
            }

            let table_metadata = table_metadata
                .with_extension(relation_extensions.remove(&table_oid))
                .with_extension_grants(
                    relation_extension_grants
                        .remove(&table_oid)
                        .unwrap_or_default(),
                );
            let table_metadata = shared.share(table_oid, table_metadata);
            generic_builder = generic_builder.add_table(table, table_metadata)?;
        }

        for view in views {
            let (_, facts) = view_facts_for(
                &mut view_facts,
                view.schemaname.as_deref(),
                view.viewname.as_deref(),
            );
            let view = PgViewDefinition::plain_from_row(view, facts, &mut shared.view_queries)?;
            generic_builder = generic_builder.add_view(shared.share_value(view), ());
        }
        let mut loaded_materialized_views = Vec::new();
        for view in materialized_views {
            let (oid, facts) = view_facts_for(
                &mut view_facts,
                view.schemaname.as_deref(),
                view.matviewname.as_deref(),
            );
            let oid = oid.ok_or(diesel::result::Error::NotFound)?;
            let view =
                PgViewDefinition::materialized_from_row(view, facts, &mut shared.view_queries)?;
            loaded_materialized_views.push((oid, shared.share(oid, view)));
        }
        let (mut view_attributes, mut view_indices) = materialized_view_indexes.into_maps();
        for (oid, view) in loaded_materialized_views {
            let attributes = view_attributes.remove(&oid).unwrap_or_default();
            for row in view_indices.remove(&oid).unwrap_or_default() {
                // A materialized view carries no constraint for an index to back.
                let index = PgIndexEntry::from_catalog(
                    row,
                    view.schema().to_owned(),
                    view.name().to_owned(),
                    &attributes,
                    None,
                    shared,
                )?;
                let description = relation_descriptions.remove(&index.oid());
                let metadata =
                    index_metadata(&index, &view, description, &functions_by_name, &search_path);
                let metadata = shared.share(index.oid(), metadata);
                let index = shared.share(index.oid(), index);
                generic_builder = generic_builder.add_materialized_view_index(index, metadata);
            }
            generic_builder = generic_builder.add_materialized_view(view, ());
        }

        for sequence in sequences {
            let description = relation_descriptions.remove(&sequence.oid());
            generic_builder = generic_builder.add_sequence(sequence, description);
        }

        for row in rules {
            let rule = PgRuleEntry::from_row(row, temporary_schema.clone(), &mut shared.rules)?;
            generic_builder = generic_builder.add_rule(shared.share(rule.oid(), rule), ());
        }

        for mut row in triggers {
            let description = row.description.take();
            let trigger = TriggerMetadata::from_row(row, &mut shared.trigger_conditions)?;
            let trigger = shared.share(trigger.oid, trigger);
            generic_builder = generic_builder.add_trigger(trigger, description);
        }

        for extension in extensions {
            generic_builder = generic_builder.add_extension(Arc::new(extension), ());
        }

        let mut catalog_domains = Vec::new();
        let domains =
            PgDomainEntry::from_rows(domains, &cache, &selection.schemas, &mut shared.expressions)?;
        for domain in domains {
            let metadata = DomainMetadata::new(
                expression_calls(
                    domain.default_expression(),
                    &functions_by_name,
                    &search_path,
                ),
                domain
                    .checks()
                    .iter()
                    .map(|check| {
                        expression_calls(Some(check.expression()), &functions_by_name, &search_path)
                    })
                    .collect(),
            )
            .with_descriptions(
                type_descriptions.remove(&domain.oid()),
                domain
                    .checks()
                    .iter()
                    .map(|check| constraint_descriptions.remove(&check.oid()))
                    .collect(),
            );
            let listed = selection
                .schemas
                .iter()
                .any(|schema| schema == domain.schema());
            let entry = shared.share(domain.oid(), domain);
            let unlisted = if listed {
                generic_builder = generic_builder
                    .add_domain(Arc::clone(&entry), shared.share(entry.oid(), metadata));
                None
            } else {
                Some(metadata)
            };
            catalog_domains.push(CatalogDomain { entry, unlisted });
        }
        catalog_domains.sort_unstable_by(|left, right| {
            (left.entry.schema(), left.entry.name())
                .cmp(&(right.entry.schema(), right.entry.name()))
        });

        for user_defined_type in PgUserDefinedType::from_rows(user_defined_types, &cache)? {
            let metadata = UserDefinedTypeMetadata::new(
                type_descriptions.remove(&user_defined_type.oid()),
                type_extensions.remove(&user_defined_type.oid()),
            );
            let user_defined_type = shared.share(user_defined_type.oid(), user_defined_type);
            generic_builder = generic_builder.add_user_defined_type(user_defined_type, metadata);
        }

        let mut role_memberships: HashMap<u32, Vec<u32>> = HashMap::new();
        for (member, role) in memberships {
            role_memberships.entry(member).or_default().push(role);
        }
        let roles_map: HashMap<u32, Arc<PgRole>> = roles
            .into_iter()
            .filter_map(|role| Some((role.oid?, role)))
            .collect();

        for (role_oid, role_rc) in &roles_map {
            let member_of_oids = role_memberships.remove(role_oid).unwrap_or_default();

            let member_of: Vec<Arc<PgRole>> = member_of_oids
                .iter()
                .filter_map(|oid| roles_map.get(oid).cloned())
                .collect();

            let policies = role_rc
                .rolname
                .as_ref()
                .and_then(|name| policies_by_role.remove(name))
                .unwrap_or_default();

            let metadata = crate::model_metadata::RoleMetadata::new(member_of, policies);
            let metadata = shared.share(role_oid, metadata);
            generic_builder = generic_builder.add_role(Arc::clone(role_rc), metadata);
        }

        for membership in PgRoleMembership::fold(membership_grants, &cache) {
            generic_builder = generic_builder.add_role_membership(Arc::new(membership), ());
        }
        generic_builder = generic_builder.add_role_settings(PgDbRoleSetting::settings_from_rows(
            role_settings,
            &selection.catalog,
            &cache,
        )?);

        // The server expands `GRANT ALL` into one `aclexplode` row per
        // privilege, so the rows of one relation and grantee group back into
        // the grant the DDL wrote.
        let mut grants_by_relation: std::collections::BTreeMap<
            (String, String, Option<String>),
            Vec<AclTableGrant>,
        > = std::collections::BTreeMap::new();
        for grant in table_grants {
            grants_by_relation
                .entry((
                    grant.table_schema.clone(),
                    grant.table_name.clone(),
                    grant.grantee.clone(),
                ))
                .or_default()
                .push(grant);
        }
        for ((table_schema, table_name, grantee), rows) in grants_by_relation {
            let held: std::collections::BTreeSet<String> = rows
                .iter()
                .map(|row| row.privilege_type.to_uppercase())
                .collect();
            let full: &'static [&'static str] = all_privileges_for(&rows[0].relkind, version);
            let full_set: std::collections::BTreeSet<String> =
                full.iter().copied().map(ToString::to_string).collect();
            if !full_set.is_empty() && held == full_set {
                let grant = PgTableGrant::new(
                    rows[0].grantor.clone(),
                    grantee.as_deref(),
                    table_schema,
                    Some(table_name),
                    None,
                    rows.iter().all(|row| row.is_grantable),
                );
                generic_builder = generic_builder.add_table_grant(shared.share_value(grant), ());
                continue;
            }
            for row in rows {
                let action = string_to_action(&row.privilege_type).ok_or_else(|| {
                    PgDatabaseBuildError::UnrepresentablePrivilege {
                        object: format!("{}.{}", row.table_schema, row.table_name),
                        privilege: row.privilege_type.clone(),
                    }
                })?;
                let grant = PgTableGrant::new(
                    row.grantor,
                    row.grantee.as_deref(),
                    row.table_schema,
                    Some(row.table_name),
                    Some(action),
                    row.is_grantable,
                );
                generic_builder = generic_builder.add_table_grant(shared.share_value(grant), ());
            }
        }

        // A schema grant goes through the table grants as in `ParserDB`,
        // a grant naming its schema and no relation.
        for row in schema_grants {
            let action = schema_action(&row.privilege_type).ok_or_else(|| {
                PgDatabaseBuildError::UnrepresentablePrivilege {
                    object: row.schema.clone(),
                    privilege: row.privilege_type.clone(),
                }
            })?;
            let grant = PgTableGrant::new(
                row.grantor,
                row.grantee.as_deref(),
                row.schema,
                None,
                Some(action),
                row.is_grantable,
            );
            generic_builder = generic_builder.add_table_grant(shared.share_value(grant), ());
        }

        for row in column_grants {
            let action = string_to_action(&row.privilege_type).ok_or_else(|| {
                PgDatabaseBuildError::UnrepresentablePrivilege {
                    object: format!(
                        "{}.{}.{}",
                        row.table_schema, row.table_name, row.column_name
                    ),
                    privilege: row.privilege_type.clone(),
                }
            })?;
            let grant = PgColumnGrant::new(
                row.grantor,
                row.grantee.as_deref(),
                row.table_schema,
                row.table_name,
                row.column_name,
                action,
                row.is_grantable,
            );
            generic_builder = generic_builder.add_column_grant(shared.share_value(grant), ());
        }

        Ok(generic_builder
            .with_search_path(owned_search_path)
            .into_database(Some(Arc::new(PgCatalogMetadata {
                functions,
                operators: shared.share((), operators),
                casts: shared.share((), casts),
                types,
                domains: catalog_domains.into(),
                stored: crate::model_metadata::StoredExpressions::from_rows(stored, &cache, shared),
                cache,
                server: Some(version),
            }))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unparsable_argument_defaults_name_the_function_and_the_print() {
        let function = PgFunction::new(PgProc::fixture(1), "app".to_owned(), None);
        let error = parse_argument_defaults(&function, "1, )".to_owned())
            .expect_err("a closing parenthesis is no default");
        assert!(
            matches!(
                &error,
                PgDatabaseBuildError::UnparsableArgumentDefaults { function, printed, .. }
                    if function == "app.func" && printed == "1, )"
            ),
            "unexpected error: {error:?}"
        );
    }
}
