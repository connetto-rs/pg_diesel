//! Builder pattern for constructing a [`PgDieselDatabase`] instance.

use std::collections::HashMap;

use diesel::{
    Connection, ExpressionMethods, JoinOnDsl, PgConnection, QueryDsl, RunQueryDsl,
    connection::TransactionManager,
    sql_types::{Array, Nullable, Oid, Text},
};
use sql_traits::errors::LookupError;

use crate::cached_sql::{cached_sql, namespace_name, visible_source_names, visible_source_schemas};
use crate::{
    PgDieselDatabase,
    database::{
        AclColumnGrant, AclExtensionGrant, AclSchemaGrant, AclTableGrant, PgSharedObjects,
        RelationFilter, RowScope, ServerVersion, VersionCatalog,
        builtin_rows::{BuiltinRows, with_builtin},
        catalog_cache::{CatalogCacheRows, TypeReach},
        catalog_reach::{CatalogReach, column_types},
        catalog_rows::{
            FunctionRows, PgCatalogRows, PgCatalogRowsHeader, RowSelection, ViewFactsRow,
        },
        catalog_versions::{OwnerLists, RecentRows},
        extension_grant_rows::{FunctionExtensionGrantSources, FunctionExtensionGrants},
        partial_read::{self, HeldRead, ReadKey},
        type_facts::TypeFactsRows,
    },
    model_metadata::{
        DomainDefinitionError, DomainRows, IndexDefinitionError, PgCastEntry, PgExtensionEntry,
        PgOperatorEntry, PgRuleEntry, PgSchema, PgTableError, PgUserDefinedType,
        RuleDefinitionError, RuleRow, SequenceRows, StoredExpressionRows, TriggerDefinitionError,
        TriggerMetadata, UserDefinedTypeError, ViewDefinitionError,
    },
    models::{
        BoundDefinitionRow, PgDbRoleSetting, PgMatview, PgProc, PgRole, PgView, RelationIndexRows,
        RoleSettingError, Table, TableCatalogRows, TableMetadataError,
    },
};

/// Returns the `COMMENT ON` text `pg_description` holds for every object
/// the system catalog `catalog` lists, beside the object's OID.
///
/// # Errors
///
/// Returns a `diesel::result::Error` if the query fails.
pub(super) fn catalog_descriptions(
    connection: &mut PgConnection,
    catalog: &'static str,
) -> Result<Vec<(u32, String)>, diesel::result::Error> {
    use crate::schema::pg_catalog::pg_description::pg_description;

    pg_description::table
        .filter(pg_description::classoid.eq(cached_sql::<Oid>(format!(
            "'pg_catalog.{catalog}'::regclass"
        ))))
        .filter(pg_description::objsubid.eq(0))
        .select((pg_description::objoid, pg_description::description))
        .load::<(u32, String)>(connection)
}

/// Returns `read` run on `connection` with an empty `search_path`, under
/// which a definition the server prints names every relation, function,
/// type and operator with its schema unless it lives in `pg_catalog` or in
/// the session's temporary schema.
///
/// The path is set inside a transaction, or a savepoint of the caller's,
/// that is then rolled back, which restores the caller's own setting.
///
/// # Errors
///
/// Returns a `diesel::result::Error` if a query fails.
pub(super) fn under_empty_search_path<T>(
    connection: &mut PgConnection,
    read: impl FnOnce(&mut PgConnection) -> Result<T, diesel::result::Error>,
) -> Result<T, diesel::result::Error> {
    type Transactions = <PgConnection as Connection>::TransactionManager;

    Transactions::begin_transaction(connection)?;
    let rows = diesel::select(cached_sql::<Text>("set_config('search_path', '', true)"))
        .execute(connection)
        .and_then(|_| read(connection));
    let rolled_back = Transactions::rollback_transaction(connection);
    let rows = rows?;
    rolled_back.map(|()| rows)
}

