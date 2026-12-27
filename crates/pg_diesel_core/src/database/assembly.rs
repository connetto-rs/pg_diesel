//! The steps adding each kind of catalog object to a database, which a whole
//! read runs over every object and a partial read over the objects it reads
//! again.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    convert::Infallible,
    ops::ControlFlow,
    sync::Arc,
};

use sql_traits::structs::{
    AggregateKind, IdentifierCase,
    generic_db::GenericDBBuilder,
    metadata::{ExpressionCalls, FunctionsByName},
};
use sqlparser::{
    ast::{Action, Expr, Ident, Owner, visit_expressions},
    dialect::PostgreSqlDialect,
    parser::Parser,
};

use crate::{
    database::{
        AclColumnGrant, AclSchemaGrant, AclTableGrant, CatalogCache, CatalogDomain,
        FIRST_NORMAL_OBJECT_ID, PgDatabaseBuildError, PgDieselProfile, PgSharedObjects,
        ServerVersion, catalog_rows::FunctionRows,
    },
    impls::string_to_action,
    model_metadata::{
        BoundBody, BoundBodyError, DomainMetadata, IndexMetadata, IndexedRelation,
        OnMaterializedView, PgCheckConstraint, PgColumnGrant, PgDomainCheck, PgDomainEntry,
        PgExtensionGrant, PgFunction, PgIndexEntry, PgPolicy, PgRuleEntry, PgSequenceEntry,
        PgTable, PgTableGrant, PgUserDefinedType, PgViewDefinition, PolicyMetadata,
        PrintedDefinition, RoleMetadata, RuleRow, TriggerMetadata, TriggerRow,
        UserDefinedTypeMetadata, ViewFacts, parse_printed_expressions, visible_sources,
    },
    models::{
        AttributeFacts, IndexRow, LoadedTable, PgMatview, PgProc, PgRole, PgView, ProcAclEntry,
        Table, TableRows, aggregate_kind,
    },
};

/// A database under construction.
pub(super) type Builder = GenericDBBuilder<PgDieselProfile>;

/// An object whose expressions call functions by name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Caller {
    /// The table of the OID, through its columns, checks, indexes and
    /// policies.
    Table(u32),
    /// The materialized view of the OID, through its indexes.
    MaterializedView(u32),
    /// The domain of the OID, through its default and checks.
    Domain(u32),
}

/// A table the database lists, with the policies its roles list.
#[derive(Debug, Clone)]
pub(super) struct HeldTable {
    /// The table.
    pub(super) table: Arc<PgTable>,
    /// Each policy of the table in the order the catalog lists them, with
    /// the names of the roles it applies to.
    pub(super) policies: Vec<(Arc<PgPolicy>, Vec<String>)>,
}

/// A materialized view the database lists, with its indexes.
#[derive(Debug, Clone)]
pub(super) struct HeldMaterializedView {
    /// The view.
    pub(super) view: Arc<PgViewDefinition>,
    /// Its indexes in the order the database lists them.
    pub(super) indexes: Vec<Arc<PgIndexEntry<OnMaterializedView>>>,
}

/// A domain of the catalog, of any schema.
#[derive(Debug, Clone)]
pub(super) struct HeldDomain {
    /// The domain.
    pub(super) entry: Arc<PgDomainEntry>,
    /// What the catalog records about a domain outside the schemas read.
    pub(super) unlisted: Option<DomainMetadata>,
}

/// The schema and name a relation is stored under.
pub(super) type RelationName = (String, String);

/// Every object a database lists, by what a partial read finds it under.
#[derive(Debug, Default, Clone)]
pub(super) struct HeldUnits {
    /// The tables, by OID.
    pub(super) tables: HashMap<u32, HeldTable>,
    /// The plain views, by OID.
    pub(super) views: HashMap<u32, Arc<PgViewDefinition>>,
    /// The materialized views, by OID.
    pub(super) materialized_views: HashMap<u32, HeldMaterializedView>,
    /// The sequences, by OID.
    pub(super) sequences: HashMap<u32, Arc<PgSequenceEntry>>,
    /// The rules, by the relation they are on.
    pub(super) rules: HashMap<RelationName, Vec<Arc<PgRuleEntry>>>,
    /// The triggers, by the relation they are on.
    pub(super) triggers: HashMap<RelationName, Vec<Arc<TriggerMetadata>>>,
    /// The domains of every schema, by OID.
    pub(super) domains: HashMap<u32, HeldDomain>,
    /// The user-defined types, by OID.
    pub(super) user_defined_types: HashMap<u32, Arc<PgUserDefinedType>>,
    /// The functions `initdb` creates, by OID.
    pub(super) builtin_functions: Arc<HashMap<u32, Arc<PgFunction>>>,
    /// Every other function, by OID.
    pub(super) functions: HashMap<u32, Arc<PgFunction>>,
    /// Every function by name, `None` until a partial read lists them.
    pub(super) by_name: Option<Arc<FunctionsByName<PgFunction>>>,
    /// Each role with the roles it is a member of, in the order added.
    pub(super) roles: Vec<(Arc<PgRole>, Vec<Arc<PgRole>>)>,
    /// The table and schema grants in the order the database lists them.
    pub(super) table_grants: Vec<Arc<PgTableGrant>>,
    /// The column grants in the order the database lists them.
    pub(super) column_grants: Vec<Arc<PgColumnGrant>>,
    /// The function names each caller's expressions call.
    pub(super) calls: HashMap<Caller, Vec<String>>,
    /// The callers of each function name.
    pub(super) callers: HashMap<String, HashSet<Caller>>,
}

