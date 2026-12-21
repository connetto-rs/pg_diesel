//! Builder pattern for constructing a [`PgDieselDatabase`] instance.

use std::collections::HashMap;

use diesel::{
    Connection, ExpressionMethods, JoinOnDsl, PgConnection, QueryDsl, RunQueryDsl,
    connection::TransactionManager,
    sql_types::{Array, Nullable, Oid, Text},
};
use sql_traits::errors::LookupError;

use crate::cached_sql::{cached_sql, namespace_name};
use crate::{
    PgDieselDatabase,
    database::{
        AclColumnGrant, AclSchemaGrant, AclTableGrant, ServerVersion, VersionCatalog,
        catalog_cache::{CatalogCacheRows, TypeReach},
        catalog_reach::CatalogReach,
        catalog_rows::{
            FunctionRows, PgCatalogRows, PgCatalogRowsHeader, RowSelection, ViewFactsRow,
        },
        type_facts::TypeFactsRows,
    },
    model_metadata::{
        DomainDefinitionError, DomainRows, IndexDefinitionError, PgCastEntry, PgExtensionEntry,
        PgOperatorEntry, PgRuleEntry, PgSchema, PgTableError, PgUserDefinedType,
        RuleDefinitionError, SequenceRows, StoredExpressionRows, TriggerDefinitionError,
        TriggerMetadata, UserDefinedTypeError, ViewDefinitionError,
    },
    models::{
        PgDbRoleSetting, PgMatview, PgProc, PgRole, PgView, RelationIndexRows, RoleSettingError,
        Table, TableCatalogRows, TableMetadataError,
    },
};

