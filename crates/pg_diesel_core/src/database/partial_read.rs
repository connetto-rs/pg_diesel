//! The read of only the relations, functions and types whose catalog rows
//! changed since the read a [`PgSharedObjects`] holds, beside the objects
//! depending on them, replacing them in the database of that read.

use std::{
    collections::{HashMap, HashSet},
    ops::Range,
    sync::Arc,
};

use diesel::{
    PgConnection, QueryableByName, RunQueryDsl,
    sql_types::{Array, Oid, Text, Untyped},
};

use super::{
    AclColumnGrant, AclExtensionGrant, AclTableGrant, CatalogCache, PgCatalogMetadata,
    PgDatabaseBuildError, PgSharedObjects, RowScope,
    assembly::{
        self, Caller, Context, HeldUnits, RelationExtras, RelationName, Sequences, TableInputs,
        TypeDescriptions,
    },
    builder::{catalog_descriptions, under_empty_search_path, view_facts},
    builtin_rows::with_builtin,
    catalog_cache::CatalogCacheRows,
    catalog_rows::{
        FunctionRows, PgCatalogRowsHeader, borrowed_path, quoted_path, view_facts_by_name,
        view_facts_for,
    },
    catalog_versions::{
        self, Changes, NamedCatalog, Owner, OwnerLists, RecentRows, dependents, name_clashes,
        related_types,
    },
    type_facts::{PgTypeCatalog, TypeFactsRows},
};
use crate::{
    PgDieselDatabase,
    cached_sql::{cached_sql, namespace_name},
    database::RelationFilter,
    model_metadata::{
        DomainRows, PgDomainEntry, PgExtensionEntry, PgExtensionGrant, PgRuleEntry,
        PgSequenceEntry, PgUserDefinedType, SequenceRows, StoredExpressionRows, StoredExpressions,
        TriggerMetadata, catalog_identity::CatalogObjects,
    },
    models::{PgMatview, PgProc, PgView, RelationIndexRows, Table, TableCatalogRows, TableRows},
};

/// What a read was asked for and the session it read through, which a
/// partial read shares with the read it starts from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ReadKey {
    /// Where the read was taken.
    pub(super) header: PgCatalogRowsHeader,
    /// The catalog (database) name the database is built under.
    pub(super) catalog: String,
    /// The schemas read.
    pub(super) schemas: Vec<String>,
    /// The types whose columns are left out.
    pub(super) denylist_types: Vec<String>,
}

/// The last database a [`PgSharedObjects`] read, with what the next read
/// needs to read only what changed.
#[derive(Debug)]
pub(super) struct HeldRead {
    /// What the read was asked for.
    pub(super) key: ReadKey,
    /// The versions of the catalog rows, read before the rows.
    pub(super) versions: RecentRows,
    /// The versions of the rows of each object, read before the rows.
    pub(super) lists: OwnerLists,
    /// Every object the database lists, by what a partial read finds it
    /// under.
    pub(super) units: HeldUnits,
    /// The database.
    pub(super) database: PgDieselDatabase,
}

/// The objects a partial read reads again, by OID.
#[derive(Debug, Default)]
struct Reread {
    /// The relations.
    relations: HashSet<u32>,
    /// The functions.
    functions: HashSet<u32>,
    /// The types.
    types: HashSet<u32>,
    /// The relations of which only the triggers are read again.
    triggers: HashSet<u32>,
}

impl Reread {
    /// Adds `owner`, answering whether it is a function not added before,
    /// or `None` for an owner no partial read covers.
    fn add(&mut self, owner: Owner) -> Option<bool> {
        match owner {
            Owner::Relation(oid) => {
                self.relations.insert(oid);
                Some(false)
            }
            Owner::Type(oid) => {
                self.types.insert(oid);
                Some(false)
            }
            Owner::Function(oid) => Some(self.functions.insert(oid)),
            Owner::Other => None,
        }
    }
}

