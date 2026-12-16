//! Builder pattern for constructing a [`PgDieselDatabase`] instance.

use std::{collections::HashMap, sync::Arc};

use diesel::{
    ExpressionMethods, JoinOnDsl, PgConnection, QueryDsl, RunQueryDsl,
    sql_types::{Array, Nullable, Oid, Text},
};
use sql_traits::{
    errors::LookupError,
    structs::{
        AggregateKind, IdentifierCase,
        generic_db::GenericDBBuilder,
        metadata::{ExpressionCalls, FunctionsByName},
    },
};
use sqlparser::{
    ast::{Action, Expr, Ident, Owner},
    dialect::PostgreSqlDialect,
    parser::Parser,
};

use crate::cached_sql::cached_sql;
use crate::{
    PgDieselDatabase,
    database::{
        AclColumnGrant, AclSchemaGrant, AclTableGrant, CatalogCache, FIRST_NORMAL_OBJECT_ID,
        PgCatalogMetadata, ServerVersion, VersionCatalog, catalog_cache::TypeReach,
        catalog_reach::CatalogReach,
    },
    dialect::PostgresDialect,
    impls::string_to_action,
    model_metadata::{
        DomainDefinitionError, DomainMetadata, IndexDefinitionError, IndexMetadata,
        IndexedRelation, PgCastEntry, PgColumnGrant, PgDomainEntry, PgExtensionEntry, PgFunction,
        PgIndexEntry, PgOperatorEntry, PgPolicy, PgRoleMembership, PgRuleEntry, PgSchema,
        PgSequenceEntry, PgTable, PgTableError, PgTableGrant, PgUserDefinedType, PgViewDefinition,
        RuleDefinitionError, TriggerDefinitionError, TriggerMetadata, UserDefinedTypeError,
        ViewDefinitionError, ViewFacts, catalog_identity::CatalogObjects,
        parse_printed_expressions,
    },
    models::{
        LoadedTable, PgDbRoleSetting, PgMatview, PgProc, PgRole, PgView, RoleSettingError, Table,
        TableMetadataError, TableRows,
    },
};

/// Returns the schemas the reading session resolves unqualified names in,
/// which is the path `pg_get_expr` leaves names unqualified under.
///
/// # Errors
///
/// Returns a `diesel::result::Error` if the query fails.
fn session_search_path(
    connection: &mut PgConnection,
) -> Result<Vec<(String, bool)>, diesel::result::Error> {
    let schemas: Vec<String> =
        diesel::select(cached_sql::<Array<Text>>("current_schemas(false)::text[]"))
            .get_result(connection)?;
    Ok(schemas.into_iter().map(|schema| (schema, true)).collect())
}

/// The privileges `GRANT ALL` on a view, materialized view or foreign table
/// hands over, the full set the server materializes for it.
const VIEW_ALL_PRIVILEGES: [&str; 4] = ["SELECT", "INSERT", "UPDATE", "DELETE"];