impl HeldUnits {
    /// Records the function names `expressions` call as those of `caller`,
    /// in place of any recorded before.
    fn record_calls<'e>(
        &mut self,
        caller: Caller,
        expressions: impl IntoIterator<Item = &'e Expr>,
    ) {
        self.forget_calls(caller);
        let mut names: BTreeSet<String> = BTreeSet::new();
        for expression in expressions {
            let _ = visit_expressions(expression, |node| {
                if let Expr::Function(function) = node
                    && let Some(part) = function.name.0.last()
                    && let Some(ident) = part.as_ident()
                {
                    names.insert(ident.value.to_lowercase());
                }
                ControlFlow::<()>::Continue(())
            });
        }
        if names.is_empty() {
            return;
        }
        let names: Vec<String> = names.into_iter().collect();
        for name in &names {
            match self.callers.get_mut(name) {
                Some(callers) => {
                    callers.insert(caller);
                }
                None => {
                    self.callers
                        .insert(name.to_owned(), HashSet::from([caller]));
                }
            }
        }
        self.calls.insert(caller, names);
    }

    /// Forgets the function names `caller` calls.
    pub(super) fn forget_calls(&mut self, caller: Caller) {
        for name in self.calls.remove(&caller).unwrap_or_default() {
            if let Some(callers) = self.callers.get_mut(&name) {
                callers.remove(&caller);
                if callers.is_empty() {
                    self.callers.remove(&name);
                }
            }
        }
    }

    /// Returns every function, ordered by name and OID as a whole read
    /// lists them.
    pub(super) fn functions_by_name(&self) -> FunctionsByName<PgFunction> {
        let mut functions: Vec<&Arc<PgFunction>> = self
            .builtin_functions
            .values()
            .chain(self.functions.values())
            .collect();
        functions.sort_unstable_by(|left, right| {
            (&left.model().proname, left.oid()).cmp(&(&right.model().proname, right.oid()))
        });
        functions.into_iter().map(Arc::clone).collect()
    }

    /// Returns every sequence.
    pub(super) fn sequence_list(&self) -> Vec<Arc<PgSequenceEntry>> {
        self.sequences.values().map(Arc::clone).collect()
    }

    /// Returns every domain of the catalog sorted by schema and name.
    pub(super) fn catalog_domains(&self) -> Arc<[CatalogDomain]> {
        let mut domains: Vec<CatalogDomain> = self
            .domains
            .values()
            .map(|domain| CatalogDomain {
                entry: Arc::clone(&domain.entry),
                unlisted: domain.unlisted.clone(),
            })
            .collect();
        domains.sort_unstable_by(|left, right| {
            (left.entry.schema(), left.entry.name())
                .cmp(&(right.entry.schema(), right.entry.name()))
        });
        domains.into()
    }
}

/// What every step reads beside the rows of its objects.
pub(super) struct Context<'a> {
    /// The version of the server the rows were read from.
    pub(super) version: ServerVersion,
    /// The path the expressions were printed under.
    pub(super) search_path: &'a [(&'a str, bool)],
    /// The rows of the catalog lookups.
    pub(super) cache: &'a CatalogCache,
    /// The types whose columns are left out.
    pub(super) denylist_types: &'a [String],
    /// The schemas read.
    pub(super) schemas: &'a [String],
}

impl Context<'_> {
    /// Returns `expression`'s calls resolved against `functions` under the
    /// path of the read, or no calls for an absent expression.
    fn calls(
        &self,
        expression: Option<&Expr>,
        functions: &FunctionsByName<PgFunction>,
    ) -> ExpressionCalls<PgFunction> {
        expression.map_or_else(ExpressionCalls::default, |expression| {
            ExpressionCalls::resolve(
                expression,
                functions,
                self.search_path,
                IdentifierCase::AsWritten,
            )
        })
    }

    /// Returns the metadata of `index`, defined on `relation` and documented
    /// by `description`, with the calls of its key and predicate resolved
    /// against `functions`.
    fn index_metadata<On: IndexedRelation>(
        &self,
        index: &PgIndexEntry<On>,
        relation: &Arc<On::Relation>,
        description: Option<String>,
        functions: &FunctionsByName<PgFunction>,
    ) -> IndexMetadata<On> {
        let key_calls = self.calls(Some(index.expression()), functions);
        let predicate_calls = self.calls(index.predicate(), functions);
        IndexMetadata::new(Arc::clone(relation))
            .with_calls(key_calls, predicate_calls)
            .with_description(description)
    }
}

/// The rows describing relations beside their own, by relation OID.
#[derive(Debug, Default)]
pub(super) struct RelationExtras {
    /// The `COMMENT ON` text of each relation, index and sequence.
    pub(super) descriptions: HashMap<u32, String>,
    /// The name of the extension each member relation belongs to.
    pub(super) extensions: HashMap<u32, String>,
    /// The privileges each extension's relation was installed with.
    pub(super) extension_grants: HashMap<u32, Vec<PgExtensionGrant>>,
}

/// The sequences column defaults draw from.
pub(super) struct Sequences<'a> {
    /// Every sequence of the schemas read.
    all: &'a [Arc<PgSequenceEntry>],
    /// The identity sequences by schema, table and column.
    identity: HashMap<(&'a str, &'a str, &'a str), &'a Arc<PgSequenceEntry>>,
}

impl<'a> Sequences<'a> {
    /// Indexes `all`.
    pub(super) fn new(all: &'a [Arc<PgSequenceEntry>]) -> Self {
        Self {
            all,
            identity: PgSequenceEntry::identity_sequences(all),
        }
    }
}

/// A function read, before the calls of its bound body are resolved.
pub(super) struct LoadedFunction {
    /// The function.
    function: Arc<PgFunction>,
    /// Its metadata.
    metadata: crate::database::PgProcMetadata,
    /// The functions `pg_depend` records its bound body reaching.
    bound_dependencies: Vec<u32>,
}