/// Returns the `COMMENT ON` text `pg_description` holds for every object
/// the system catalog `catalog` lists, beside the object's OID.
///
/// # Errors
///
/// Returns a `diesel::result::Error` if the query fails.
fn catalog_descriptions(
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
/// which `pg_get_viewdef` names every relation, function, type and operator
/// with its schema unless it lives in `pg_catalog` or in the session's
/// temporary schema.
///
/// The path is set inside a transaction, or a savepoint of the caller's,
/// that is then rolled back, which restores the caller's own setting.
///
/// # Errors
///
/// Returns a `diesel::result::Error` if a query fails.
fn under_empty_search_path<T>(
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

/// Builds the array of `$column` over the relations the rewrite rule of the
/// `pg_class` row reads that `pg_table_is_visible` reports visible, in OID
/// order, `source` being each relation and `source_namespace` its schema.
macro_rules! visible_sources {
    ($($column:tt)+) => {
        concat!(
            "ARRAY(SELECT ",
            $($column)+,
            " FROM pg_catalog.pg_class AS source \
             JOIN pg_catalog.pg_namespace AS source_namespace \
             ON source_namespace.oid = source.relnamespace \
             WHERE source.oid IN (SELECT dependency.refobjid \
             FROM pg_catalog.pg_depend AS dependency \
             JOIN pg_catalog.pg_rewrite AS rule ON rule.oid = dependency.objid \
             WHERE dependency.classid = 'pg_catalog.pg_rewrite'::regclass \
             AND dependency.refclassid = 'pg_catalog.pg_class'::regclass \
             AND dependency.deptype = 'n' AND rule.ev_class = pg_class.oid) \
             AND pg_catalog.pg_table_is_visible(source.oid) \
             ORDER BY source.oid)"
        )
    };
}

/// Returns the OID and what `pg_class` and `pg_description` record about
/// every view and materialized view in the schemas, with the names of the
/// relations its definition reads that are visible on the session's path
/// and their schemas as `quote_ident` prints them.
///
/// # Errors
///
/// Returns a `diesel::result::Error` if the query fails.
fn view_facts(
    connection: &mut PgConnection,
    schemas: &[String],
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
        .filter(schema().eq_any(schemas))
        .filter(pg_class::relkind.eq_any(&["v", "m"]))
        .select((
            pg_class::oid,
            schema(),
            pg_class::relname,
            pg_class::reloptions,
            owner_entry,
            cached_sql::<Nullable<Text>>("obj_description(pg_class.oid, 'pg_class')"),
            cached_sql::<Array<Text>>(visible_sources!("source.relname::text")),
            cached_sql::<Array<Text>>(visible_sources!(
                "pg_catalog.quote_ident(",
                namespace_name!("source_namespace"),
                ")"
            )),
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
    #[expect(
        clippy::too_many_lines,
        reason = "the fetch runs every catalog query of one read in sequence"
    )]
    pub fn fetch(self) -> Result<PgCatalogRows, PgDatabaseBuildError> {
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

        let version = ServerVersion::load(connection)?;
        let compiled = C::MAJORS;
        if !compiled.contains(&version.major()) {
            return Err(PgDatabaseBuildError::UnsupportedServerVersion {
                server: version.major(),
                compiled,
            });
        }
        let header = PgCatalogRowsHeader::fetch(connection, version)?;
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
        // A definition read under the session's path leaves bare whatever
        // the path reaches, which a stored definition would bind to the
        // default schema.
        let (view_facts, views, materialized_views) =
            under_empty_search_path(connection, |connection| {
                Ok((
                    view_facts(connection, &schemas)?,
                    PgView::load_all(&schemas, connection)?,
                    PgMatview::load_all(&schemas, connection)?,
                ))
            })?;

        // A selection reads the functions and operators its relations reach
        // instead of the whole catalog.
        let reach = if self.tables.is_some() {
            let relations: Vec<u32> = table_rows
                .relation_oids()
                .chain(view_facts.iter().map(|row| row.0))
                .collect();
            Some(CatalogReach::load(connection, &relations, &schemas)?)
        } else {
            None
        };
        let reached_types: Vec<u32> = reach.as_ref().map_or_else(Vec::new, |reach| {
            table_rows
                .attribute_type_oids()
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
        )?;
        let (reached_functions, reached_operators) = match reach {
            Some(reach) => (Some(reach.functions), Some(reach.operators)),
            None => (None, None),
        };
        let function_filter: Option<Vec<u32>> = reached_functions
            .as_ref()
            .map(|functions| functions.iter().map(|function| function.oid).collect());
        let function_filter = function_filter.as_deref();
        let functions = FunctionRows {
            execute_grants: PgProc::load_execute_grants(connection, function_filter)?,
            bound_definitions: PgProc::load_bound_definitions(connection, function_filter)?,
            argument_defaults: PgProc::load_argument_defaults(connection, function_filter)?,
            bound_dependencies: PgProc::load_bound_dependencies(connection, function_filter)?,
            aggregate_kinds: PgProc::load_aggregate_kinds(connection, function_filter)?,
            extension_memberships: PgProc::load_extension_memberships(connection, function_filter)?,
            descriptions: PgProc::load_descriptions(connection, function_filter)?,
            functions: match reached_functions {
                Some(functions) => functions,
                None => PgProc::load_all(connection)?,
            },
        };

        let table_oids: Option<Vec<u32>> = match &self.tables {
            Some(_) => Some(
                tables
                    .iter()
                    .map(|table| table_rows.oid(table).ok_or(diesel::result::Error::NotFound))
                    .collect::<Result<_, _>>()?,
            ),
            None => None,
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
            roles: PgRole::load_all(connection)?,
            functions,
            operators: match reached_operators {
                Some(operators) => operators,
                None => PgOperatorEntry::fetch_models(connection)?,
            },
            casts: PgCastEntry::fetch_models(connection)?,
            type_facts: TypeFactsRows::fetch(connection)?,
            sequences: SequenceRows::fetch(&schemas, connection)?,
            relation_descriptions: catalog_descriptions(connection, "pg_class")?,
            type_descriptions: catalog_descriptions(connection, "pg_type")?,
            constraint_descriptions: catalog_descriptions(connection, "pg_constraint")?,
            views,
            materialized_view_indexes: RelationIndexRows::fetch(
                &materialized_view_oids,
                version,
                connection,
            )?,
            materialized_views,
            rules: PgRuleEntry::load_filtered(&schemas, table_oids.as_deref(), connection)?,
            triggers: TriggerMetadata::load_filtered(&schemas, table_oids.as_deref(), connection)?,
            extensions: PgExtensionEntry::load_all(connection)?,
            domains: DomainRows::fetch(&schemas, connection)?,
            user_defined_types: PgUserDefinedType::fetch_rows(&schemas, connection)?,
            memberships: crate::models::pg_role::cached_queries::memberships(connection)?,
            membership_grants: self
                .version_catalog
                .membership_grants(version, connection)?,
            role_settings: PgDbRoleSetting::fetch_rows(&catalog, connection)?,
            table_grants: AclTableGrant::load_filtered(
                &schemas,
                table_oids.as_deref(),
                connection,
            )?,
            schema_grants: AclSchemaGrant::load(&schemas, connection)?,
            column_grants: AclColumnGrant::load_filtered(
                &schemas,
                table_oids.as_deref(),
                connection,
            )?,
            stored: StoredExpressionRows::fetch(connection)?,
            header,
            tables,
            table_rows,
            view_facts,
            cache,
        })
    }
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
