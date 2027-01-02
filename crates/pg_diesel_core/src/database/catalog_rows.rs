//! The rows a catalog read fetches, which assemble into a
//! [`PgDieselDatabase`] with no connection.

use std::{collections::HashMap, sync::Arc};

use diesel::{
    PgConnection, RunQueryDsl,
    sql_types::{Array, Nullable, Text},
};
use sql_traits::structs::{generic_db::GenericDBBuilder, metadata::FunctionsByName};

use crate::cached_sql::{cached_sql, namespace_name};
use crate::{
    PgDieselDatabase,
    database::{
        AclColumnGrant, AclExtensionGrant, AclSchemaGrant, AclTableGrant, CatalogCache,
        FIRST_NORMAL_OBJECT_ID, PgCatalogMetadata, PgDatabaseBuildError, PgSharedObjects,
        ServerVersion,
        assembly::{
            self, Context, HeldUnits, RelationExtras, Sequences, TableInputs, TypeDescriptions,
        },
        catalog_cache::CatalogCacheRows,
        type_facts::{PgTypeCatalog, TypeFactsRows},
    },
    dialect::PostgresDialect,
    impls::string_to_action,
    model_metadata::{
        DomainRows, MembershipGrant, PgCastEntry, PgDomainEntry, PgExtensionEntry,
        PgExtensionGrant, PgFunction, PgOperatorEntry, PgRoleMembership, PgSchema, PgSequenceEntry,
        PgUserDefinedType, RuleRow, SequenceRows, StoredExpressionRows, StoredExpressions,
        TriggerRow, UserDefinedTypeRow, ViewFacts, catalog_identity::CatalogObjects,
        visible_sources,
    },
    models::{
        BoundDefinitionRow, PgCast, PgDbRoleSetting, PgMatview, PgOperator, PgProc, PgRole, PgView,
        ProcAclEntry, RelationIndexRows, Table, TableCatalogRows, TableRows,
    },
};

/// The version of the shape of [`PgCatalogRows`], which a row set carries in
/// its header and assembly requires to match.
pub const CATALOG_ROWS_FORMAT_VERSION: u32 = 13;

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
    /// Every schema but those `PostgreSQL` provides and temporary ones,
    /// beside the schemas read.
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
    /// The sequences of the schemas read, beside those the column defaults
    /// read draw from.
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
    /// The views of the schemas read, beside those a table selection reaches.
    pub(super) views: Vec<PgView>,
    /// The materialized views of the schemas read, beside those a table
    /// selection reaches.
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
    /// The user-defined types of every schema.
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

/// The OID and the facts of each view and materialized view, by the schema
/// and name `pg_class` records the relation under.
pub(super) type ViewFactsByName = HashMap<(String, String), (u32, ViewFacts)>;

/// Indexes the view facts `rows` by the schema and name `pg_class` records
/// each relation under, with the owner's privileges in the order a server
/// of `version` lists table privileges, read by a session whose temporary
/// schema is `temporary_schema`. The extension of each member view is taken
/// out of `extensions`, and the privileges it was installed with out of
/// `extension_grants`.
pub(super) fn view_facts_by_name(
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
pub(super) fn view_facts_for(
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
            .map(|(database, _)| database)
    }
}

/// Returns the path `search_path` names, each schema quoted.
pub(super) fn quoted_path(search_path: &[String]) -> Vec<(String, bool)> {
    search_path
        .iter()
        .map(|schema| (schema.clone(), true))
        .collect()
}

/// Returns `path` with borrowed schema names.
pub(super) fn borrowed_path(path: &[(String, bool)]) -> Vec<(&str, bool)> {
    path.iter()
        .map(|(schema, quoted)| (schema.as_str(), *quoted))
        .collect()
}

