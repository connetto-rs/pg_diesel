//! The catalog lookups a build resolves in one query instead of many.

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use sql_traits::{
    structs::TargetName, traits::CatalogOrigin, utils::identifier_resolution::stored_identifier,
};

use diesel::sql_types::{Integer, Text};
use diesel::{
    BoolExpressionMethods, ExpressionMethods, JoinOnDsl, NullableExpressionMethods, PgConnection,
    QueryDsl, RunQueryDsl, SelectableHelper,
};

use super::{PgSharedObjects, RowScope, builtin_rows::with_builtin};
use crate::cached_sql::{cached_sql, namespace_name};
use crate::models::PgType;

/// The first OID `PostgreSQL` hands to an object created after `initdb`.
///
/// Objects below it are built in and pinned, so the server records no
/// `pg_depend` row on one and no user-defined type lives under it.
pub const FIRST_NORMAL_OBJECT_ID: u32 = 16384;

/// The origin of the catalog object with OID `oid`.
pub(crate) const fn catalog_origin(oid: u32) -> CatalogOrigin {
    if oid < FIRST_NORMAL_OBJECT_ID {
        CatalogOrigin::Builtin
    } else {
        CatalogOrigin::Declared
    }
}

/// A live composite attribute with its declared type and collation.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, diesel::Queryable)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct CompositeAttribute {
    /// The stored field name.
    pub name: String,
    /// The declared type OID.
    pub type_oid: u32,
    /// The declared type modifier.
    pub typmod: i32,
    /// The declared array dimension count.
    pub dimensions: i32,
    /// Whether the field carries a `NOT NULL` constraint.
    pub not_null: bool,
    /// The effective collation OID.
    pub collation_oid: u32,
    /// The nondefault collation's schema, name and determinism.
    pub collation: Option<(String, String, bool)>,
}

/// The types a load builds data types from, so the composites whose
/// attributes it reads are those these reach.
#[derive(Debug, Clone, Copy)]
pub(crate) struct TypeReach<'a> {
    /// The types the loaded columns, views and functions declare, beside
    /// every composite type a database lists.
    pub(crate) types: &'a [u32],
    /// The schemas whose every type the load reads.
    pub(crate) schemas: &'a [String],
}

/// The catalog rows a build resolves by OID, loaded once.
///
/// `pg_proc` alone names a type per argument and a role per function, and a
/// `PostgreSQL` database carries thousands of functions, so resolving each of
/// those by its own query dominates the cost of building a database.
#[derive(Debug, Clone, Default)]
pub struct CatalogCache {
    /// Every type, by the OID `pg_type` records it under.
    types: Arc<HashMap<u32, Arc<PgType>>>,
    /// The name `format_type` resolves each type to in the reading session,
    /// by OID.
    type_names: Arc<HashMap<u32, String>>,
    /// Every role name, by the OID `pg_roles` records it under.
    roles: Arc<HashMap<u32, String>>,
    /// Every schema name, by the OID `pg_namespace` records it under.
    namespaces: Arc<HashMap<u32, String>>,
    /// Every language name, by the OID `pg_language` records it under.
    languages: Arc<HashMap<u32, String>>,
    /// Whether a collation compares deterministically, by schema and then
    /// name.
    collations: Arc<HashMap<String, HashMap<String, bool>>>,
    /// The subtype a range or multirange type holds, by the OID
    /// `pg_range` records the range or the multirange under.
    range_subtypes: Arc<HashMap<u32, u32>>,
    /// Every composite relation's live attributes in `attnum` order.
    composite_attributes: Arc<HashMap<u32, Arc<Vec<Arc<CompositeAttribute>>>>>,
    /// Every enum's labels in catalog sort order.
    enum_labels: Arc<HashMap<u32, Arc<[String]>>>,
}

/// The composite relations a read covered beside their live attributes, each
/// attribute beside its relation.
type CompositeRows = (Vec<u32>, Vec<(u32, CompositeAttribute)>);