impl LoadedFunction {
    /// Returns the function.
    pub(super) fn function(&self) -> &Arc<PgFunction> {
        &self.function
    }
}

/// Returns the defaults of `function`'s trailing input arguments from
/// `printed`, the list `pg_get_expr` prints for its `proargdefaults`.
///
/// # Errors
///
/// Returns [`PgDatabaseBuildError::UnparsableArgumentDefaults`] when
/// `printed` is no comma-separated list of expressions.
pub(super) fn parse_argument_defaults(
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

/// Returns the functions `rows` describes, in the order they were read.
///
/// # Errors
///
/// Returns [`PgDatabaseBuildError::UnparsableArgumentDefaults`] when the
/// argument defaults of a function do not parse.
pub(super) fn load_functions(
    rows: FunctionRows,
    cache: &CatalogCache,
    temporary_schema: Option<&Arc<str>>,
    shared: &mut PgSharedObjects,
) -> Result<Vec<LoadedFunction>, PgDatabaseBuildError> {
    let mut acls = rows.execute_grants.into_iter().fold(
        HashMap::<u32, Vec<ProcAclEntry>>::new(),
        |mut acls, entry| {
            acls.entry(entry.function_oid).or_default().push(entry);
            acls
        },
    );
    let mut bound_definitions: HashMap<u32, (String, Vec<String>, Vec<String>)> = rows
        .bound_definitions
        .into_iter()
        .map(|(function, definition, names, schemas)| (function, (definition, names, schemas)))
        .collect();
    let mut argument_defaults: HashMap<u32, String> = rows.argument_defaults.into_iter().collect();
    let mut bound_dependencies = rows.bound_dependencies.into_iter().fold(
        HashMap::<u32, Vec<u32>>::new(),
        |mut reached, (function, called)| {
            reached.entry(function).or_default().push(called);
            reached
        },
    );
    let mut aggregate_kinds: HashMap<u32, AggregateKind> = rows
        .aggregate_kinds
        .into_iter()
        .map(|(function, kind, direct_arguments)| {
            (function, aggregate_kind(&kind, direct_arguments))
        })
        .collect();
    // PostgreSQL lets a function belong to one extension at most.
    let mut extension_memberships: HashMap<u32, String> =
        rows.extension_memberships.into_iter().collect();
    let mut extension_grants = PgExtensionGrant::by_object(rows.extension_grants)?;
    let mut descriptions: HashMap<u32, String> = rows.descriptions.into_iter().collect();
    let mut loaded = Vec::with_capacity(rows.functions.len());
    for function in rows.functions {
        let oid = function.oid;
        let extras = FunctionExtras {
            acls: acls.remove(&oid),
            aggregate_kind: aggregate_kinds.remove(&oid),
            extension: extension_memberships.remove(&oid),
            extension_grants: extension_grants.remove(&oid).unwrap_or_default(),
            description: descriptions.remove(&oid),
            definition: bound_definitions.remove(&oid),
            defaults: argument_defaults.remove(&oid),
            bound_dependencies: bound_dependencies.remove(&oid).unwrap_or_default(),
        };
        loaded.push(load_function(
            function,
            cache,
            temporary_schema,
            shared,
            extras,
        )?);
    }
    Ok(loaded)
}

/// The rows describing one function beside its own.
struct FunctionExtras {
    /// Its `EXECUTE` grants.
    acls: Option<Vec<ProcAclEntry>>,
    /// Its aggregate kind, for an aggregate.
    aggregate_kind: Option<AggregateKind>,
    /// The extension it belongs to.
    extension: Option<String>,
    /// The privileges its extension installed it with.
    extension_grants: Vec<PgExtensionGrant>,
    /// Its `COMMENT ON` text.
    description: Option<String>,
    /// The definition of its bound body, with the relations it names.
    definition: Option<(String, Vec<String>, Vec<String>)>,
    /// Its argument defaults as `pg_get_expr` prints them.
    defaults: Option<String>,
    /// The functions `pg_depend` records its bound body reaching.
    bound_dependencies: Vec<u32>,
}

/// Returns the function `row` describes with the rows `extras` beside it.
///
/// # Errors
///
/// Returns [`PgDatabaseBuildError::UnparsableArgumentDefaults`] when its
/// argument defaults do not parse.
fn load_function(
    row: PgProc,
    cache: &CatalogCache,
    temporary_schema: Option<&Arc<str>>,
    shared: &mut PgSharedObjects,
    extras: FunctionExtras,
) -> Result<LoadedFunction, PgDatabaseBuildError> {
    let metadata = crate::database::PgProcMetadata::new(&row, cache, extras.acls.as_deref())
        .with_aggregate_kind(extras.aggregate_kind)
        .with_extension(extras.extension)
        .with_extension_grants(extras.extension_grants)
        .with_description(extras.description);
    let schema = cache
        .namespace(row.pronamespace)
        .unwrap_or_default()
        .to_owned();
    let language = cache.language(row.prolang).map(ToOwned::to_owned);
    let mut function = PgFunction::new(row, schema, language);
    if let Some((definition, names, schemas)) = extras.definition {
        let printed = PrintedDefinition {
            text: definition,
            sources: visible_sources(names, &schemas),
            temporary_schema: temporary_schema.map(Arc::clone),
        };
        let Ok(body) = shared.bound_bodies.parsed(printed, |printed| {
            Ok::<_, Infallible>(BoundBody::read(printed))
        });
        function = function.with_bound_body(body);
    }
    if let Some(printed) = extras.defaults {
        let parsed = shared
            .argument_defaults
            .parsed_or_error(printed, |printed| {
                parse_argument_defaults(&function, printed.as_str())
            })?;
        function = function.with_shared_argument_defaults(parsed);
    }
    Ok(LoadedFunction {
        function: shared.share(function.oid(), function),
        metadata,
        bound_dependencies: extras.bound_dependencies,
    })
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

/// Adds the `loaded` functions, the calls of their bound bodies resolved
/// against `functions`.
pub(super) fn add_functions(
    mut builder: Builder,
    loaded: Vec<LoadedFunction>,
    functions: &FunctionsByName<PgFunction>,
    shared: &mut PgSharedObjects,
) -> Builder {
    for LoadedFunction {
        function,
        metadata,
        bound_dependencies,
    } in loaded
    {
        let metadata = match function.bound_body() {
            Some(body) => metadata.with_bound_functions(
                bound_calls(body, functions)
                    .map(|pinned| {
                        let mut reached = bound_dependencies;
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
        builder = builder.add_function(function, metadata);
    }
    builder
}

/// What the table steps read beside the rows of the tables.
pub(super) struct TableInputs<'a> {
    /// What every step reads.
    pub(super) context: &'a Context<'a>,
    /// Every function, for the calls of the tables' expressions.
    pub(super) functions: &'a FunctionsByName<PgFunction>,
    /// Every sequence of the schemas read.
    pub(super) sequences: &'a Sequences<'a>,
}

/// Returns each table of `tables` beside its OID, as `rows` records it.
///
/// # Errors
///
/// Returns a [`PgDatabaseBuildError`] when a table has no catalog rows or
/// cannot be represented.
pub(super) fn read_tables(
    tables: Vec<Table>,
    rows: &TableRows,
    shared: &mut PgSharedObjects,
) -> Result<Vec<(u32, Arc<PgTable>)>, PgDatabaseBuildError> {
    let mut read = Vec::with_capacity(tables.len());
    for row in tables {
        let oid = rows.oid(&row).ok_or(diesel::result::Error::NotFound)?;
        let facts = rows
            .facts
            .get(&oid)
            .ok_or(diesel::result::Error::NotFound)?;
        read.push((oid, shared.share(oid, PgTable::new(row, facts)?)));
    }
    Ok(read)
}

/// Adds each of `tables`, ordered by schema and name, with the objects
/// belonging to it, taking their rows out of `rows` and `extras`.
///
/// # Errors
///
/// Returns a [`PgDatabaseBuildError`] when a row of a table cannot be
/// represented.
pub(super) fn add_tables(
    mut builder: Builder,
    inputs: &TableInputs<'_>,
    mut tables: Vec<(u32, Arc<PgTable>)>,
    rows: &mut TableRows,
    extras: &mut RelationExtras,
    shared: &mut PgSharedObjects,
    held: &mut HeldUnits,
) -> Result<Builder, PgDatabaseBuildError> {
    tables.sort_by(|(_, left), (_, right)| {
        (left.schema(), left.name()).cmp(&(right.schema(), right.name()))
    });
    let context = inputs.context;
    for (oid, table) in tables {
        let LoadedTable {
            metadata,
            foreign_keys,
            policies,
        } = table.metadata(
            rows,
            context.version,
            context.denylist_types,
            context.cache,
            shared,
        )?;
        builder = add_table_columns(builder, inputs, oid, &metadata, shared);
        builder = add_table_checks(builder, inputs, oid, &metadata, shared);
        for (foreign_key, key_metadata) in foreign_keys {
            let key_metadata =
                shared.share((oid, &foreign_key.model().constraint_name), key_metadata);
            builder = builder.add_foreign_key(foreign_key, key_metadata);
        }
        let descriptions = table_index_descriptions(&metadata, extras);
        builder = add_table_indexes(builder, inputs, &table, &metadata, &descriptions, shared);

        let mut held_policies = Vec::with_capacity(policies.len());
        let mut expressions: Vec<Arc<Expr>> = Vec::new();
        for (policy, definition) in policies {
            let mut parse = |printed: Option<String>| {
                shared
                    .policy_expressions
                    .parsed(printed?, |sql| {
                        Parser::new(&PostgreSqlDialect {})
                            .try_with_sql(sql)?
                            .parse_expr()
                    })
                    .ok()
            };
            let using = parse(definition.using);
            let check = parse(definition.check);
            expressions.extend(using.iter().chain(check.iter()).map(Arc::clone));
            // A stored name, quoted so that folding cannot rename it.
            let owners: Vec<Owner> = definition
                .roles
                .iter()
                .map(|role| Owner::Ident(Ident::with_quote('"', role.as_str())))
                .collect();
            let policy_metadata = PolicyMetadata::new(
                context.calls(using.as_deref(), inputs.functions),
                context.calls(check.as_deref(), inputs.functions),
                using,
                check,
                owners,
            );
            let policy_metadata = shared.share(policy.oid(), policy_metadata);
            builder = builder.add_policy(Arc::clone(&policy), policy_metadata);
            held_policies.push((policy, definition.roles));
        }

        let metadata = metadata
            .with_extension(extras.extensions.remove(&oid))
            .with_extension_grants(extras.extension_grants.remove(&oid).unwrap_or_default());
        held.record_calls(
            Caller::Table(oid),
            metadata
                .columns()
                .flat_map(|column| {
                    column
                        .default_expression()
                        .into_iter()
                        .chain(column.generation_expression())
                })
                .chain(
                    metadata
                        .check_constraints()
                        .map(PgCheckConstraint::expression),
                )
                .chain(
                    metadata
                        .indices()
                        .chain(metadata.unique_indices())
                        .chain(metadata.exclusion_indices())
                        .flat_map(|index| [Some(index.expression()), index.predicate()])
                        .flatten(),
                )
                .chain(expressions.iter().map(AsRef::as_ref)),
        );
        let metadata = shared.share(oid, metadata);
        builder = builder.add_table(Arc::clone(&table), metadata)?;
        held.tables.insert(
            oid,
            HeldTable {
                table,
                policies: held_policies,
            },
        );
    }
    Ok(builder)
}

/// Returns the `COMMENT ON` text of each index of a table, taken out of
/// `extras`.
fn table_index_descriptions(
    metadata: &crate::model_metadata::TableMetadata,
    extras: &mut RelationExtras,
) -> HashMap<u32, String> {
    metadata
        .unique_indices()
        .chain(metadata.exclusion_indices())
        .chain(metadata.indices())
        .filter_map(|index| {
            extras
                .descriptions
                .remove(&index.oid())
                .map(|description| (index.oid(), description))
        })
        .collect()
}

/// Adds the columns of the table `oid` its `metadata` holds, in their order.
pub(super) fn add_table_columns(
    mut builder: Builder,
    inputs: &TableInputs<'_>,
    oid: u32,
    metadata: &crate::model_metadata::TableMetadata,
    shared: &mut PgSharedObjects,
) -> Builder {
    let context = inputs.context;
    for column in metadata.column_arcs() {
        let column_metadata = metadata
            .column_metadata(column.column_name())
            .expect("a column of the table carries the metadata read with it")
            .clone()
            .with_calls(
                context.calls(column.default_expression(), inputs.functions),
                context.calls(column.generation_expression(), inputs.functions),
            )
            .with_drawn_sequences(PgSequenceEntry::drawn_by(
                column.default_expression(),
                inputs.sequences.all,
            ))
            .with_identity_sequence(
                inputs
                    .sequences
                    .identity
                    .get(&(
                        column.table_schema(),
                        column.table_name(),
                        column.column_name(),
                    ))
                    .map(|sequence| Arc::clone(sequence)),
            );
        let column_metadata = shared.share((oid, column.column_name()), column_metadata);
        builder = builder.add_column(Arc::clone(column), column_metadata);
    }
    builder
}

/// Adds the check constraints of the table `oid` its `metadata` holds.
pub(super) fn add_table_checks(
    mut builder: Builder,
    inputs: &TableInputs<'_>,
    oid: u32,
    metadata: &crate::model_metadata::TableMetadata,
    shared: &mut PgSharedObjects,
) -> Builder {
    for check in metadata.check_constraint_arcs() {
        let check_metadata = check.metadata(metadata, inputs.functions, inputs.context.search_path);
        let check_metadata = shared.share((oid, check.name()), check_metadata);
        builder = builder.add_check_constraint(Arc::clone(check), check_metadata);
    }
    builder
}

/// Adds the unique, exclusion and plain indexes of `table` its `metadata`
/// holds, each documented by its entry of `descriptions`.
pub(super) fn add_table_indexes(
    mut builder: Builder,
    inputs: &TableInputs<'_>,
    table: &Arc<PgTable>,
    metadata: &crate::model_metadata::TableMetadata,
    descriptions: &HashMap<u32, String>,
    shared: &mut PgSharedObjects,
) -> Builder {
    let context = inputs.context;
    let mut index_metadata = |index: &PgIndexEntry| {
        let description = descriptions.get(&index.oid()).cloned();
        let index_metadata = context.index_metadata(index, table, description, inputs.functions);
        shared.share(index.oid(), index_metadata)
    };
    for index in metadata.unique_index_arcs() {
        builder = builder.add_unique_index(Arc::clone(index), index_metadata(index));
    }
    for index in metadata.exclusion_index_arcs() {
        builder = builder.add_exclusion_index(Arc::clone(index), index_metadata(index));
    }
    for index in metadata.index_arcs() {
        builder = builder.add_index(Arc::clone(index), index_metadata(index));
    }
    builder
}

/// Adds the columns, checks, indexes and policies of `table`, of the OID
/// `oid`, again with their calls resolved against the functions of
/// `inputs`, keeping what `database` holds for them.
pub(super) fn rebind_table(
    mut builder: Builder,
    inputs: &TableInputs<'_>,
    oid: u32,
    table: &HeldTable,
    database: &crate::PgDieselDatabase,
    shared: &mut PgSharedObjects,
) -> Builder {
    let Some(metadata) = database.table_metadata(&table.table) else {
        return builder;
    };
    let mut descriptions: HashMap<u32, String> = HashMap::new();
    for index in metadata.unique_index_arcs() {
        if let Some(description) = database
            .unique_index_metadata(index)
            .and_then(IndexMetadata::description)
        {
            descriptions.insert(index.oid(), description.to_owned());
        }
        builder.remove_unique_index(index);
    }
    for index in metadata.exclusion_index_arcs() {
        if let Some(description) = database
            .exclusion_index_metadata(index)
            .and_then(IndexMetadata::description)
        {
            descriptions.insert(index.oid(), description.to_owned());
        }
        builder.remove_exclusion_index(index);
    }
    for index in metadata.index_arcs() {
        if let Some(description) = database
            .index_metadata(index)
            .and_then(IndexMetadata::description)
        {
            descriptions.insert(index.oid(), description.to_owned());
        }
        builder.remove_index(index);
    }
    for column in metadata.column_arcs() {
        builder.remove_column(column);
    }
    for check in metadata.check_constraint_arcs() {
        builder.remove_check_constraint(check);
    }
    builder = add_table_columns(builder, inputs, oid, metadata, shared);
    builder = add_table_checks(builder, inputs, oid, metadata, shared);
    builder = add_table_indexes(
        builder,
        inputs,
        &table.table,
        metadata,
        &descriptions,
        shared,
    );
    rebind_policies(
        builder,
        inputs.context,
        inputs.functions,
        table,
        database,
        shared,
    )
}

/// Removes `table` and every object belonging to it but its triggers and
/// rules, which `database` lists.
pub(super) fn remove_table(
    builder: &mut Builder,
    table: &HeldTable,
    database: &crate::PgDieselDatabase,
) {
    if let Some(metadata) = database.table_metadata(&table.table) {
        for column in metadata.column_arcs() {
            builder.remove_column(column);
        }
        for check in metadata.check_constraint_arcs() {
            builder.remove_check_constraint(check);
        }
        for key in metadata.foreign_key_arcs() {
            builder.remove_foreign_key(key);
        }
        for index in metadata.unique_index_arcs() {
            builder.remove_unique_index(index);
        }
        for index in metadata.exclusion_index_arcs() {
            builder.remove_exclusion_index(index);
        }
        for index in metadata.index_arcs() {
            builder.remove_index(index);
        }
    }
    for (policy, _) in &table.policies {
        builder.remove_policy(policy);
    }
    builder.remove_table(&table.table);
}

/// Adds the policies of `table` again with their calls resolved against
/// `functions`, keeping the trees and roles `database` holds for them.
pub(super) fn rebind_policies(
    mut builder: Builder,
    context: &Context<'_>,
    functions: &FunctionsByName<PgFunction>,
    table: &HeldTable,
    database: &crate::PgDieselDatabase,
    shared: &mut PgSharedObjects,
) -> Builder {
    for (policy, _) in &table.policies {
        let Some(held) = database.policy_metadata(policy) else {
            continue;
        };
        let mut rebound = held.clone();
        rebound.using_calls = context.calls(held.using_expression.as_deref(), functions);
        rebound.check_calls = context.calls(held.check_expression.as_deref(), functions);
        if builder.remove_policy(policy) {
            let rebound = shared.share(policy.oid(), rebound);
            builder = builder.add_policy(Arc::clone(policy), rebound);
        }
    }
    builder
}

/// Adds the plain view `row`, of which `pg_class` records `facts`.
///
/// # Errors
///
/// Returns [`PgDatabaseBuildError::ViewDefinition`] when its definition
/// cannot be read.
pub(super) fn add_view(
    builder: Builder,
    oid: Option<u32>,
    row: PgView,
    facts: ViewFacts,
    shared: &mut PgSharedObjects,
    held: &mut HeldUnits,
) -> Result<Builder, PgDatabaseBuildError> {
    let view = PgViewDefinition::plain_from_row(row, facts, &mut shared.view_queries)?;
    let view = shared.share_value(view);
    if let Some(oid) = oid {
        held.views.insert(oid, Arc::clone(&view));
    }
    Ok(builder.add_view(view, ()))
}

/// Adds the materialized view `row` of the OID `oid`, of which `pg_class`
/// records `facts`, with the indexes `indexes` over the attributes
/// `attributes`.
///
/// # Errors
///
/// Returns a [`PgDatabaseBuildError`] when its definition or an index
/// cannot be read.
#[expect(
    clippy::too_many_arguments,
    reason = "a materialized view is added from its own rows and those of its indexes"
)]
pub(super) fn add_materialized_view(
    mut builder: Builder,
    inputs: &TableInputs<'_>,
    oid: u32,
    row: PgMatview,
    facts: ViewFacts,
    (attributes, indexes): (Vec<AttributeFacts>, Vec<IndexRow>),
    descriptions: &mut HashMap<u32, String>,
    shared: &mut PgSharedObjects,
    held: &mut HeldUnits,
) -> Result<Builder, PgDatabaseBuildError> {
    let view = PgViewDefinition::materialized_from_row(row, facts, &mut shared.view_queries)?;
    let view = shared.share(oid, view);
    let mut held_indexes = Vec::with_capacity(indexes.len());
    let mut expressions: Vec<Expr> = Vec::new();
    for index_row in indexes {
        // A materialized view carries no constraint for an index to back.
        let index = PgIndexEntry::from_catalog(
            index_row,
            view.schema().to_owned(),
            view.name().to_owned(),
            &attributes,
            None,
            shared,
        )?;
        let description = descriptions.remove(&index.oid());
        let index_metadata =
            inputs
                .context
                .index_metadata(&index, &view, description, inputs.functions);
        expressions.push(index.expression().clone());
        expressions.extend(index.predicate().cloned());
        let index_metadata = shared.share(index.oid(), index_metadata);
        let index = shared.share(index.oid(), index);
        builder = builder.add_materialized_view_index(Arc::clone(&index), index_metadata);
        held_indexes.push(index);
    }
    held.record_calls(Caller::MaterializedView(oid), &expressions);
    held.materialized_views.insert(
        oid,
        HeldMaterializedView {
            view: Arc::clone(&view),
            indexes: held_indexes,
        },
    );
    Ok(builder.add_materialized_view(view, ()))
}

/// Adds the indexes of the materialized view `view` again with their calls
/// resolved against `functions`, keeping their descriptions.
pub(super) fn rebind_materialized_view(
    mut builder: Builder,
    context: &Context<'_>,
    functions: &FunctionsByName<PgFunction>,
    view: &HeldMaterializedView,
    database: &crate::PgDieselDatabase,
    shared: &mut PgSharedObjects,
) -> Builder {
    let rebound: Vec<_> = view
        .indexes
        .iter()
        .map(|index| {
            let description = database
                .materialized_view_index_metadata(index)
                .and_then(IndexMetadata::description)
                .map(ToOwned::to_owned);
            context.index_metadata(index.as_ref(), &view.view, description, functions)
        })
        .collect();
    for index in &view.indexes {
        builder.remove_materialized_view_index(index);
    }
    for (index, metadata) in view.indexes.iter().zip(rebound) {
        let metadata = shared.share(index.oid(), metadata);
        builder = builder.add_materialized_view_index(Arc::clone(index), metadata);
    }
    builder
}

/// Adds each sequence of `sequences`, documented by its entry of
/// `descriptions`.
pub(super) fn add_sequences(
    mut builder: Builder,
    sequences: impl IntoIterator<Item = Arc<PgSequenceEntry>>,
    descriptions: &mut HashMap<u32, String>,
    held: &mut HeldUnits,
) -> Builder {
    for sequence in sequences {
        let description = descriptions.remove(&sequence.oid());
        held.sequences.insert(sequence.oid(), Arc::clone(&sequence));
        builder = builder.add_sequence(sequence, description);
    }
    builder
}

/// Adds the rule `row` of a session whose temporary schema is
/// `temporary_schema`.
///
/// # Errors
///
/// Returns [`PgDatabaseBuildError::RuleDefinition`] when its definition
/// cannot be read.
pub(super) fn add_rule(
    builder: Builder,
    row: RuleRow,
    temporary_schema: Option<&Arc<str>>,
    shared: &mut PgSharedObjects,
    held: &mut HeldUnits,
) -> Result<Builder, PgDatabaseBuildError> {
    let rule = PgRuleEntry::from_row(row, temporary_schema.map(Arc::clone), &mut shared.rules)?;
    let rule = shared.share(rule.oid(), rule);
    let target = rule.target();
    held.rules
        .entry((target.schema().to_owned(), target.name().to_owned()))
        .or_default()
        .push(Arc::clone(&rule));
    Ok(builder.add_rule(rule, ()))
}

/// Adds the trigger `row`.
///
/// # Errors
///
/// Returns [`PgDatabaseBuildError::TriggerDefinition`] when its definition
/// cannot be read.
pub(super) fn add_trigger(
    builder: Builder,
    mut row: TriggerRow,
    shared: &mut PgSharedObjects,
    held: &mut HeldUnits,
) -> Result<Builder, PgDatabaseBuildError> {
    let description = row.description.take();
    let trigger = TriggerMetadata::from_row(row, &mut shared.trigger_conditions)?;
    let trigger = shared.share(trigger.oid, trigger);
    held.triggers
        .entry((
            trigger.target.schema().to_owned(),
            trigger.target.name().to_owned(),
        ))
        .or_default()
        .push(Arc::clone(&trigger));
    Ok(builder.add_trigger(trigger, description))
}

/// The `COMMENT ON` texts documenting types and their constraints, by OID.
#[derive(Debug, Default)]
pub(super) struct TypeDescriptions {
    /// The text of each type.
    pub(super) types: HashMap<u32, String>,
    /// The text of each constraint.
    pub(super) constraints: HashMap<u32, String>,
    /// The name of the extension each member type belongs to.
    pub(super) extensions: HashMap<u32, String>,
}

/// Returns the metadata of `domain`, its calls resolved against
/// `functions`.
fn domain_metadata(
    context: &Context<'_>,
    domain: &PgDomainEntry,
    functions: &FunctionsByName<PgFunction>,
) -> DomainMetadata {
    DomainMetadata::new(
        context.calls(domain.default_expression(), functions),
        domain
            .checks()
            .iter()
            .map(|check| context.calls(Some(check.expression()), functions))
            .collect(),
    )
}

/// Adds the domains `domains`, those of the schemas read to the builder
/// and every one to `held`.
pub(super) fn add_domains(
    mut builder: Builder,
    context: &Context<'_>,
    functions: &FunctionsByName<PgFunction>,
    domains: Vec<PgDomainEntry>,
    descriptions: &mut TypeDescriptions,
    shared: &mut PgSharedObjects,
    held: &mut HeldUnits,
) -> Builder {
    for domain in domains {
        let metadata = domain_metadata(context, &domain, functions).with_descriptions(
            descriptions.types.remove(&domain.oid()),
            domain
                .checks()
                .iter()
                .map(|check| descriptions.constraints.remove(&check.oid()))
                .collect(),
        );
        held.record_calls(
            Caller::Domain(domain.oid()),
            domain
                .default_expression()
                .into_iter()
                .chain(domain.checks().iter().map(PgDomainCheck::expression)),
        );
        let listed = context
            .schemas
            .iter()
            .any(|schema| schema == domain.schema());
        let entry = shared.share(domain.oid(), domain);
        let unlisted = if listed {
            builder = builder.add_domain(Arc::clone(&entry), shared.share(entry.oid(), metadata));
            None
        } else {
            Some(metadata)
        };
        held.domains
            .insert(entry.oid(), HeldDomain { entry, unlisted });
    }
    builder
}

/// Adds the domain `domain` again with its calls resolved against
/// `functions`, keeping its descriptions.
pub(super) fn rebind_domain(
    mut builder: Builder,
    context: &Context<'_>,
    functions: &FunctionsByName<PgFunction>,
    domain: &mut HeldDomain,
    database: &crate::PgDieselDatabase,
    shared: &mut PgSharedObjects,
) -> Builder {
    let entry = &domain.entry;
    let rebound = |held: &DomainMetadata| {
        domain_metadata(context, entry, functions).with_descriptions(
            held.description().map(ToOwned::to_owned),
            (0..entry.checks().len())
                .map(|position| held.check_description(position).map(ToOwned::to_owned))
                .collect(),
        )
    };
    match &domain.unlisted {
        Some(held) => domain.unlisted = Some(rebound(held)),
        None => {
            if let Some(held) = database.domain_metadata(entry) {
                let metadata = rebound(held);
                if builder.remove_domain(entry) {
                    builder =
                        builder.add_domain(Arc::clone(entry), shared.share(entry.oid(), metadata));
                }
            }
        }
    }
    builder
}

/// Adds the user-defined types `types`.
pub(super) fn add_user_defined_types(
    mut builder: Builder,
    types: Vec<PgUserDefinedType>,
    descriptions: &mut TypeDescriptions,
    shared: &mut PgSharedObjects,
    held: &mut HeldUnits,
) -> Builder {
    for user_defined_type in types {
        let metadata = UserDefinedTypeMetadata::new(
            descriptions.types.remove(&user_defined_type.oid()),
            descriptions.extensions.remove(&user_defined_type.oid()),
        );
        let user_defined_type = shared.share(user_defined_type.oid(), user_defined_type);
        held.user_defined_types
            .insert(user_defined_type.oid(), Arc::clone(&user_defined_type));
        builder = builder.add_user_defined_type(user_defined_type, metadata);
    }
    builder
}

/// Returns the policies each role applies, by role name, listed in the
/// order of the schema and name of their table.
fn policies_by_role(held: &HeldUnits) -> HashMap<&str, Vec<Arc<PgPolicy>>> {
    let mut tables: Vec<&HeldTable> = held.tables.values().collect();
    tables.sort_unstable_by(|left, right| {
        (left.table.schema(), left.table.name()).cmp(&(right.table.schema(), right.table.name()))
    });
    let mut policies: HashMap<&str, Vec<Arc<PgPolicy>>> = HashMap::new();
    for table in tables {
        for (policy, roles) in &table.policies {
            for role in roles {
                policies
                    .entry(role.as_str())
                    .or_default()
                    .push(Arc::clone(policy));
            }
        }
    }
    policies
}

/// Returns the metadata of each role of `held`, the policies they apply
/// read from its tables.
pub(super) fn role_metadata(
    held: &HeldUnits,
    shared: &mut PgSharedObjects,
) -> Vec<(Arc<PgRole>, Arc<RoleMetadata>)> {
    let mut policies = policies_by_role(held);
    held.roles
        .iter()
        .filter_map(|(role, member_of)| {
            let oid = role.oid?;
            let policies = role
                .rolname
                .as_deref()
                .and_then(|name| policies.remove(name))
                .unwrap_or_default();
            let metadata = RoleMetadata::new(member_of.clone(), policies);
            Some((Arc::clone(role), shared.share(oid, metadata)))
        })
        .collect()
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

/// Returns the grants the relation ACL rows `rows` hold, sorted by schema,
/// relation and grantee.
///
/// # Errors
///
/// Returns [`PgDatabaseBuildError::UnrepresentablePrivilege`] when a row
/// names a privilege no action spells.
pub(super) fn table_grants(
    rows: Vec<AclTableGrant>,
    version: ServerVersion,
    shared: &mut PgSharedObjects,
) -> Result<Vec<Arc<PgTableGrant>>, PgDatabaseBuildError> {
    // The server expands `GRANT ALL` into one `aclexplode` row per
    // privilege, so the rows of one relation and grantee group back into
    // the grant the DDL wrote.
    let mut by_relation: BTreeMap<(String, String, Option<String>), Vec<AclTableGrant>> =
        BTreeMap::new();
    for grant in rows {
        by_relation
            .entry((
                grant.table_schema.clone(),
                grant.table_name.clone(),
                grant.grantee.clone(),
            ))
            .or_default()
            .push(grant);
    }
    let mut grants = Vec::new();
    for ((table_schema, table_name, grantee), rows) in by_relation {
        let held: BTreeSet<String> = rows
            .iter()
            .map(|row| row.privilege_type.to_uppercase())
            .collect();
        let full: BTreeSet<String> = all_privileges_for(&rows[0].relkind, version)
            .iter()
            .copied()
            .map(ToString::to_string)
            .collect();
        if !full.is_empty() && held == full {
            let grant = PgTableGrant::new(
                rows[0].grantor.clone(),
                grantee.as_deref(),
                table_schema,
                Some(table_name),
                None,
                rows.iter().all(|row| row.is_grantable),
            );
            grants.push(shared.share_value(grant));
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
            grants.push(shared.share_value(grant));
        }
    }
    Ok(grants)
}

/// Returns the grants the schema ACL rows `rows` hold, which go through the
/// table grants as in `ParserDB`, each naming its schema and no relation.
///
/// # Errors
///
/// Returns [`PgDatabaseBuildError::UnrepresentablePrivilege`] when a row
/// names a privilege no action spells.
pub(super) fn schema_grants(
    rows: Vec<AclSchemaGrant>,
    shared: &mut PgSharedObjects,
) -> Result<Vec<Arc<PgTableGrant>>, PgDatabaseBuildError> {
    rows.into_iter()
        .map(|row| {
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
            Ok(shared.share_value(grant))
        })
        .collect()
}

/// Returns the grants the column ACL rows `rows` hold, in their order.
///
/// # Errors
///
/// Returns [`PgDatabaseBuildError::UnrepresentablePrivilege`] when a row
/// names a privilege no action spells.
pub(super) fn column_grants(
    rows: Vec<AclColumnGrant>,
    shared: &mut PgSharedObjects,
) -> Result<Vec<Arc<PgColumnGrant>>, PgDatabaseBuildError> {
    rows.into_iter()
        .map(|row| {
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
            Ok(shared.share_value(grant))
        })
        .collect()
}

/// Returns the relation a column or relation grant is on, `None` for a
/// schema grant.
pub(super) fn table_grant_relation(grant: &PgTableGrant) -> Option<(&str, &str)> {
    grant
        .relation_name()
        .map(|relation| (grant.schema_name(), relation))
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