/// Returns the functions of `loaded` split at [`FIRST_NORMAL_OBJECT_ID`],
/// those `initdb` creates first, each map by OID.
pub(super) fn split_functions(
    loaded: &[assembly::LoadedFunction],
) -> (HashMap<u32, Arc<PgFunction>>, HashMap<u32, Arc<PgFunction>>) {
    let mut builtin = HashMap::new();
    let mut declared = HashMap::new();
    for loaded in loaded {
        let function = loaded.function();
        let functions = if function.oid() < FIRST_NORMAL_OBJECT_ID {
            &mut builtin
        } else {
            &mut declared
        };
        functions.insert(function.oid(), Arc::clone(function));
    }
    (builtin, declared)
}

impl PgCatalogRows {
    /// Assembles the database these rows describe, with no connection,
    /// holding every object `shared` holds unchanged from the last read
    /// assembled with it, beside the objects it lists by what a partial read
    /// finds them under.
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
    pub(super) fn assemble(
        self,
        shared: &mut PgSharedObjects,
    ) -> Result<(PgDieselDatabase, HeldUnits), PgDatabaseBuildError> {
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
        let mut held = HeldUnits::default();
        let version = header.server_version;
        let temporary_schema: Option<Arc<str>> = header.temporary_schema.map(Arc::from);
        let mut builder = GenericDBBuilder::new(selection.catalog.clone(), PostgresDialect);
        for schema in schemas {
            builder = builder.add_schema(Arc::new(schema), ());
        }
        let mut table_rows = TableRows::from_rows(table_rows);
        let mut extras = RelationExtras {
            descriptions: relation_descriptions.into_iter().collect(),
            extensions: relation_extensions.into_iter().collect(),
            extension_grants: PgExtensionGrant::by_object(relation_extension_grants)?,
        };
        let mut view_facts = view_facts_by_name(
            view_facts,
            &mut extras.extensions,
            &mut extras.extension_grants,
            version,
            temporary_schema.as_ref(),
        );
        let cache = CatalogCache::from_rows(cache, shared);
        let owned_search_path = quoted_path(&header.search_path);
        let search_path = borrowed_path(&owned_search_path);
        let context = Context {
            version,
            search_path: &search_path,
            cache: &cache,
            denylist_types: &selection.denylist_types,
            schemas: &selection.schemas,
        };

        // Functions come first: other objects reference them.
        let loaded =
            assembly::load_functions(functions, &cache, temporary_schema.as_ref(), shared)?;
        let (builtin_functions, declared_functions) = split_functions(&loaded);
        held.builtin_functions = shared.share(FIRST_NORMAL_OBJECT_ID - 1, builtin_functions);
        held.functions = declared_functions;
        let functions_by_name: FunctionsByName<PgFunction> = loaded
            .iter()
            .map(|loaded| Arc::clone(loaded.function()))
            .collect();
        builder = assembly::add_functions(builder, loaded, &functions_by_name, shared);
        let (operators, casts, types) = {
            let mut objects =
                CatalogObjects::new(&cache, [&held.builtin_functions, &held.functions], shared);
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
        let drawn = Sequences::new(&sequences);
        let inputs = TableInputs {
            context: &context,
            functions: &functions_by_name,
            sequences: &drawn,
        };

        let loaded_tables = assembly::read_tables(tables, &table_rows, shared)?;
        builder = assembly::add_tables(
            builder,
            &inputs,
            loaded_tables,
            &mut table_rows,
            &mut extras,
            shared,
            &mut held,
        )?;

        for view in views {
            let (oid, facts) = view_facts_for(
                &mut view_facts,
                view.schemaname.as_deref(),
                view.viewname.as_deref(),
            );
            builder = assembly::add_view(builder, oid, view, facts, shared, &mut held)?;
        }
        let (mut view_attributes, mut view_indices) = materialized_view_indexes.into_maps();
        for view in materialized_views {
            let (oid, facts) = view_facts_for(
                &mut view_facts,
                view.schemaname.as_deref(),
                view.matviewname.as_deref(),
            );
            let oid = oid.ok_or(diesel::result::Error::NotFound)?;
            let indexes = (
                view_attributes.remove(&oid).unwrap_or_default(),
                view_indices.remove(&oid).unwrap_or_default(),
            );
            builder = assembly::add_materialized_view(
                builder,
                &inputs,
                oid,
                view,
                facts,
                indexes,
                &mut extras.descriptions,
                shared,
                &mut held,
            )?;
        }
        builder = assembly::add_sequences(builder, sequences, &mut extras.descriptions, &mut held);
        for row in rules {
            builder =
                assembly::add_rule(builder, row, temporary_schema.as_ref(), shared, &mut held)?;
        }
        for row in triggers {
            builder = assembly::add_trigger(builder, row, shared, &mut held)?;
        }
        for extension in extensions {
            builder = builder.add_extension(Arc::new(extension), ());
        }

        let mut descriptions = TypeDescriptions {
            types: type_descriptions.into_iter().collect(),
            constraints: constraint_descriptions.into_iter().collect(),
            extensions: type_extensions.into_iter().collect(),
        };
        let domains =
            PgDomainEntry::from_rows(domains, &cache, &selection.schemas, &mut shared.expressions)?;
        builder = assembly::add_domains(
            builder,
            &context,
            &functions_by_name,
            domains,
            &mut descriptions,
            shared,
            &mut held,
        );
        builder = assembly::add_user_defined_types(
            builder,
            PgUserDefinedType::from_rows(user_defined_types, &cache)?,
            &mut descriptions,
            shared,
            &mut held,
        );

        let mut role_memberships: HashMap<u32, Vec<u32>> = HashMap::new();
        for (member, role) in memberships {
            role_memberships.entry(member).or_default().push(role);
        }
        let roles: Vec<Arc<PgRole>> = roles
            .into_iter()
            .map(|role| shared.share(role.oid, role))
            .collect();
        let roles_by_oid: HashMap<u32, &Arc<PgRole>> = roles
            .iter()
            .filter_map(|role| Some((role.oid?, role)))
            .collect();
        held.roles = roles
            .iter()
            .map(|role| {
                let member_of = role
                    .oid
                    .and_then(|oid| role_memberships.remove(&oid))
                    .unwrap_or_default()
                    .iter()
                    .filter_map(|oid| roles_by_oid.get(oid).map(|role| Arc::clone(role)))
                    .collect();
                (Arc::clone(role), member_of)
            })
            .collect();
        for (role, metadata) in assembly::role_metadata(&held, shared) {
            builder = builder.add_role(role, metadata);
        }

        for membership in PgRoleMembership::fold(membership_grants, &cache) {
            builder = builder.add_role_membership(Arc::new(membership), ());
        }
        builder = builder.add_role_settings(PgDbRoleSetting::settings_from_rows(
            role_settings,
            &selection.catalog,
            &cache,
        )?);

        held.table_grants = assembly::table_grants(table_grants, version, shared)?;
        held.table_grants
            .extend(assembly::schema_grants(schema_grants, shared)?);
        for grant in &held.table_grants {
            builder = builder.add_table_grant(Arc::clone(grant), ());
        }
        held.column_grants = assembly::column_grants(column_grants, shared)?;
        for grant in &held.column_grants {
            builder = builder.add_column_grant(Arc::clone(grant), ());
        }

        let database = builder
            .with_search_path(owned_search_path)
            .into_database(Some(Arc::new(PgCatalogMetadata {
                builtin_functions: Arc::clone(&held.builtin_functions),
                functions: Arc::new(held.functions.clone()),
                operators: shared.share((), operators),
                casts: shared.share((), casts),
                types,
                domains: held.catalog_domains(),
                stored: Arc::new(StoredExpressions::from_rows(stored, &cache, shared)),
                cache,
                server: Some(version),
            })));
        Ok((database, held))
    }
}