/// The rows whose definitions the server prints under an empty
/// `search_path`, and the reach of a table selection, which those of the
/// functions depend on.
struct QualifiedRows {
    /// What `pg_class` records about each view and materialized view.
    view_facts: Vec<ViewFactsRow>,
    /// The views read.
    views: Vec<PgView>,
    /// The materialized views read.
    materialized_views: Vec<PgMatview>,
    /// The rules of the relations read.
    rules: Vec<RuleRow>,
    /// What a table selection reaches, `None` when every table is read.
    reach: Option<CatalogReach>,
    /// The OIDs of the tables selected and the views in `reach`.
    relation_filter: Option<Vec<u32>>,
    /// The OIDs of the functions in `reach`.
    function_filter: Option<Vec<u32>>,
    /// The definitions of the functions whose body `PostgreSQL` bound.
    bound_definitions: Vec<BoundDefinitionRow>,
}

/// The `pg_depend` rows of the rewrite rules of the `pg_class` row.
macro_rules! view_rules {
    () => {
        "dependency.classid = 'pg_catalog.pg_rewrite'::regclass \
         AND dependency.objid IN (SELECT rule.oid FROM pg_catalog.pg_rewrite AS rule \
         WHERE rule.ev_class = pg_class.oid)"
    };
}

/// Returns the OID and what `pg_class` and `pg_description` record about
/// every view and materialized view `filter` names, with the names of the
/// relations its definition reads that are visible on the session's path
/// and their schemas as `quote_ident` prints them.
///
/// # Errors
///
/// Returns a `diesel::result::Error` if the query fails.
pub(super) fn view_facts(
    connection: &mut PgConnection,
    schemas: &[String],
    filter: RelationFilter<'_>,
) -> Result<Vec<ViewFactsRow>, diesel::result::Error> {
    use crate::{
        schema::pg_catalog::pg_namespace::pg_namespace, shared::schema::pg_catalog::pg_class,
    };

    // `aclexplode` is a table function the DSL cannot place in a `FROM`, so
    // the owner's entry is read through a fragment. `acldefault` stands for
    // the ACL a relation holds while `relacl` is `NULL`.
    let owner_entry = cached_sql::<Array<Text>>(
        "ARRAY(SELECT entry.privilege_type \
         FROM aclexplode(coalesce(pg_class.relacl, acldefault('r', pg_class.relowner))) AS entry \
         WHERE entry.grantee = pg_class.relowner)",
    );
    let schema = || cached_sql::<Text>(namespace_name!("pg_namespace"));
    pg_class::table
        .inner_join(pg_namespace::table.on(pg_namespace::oid.eq(pg_class::relnamespace)))
        .filter(filter.matches(schemas))
        .filter(pg_class::relkind.eq_any(&["v", "m"]))
        .select((
            pg_class::oid,
            schema(),
            pg_class::relname,
            pg_class::reloptions,
            owner_entry,
            cached_sql::<Nullable<Text>>("obj_description(pg_class.oid, 'pg_class')"),
            cached_sql::<Array<Text>>(visible_source_names!(view_rules!())),
            cached_sql::<Array<Text>>(visible_source_schemas!(view_rules!())),
        ))
        .load::<ViewFactsRow>(connection)
}

#[derive(Default)]
/// Builder for constructing a [`PgDieselDatabase`] instance from `PostgreSQL`
/// metadata, taking the reads whose queries depend on the server's version
/// from the [`VersionCatalog`] `C`.
pub struct PgDieselDatabaseBuilder<'conn, C> {
    /// Connection to the `PostgreSQL` database.
    connection: Option<&'conn mut PgConnection>,
    /// The catalog (database) name to filter by.
    catalog: Option<String>,
    /// The schema names to include.
    schemas: Vec<String>,
    /// The exact table names to include, grouped by schema.
    tables: Option<HashMap<String, Vec<String>>>,
    /// Types denylist.
    denylist_types: Vec<String>,
    /// The reads whose queries depend on the server's version.
    version_catalog: C,
}