/// The catalog rows a [`CatalogCache`] answers from, as the server returned
/// them.
#[derive(Debug, Clone, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub(crate) struct CatalogCacheRows {
    /// Every `pg_type` row.
    types: Vec<PgType>,
    /// Each type's OID beside the name `format_type` prints for it.
    type_names: Vec<(u32, String)>,
    /// Each `pg_roles` OID beside its name.
    roles: Vec<(Option<u32>, Option<String>)>,
    /// Each `pg_namespace` OID beside its name.
    namespaces: Vec<(u32, String)>,
    /// Each `pg_language` OID beside its name.
    languages: Vec<(u32, String)>,
    /// Each collation's namespace OID, name and determinism.
    collations: Vec<(u32, String, bool)>,
    /// Each `pg_range` row's range, subtype and multirange OIDs.
    ranges: Vec<(u32, u32, u32)>,
    /// The composite relations whose attributes were read, those without
    /// live attributes included.
    composite_relations: Vec<u32>,
    /// The live attributes of the composite relations in `attnum` order,
    /// each beside its relation.
    composite_attributes: Vec<(u32, CompositeAttribute)>,
    /// Each enum label beside its type, in type and sort order.
    enum_labels: Vec<(u32, String)>,
}

/// The [`CatalogCacheRows`] of the objects `initdb` creates.
#[derive(Debug)]
pub(super) struct BuiltinCacheRows {
    /// The `pg_type` rows.
    types: Vec<PgType>,
    /// Each collation's namespace OID, name and determinism.
    collations: Vec<(u32, String, bool)>,
    /// The composite relations.
    composite_relations: Vec<u32>,
    /// The live attributes of the composite relations in `attnum` order,
    /// each beside its relation.
    composite_attributes: Vec<(u32, CompositeAttribute)>,
}

impl CatalogCacheRows {
    /// Reads the rows of the objects `initdb` creates.
    ///
    /// # Errors
    ///
    /// * If one of the catalogs cannot be read.
    pub(super) fn fetch_builtin(
        conn: &mut PgConnection,
    ) -> Result<BuiltinCacheRows, diesel::result::Error> {
        let types = Self::fetch_types(conn, RowScope::Builtin)?;
        let composite_relations = Self::composite_relations(&types);
        Ok(BuiltinCacheRows {
            collations: Self::fetch_collations(conn, RowScope::Builtin)?,
            composite_attributes: Self::fetch_composite_attributes(conn, &composite_relations)?,
            types,
            composite_relations,
        })
    }

    /// Reads the `pg_type` rows of `scope`.
    fn fetch_types(
        conn: &mut PgConnection,
        scope: RowScope,
    ) -> Result<Vec<PgType>, diesel::result::Error> {
        use crate::schema::pg_catalog::pg_type::pg_type;

        pg_type::table
            .filter(scope.holds("pg_type.oid"))
            .select(PgType::as_select())
            .load::<PgType>(conn)
    }

    /// Reads the namespace OID, name and determinism of each collation of
    /// `scope`.
    fn fetch_collations(
        conn: &mut PgConnection,
        scope: RowScope,
    ) -> Result<Vec<(u32, String, bool)>, diesel::result::Error> {
        use crate::shared::schema::pg_catalog::pg_collation;

        pg_collation::table
            .filter(scope.holds("pg_collation.oid"))
            .select((
                pg_collation::collnamespace,
                pg_collation::collname,
                pg_collation::collisdeterministic,
            ))
            .load::<(u32, String, bool)>(conn)
    }

    /// Returns the relation of each composite among `types`.
    fn composite_relations(types: &[PgType]) -> Vec<u32> {
        types
            .iter()
            .filter(|data_type| data_type.typtype == "c" && data_type.typrelid != 0)
            .map(|data_type| data_type.typrelid)
            .collect()
    }