/// Reads again what changed since `held`, whose versions `versions`
/// replaced, answering the read that replaces it, or `None` when the
/// changes call for a whole read.
///
/// # Errors
///
/// Returns a [`PgDatabaseBuildError`] when a query fails or a row cannot be
/// represented.
pub(super) fn read_again(
    held: HeldRead,
    versions: RecentRows,
    connection: &mut PgConnection,
    shared: &mut PgSharedObjects,
) -> Result<Option<HeldRead>, PgDatabaseBuildError> {
    let HeldRead {
        key,
        versions: before,
        mut lists,
        units,
        database,
    } = held;
    if versions.unmoved_since(&before) {
        return Ok(Some(HeldRead {
            key,
            versions: versions.into_held(),
            lists,
            units,
            database,
        }));
    }
    let Some(changes) = catalog_versions::changes(&before, &versions, &mut lists, connection)?
    else {
        return Ok(None);
    };
    if changes.needs_whole_read() {
        return Ok(None);
    }
    let Some(reread) = closure(&changes, connection)? else {
        return Ok(None);
    };
    let types_moved = ["pg_type", "pg_range", "pg_enum", "pg_attribute"]
        .iter()
        .any(|catalog| changes.moved.contains(catalog));
    let stored_moved = types_moved
        || ["pg_constraint", "pg_attrdef"]
            .iter()
            .any(|catalog| changes.moved.contains(catalog))
        || changes.renamed.contains_key(&NamedCatalog::Relations);
    let (database, units) = Replacement {
        types_moved,
        stored_moved,
        key: &key,
        database,
        units,
        reread,
        connection,
        shared,
    }
    .run()?;
    Ok(Some(HeldRead {
        key,
        versions: versions.into_held(),
        lists,
        units,
        database,
    }))
}

/// Returns the objects to read again for `changes`, the changed ones and
/// those whose printed text or binding follows them, or `None` when one of
/// them is of a kind no partial read covers.
///
/// # Errors
///
/// Returns a `diesel::result::Error` if a query fails.
fn closure(
    changes: &Changes,
    connection: &mut PgConnection,
) -> Result<Option<Reread>, diesel::result::Error> {
    let mut reread = Reread {
        triggers: changes.triggers.clone(),
        ..Reread::default()
    };
    for owner in &changes.owners {
        if reread.add(*owner).is_none() {
            return Ok(None);
        }
    }
    // The objects whose name, schema, columns or definition other objects
    // print.
    let mut relations: HashSet<u32> = changes.attributes.clone();
    let mut types: HashSet<u32> = reread.types.clone();
    let mut functions: HashSet<u32> = HashSet::new();
    for (catalog, (rows, names)) in &changes.renamed {
        let Some(others) = name_clashes(*catalog, names, rows, connection)? else {
            return Ok(None);
        };
        let printed = match catalog {
            NamedCatalog::Relations => &mut relations,
            NamedCatalog::Functions => &mut functions,
            NamedCatalog::Types => &mut types,
        };
        printed.extend(rows.iter().copied().chain(others));
    }
    let relation_list: Vec<u32> = relations.iter().copied().collect();
    let type_list: Vec<u32> = types.iter().copied().collect();
    let mut printed: HashSet<u32> = relations
        .into_iter()
        .chain(types)
        .chain(functions)
        .chain(related_types(&relation_list, &type_list, connection)?)
        .collect();
    printed.remove(&0);
    let mut bound: HashSet<u32> = reread.functions.clone();
    let mut referenced: Vec<u32> = printed.iter().chain(&bound).copied().collect();
    while !referenced.is_empty() {
        let mut added: Vec<u32> = Vec::new();
        for dependent in dependents(&referenced, connection)? {
            let owner = dependent.owner();
            let prints = printed.contains(&dependent.referenced);
            if owner == Owner::Other {
                // Operators and casts hold the functions they call.
                if prints || bound.contains(&dependent.referenced) {
                    return Ok(None);
                }
                continue;
            }
            if prints
                && reread.add(owner) == Some(true)
                && let Owner::Function(oid) = owner
            {
                added.push(oid);
            }
        }
        bound.extend(added.iter().copied());
        referenced = added;
    }
    Ok(Some(reread))
}

/// A relation of the schemas read, as the catalog records it now.
#[derive(Debug, QueryableByName)]
struct RelationRow {
    /// The OID.
    #[diesel(sql_type = Oid)]
    oid: u32,
    /// The `pg_class.relkind`.
    #[diesel(sql_type = Text)]
    kind: String,
    /// The schema.
    #[diesel(sql_type = Text)]
    schema: String,
    /// The name.
    #[diesel(sql_type = Text)]
    name: String,
}