#[derive(Debug, thiserror::Error)]
/// Errors that can occur when building a [`PgDieselDatabase`] instance.
pub enum PgDatabaseBuildError {
    #[error("Missing required builder attribute: {0}")]
    /// An attribute was missing.
    MissingAttribute(&'static str),
    #[error("Diesel error: {0}")]
    /// An error occurred while querying the database schema.
    Diesel(#[from] diesel::result::Error),
    #[error("Duplicate denylisted type: {0}")]
    /// A deny-listed type was inserted multiple times.
    DuplicateDenylistedType(String),
    #[error("Table definition: {0}")]
    /// A table could not be read from the catalogs.
    TableDefinition(#[from] PgTableError),
    #[error("View definition: {0}")]
    /// A view could not be read from the catalogs.
    ViewDefinition(#[from] ViewDefinitionError),
    #[error("Rule definition: {0}")]
    /// A rule's definition could not be read from the catalogs.
    RuleDefinition(#[from] RuleDefinitionError),
    #[error("Trigger definition: {0}")]
    /// A trigger could not be read from the catalogs.
    TriggerDefinition(#[from] TriggerDefinitionError),
    #[error("Domain definition: {0}")]
    /// A domain could not be read from the catalogs.
    DomainDefinition(#[from] DomainDefinitionError),
    #[error("User-defined type: {0}")]
    /// A user-defined type could not be read from the catalogs.
    UserDefinedType(#[from] UserDefinedTypeError),
    #[error("Lookup error: {0}")]
    /// Adding an object left the database unable to resolve a name.
    Lookup(#[from] LookupError),
    #[error("Role setting: {0}")]
    /// A role setting could not be read from `pg_db_role_setting`.
    RoleSetting(#[from] RoleSettingError),
    #[error("Table metadata: {0}")]
    /// A table's columns, keys or indexes could not be read.
    TableMetadata(#[from] TableMetadataError),
    #[error("Index definition: {0}")]
    /// An index on a materialized view could not be read from the catalogs.
    IndexDefinition(#[from] IndexDefinitionError),
    #[error("The argument defaults `{printed}` of the function {function} do not parse: {source}")]
    /// The defaults `pg_get_expr` prints for a function's arguments do not
    /// parse.
    UnparsableArgumentDefaults {
        /// The schema-qualified name of the function.
        function: String,
        /// The defaults as `pg_get_expr` prints them.
        printed: String,
        /// The parser's complaint.
        #[source]
        source: sqlparser::parser::ParserError,
    },
    #[error("The privilege {privilege} on {object} has no sqlparser action")]
    /// The catalog grants a privilege `sqlparser::ast::Action` cannot spell.
    UnrepresentablePrivilege {
        /// The relation or column the privilege is granted on.
        object: String,
        /// The privilege as `PostgreSQL` names it.
        privilege: String,
    },
    #[error("The catalog rows have format version {found}, and this build assembles {expected}")]
    /// A row set was fetched by a build whose rows have another shape.
    RowFormatVersion {
        /// The format version the row set carries.
        found: u32,
        /// The format version this build assembles.
        expected: u32,
    },
    #[error("PostgreSQL {server} is not among the versions this build reads, {compiled:?}")]
    /// The server's major version has no catalog compiled in.
    UnsupportedServerVersion {
        /// The major version of the server.
        server: u32,
        /// The major versions whose catalogs this build holds.
        compiled: &'static [u32],
    },
}

impl<'conn, C> PgDieselDatabaseBuilder<'conn, C> {
    /// Sets the `PostgreSQL` connection to use for building the `PgDieselDatabase`.
    #[must_use]
    pub fn connection(mut self, connection: &'conn mut PgConnection) -> Self {
        self.connection = Some(connection);
        self
    }

    /// Sets the catalog (database) name to filter by.
    #[must_use]
    pub fn catalog<S: AsRef<str>>(mut self, catalog: S) -> Self {
        self.catalog = Some(catalog.as_ref().to_string());
        self
    }

    /// Adds a schema name to include.
    ///
    /// `pg_temp` names the reading session's own temporary schema, whose
    /// objects the database records under `pg_temp`.
    ///
    /// Every other schema is listed with its grants and its user-defined
    /// types, except the temporary ones and those `PostgreSQL` provides. Its
    /// sequences are loaded when a loaded column default draws from them.
    #[must_use]
    pub fn schema<S: AsRef<str>>(mut self, schema: S) -> Self {
        self.schemas.push(schema.as_ref().to_string());
        self
    }

    /// Sets the schema names to include, `pg_temp` naming the reading
    /// session's own temporary schema as in [`Self::schema`].
    #[must_use]
    pub fn schemas<I, S>(mut self, schemas: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: ToString + AsRef<str>,
    {
        for schema in schemas {
            if !self.schemas.contains(&schema.as_ref().to_string()) {
                self = self.schema(schema);
            }
        }
        self
    }

    /// Restricts tables and their metadata to these exact `(schema, table)` names within the selected schemas.
    ///
    /// An empty selection loads no tables, and missing names are ignored.
    /// Each call replaces the selection, while omitting this method loads all tables.
    /// Non-table objects retain their existing loading scope, except views, functions and operators.
    /// A selection loads the functions and operators that the selected tables, the views of
    /// the selected schemas and every domain reach, every `SECURITY DEFINER` and cast function,
    /// what those reach, and every overload of a function or operator they call.
    /// Listings of every function or operator therefore cover those alone.
    /// It also loads the views and materialized views those reach in any other schema, with their
    /// rules, triggers and grants, except the ones `PostgreSQL` itself provides.
    /// A function body stored as text reaches every view whose name it writes.
    /// Navigation to excluded relations behaves as it does for an unloaded schema.
    #[must_use]
    pub fn tables<I, S, T>(mut self, tables: I) -> Self
    where
        I: IntoIterator<Item = (S, T)>,
        S: AsRef<str>,
        T: AsRef<str>,
    {
        let mut selected = HashMap::<String, Vec<String>>::new();
        for (schema, table) in tables {
            let names = selected.entry(schema.as_ref().to_owned()).or_default();
            if !names.iter().any(|name| name == table.as_ref()) {
                names.push(table.as_ref().to_owned());
            }
        }
        self.tables = Some(selected);
        self
    }

    /// Adds a type to the denylist.
    ///
    /// # Errors
    ///
    /// Returns [`PgDatabaseBuildError::DuplicateDenylistedType`] if the type is already in the denylist.
    pub fn denylist_type<S: AsRef<str>>(mut self, ty: S) -> Result<Self, PgDatabaseBuildError> {
        let ty_str = ty.as_ref().to_string();
        if self.denylist_types.contains(&ty_str) {
            return Err(PgDatabaseBuildError::DuplicateDenylistedType(ty_str));
        }
        self.denylist_types.push(ty_str);
        Ok(self)
    }

    /// Adds multiple types to the denylist.
    ///
    /// # Errors
    ///
    /// Returns [`PgDatabaseBuildError::DuplicateDenylistedType`] if any type is already in the denylist.
    pub fn denylist_types<I, S>(mut self, types: I) -> Result<Self, PgDatabaseBuildError>
    where
        I: IntoIterator<Item = S>,
        S: ToString + AsRef<str>,
    {
        for ty in types {
            self = self.denylist_type(ty)?;
        }
        Ok(self)
    }
}

impl<C: VersionCatalog> PgDieselDatabaseBuilder<'_, C> {
    /// Runs every catalog query the database is built from and returns the
    /// rows, which [`PgDieselDatabase::try_from`] assembles with no
    /// connection.
    ///
    /// # Errors
    ///
    /// Returns [`PgDatabaseBuildError::MissingAttribute`] when the
    /// connection, the catalog or the schemas are missing,
    /// [`PgDatabaseBuildError::UnsupportedServerVersion`] when no catalog of
    /// the server's major version is compiled in, and
    /// [`PgDatabaseBuildError::Diesel`] when a query fails or a selected
    /// table has no OID.
    pub fn fetch(self) -> Result<PgCatalogRows, PgDatabaseBuildError> {
        self.fetch_beside(None)
    }

    /// Reads the database as [`Self::fetch`] and [`PgDieselDatabase::try_from`]
    /// do, holding every object `shared` holds unchanged from the read
    /// before.
    ///
    /// After a read of the same schemas through a session of the same
    /// path, role and temporary schema, only the relations, functions and
    /// types whose catalog rows changed are read again, beside the objects
    /// depending on them, and the database is the one of the read before
    /// with those objects replaced. Any other read, a read of selected
    /// tables included, reads the whole catalog, as does every read after
    /// one that failed.
    ///
    /// # Errors
    ///
    /// Returns the errors [`Self::fetch`] and [`PgDieselDatabase::try_from`]
    /// do.
    pub fn read_shared(
        self,
        shared: &mut PgSharedObjects,
    ) -> Result<PgDieselDatabase, PgDatabaseBuildError> {
        let read = self.read_beside(shared);
        if read.is_err() {
            shared.held = None;
        }
        read
    }

    /// Reads the database as [`Self::read_shared`] does.
    ///
    /// # Errors
    ///
    /// Returns the errors [`Self::read_shared`] does.
    fn read_beside(
        mut self,
        shared: &mut PgSharedObjects,
    ) -> Result<PgDieselDatabase, PgDatabaseBuildError> {
        let held = shared.held.take();
        if self.tables.is_some() {
            let rows = self.fetch_beside(None)?;
            return rows.assemble(shared).map(|(database, _)| database);
        }
        let connection = self
            .connection
            .as_deref_mut()
            .ok_or(PgDatabaseBuildError::MissingAttribute("connection"))?;
        let catalog = self
            .catalog
            .clone()
            .ok_or(PgDatabaseBuildError::MissingAttribute("catalog"))?;
        if self.schemas.is_empty() {
            return Err(PgDatabaseBuildError::MissingAttribute("schemas"));
        }
        let version = supported_version::<C>(connection)?;
        let key = ReadKey {
            header: PgCatalogRowsHeader::fetch(connection, version)?,
            catalog,
            schemas: self.schemas.clone(),
            denylist_types: self.denylist_types.clone(),
        };
        let held = held.filter(|held| held.key == key);
        let versions = RecentRows::read(held.as_ref().map(|held| &held.versions), connection)?;
        if let Some(held) = held
            && held.versions.same_server(&versions)
            && let Some(read) =
                partial_read::read_again(held, versions.clone(), connection, shared)?
        {
            let database = read.database.clone();
            shared.held = Some(read);
            shared.sweep();
            return Ok(database);
        }
        let fingerprint = versions.builtin_fingerprint(connection)?;
        let lists = OwnerLists::read(connection)?;
        let rows = self.fetch_beside(Some((shared, fingerprint)))?;
        let (database, units) = rows.assemble(shared)?;
        shared.held = Some(HeldRead {
            key,
            versions: versions.into_held(),
            lists,
            units,
            database: database.clone(),
        });
        Ok(database)
    }

    /// Runs every catalog query, but those of the built-in rows `shared`
    /// still answers.
    ///
    /// # Errors
    ///
    /// Returns the errors [`Self::fetch`] does.
    #[expect(
        clippy::too_many_lines,
        reason = "the fetch runs every catalog query of one read in sequence"
    )]
    fn fetch_beside(
        self,
        shared: Option<(&mut PgSharedObjects, String)>,
    ) -> Result<PgCatalogRows, PgDatabaseBuildError> {
        let connection = self
            .connection
            .ok_or(PgDatabaseBuildError::MissingAttribute("connection"))?;
        let catalog = self
            .catalog
            .ok_or(PgDatabaseBuildError::MissingAttribute("catalog"))?;
        if self.schemas.is_empty() {
            return Err(PgDatabaseBuildError::MissingAttribute("schemas"));
        }
        let schemas = self.schemas;

        let version = supported_version::<C>(connection)?;
        let header = PgCatalogRowsHeader::fetch(connection, version)?;
        let (builtin, held_extension_grants) = match shared {
            Some((shared, fingerprint)) if self.tables.is_none() => (
                Some(BuiltinRows::refresh(
                    &mut shared.builtin,
                    fingerprint,
                    connection,
                )?),
                Some(&mut shared.function_extension_grants),
            ),
            _ => (None, None),
        };
        let scope = RowScope::beside(builtin);
        let schema_rows = PgSchema::load_all(&catalog, &schemas, connection)?;

        let schema_names: Vec<&str> = schemas.iter().map(String::as_str).collect();
        let tables = match &self.tables {
            None => Table::load_filtered(connection, &catalog, &schema_names, None)?,
            Some(selected) => {
                let names: Vec<&str> = schemas
                    .iter()
                    .filter_map(|schema| selected.get(schema))
                    .flatten()
                    .map(String::as_str)
                    .collect();
                if names.is_empty() {
                    Vec::new()
                } else {
                    let mut rows =
                        Table::load_filtered(connection, &catalog, &schema_names, Some(&names))?;
                    rows.retain(|row| {
                        selected
                            .get(&row.table_schema)
                            .is_some_and(|names| names.contains(&row.table_name))
                    });
                    rows
                }
            }
        };
        let table_rows = TableCatalogRows::fetch(&tables, version, connection)?;
        let table_oids: Option<Vec<u32>> = match &self.tables {
            Some(_) => Some(
                tables
                    .iter()
                    .map(|table| table_rows.oid(table).ok_or(diesel::result::Error::NotFound))
                    .collect::<Result<_, _>>()?,
            ),
            None => None,
        };
        // A definition read under the session's path leaves bare whatever
        // the path reaches, which a stored definition would bind to the
        // default schema.
        let QualifiedRows {
            view_facts,
            views,
            materialized_views,
            rules,
            reach,
            relation_filter,
            function_filter,
            bound_definitions,
        } = under_empty_search_path(connection, |connection| {
            // A selection reads the functions and operators its relations
            // reach instead of the whole catalog, and the views they reach
            // beside those of the schemas.
            let reach = if self.tables.is_some() {
                let relations = table_rows.relation_oids().collect();
                Some(CatalogReach::load(connection, &schemas, relations)?)
            } else {
                None
            };
            let relation_filter: Option<Vec<u32>> = table_oids
                .zip(reach.as_ref())
                .map(|(tables, reach)| [tables.as_slice(), &reach.views].concat());
            let filter = RelationFilter::selection(relation_filter.as_deref());
            let function_filter: Option<Vec<u32>> = reach.as_ref().map(|reach| {
                reach
                    .functions
                    .iter()
                    .map(|function| function.oid)
                    .collect()
            });
            Ok(QualifiedRows {
                views: PgView::load_filtered(&schemas, filter, connection)?,
                materialized_views: PgMatview::load_filtered(&schemas, filter, connection)?,
                rules: PgRuleEntry::load_filtered(&schemas, filter, connection)?,
                bound_definitions: PgProc::load_bound_definitions(
                    connection,
                    function_filter.as_deref(),
                )?,
                view_facts: view_facts(connection, &schemas, filter)?,
                reach,
                relation_filter,
                function_filter,
            })
        })?;
        let relation_filter = RelationFilter::selection(relation_filter.as_deref());
        let user_defined_types = PgUserDefinedType::fetch_rows(&schemas, connection)?;
        let view_types = match &reach {
            Some(reach) => column_types(connection, &reach.views)?,
            None => Vec::new(),
        };
        let reached_types: Vec<u32> = reach.as_ref().map_or_else(Vec::new, |reach| {
            table_rows
                .attribute_type_oids()
                .chain(view_types)
                .chain(
                    user_defined_types
                        .iter()
                        .filter(|(_, _, _, kind)| kind == "c")
                        .map(|(oid, ..)| *oid),
                )
                .chain(reach.functions.iter().flat_map(|function| {
                    function
                        .proallargtypes
                        .as_deref()
                        .unwrap_or(function.proargtypes.as_slice())
                        .iter()
                        .copied()
                        .chain([function.prorettype])
                }))
                .collect()
        });
        let cache = CatalogCacheRows::fetch(
            connection,
            reach.as_ref().map(|_| TypeReach {
                types: &reached_types,
                schemas: &schemas,
            }),
            builtin.map(|rows| &rows.cache),
        )?;
        let (reached_functions, reached_operators) = match reach {
            Some(reach) => (Some(reach.functions), Some(reach.operators)),
            None => (None, None),
        };
        let function_filter = function_filter.as_deref();
        let functions = if let Some(functions) = reached_functions {
            functions
        } else {
            let mut functions = with_builtin(
                builtin.map(|rows| &rows.functions),
                PgProc::load_scope(connection, scope)?,
            );
            if builtin.is_some() {
                // The two ordered runs merge into one.
                functions.sort_by(|left, right| {
                    (&left.proname, left.oid).cmp(&(&right.proname, right.oid))
                });
            }
            functions
        };
        let extension_memberships =
            PgProc::load_extension_memberships(connection, function_filter)?;
        let roles = PgRole::load_all(connection)?;
        let extension_grants = match (builtin, held_extension_grants) {
            (Some(builtin), Some(held)) => {
                let sources = FunctionExtensionGrantSources::read(
                    builtin,
                    &functions,
                    &extension_memberships,
                    &roles,
                    connection,
                )?;
                FunctionExtensionGrants::refresh(held, sources, connection)?
            }
            _ => AclExtensionGrant::load_functions(function_filter, connection)?,
        };
        let functions = FunctionRows {
            functions,
            extension_memberships,
            extension_grants,
            execute_grants: PgProc::load_execute_grants(connection, function_filter)?,
            bound_definitions,
            argument_defaults: PgProc::load_argument_defaults(connection, function_filter)?,
            bound_dependencies: PgProc::load_bound_dependencies(connection, function_filter)?,
            aggregate_kinds: PgProc::load_aggregate_kinds(connection, function_filter)?,
            descriptions: match function_filter {
                Some(_) => PgProc::load_descriptions(connection, function_filter)?,
                None => with_builtin(
                    builtin.map(|rows| &rows.function_descriptions),
                    PgProc::load_scope_descriptions(connection, scope)?,
                ),
            },
        };

        let materialized_view_oids: Vec<u32> = materialized_views
            .iter()
            .filter_map(|view| {
                view_facts
                    .iter()
                    .find(|row| {
                        view.schemaname.as_deref() == Some(row.1.as_str())
                            && view.matviewname.as_deref() == Some(row.2.as_str())
                    })
                    .map(|row| row.0)
            })
            .collect();

        let sequences = SequenceRows::fetch(&schemas, relation_filter, connection)?;
        let declared_schemas: Vec<String> = schema_rows
            .iter()
            .map(|schema| schema.model().schema_name.clone())
            .collect();

        Ok(PgCatalogRows {
            selection: RowSelection {
                catalog: catalog.clone(),
                tables: self.tables.map(|selected| {
                    let mut names: Vec<(String, String)> = selected
                        .into_iter()
                        .flat_map(|(schema, tables)| {
                            tables.into_iter().map(move |table| (schema.clone(), table))
                        })
                        .collect();
                    names.sort_unstable();
                    names
                }),
                denylist_types: self.denylist_types,
                schemas: schemas.clone(),
            },
            schemas: schema_rows,
            roles,
            functions,
            operators: match reached_operators {
                Some(operators) => operators,
                None => with_builtin(
                    builtin.map(|rows| &rows.operators),
                    PgOperatorEntry::fetch_models(connection, scope)?,
                ),
            },
            casts: PgCastEntry::fetch_models(connection)?,
            type_facts: TypeFactsRows::fetch(connection)?,
            relation_descriptions: catalog_descriptions(connection, "pg_class")?,
            type_descriptions: catalog_descriptions(connection, "pg_type")?,
            constraint_descriptions: catalog_descriptions(connection, "pg_constraint")?,
            relation_extensions: PgExtensionEntry::load_members("pg_class", None, connection)?,
            relation_extension_grants: AclExtensionGrant::load_relations(None, connection)?,
            type_extensions: PgExtensionEntry::load_members("pg_type", None, connection)?,
            views,
            materialized_view_indexes: RelationIndexRows::fetch(
                &materialized_view_oids,
                version,
                connection,
            )?,
            materialized_views,
            rules,
            triggers: TriggerMetadata::load_filtered(&schemas, relation_filter, connection)?,
            extensions: PgExtensionEntry::load_all(connection)?,
            domains: DomainRows::fetch(connection)?,
            user_defined_types,
            memberships: crate::models::pg_role::cached_queries::memberships(connection)?,
            membership_grants: self
                .version_catalog
                .membership_grants(version, connection)?,
            role_settings: PgDbRoleSetting::fetch_rows(&catalog, connection)?,
            table_grants: AclTableGrant::load_beside(
                &schemas,
                relation_filter,
                &sequences.outside(&schemas),
                connection,
            )?,
            sequences,
            schema_grants: AclSchemaGrant::load(&declared_schemas, connection)?,
            column_grants: AclColumnGrant::load_filtered(&schemas, relation_filter, connection)?,
            stored: {
                let types = with_builtin(
                    builtin.map(|rows| &rows.stored_types),
                    StoredExpressionRows::fetch_types(connection, scope)?,
                );
                StoredExpressionRows::fetch(connection, types)?
            },
            header,
            tables,
            table_rows,
            view_facts,
            cache,
        })
    }
}

/// Returns the version of the server behind `connection`, one whose
/// catalog `C` compiles in.
///
/// # Errors
///
/// Returns [`PgDatabaseBuildError::UnsupportedServerVersion`] when no catalog
/// of the server's major version is compiled in, and
/// [`PgDatabaseBuildError::Diesel`] when the query fails.
fn supported_version<C: VersionCatalog>(
    connection: &mut PgConnection,
) -> Result<ServerVersion, PgDatabaseBuildError> {
    let version = ServerVersion::load(connection)?;
    let compiled = C::MAJORS;
    if !compiled.contains(&version.major()) {
        return Err(PgDatabaseBuildError::UnsupportedServerVersion {
            server: version.major(),
            compiled,
        });
    }
    Ok(version)
}

impl<'a, C: VersionCatalog> TryFrom<PgDieselDatabaseBuilder<'a, C>> for PgDieselDatabase {
    type Error = PgDatabaseBuildError;

    fn try_from(value: PgDieselDatabaseBuilder<'a, C>) -> Result<Self, Self::Error> {
        value.fetch()?.try_into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The builder under test. Its configuration methods hold for any
    /// version catalog, so the unit type stands in for one.
    type Builder<'conn> = PgDieselDatabaseBuilder<'conn, ()>;

    #[test]
    fn test_denylist_type() {
        let builder = Builder::default();
        let builder = builder.denylist_type("foo").unwrap();
        assert_eq!(builder.denylist_types, vec!["foo"]);
    }

    #[test]
    fn test_denylist_type_duplicate() {
        let builder = Builder::default();
        let builder = builder.denylist_type("foo").unwrap();
        match builder.denylist_type("foo") {
            Ok(_) => panic!("Expected error"),
            Err(e) => match e {
                PgDatabaseBuildError::DuplicateDenylistedType(t) => assert_eq!(t, "foo"),
                _ => panic!("Unexpected error: {e:?}"),
            },
        }
    }

    #[test]
    fn test_denylist_types() {
        let builder = Builder::default();
        let builder = builder.denylist_types(["foo", "bar"]).unwrap();
        assert_eq!(builder.denylist_types, vec!["foo", "bar"]);
    }

    #[test]
    fn test_denylist_types_duplicate() {
        let builder = Builder::default();
        let builder = builder.denylist_type("foo").unwrap();
        match builder.denylist_types(["bar", "foo"]) {
            Ok(_) => panic!("Expected error"),
            Err(e) => match e {
                PgDatabaseBuildError::DuplicateDenylistedType(t) => assert_eq!(t, "foo"),
                _ => panic!("Unexpected error: {e:?}"),
            },
        }
    }

    #[test]
    fn test_schema() {
        let builder = Builder::default();
        let builder = builder.schema("public");
        assert_eq!(builder.schemas, vec!["public"]);
    }

    #[test]
    fn test_schemas() {
        let builder = Builder::default();
        let builder = builder.schemas(["public", "private"]);
        assert_eq!(builder.schemas, vec!["public", "private"]);
    }

    #[test]
    fn test_schemas_deduplication() {
        let builder = Builder::default();
        let builder = builder.schema("public");
        let builder = builder.schemas(["public", "private"]);
        // "public" is already there, so it should not be added again by schemas()
        assert_eq!(builder.schemas, vec!["public", "private"]);
    }

    #[test]
    fn test_schema_no_deduplication() {
        let builder = Builder::default();
        let builder = builder.schema("public");
        let builder = builder.schema("public");
        // schema() does not check for duplicates
        assert_eq!(builder.schemas, vec!["public", "public"]);
    }
}