    /// Reads the rows of every lookup table a cache answers from, the
    /// attributes of only the composites `reach` reaches when given, taking
    /// the rows `builtin` holds from there.
    ///
    /// # Errors
    ///
    /// * If one of the catalogs cannot be read.
    pub(super) fn fetch(
        conn: &mut PgConnection,
        reach: Option<TypeReach<'_>>,
        builtin: Option<&BuiltinCacheRows>,
    ) -> Result<Self, diesel::result::Error> {
        use crate::schema::pg_catalog::{
            pg_enum::pg_enum, pg_language::pg_language, pg_namespace::pg_namespace,
            pg_range::pg_range, pg_roles::pg_roles, pg_type::pg_type,
        };

        let scope = RowScope::beside(builtin);
        let types = Self::fetch_types(conn, scope)?;
        // The name a type reads as is the session's own print of it, no type
        // modifier.
        let type_names = pg_type::table
            .select((pg_type::oid, cached_sql::<Text>("format_type(oid, NULL)")))
            .load::<(u32, String)>(conn)?;
        let roles = pg_roles::table
            .select((pg_roles::oid, pg_roles::rolname))
            .load::<(Option<u32>, Option<String>)>(conn)?;
        let namespaces = pg_namespace::table
            .select((
                pg_namespace::oid,
                cached_sql::<Text>(namespace_name!("pg_namespace")),
            ))
            .load::<(u32, String)>(conn)?;
        let languages = pg_language::table
            .select((pg_language::oid, pg_language::lanname))
            .load::<(u32, String)>(conn)?;
        let collations = Self::fetch_collations(conn, scope)?;
        let ranges = pg_range::table
            .select((
                pg_range::rngtypid,
                pg_range::rngsubtype,
                pg_range::rngmultitypid,
            ))
            .load::<(u32, u32, u32)>(conn)?;

        let (composite_relations, composite_attributes) = match reach {
            None => {
                let relations = Self::composite_relations(&types);
                let attributes = Self::fetch_composite_attributes(conn, &relations)?;
                (relations, attributes)
            }
            Some(reach) => {
                Self::fetch_reached_composites(conn, &types, &namespaces, &ranges, reach)?
            }
        };
        let enum_labels = pg_enum::table
            .order((pg_enum::enumtypid.asc(), pg_enum::enumsortorder.asc()))
            .select((pg_enum::enumtypid, pg_enum::enumlabel))
            .load::<(u32, String)>(conn)?;

        Ok(Self {
            types: with_builtin(builtin.map(|rows| &rows.types), types),
            type_names,
            roles,
            namespaces,
            languages,
            collations: with_builtin(builtin.map(|rows| &rows.collations), collations),
            ranges,
            composite_relations: with_builtin(
                builtin.map(|rows| &rows.composite_relations),
                composite_relations,
            ),
            composite_attributes: with_builtin(
                builtin.map(|rows| &rows.composite_attributes),
                composite_attributes,
            ),
            enum_labels,
        })
    }

    /// Reads the attributes of the composites the types of `reach` reach
    /// through array elements, domain bases, range subtypes and attributes,
    /// returning the relations read beside their attributes.
    fn fetch_reached_composites(
        conn: &mut PgConnection,
        types: &[PgType],
        namespaces: &[(u32, String)],
        ranges: &[(u32, u32, u32)],
        reach: TypeReach<'_>,
    ) -> Result<CompositeRows, diesel::result::Error> {
        let types: HashMap<u32, &PgType> = types
            .iter()
            .map(|data_type| (data_type.oid, data_type))
            .collect();
        let namespaces: HashMap<u32, &str> = namespaces
            .iter()
            .map(|(oid, name)| (*oid, name.as_str()))
            .collect();
        let range_subtypes: HashMap<u32, u32> = ranges
            .iter()
            .flat_map(|(range, subtype, multirange)| [(*range, *subtype), (*multirange, *subtype)])
            .collect();
        let mut pending: Vec<u32> = reach.types.to_vec();
        pending.extend(
            types
                .values()
                .filter(|data_type| {
                    namespaces
                        .get(&data_type.typnamespace)
                        .is_some_and(|schema| reach.schemas.iter().any(|reached| reached == schema))
                })
                .map(|data_type| data_type.oid),
        );
        let mut seen: HashSet<u32> = HashSet::new();
        let mut read_relations = Vec::new();
        let mut composite_attributes = Vec::new();
        loop {
            let mut relations = Vec::new();
            while let Some(oid) = pending.pop() {
                if !seen.insert(oid) {
                    continue;
                }
                let Some(data_type) = types.get(&oid) else {
                    continue;
                };
                pending.extend(
                    [data_type.typelem, data_type.typbasetype]
                        .into_iter()
                        .chain(range_subtypes.get(&oid).copied())
                        .filter(|linked| *linked != 0),
                );
                if data_type.typtype == "c" && data_type.typrelid != 0 {
                    relations.push(data_type.typrelid);
                }
            }
            if relations.is_empty() {
                return Ok((read_relations, composite_attributes));
            }
            let read = Self::fetch_composite_attributes(conn, &relations)?;
            pending.extend(read.iter().map(|(_, attribute)| attribute.type_oid));
            read_relations.extend(relations);
            composite_attributes.extend(read);
        }
    }