/// The full privilege set a `GRANT ALL` on a relation of kind `relkind`
/// materializes on a server of `version`, empty when the kind is no relation
/// the grant reaches.
fn all_privileges_for(relkind: &str, version: ServerVersion) -> &'static [&'static str] {
    match relkind {
        "r" | "p" => version.table_privileges(),
        "v" | "m" | "f" => &VIEW_ALL_PRIVILEGES,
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

/// Returns the `COMMENT ON` text `pg_description` holds for every object
/// the system catalog `catalog` lists, keyed by the object's OID.
///
/// # Errors
///
/// Returns a `diesel::result::Error` if the query fails.
fn catalog_descriptions(
    connection: &mut PgConnection,
    catalog: &'static str,
) -> Result<HashMap<u32, String>, diesel::result::Error> {
    use crate::schema::pg_catalog::pg_description::pg_description;

    Ok(pg_description::table
        .filter(pg_description::classoid.eq(cached_sql::<Oid>(format!(
            "'pg_catalog.{catalog}'::regclass"
        ))))
        .filter(pg_description::objsubid.eq(0))
        .select((pg_description::objoid, pg_description::description))
        .load::<(u32, String)>(connection)?
        .into_iter()
        .collect())
}

/// Returns the pinned functions the calls of the bound body `definition`
/// reach, resolved against `functions` under `search_path`, the path
/// `pg_get_functiondef` printed the definition under.
///
/// # Errors
///
/// Returns the parser's complaint when `definition` does not parse.
fn bound_calls(
    definition: &str,
    functions: &FunctionsByName<PgFunction>,
    search_path: &[(&str, bool)],
) -> Result<Vec<u32>, String> {
    let statements =
        Parser::parse_sql(&PostgreSqlDialect {}, definition).map_err(|error| error.to_string())?;
    let calls = ExpressionCalls::resolve(
        &statements,
        functions,
        search_path,
        IdentifierCase::AsWritten,
    );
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
    printed: String,
) -> Result<Vec<Expr>, PgDatabaseBuildError> {
    parse_printed_expressions(&printed).map_err(|source| {
        PgDatabaseBuildError::UnparsableArgumentDefaults {
            function: format!("{}.{}", function.schema(), function.model().proname),
            printed,
            source,
        }
    })
}

/// The OID and the facts of each view and materialized view, by the schema
/// and name `pg_class` records the relation under.
type ViewFactsByName = HashMap<(String, String), (u32, ViewFacts)>;

/// Returns the OID and what `pg_class` and `pg_description` record about
/// every view and materialized view in the schemas, keyed by the schema and
/// name `pg_class` records the relation under, with the owner's privileges
/// in the order a server of `version` lists table privileges.
///
/// # Errors
///
/// Returns a `diesel::result::Error` if the query fails.
fn view_facts(
    connection: &mut PgConnection,
    schemas: &[String],
    version: ServerVersion,
) -> Result<ViewFactsByName, diesel::result::Error> {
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
    let rows = pg_class::table
        .inner_join(pg_namespace::table.on(pg_namespace::oid.eq(pg_class::relnamespace)))
        .filter(pg_namespace::nspname.eq_any(schemas))
        .filter(pg_class::relkind.eq_any(&["v", "m"]))
        .select((
            pg_class::oid,
            pg_namespace::nspname,
            pg_class::relname,
            pg_class::reloptions,
            owner_entry,
            cached_sql::<Nullable<Text>>("obj_description(pg_class.oid, 'pg_class')"),
        ))
        .load::<(
            u32,
            String,
            String,
            Option<Vec<String>>,
            Vec<String>,
            Option<String>,
        )>(connection)?;
    Ok(rows
        .into_iter()
        .map(|(oid, schema, name, options, held, description)| {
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
            };
            ((schema, name), (oid, facts))
        })
        .collect())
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
    #[must_use]
    pub fn schema<S: AsRef<str>>(mut self, schema: S) -> Self {
        self.schemas.push(schema.as_ref().to_string());
        self
    }

    /// Sets the schema names to include.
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
    /// Non-table objects retain their existing loading scope, except functions and operators.
    /// A selection loads the functions and operators that the selected tables, the views and
    /// the domains of the selected schemas reach, every `SECURITY DEFINER` and cast function,
    /// what those reach, and every overload of a function or operator they call.
    /// Listings of every function or operator therefore cover those alone.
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

impl<'a, C: VersionCatalog> TryFrom<PgDieselDatabaseBuilder<'a, C>> for PgDieselDatabase {
    type Error = PgDatabaseBuildError;

    #[allow(clippy::needless_borrow)]
    #[allow(clippy::too_many_lines)]
    fn try_from(value: PgDieselDatabaseBuilder<'a, C>) -> Result<Self, Self::Error> {
        let connection = value
            .connection
            .ok_or(PgDatabaseBuildError::MissingAttribute("connection"))?;

        let table_catalog = value
            .catalog
            .ok_or(PgDatabaseBuildError::MissingAttribute("catalog"))?;

        let table_schemas = {
            if value.schemas.is_empty() {
                return Err(PgDatabaseBuildError::MissingAttribute("schemas"));
            }
            value.schemas
        };

        let version = ServerVersion::load(connection)?;
        let compiled = C::MAJORS;
        if !compiled.contains(&version.major()) {
            return Err(PgDatabaseBuildError::UnsupportedServerVersion {
                server: version.major(),
                compiled,
            });
        }
        let mut generic_builder = GenericDBBuilder::new(table_catalog.clone(), PostgresDialect);

        for schema in PgSchema::load_all(&table_catalog, &table_schemas, connection)? {
            generic_builder = generic_builder.add_schema(Arc::new(schema), ());
        }

        let schema_names: Vec<&str> = table_schemas.iter().map(String::as_str).collect();
        let selected_tables = match &value.tables {
            None => Table::load_filtered(connection, &table_catalog, &schema_names, None)?,
            Some(selected) => {
                let names: Vec<&str> = table_schemas
                    .iter()
                    .filter_map(|schema| selected.get(schema))
                    .flatten()
                    .map(String::as_str)
                    .collect();
                if names.is_empty() {
                    Vec::new()
                } else {
                    let mut rows = Table::load_filtered(
                        connection,
                        &table_catalog,
                        &schema_names,
                        Some(&names),
                    )?;
                    rows.retain(|row| {
                        selected
                            .get(&row.table_schema)
                            .is_some_and(|names| names.contains(&row.table_name))
                    });
                    rows
                }
            }
        };
        let mut table_rows = TableRows::load(&selected_tables, version, connection)?;
        let mut view_facts = view_facts(connection, &table_schemas, version)?;

        // A selection reads the functions and operators its relations reach
        // instead of the whole catalog.
        let reach = if value.tables.is_some() {
            let relations: Vec<u32> = table_rows
                .facts
                .keys()
                .copied()
                .chain(view_facts.values().map(|(oid, _)| *oid))
                .collect();
            Some(CatalogReach::load(connection, &relations, &table_schemas)?)
        } else {
            None
        };
        let reached_types: Vec<u32> = reach.as_ref().map_or_else(Vec::new, |reach| {
            table_rows
                .attributes
                .values()
                .flatten()
                .map(|attribute| attribute.type_oid)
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
        let cache = CatalogCache::load_reaching(
            connection,
            reach.as_ref().map(|_| TypeReach {
                types: &reached_types,
                schemas: &table_schemas,
            }),
        )?;
        let (reached_functions, reached_operators) = match reach {
            Some(reach) => (Some(reach.functions), Some(reach.operators)),
            None => (None, None),
        };
        let function_filter: Option<Vec<u32>> = reached_functions
            .as_ref()
            .map(|functions| functions.iter().map(|function| function.oid).collect());
        let function_filter = function_filter.as_deref();

        let owned_search_path = session_search_path(connection)?;
        let search_path: Vec<(&str, bool)> = owned_search_path
            .iter()
            .map(|(schema, quoted)| (schema.as_str(), *quoted))
            .collect();

        let roles: Vec<Arc<PgRole>> = PgRole::load_all(connection)?
            .into_iter()
            .map(Arc::new)
            .collect();

        // Functions come first: other objects reference them.
        let mut function_acls = PgProc::load_execute_grants(connection, function_filter)?
            .into_iter()
            .fold(
                HashMap::<u32, Vec<crate::models::ProcAclEntry>>::new(),
                |mut acls, entry| {
                    acls.entry(entry.function_oid).or_default().push(entry);
                    acls
                },
            );
        let mut bound_definitions: HashMap<u32, String> =
            PgProc::load_bound_definitions(connection, function_filter)?
                .into_iter()
                .collect();
        let mut argument_defaults: HashMap<u32, String> =
            PgProc::load_argument_defaults(connection, function_filter)?
                .into_iter()
                .collect();
        let mut bound_dependencies = PgProc::load_bound_dependencies(connection, function_filter)?
            .into_iter()
            .fold(
                HashMap::<u32, Vec<u32>>::new(),
                |mut reached, (function, called)| {
                    reached.entry(function).or_default().push(called);
                    reached
                },
            );
        let mut aggregate_kinds: HashMap<u32, AggregateKind> =
            PgProc::load_aggregate_kinds(connection, function_filter)?
                .into_iter()
                .collect();
        // PostgreSQL lets a function belong to one extension at most.
        let mut extension_memberships: HashMap<u32, String> =
            PgProc::load_extension_memberships(connection, function_filter)?
                .into_iter()
                .collect();
        let mut descriptions: HashMap<u32, String> =
            PgProc::load_descriptions(connection, function_filter)?
                .into_iter()
                .collect();
        let function_rows = match reached_functions {
            Some(functions) => functions,
            None => PgProc::load_all(connection)?,
        };
        let mut loaded = Vec::with_capacity(function_rows.len());
        for function in function_rows {
            let acls = function_acls.remove(&function.oid);
            let metadata = crate::database::PgProcMetadata::new(&function, &cache, acls.as_deref())
                .with_aggregate_kind(aggregate_kinds.remove(&function.oid))
                .with_extension(extension_memberships.remove(&function.oid))
                .with_description(descriptions.remove(&function.oid));
            let schema = cache
                .namespace(function.pronamespace)
                .unwrap_or_default()
                .to_owned();
            let language = cache.language(function.prolang).map(ToOwned::to_owned);
            let definition = bound_definitions.remove(&function.oid);
            let defaults = argument_defaults.remove(&function.oid);
            let mut pg_function = PgFunction::new(function, schema, language);
            if let Some(definition) = definition {
                pg_function = pg_function.with_bound_definition(definition);
            }
            if let Some(printed) = defaults {
                let parsed = parse_argument_defaults(&pg_function, printed)?;
                pg_function = pg_function.with_argument_defaults(parsed);
            }
            loaded.push((Arc::new(pg_function), metadata));
        }
        let functions: Vec<Arc<PgFunction>> = loaded
            .iter()
            .map(|(function, _)| Arc::clone(function))
            .collect();
        let functions_by_name: FunctionsByName<PgFunction> = functions.iter().cloned().collect();
        for (function, metadata) in loaded {
            let recorded = bound_dependencies
                .remove(&function.oid())
                .unwrap_or_default();
            let metadata = match function.bound_definition() {
                Some(definition) => metadata.with_bound_functions(
                    bound_calls(definition, &functions_by_name, &search_path).map(|pinned| {
                        let mut reached = recorded;
                        for oid in pinned {
                            if !reached.contains(&oid) {
                                reached.push(oid);
                            }
                        }
                        reached
                    }),
                ),
                None => metadata,
            };
            generic_builder = generic_builder.add_function(function, metadata);
        }
        let (operators, casts, types) = {
            let mut objects = CatalogObjects::new(&cache, &functions);
            (
                match reached_operators {
                    Some(models) => PgOperatorEntry::from_models(models, &mut objects)?,
                    None => PgOperatorEntry::load(connection, &mut objects)?,
                },
                PgCastEntry::load(connection, &mut objects)?,
                super::type_facts::PgTypeCatalog::load(connection, &cache, &mut objects)?,
            )
        };
        let sequences: Vec<Arc<PgSequenceEntry>> =
            PgSequenceEntry::load_all(&table_schemas, connection)?
                .into_iter()
                .map(Arc::new)
                .collect();
        let mut relation_descriptions = catalog_descriptions(connection, "pg_class")?;
        let mut type_descriptions = catalog_descriptions(connection, "pg_type")?;
        let mut constraint_descriptions = catalog_descriptions(connection, "pg_constraint")?;

        let mut tables = Vec::with_capacity(selected_tables.len());
        let mut table_oids = value.tables.as_ref().map(|_| Vec::new());
        for row in selected_tables {
            let oid = table_rows
                .oid(&row)
                .ok_or(diesel::result::Error::NotFound)?;
            let facts = table_rows
                .facts
                .get(&oid)
                .ok_or(diesel::result::Error::NotFound)?;
            if let Some(oids) = &mut table_oids {
                oids.push(oid);
            }
            tables.push(Arc::new(PgTable::new(row, facts)?));
        }

        tables.sort_by(|left, right| {
            (left.schema(), left.name()).cmp(&(right.schema(), right.name()))
        });

        let mut tables_by_schema_name: HashMap<(String, String), Arc<PgTable>> = HashMap::new();
        let mut policies_by_role: HashMap<String, Vec<Arc<PgPolicy>>> = HashMap::new();

        for table in tables {
            tables_by_schema_name.insert(
                (table.schema().to_string(), table.name().to_string()),
                Arc::clone(&table),
            );

            let LoadedTable {
                metadata: table_metadata,
                foreign_keys,
                policies,
            } = table.metadata(&mut table_rows, version, &value.denylist_types, &cache)?;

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
                    ));
                generic_builder = generic_builder.add_column(Arc::clone(column), metadata);
            }

            for check_constraint in table_metadata.check_constraint_arcs() {
                let metadata =
                    check_constraint.metadata(&table_metadata, &functions_by_name, &search_path);
                generic_builder =
                    generic_builder.add_check_constraint(Arc::clone(check_constraint), metadata);
            }

            for (foreign_key, metadata) in foreign_keys {
                generic_builder = generic_builder.add_foreign_key(foreign_key, metadata);
            }

            for index in table_metadata.unique_index_arcs() {
                let description = relation_descriptions.remove(&index.oid());
                let metadata =
                    index_metadata(index, &table, description, &functions_by_name, &search_path);
                generic_builder = generic_builder.add_unique_index(Arc::clone(index), metadata);
            }

            for index in table_metadata.exclusion_index_arcs() {
                let description = relation_descriptions.remove(&index.oid());
                let metadata =
                    index_metadata(index, &table, description, &functions_by_name, &search_path);
                generic_builder = generic_builder.add_exclusion_index(Arc::clone(index), metadata);
            }

            for index in table_metadata.index_arcs() {
                let description = relation_descriptions.remove(&index.oid());
                let metadata =
                    index_metadata(index, &table, description, &functions_by_name, &search_path);
                generic_builder = generic_builder.add_index(Arc::clone(index), metadata);
            }

            for (policy, definition) in policies {
                let parse_expr = |sql: Option<String>| -> Option<Expr> {
                    Parser::new(&PostgreSqlDialect {})
                        .try_with_sql(&sql?)
                        .ok()?
                        .parse_expr()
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
                    expression_calls(using_expression.as_ref(), &functions_by_name, &search_path),
                    expression_calls(check_expression.as_ref(), &functions_by_name, &search_path),
                    using_expression,
                    check_expression,
                    roles,
                );

                generic_builder = generic_builder.add_policy(policy, metadata);
            }

            generic_builder = generic_builder.add_table(table, table_metadata)?;
        }

        for view in PgView::load_all(&table_schemas, connection)? {
            let (_, facts) = view_facts_for(
                &mut view_facts,
                view.schemaname.as_deref(),
                view.viewname.as_deref(),
            );
            generic_builder =
                generic_builder.add_view(Arc::new(PgViewDefinition::plain(view, facts)?), ());
        }
        let mut materialized_views = Vec::new();
        for view in PgMatview::load_all(&table_schemas, connection)? {
            let (oid, facts) = view_facts_for(
                &mut view_facts,
                view.schemaname.as_deref(),
                view.matviewname.as_deref(),
            );
            let oid = oid.ok_or(diesel::result::Error::NotFound)?;
            materialized_views.push((oid, Arc::new(PgViewDefinition::materialized(view, facts)?)));
        }
        let (mut view_attributes, mut view_indices) = if materialized_views.is_empty() {
            (HashMap::new(), HashMap::new())
        } else {
            let oids: Vec<u32> = materialized_views.iter().map(|(oid, _)| *oid).collect();
            (
                crate::models::attributes(&oids, connection)?,
                crate::models::indices(&oids, version, connection)?,
            )
        };
        for (oid, view) in materialized_views {
            let attributes = view_attributes.remove(&oid).unwrap_or_default();
            for row in view_indices.remove(&oid).unwrap_or_default() {
                // A materialized view carries no constraint for an index to back.
                let index =
                    PgIndexEntry::from_catalog(row, view.schema().to_owned(), &attributes, None)?;
                let description = relation_descriptions.remove(&index.oid());
                let metadata =
                    index_metadata(&index, &view, description, &functions_by_name, &search_path);
                generic_builder =
                    generic_builder.add_materialized_view_index(Arc::new(index), metadata);
            }
            generic_builder = generic_builder.add_materialized_view(view, ());
        }

        for sequence in sequences {
            let description = relation_descriptions.remove(&sequence.oid());
            generic_builder = generic_builder.add_sequence(sequence, description);
        }

        for row in PgRuleEntry::load_filtered(&table_schemas, table_oids.as_deref(), connection)? {
            generic_builder = generic_builder.add_rule(Arc::new(PgRuleEntry::new(row)?), ());
        }

        for mut row in
            TriggerMetadata::load_filtered(&table_schemas, table_oids.as_deref(), connection)?
        {
            let description = row.description.take();
            generic_builder =
                generic_builder.add_trigger(Arc::new(TriggerMetadata::new(row)?), description);
        }

        for extension in PgExtensionEntry::load_all(connection)? {
            generic_builder = generic_builder.add_extension(Arc::new(extension), ());
        }

        for domain in PgDomainEntry::load_all(&table_schemas, &cache, connection)? {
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
            generic_builder = generic_builder.add_domain(Arc::new(domain), metadata);
        }

        for user_defined_type in PgUserDefinedType::load_all(&table_schemas, &cache, connection)? {
            let description = type_descriptions.remove(&user_defined_type.oid());
            generic_builder =
                generic_builder.add_user_defined_type(Arc::new(user_defined_type), description);
        }

        let mut role_memberships = crate::models::pg_role::cached_queries::memberships(connection)?;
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
            generic_builder = generic_builder.add_role(Arc::clone(role_rc), metadata);
        }

        for membership in PgRoleMembership::fold(
            value
                .version_catalog
                .membership_grants(version, connection)?,
            &cache,
        ) {
            generic_builder = generic_builder.add_role_membership(Arc::new(membership), ());
        }
        generic_builder = generic_builder.add_role_settings(PgDbRoleSetting::load_settings(
            &table_catalog,
            &cache,
            connection,
        )?);

        // The server expands `GRANT ALL` into one `aclexplode` row per
        // privilege, so the rows of one relation and grantee group back into
        // the grant the DDL wrote.
        let mut grants_by_relation: std::collections::BTreeMap<
            (String, String, Option<String>),
            Vec<AclTableGrant>,
        > = std::collections::BTreeMap::new();
        for grant in
            AclTableGrant::load_filtered(&table_schemas, table_oids.as_deref(), connection)?
        {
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
                generic_builder = generic_builder.add_table_grant(Arc::new(grant), ());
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
                generic_builder = generic_builder.add_table_grant(Arc::new(grant), ());
            }
        }

        // A schema grant goes through the table grants as in `ParserDB`,
        // a grant naming its schema and no relation.
        for row in AclSchemaGrant::load(&table_schemas, connection)? {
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
            generic_builder = generic_builder.add_table_grant(Arc::new(grant), ());
        }

        for row in AclColumnGrant::load_filtered(&table_schemas, table_oids.as_deref(), connection)?
        {
            let action = string_to_action(&row.privilege_type).ok_or_else(|| {
                PgDatabaseBuildError::UnrepresentablePrivilege {
                    object: format!(
                        "{}.{}.{}",
                        row.table_schema, row.table_name, row.column_name
                    ),
                    privilege: row.privilege_type.clone(),
                }
            })?;
            let table = tables_by_schema_name
                .get(&(row.table_schema.clone(), row.table_name.clone()))
                .cloned();
            let grant = PgColumnGrant::new(
                row.grantor,
                row.grantee.as_deref(),
                row.table_schema,
                row.table_name,
                row.column_name,
                action,
                row.is_grantable,
            );
            generic_builder = generic_builder.add_column_grant(Arc::new(grant), table);
        }

        Ok(generic_builder
            .with_search_path(owned_search_path)
            .into_database(Some(Arc::new(PgCatalogMetadata {
                operators: operators.into(),
                casts: casts.into(),
                types,
                stored: crate::model_metadata::StoredExpressions::load(connection, &cache)?,
            }))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The builder under test. Its configuration methods hold for any
    /// version catalog, so the unit type stands in for one.
    type Builder<'conn> = PgDieselDatabaseBuilder<'conn, ()>;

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