/// Returns the relations of the OIDs `relations` in the schemas `schemas`.
///
/// # Errors
///
/// Returns a `diesel::result::Error` if the query fails.
fn relation_rows(
    relations: &[u32],
    schemas: &[String],
    connection: &mut PgConnection,
) -> Result<Vec<RelationRow>, diesel::result::Error> {
    cached_sql::<Untyped>(concat!(
        "SELECT class.oid, class.relkind::text AS kind, ",
        namespace_name!("namespace"),
        "::text AS schema, class.relname::text AS name \
         FROM pg_catalog.pg_class AS class \
         JOIN pg_catalog.pg_namespace AS namespace ON namespace.oid = class.relnamespace \
         WHERE class.oid = ANY($1) AND ",
        namespace_name!("namespace"),
        " = ANY($2)"
    ))
    .bind::<Array<Oid>, _>(relations)
    .bind::<Array<Text>, _>(schemas)
    .load(connection)
}

/// One OID a query lists.
#[derive(Debug, QueryableByName)]
struct OidRow {
    /// The OID.
    #[diesel(sql_type = Oid)]
    oid: u32,
}

/// One `COMMENT ON` text of a relation.
#[derive(Debug, QueryableByName)]
struct DescriptionRow {
    /// The OID of the relation.
    #[diesel(sql_type = Oid)]
    oid: u32,
    /// The text.
    #[diesel(sql_type = Text)]
    description: String,
}

/// Returns the `COMMENT ON` text of each of `relations` and their indexes.
///
/// # Errors
///
/// Returns a `diesel::result::Error` if the query fails.
fn relation_descriptions(
    relations: &[u32],
    connection: &mut PgConnection,
) -> Result<HashMap<u32, String>, diesel::result::Error> {
    let rows: Vec<DescriptionRow> = cached_sql::<Untyped>(
        "SELECT description.objoid AS oid, description.description \
         FROM pg_catalog.pg_description AS description \
         WHERE description.objoid = ANY($1 || ARRAY(SELECT indexrelid \
         FROM pg_catalog.pg_index WHERE indrelid = ANY($1))) \
         AND description.classoid = 'pg_catalog.pg_class'::regclass \
         AND description.objsubid = 0",
    )
    .bind::<Array<Oid>, _>(relations)
    .load(connection)?;
    Ok(rows
        .into_iter()
        .map(|row| (row.oid, row.description))
        .collect())
}

/// Returns the relations whose column defaults draw from one of
/// `sequences` or whose columns own one of them.
///
/// # Errors
///
/// Returns a `diesel::result::Error` if the query fails.
fn sequence_users(
    sequences: &[u32],
    connection: &mut PgConnection,
) -> Result<Vec<u32>, diesel::result::Error> {
    let rows: Vec<OidRow> = cached_sql::<Untyped>(
        "SELECT DISTINCT oid FROM (\
         SELECT attribute_default.adrelid AS oid FROM pg_catalog.pg_depend AS dependency \
         JOIN pg_catalog.pg_attrdef AS attribute_default \
         ON dependency.classid = 'pg_catalog.pg_attrdef'::regclass \
         AND attribute_default.oid = dependency.objid \
         WHERE dependency.refclassid = 'pg_catalog.pg_class'::regclass \
         AND dependency.refobjid = ANY($1) \
         UNION ALL SELECT dependency.refobjid FROM pg_catalog.pg_depend AS dependency \
         WHERE dependency.classid = 'pg_catalog.pg_class'::regclass \
         AND dependency.objid = ANY($1) \
         AND dependency.refclassid = 'pg_catalog.pg_class'::regclass \
         AND dependency.deptype IN ('a', 'i')) AS users",
    )
    .bind::<Array<Oid>, _>(sequences)
    .load(connection)?;
    Ok(rows.into_iter().map(|row| row.oid).collect())
}

/// Returns the rows of the functions of the OIDs `functions` and the rows
/// describing them, querying installed privileges only for functions an
/// extension owns.
///
/// # Errors
///
/// Returns a `diesel::result::Error` if a query fails.
fn function_rows(
    functions: &[u32],
    connection: &mut PgConnection,
) -> Result<FunctionRows, diesel::result::Error> {
    let filter = Some(functions);
    let extension_memberships = PgProc::load_extension_memberships(connection, filter)?;
    let members: Vec<u32> = extension_memberships
        .iter()
        .map(|(function, _)| *function)
        .collect();
    let extension_grants = if members.is_empty() {
        Vec::new()
    } else {
        AclExtensionGrant::load_functions(Some(&members), connection)?
    };
    Ok(FunctionRows {
        functions: PgProc::load_oids(connection, functions)?,
        execute_grants: PgProc::load_execute_grants(connection, filter)?,
        bound_definitions: under_empty_search_path(connection, |connection| {
            PgProc::load_bound_definitions(connection, filter)
        })?,
        argument_defaults: PgProc::load_argument_defaults(connection, filter)?,
        bound_dependencies: PgProc::load_bound_dependencies(connection, filter)?,
        aggregate_kinds: PgProc::load_aggregate_kinds(connection, filter)?,
        extension_memberships,
        extension_grants,
        descriptions: PgProc::load_descriptions(connection, filter)?,
    })
}