    /// Reads the live attributes of the composite `relations` in `attnum`
    /// order, each beside its relation.
    fn fetch_composite_attributes(
        conn: &mut PgConnection,
        relations: &[u32],
    ) -> Result<Vec<(u32, CompositeAttribute)>, diesel::result::Error> {
        use crate::{
            schema::pg_catalog::{pg_namespace::pg_namespace, pg_type::pg_type},
            shared::schema::pg_catalog::{pg_attribute, pg_collation},
        };

        pg_attribute::table
            .left_join(pg_type::table.on(pg_type::oid.eq(pg_attribute::atttypid)))
            .left_join(
                pg_collation::table.on(pg_collation::oid
                    .eq(pg_attribute::attcollation)
                    .and(pg_collation::oid.ne(pg_type::typcollation))),
            )
            .left_join(pg_namespace::table.on(pg_namespace::oid.eq(pg_collation::collnamespace)))
            .filter(pg_attribute::attisdropped.eq(false))
            .filter(pg_attribute::attnum.gt(0))
            .filter(pg_attribute::attrelid.eq_any(relations))
            .order(pg_attribute::attnum.asc())
            .select((
                pg_attribute::attrelid,
                (
                    pg_attribute::attname,
                    pg_attribute::atttypid,
                    pg_attribute::atttypmod,
                    cached_sql::<Integer>("attndims::integer"),
                    pg_attribute::attnotnull,
                    pg_attribute::attcollation,
                    (
                        cached_sql::<Text>(namespace_name!("pg_namespace")),
                        pg_collation::collname,
                        pg_collation::collisdeterministic,
                    )
                        .nullable(),
                ),
            ))
            .load::<(u32, CompositeAttribute)>(conn)
    }
}

impl CatalogCache {
    /// Reads every lookup table this cache answers from.
    ///
    /// # Errors
    ///
    /// * If one of the catalogs cannot be read.
    pub fn load(conn: &mut PgConnection) -> Result<Self, diesel::result::Error> {
        CatalogCacheRows::fetch(conn, None, None)
            .map(|rows| Self::from_rows(rows, &mut PgSharedObjects::default()))
    }

    /// Indexes the fetched `rows` by OID, holding what `shared` holds
    /// unchanged.
    pub(crate) fn from_rows(rows: CatalogCacheRows, shared: &mut PgSharedObjects) -> Self {
        let CatalogCacheRows {
            types,
            type_names,
            roles,
            namespaces,
            languages,
            collations,
            ranges,
            composite_relations,
            composite_attributes: attribute_rows,
            enum_labels: label_rows,
        } = rows;
        let namespaces: HashMap<u32, String> = namespaces.into_iter().collect();
        let mut collations_by_schema: HashMap<String, HashMap<String, bool>> = HashMap::new();
        for (namespace, name, deterministic) in collations {
            let Some(schema) = namespaces.get(&namespace) else {
                continue;
            };
            if let Some(collations) = collations_by_schema.get_mut(schema) {
                collations.insert(name, deterministic);
            } else {
                collations_by_schema.insert(schema.clone(), HashMap::from([(name, deterministic)]));
            }
        }
        // A range type and the multirange it brings both hold the subtype.
        let range_subtypes: HashMap<u32, u32> = ranges
            .into_iter()
            .flat_map(|(range, subtype, multirange)| [(range, subtype), (multirange, subtype)])
            .collect();
        let mut composite_attributes: HashMap<u32, Vec<Arc<CompositeAttribute>>> =
            composite_relations
                .into_iter()
                .map(|relation| (relation, Vec::new()))
                .collect();
        for (relation, attribute) in attribute_rows {
            composite_attributes
                .entry(relation)
                .or_default()
                .push(Arc::new(attribute));
        }
        let mut label_rows = label_rows.into_iter().peekable();
        let mut enum_labels: HashMap<u32, Arc<[String]>> = HashMap::new();
        while let Some((oid, label)) = label_rows.next() {
            let mut labels = vec![label];
            while let Some((_, label)) = label_rows.next_if(|(next, _)| *next == oid) {
                labels.push(label);
            }
            enum_labels.insert(oid, Arc::from(labels));
        }
        for row in types.iter().filter(|row| row.typtype == "e") {
            enum_labels.entry(row.oid).or_insert_with(|| Arc::from([]));
        }
        let types: HashMap<u32, Arc<PgType>> = types
            .into_iter()
            .map(|pg_type| (pg_type.oid, shared.share(pg_type.oid, pg_type)))
            .collect();
        let type_names: HashMap<u32, String> = type_names.into_iter().collect();
        let roles: HashMap<u32, String> = roles
            .into_iter()
            .filter_map(|(oid, name)| Some((oid?, name?)))
            .collect();
        let languages: HashMap<u32, String> = languages.into_iter().collect();
        let composite_attributes: HashMap<u32, Arc<Vec<Arc<CompositeAttribute>>>> =
            composite_attributes
                .into_iter()
                .map(|(relation, attributes)| (relation, shared.share(relation, attributes)))
                .collect();
        // Several of the maps are of one Rust type, so a name tells them apart.
        Self {
            types: shared.share("types", types),
            type_names: shared.share("type names", type_names),
            roles: shared.share("roles", roles),
            namespaces: shared.share("namespaces", namespaces),
            languages: shared.share("languages", languages),
            collations: shared.share("collations", collations_by_schema),
            range_subtypes: shared.share("range subtypes", range_subtypes),
            composite_attributes: shared.share("composite attributes", composite_attributes),
            enum_labels: shared.share("enum labels", enum_labels),
        }
    }

    /// Returns the type recorded under `oid`.
    #[must_use]
    pub fn pg_type(&self, oid: u32) -> Option<&PgType> {
        self.types.get(&oid).map(AsRef::as_ref)
    }

    /// Iterates every cached type row.
    pub(super) fn types(&self) -> impl ExactSizeIterator<Item = &PgType> {
        self.types.values().map(AsRef::as_ref)
    }

    /// Returns the name `format_type` resolves the type under `oid` to in
    /// the reading session.
    #[must_use]
    pub fn type_name(&self, oid: u32) -> Option<&str> {
        self.type_names.get(&oid).map(String::as_str)
    }

    /// Returns the role recorded under `oid`.
    #[must_use]
    pub fn role(&self, oid: u32) -> Option<&str> {
        self.roles.get(&oid).map(String::as_str)
    }

    /// Returns the schema recorded under `oid`.
    #[must_use]
    pub fn namespace(&self, oid: u32) -> Option<&str> {
        self.namespaces.get(&oid).map(String::as_str)
    }

    /// Returns the language recorded under `oid`.
    #[must_use]
    pub fn language(&self, oid: u32) -> Option<&str> {
        self.languages.get(&oid).map(String::as_str)
    }

    /// Returns whether the named collation compares deterministically.
    #[must_use]
    pub fn collation_is_deterministic(&self, schema: &str, name: &str) -> Option<bool> {
        self.collations.get(schema)?.get(name).copied()
    }

    /// Returns the stored schema, name and determinism of the collation
    /// `name` names, in its own schema when qualified, else as `PostgreSQL`
    /// resolves a collation name, in `pg_catalog` unless `search_path` lists
    /// it and then along `search_path`.
    pub(super) fn collation_on_path<'path, I: Iterator<Item = (&'path str, bool)>>(
        &self,
        name: &TargetName<'_>,
        search_path: impl Fn() -> I,
    ) -> Option<(&str, &str, bool)> {
        let written = stored_identifier(name.name(), name.name_is_quoted());
        let qualified = |schema: &str, quoted| {
            let (schema, collations) = self
                .collations
                .get_key_value(stored_identifier(schema, quoted).as_ref())?;
            let (name, deterministic) = collations.get_key_value(written.as_ref())?;
            Some((schema.as_str(), name.as_str(), *deterministic))
        };
        if let Some(schema) = name.schema() {
            return qualified(schema, name.schema_is_quoted());
        }
        if !search_path().any(|(schema, quoted)| stored_identifier(schema, quoted) == "pg_catalog")
            && let Some(collation) = qualified("pg_catalog", true)
        {
            return Some(collation);
        }
        search_path().find_map(|(schema, quoted)| qualified(schema, quoted))
    }

    /// Returns the OID `pg_range` records the range or multirange type under
    /// `oid` holds as its subtype.
    #[must_use]
    pub fn range_subtype(&self, oid: u32) -> Option<u32> {
        self.range_subtypes.get(&oid).copied()
    }

    /// Returns a composite relation's live attributes in `attnum` order.
    #[must_use]
    pub fn composite_attributes(&self, oid: u32) -> Option<&[Arc<CompositeAttribute>]> {
        self.composite_attributes
            .get(&oid)
            .map(|attributes| attributes.as_slice())
    }

    /// Returns shared enum labels, including an empty slice for an empty enum.
    pub(crate) fn enum_labels(&self, oid: u32) -> Option<&Arc<[String]>> {
        self.enum_labels.get(&oid)
    }

    /// Records `pg_type` under its OID, as a test's catalog holds it.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn with_type(mut self, pg_type: PgType) -> Self {
        Arc::make_mut(&mut self.types).insert(pg_type.oid, Arc::new(pg_type));
        self
    }
}