/// Returns `held` with the entries `replaced` names left out and `fresh`
/// placed where their relation sorts, `relation` naming the relation of an
/// entry, `None` for one that sorts after every relation's.
fn merge<T>(
    held: &[Arc<T>],
    fresh: Vec<Arc<T>>,
    replaced: &HashSet<RelationName>,
    relation: impl Fn(&T) -> Option<(&str, &str)>,
) -> Vec<Arc<T>> {
    let mut merged = Vec::with_capacity(held.len() + fresh.len());
    let mut fresh = fresh.into_iter().peekable();
    for entry in held {
        let key = relation(entry);
        if let Some((schema, name)) = key
            && replaced.contains(&(schema.to_owned(), name.to_owned()))
        {
            continue;
        }
        while let Some(next) = fresh.peek() {
            let sorts_before = match (relation(next), key) {
                (Some(next), Some(key)) => next < key,
                (_, None) => true,
                (None, Some(_)) => false,
            };
            if !sorts_before {
                break;
            }
            merged.extend(fresh.next());
        }
        merged.push(Arc::clone(entry));
    }
    merged.extend(fresh);
    merged
}

/// Returns the positions of `held` that `merged` replaces, beside the
/// entries replacing them, leaving out the entries both start and end
/// with.
fn changed_range<'a, T>(held: &[Arc<T>], merged: &'a [Arc<T>]) -> (Range<usize>, &'a [Arc<T>]) {
    let prefix = held
        .iter()
        .zip(merged)
        .take_while(|(left, right)| Arc::ptr_eq(left, right))
        .count();
    let suffix = held[prefix..]
        .iter()
        .rev()
        .zip(merged[prefix..].iter().rev())
        .take_while(|(left, right)| Arc::ptr_eq(left, right))
        .count();
    (
        prefix..held.len() - suffix,
        &merged[prefix..merged.len() - suffix],
    )
}

/// One partial read, replacing the objects it reads again in the database
/// of the read before.
struct Replacement<'a> {
    /// What the read was asked for.
    key: &'a ReadKey,
    /// The database of the read before.
    database: PgDieselDatabase,
    /// Its objects, by what a partial read finds them under.
    units: HeldUnits,
    /// The objects to read again.
    reread: Reread,
    /// Whether a catalog the type lookups are read from moved.
    types_moved: bool,
    /// Whether a catalog the stored expressions are read from moved.
    stored_moved: bool,
    /// The connection to read through.
    connection: &'a mut PgConnection,
    /// The objects of the reads before.
    shared: &'a mut PgSharedObjects,
}

impl Replacement<'_> {
    /// Reads the objects again and answers the database with them replaced,
    /// beside its objects.
    ///
    /// # Errors
    ///
    /// Returns a [`PgDatabaseBuildError`] when a query fails or a row cannot
    /// be represented.
    #[expect(
        clippy::too_many_lines,
        reason = "a partial read replaces every kind of object in dependency order"
    )]
    fn run(self) -> Result<(PgDieselDatabase, HeldUnits), PgDatabaseBuildError> {
        let Self {
            key,
            database,
            mut units,
            mut reread,
            types_moved,
            stored_moved,
            connection,
            shared,
        } = self;
        let held = database
            .ingestion()
            .clone()
            .ok_or(diesel::result::Error::NotFound)?;
        let header = &key.header;
        let version = header.server_version();
        let schemas = &key.schemas;
        let temporary_schema: Option<Arc<str>> = header.temporary_schema().map(Arc::from);
        let mut builder = database.reopen();
        let relations_changed = !reread.relations.is_empty();

        // A sequence holds the columns drawing from it, which hold the
        // sequence in turn.
        let mut descriptions: HashMap<u32, String> = HashMap::new();
        let mut sequences: Vec<Arc<PgSequenceEntry>> = Vec::new();
        let mut old_names: HashSet<RelationName> = HashSet::new();
        let mut new_names: HashSet<RelationName> = HashSet::new();
        // The sequences read again outside the schemas read, whose grants
        // are read only while a default draws from them.
        let mut drawn_outside: Vec<u32> = Vec::new();
        let outside =
            |sequence: &PgSequenceEntry| !schemas.iter().any(|schema| schema == sequence.schema());
        if relations_changed {
            let rows = SequenceRows::fetch(schemas, RelationFilter::Every, connection)?;
            let described: Vec<u32> = reread
                .relations
                .iter()
                .copied()
                .chain(rows.oids())
                .collect();
            descriptions = relation_descriptions(&described, connection)?;
            let mut read: HashSet<u32> = HashSet::new();
            let mut changed: Vec<u32> = Vec::new();
            for sequence in PgSequenceEntry::from_rows(rows) {
                let sequence = shared.share(sequence.oid(), sequence);
                read.insert(sequence.oid());
                // A sequence whose description changed reads as the held one.
                if !reread.relations.contains(&sequence.oid())
                    && units
                        .sequences
                        .get(&sequence.oid())
                        .is_some_and(|held| Arc::ptr_eq(held, &sequence))
                {
                    continue;
                }
                changed.push(sequence.oid());
                if outside(&sequence) {
                    drawn_outside.push(sequence.oid());
                    new_names.insert((sequence.schema().to_owned(), sequence.name().to_owned()));
                }
                sequences.push(sequence);
            }
            let replaced: Vec<u32> = units
                .sequences
                .keys()
                .filter(|oid| !read.contains(oid) || changed.contains(oid))
                .copied()
                .collect();
            for oid in replaced {
                if let Some(sequence) = units.sequences.remove(&oid) {
                    builder.remove_sequence(&sequence);
                    // The grants of any other sequence are not read again.
                    if reread.relations.contains(&oid) || outside(&sequence) {
                        old_names
                            .insert((sequence.schema().to_owned(), sequence.name().to_owned()));
                    }
                }
            }
            if !changed.is_empty() {
                reread
                    .relations
                    .extend(sequence_users(&changed, connection)?);
            }
        }

        let relation_oids: Vec<u32> = reread.relations.iter().copied().collect();
        let relations = if relations_changed {
            relation_rows(&relation_oids, schemas, connection)?
        } else {
            Vec::new()
        };
        for oid in &relation_oids {
            if let Some(table) = units.tables.remove(oid) {
                assembly::remove_table(&mut builder, &table, &database);
                old_names.insert((
                    table.table.schema().to_owned(),
                    table.table.name().to_owned(),
                ));
                units.forget_calls(Caller::Table(*oid));
            }
            if let Some(view) = units.views.remove(oid) {
                builder.remove_view(&view);
                old_names.insert((view.schema().to_owned(), view.name().to_owned()));
            }
            if let Some(view) = units.materialized_views.remove(oid) {
                for index in &view.indexes {
                    builder.remove_materialized_view_index(index);
                }
                builder.remove_materialized_view(&view.view);
                old_names.insert((view.view.schema().to_owned(), view.view.name().to_owned()));
                units.forget_calls(Caller::MaterializedView(*oid));
            }
        }
        new_names.extend(
            relations
                .iter()
                .map(|relation| (relation.schema.clone(), relation.name.clone())),
        );
        let replaced_names: HashSet<RelationName> = old_names.union(&new_names).cloned().collect();
        for name in &replaced_names {
            for rule in units.rules.remove(name).unwrap_or_default() {
                builder.remove_rule(&rule);
            }
            for trigger in units.triggers.remove(name).unwrap_or_default() {
                builder.remove_trigger(&trigger);
            }
        }

        let mut function_names: HashSet<String> = HashSet::new();
        for oid in &reread.functions {
            if let Some(function) = units.functions.remove(oid) {
                builder.remove_function(&function);
                function_names.insert(function.model().proname.to_lowercase());
            }
        }
        let cache = if types_moved {
            let rows = CatalogCacheRows::fetch(
                connection,
                None,
                shared.builtin.as_ref().map(|rows| &rows.cache),
            )?;
            CatalogCache::from_rows(rows, shared)
        } else {
            held.cache.clone()
        };
        let functions_changed = !reread.functions.is_empty();
        let mut loaded = Vec::new();
        if functions_changed {
            let oids: Vec<u32> = reread.functions.iter().copied().collect();
            let rows = function_rows(&oids, connection)?;
            loaded = assembly::load_functions(rows, &cache, temporary_schema.as_ref(), shared)?;
            for loaded in &loaded {
                let function = loaded.function();
                function_names.insert(function.model().proname.to_lowercase());
                units.functions.insert(function.oid(), Arc::clone(function));
            }
        }
        let functions = match units.by_name.take() {
            Some(functions) if !functions_changed => functions,
            _ => Arc::new(units.functions_by_name()),
        };
        units.by_name = Some(Arc::clone(&functions));
        builder = assembly::add_functions(builder, loaded, &functions, shared);

        let owned_search_path = quoted_path(header.search_path());
        let search_path = borrowed_path(&owned_search_path);
        let context = Context {
            version,
            search_path: &search_path,
            cache: &cache,
            denylist_types: &key.denylist_types,
            schemas,
        };
        let mut extras = RelationExtras {
            descriptions,
            extensions: HashMap::new(),
            extension_grants: HashMap::new(),
        };
        if relations_changed {
            extras.extensions =
                PgExtensionEntry::load_members("pg_class", Some(&relation_oids), connection)?
                    .into_iter()
                    .collect();
            let members: Vec<u32> = extras.extensions.keys().copied().collect();
            if !members.is_empty() {
                extras.extension_grants = PgExtensionGrant::by_object(
                    AclExtensionGrant::load_relations(Some(&members), connection)?,
                )?;
            }
        }
        builder = assembly::add_sequences(builder, sequences, &mut extras.descriptions, &mut units);
        let all_sequences = units.sequence_list();
        let drawn = Sequences::new(&all_sequences);
        let inputs = TableInputs {
            context: &context,
            functions: &functions,
            sequences: &drawn,
        };

        let of_kinds = |kinds: &[&str]| -> Vec<&RelationRow> {
            relations
                .iter()
                .filter(|relation| kinds.contains(&relation.kind.as_str()))
                .collect()
        };
        let tables = of_kinds(&["r", "p", "f"]);
        if !tables.is_empty() {
            let schema_names: Vec<&str> = schemas.iter().map(String::as_str).collect();
            let names: Vec<&str> = tables.iter().map(|table| table.name.as_str()).collect();
            let mut rows =
                Table::load_filtered(connection, &key.catalog, &schema_names, Some(&names))?;
            rows.retain(|row| {
                tables
                    .iter()
                    .any(|table| table.schema == row.table_schema && table.name == row.table_name)
            });
            let mut table_rows =
                TableRows::from_rows(TableCatalogRows::fetch(&rows, version, connection)?);
            let read = assembly::read_tables(rows, &table_rows, shared)?;
            builder = assembly::add_tables(
                builder,
                &inputs,
                read,
                &mut table_rows,
                &mut extras,
                shared,
                &mut units,
            )?;
        }

        let views = of_kinds(&["v"]);
        let materialized_views = of_kinds(&["m"]);
        if !views.is_empty() || !materialized_views.is_empty() {
            let listed = |schema: Option<&str>, name: Option<&str>, among: &[&RelationRow]| {
                among.iter().any(|relation| {
                    Some(relation.schema.as_str()) == schema && Some(relation.name.as_str()) == name
                })
            };
            let (facts, mut view_rows, mut materialized_rows) =
                under_empty_search_path(connection, |connection| {
                    Ok((
                        view_facts(connection, schemas, RelationFilter::Every)?,
                        PgView::load_all(schemas, connection)?,
                        PgMatview::load_all(schemas, connection)?,
                    ))
                })?;
            view_rows.retain(|view| {
                listed(view.schemaname.as_deref(), view.viewname.as_deref(), &views)
            });
            materialized_rows.retain(|view| {
                listed(
                    view.schemaname.as_deref(),
                    view.matviewname.as_deref(),
                    &materialized_views,
                )
            });
            let facts = facts
                .into_iter()
                .filter(|row| reread.relations.contains(&row.0))
                .collect();
            let mut facts = view_facts_by_name(
                facts,
                &mut extras.extensions,
                &mut extras.extension_grants,
                version,
                temporary_schema.as_ref(),
            );
            for view in view_rows {
                let (oid, view_facts) = view_facts_for(
                    &mut facts,
                    view.schemaname.as_deref(),
                    view.viewname.as_deref(),
                );
                builder = assembly::add_view(builder, oid, view, view_facts, shared, &mut units)?;
            }
            let materialized_oids: Vec<u32> = materialized_views
                .iter()
                .map(|relation| relation.oid)
                .collect();
            let (mut attributes, mut indexes) =
                RelationIndexRows::fetch(&materialized_oids, version, connection)?.into_maps();
            for view in materialized_rows {
                let (oid, view_facts) = view_facts_for(
                    &mut facts,
                    view.schemaname.as_deref(),
                    view.matviewname.as_deref(),
                );
                let oid = oid.ok_or(diesel::result::Error::NotFound)?;
                let view_indexes = (
                    attributes.remove(&oid).unwrap_or_default(),
                    indexes.remove(&oid).unwrap_or_default(),
                );
                builder = assembly::add_materialized_view(
                    builder,
                    &inputs,
                    oid,
                    view,
                    view_facts,
                    view_indexes,
                    &mut extras.descriptions,
                    shared,
                    &mut units,
                )?;
            }
        }

        if !new_names.is_empty() {
            let named = |(schema, name): (&str, &str)| {
                new_names.contains(&(schema.to_owned(), name.to_owned()))
            };
            let mut rules = under_empty_search_path(connection, |connection| {
                PgRuleEntry::load_filtered(
                    schemas,
                    RelationFilter::Only(&relation_oids),
                    connection,
                )
            })?;
            rules.retain(|row| named(row.relation()));
            for row in rules {
                builder = assembly::add_rule(
                    builder,
                    row,
                    temporary_schema.as_ref(),
                    shared,
                    &mut units,
                )?;
            }
            let mut triggers = TriggerMetadata::load_filtered(
                schemas,
                RelationFilter::Only(&relation_oids),
                connection,
            )?;
            triggers.retain(|row| named(row.relation()));
            for row in triggers {
                builder = assembly::add_trigger(builder, row, shared, &mut units)?;
            }
        }

        let domains_changed = !reread.types.is_empty();
        if domains_changed {
            let domains: Vec<(u32, assembly::HeldDomain)> = units.domains.drain().collect();
            for (oid, domain) in domains {
                if domain.unlisted.is_none() {
                    builder.remove_domain(&domain.entry);
                }
                units.forget_calls(Caller::Domain(oid));
            }
            for (_, user_defined_type) in units.user_defined_types.drain() {
                builder.remove_user_defined_type(&user_defined_type);
            }
            let mut type_descriptions = TypeDescriptions {
                types: catalog_descriptions(connection, "pg_type")?
                    .into_iter()
                    .collect(),
                constraints: catalog_descriptions(connection, "pg_constraint")?
                    .into_iter()
                    .collect(),
                extensions: PgExtensionEntry::load_members("pg_type", None, connection)?
                    .into_iter()
                    .collect(),
            };
            let domains = PgDomainEntry::from_rows(
                DomainRows::fetch(connection)?,
                &cache,
                schemas,
                &mut shared.expressions,
            )?;
            builder = assembly::add_domains(
                builder,
                &context,
                &functions,
                domains,
                &mut type_descriptions,
                shared,
                &mut units,
            );
            builder = assembly::add_user_defined_types(
                builder,
                PgUserDefinedType::from_rows(
                    PgUserDefinedType::fetch_rows(schemas, connection)?,
                    &cache,
                )?,
                &mut type_descriptions,
                shared,
                &mut units,
            );
        }

        let trigger_oids: Vec<u32> = reread
            .triggers
            .difference(&reread.relations)
            .copied()
            .collect();
        if !trigger_oids.is_empty() {
            let named: HashSet<RelationName> = relation_rows(&trigger_oids, schemas, connection)?
                .into_iter()
                .map(|relation| (relation.schema, relation.name))
                .collect();
            for name in &named {
                for trigger in units.triggers.remove(name).unwrap_or_default() {
                    builder.remove_trigger(&trigger);
                }
            }
            let mut triggers = TriggerMetadata::load_filtered(
                schemas,
                RelationFilter::Only(&trigger_oids),
                connection,
            )?;
            triggers.retain(|row| {
                let (schema, name) = row.relation();
                named.contains(&(schema.to_owned(), name.to_owned()))
            });
            for row in triggers {
                builder = assembly::add_trigger(builder, row, shared, &mut units)?;
            }
        }

        // The objects calling a function by a name whose functions changed
        // bind their calls again.
        let mut rebound_tables = false;
        let mut rebound_domains = false;
        let callers: HashSet<Caller> = function_names
            .iter()
            .filter_map(|name| units.callers.get(name))
            .flatten()
            .copied()
            .collect();
        for caller in callers {
            match caller {
                Caller::Table(oid) if !reread.relations.contains(&oid) => {
                    if let Some(table) = units.tables.get(&oid) {
                        builder =
                            assembly::rebind_table(builder, &inputs, oid, table, &database, shared);
                        rebound_tables = true;
                    }
                }
                Caller::MaterializedView(oid) if !reread.relations.contains(&oid) => {
                    if let Some(view) = units.materialized_views.get(&oid) {
                        builder = assembly::rebind_materialized_view(
                            builder, &context, &functions, view, &database, shared,
                        );
                    }
                }
                Caller::Domain(oid) if !domains_changed => {
                    if let Some(domain) = units.domains.get_mut(&oid) {
                        builder = assembly::rebind_domain(
                            builder, &context, &functions, domain, &database, shared,
                        );
                        rebound_domains = true;
                    }
                }
                _ => {}
            }
        }

        if relations_changed || rebound_tables {
            for (role, _) in &units.roles {
                builder.remove_role(role);
            }
            for (role, metadata) in assembly::role_metadata(&units, shared) {
                builder = builder.add_role(role, metadata);
            }
        }

        if relations_changed {
            let mut rows = AclTableGrant::load_beside(
                schemas,
                RelationFilter::Only(&relation_oids),
                &drawn_outside,
                connection,
            )?;
            rows.retain(|row| {
                new_names.contains(&(row.table_schema.clone(), row.table_name.clone()))
            });
            let fresh = assembly::table_grants(rows, version, shared)?;
            let merged = merge(
                &units.table_grants,
                fresh,
                &replaced_names,
                assembly::table_grant_relation,
            );
            let (range, replacing) = changed_range(&units.table_grants, &merged);
            builder
                .splice_table_grants(range, replacing.iter().map(|grant| (Arc::clone(grant), ())));
            units.table_grants = merged;

            let mut rows = AclColumnGrant::load_filtered(
                schemas,
                RelationFilter::Only(&relation_oids),
                connection,
            )?;
            rows.retain(|row| {
                new_names.contains(&(row.table_schema.clone(), row.table_name.clone()))
            });
            let fresh = assembly::column_grants(rows, shared)?;
            let merged = merge(&units.column_grants, fresh, &replaced_names, |grant| {
                Some((grant.schema_name(), grant.relation_name()))
            });
            let (range, replacing) = changed_range(&units.column_grants, &merged);
            builder
                .splice_column_grants(range, replacing.iter().map(|grant| (Arc::clone(grant), ())));
            units.column_grants = merged;
        }

        let types = if types_moved {
            let type_facts = TypeFactsRows::fetch(connection)?;
            let mut objects =
                CatalogObjects::new(&cache, [&units.builtin_functions, &units.functions], shared);
            PgTypeCatalog::from_rows(type_facts, &cache, &mut objects)?
        } else {
            held.types.clone()
        };
        let stored = if stored_moved {
            let builtin = shared.builtin.as_ref();
            let scope = RowScope::beside(builtin);
            let stored_types = with_builtin(
                builtin.map(|rows| &rows.stored_types),
                StoredExpressionRows::fetch_types(connection, scope)?,
            );
            let stored_rows = StoredExpressionRows::fetch(connection, stored_types)?;
            Arc::new(StoredExpressions::from_rows(stored_rows, &cache, shared))
        } else {
            Arc::clone(&held.stored)
        };
        let metadata = PgCatalogMetadata {
            builtin_functions: Arc::clone(&units.builtin_functions),
            functions: if functions_changed {
                Arc::new(units.functions.clone())
            } else {
                Arc::clone(&held.functions)
            },
            operators: Arc::clone(&held.operators),
            casts: Arc::clone(&held.casts),
            types,
            domains: if domains_changed || rebound_domains {
                units.catalog_domains()
            } else {
                Arc::clone(&held.domains)
            },
            stored,
            cache,
            server: held.server,
        };
        drop(database);
        let database = builder.into_database(Some(Arc::new(metadata)));
        Ok((database, units))
    }
}
