//! Catalog identities captured in stored expressions.

use std::{collections::BTreeMap, sync::Arc};

use diesel::{
    BoolExpressionMethods, ExpressionMethods, JoinOnDsl, PgConnection, QueryDsl, RunQueryDsl,
    sql_types::{Nullable, Text},
};
use sql_traits::structs::{CatalogType, ExpressionBindings, OperandType, TargetName};
use sql_values::postgres::BuiltinType;
use sqlparser::ast::Expr;
use sqlparser_expr_eval::Type;

use crate::cached_sql::cached_sql;
use crate::{
    PgDieselDatabase,
    database::{CatalogCache, PgSharedObjects, RowScope},
    node_tree,
};

/// A type's exact stored identity and array element.
#[derive(Debug, PartialEq)]
struct StoredType {
    /// The namespace name.
    schema: String,
    /// The type name.
    name: String,
    /// The element OID, or zero.
    element: u32,
    /// The immediate domain base, or zero.
    base: u32,
    /// The domain's declared base modifier.
    modifier: i32,
}

/// Stored expressions indexed by their owning catalog objects.
#[derive(Debug, Default)]
pub(crate) struct StoredExpressions {
    /// Relation and domain OIDs indexed by namespace and name.
    objects: BTreeMap<String, Arc<BTreeMap<String, u32>>>,
    /// Table checks indexed by relation OID and constraint name.
    checks: BTreeMap<u32, Arc<BTreeMap<String, String>>>,
    /// Column defaults and generated expressions indexed by relation and name.
    columns: BTreeMap<u32, Arc<BTreeMap<String, String>>>,
    /// Domain checks in creation order.
    domains: Arc<BTreeMap<u32, Vec<String>>>,
    /// Domain default expressions.
    defaults: Arc<BTreeMap<u32, String>>,
    /// Stored type identities indexed by OID.
    types: Arc<BTreeMap<u32, Arc<StoredType>>>,
}

/// The `pg_type` columns a stored expression's type identity reads, the
/// OID, namespace, name, element, domain base, base modifier and the
/// domain default's node tree.
pub(crate) type StoredTypeRow = (u32, u32, String, u32, u32, i32, Option<String>);

/// The catalog rows [`StoredExpressions`] index, as the server returned them.
#[derive(Debug, Clone, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub(crate) struct StoredExpressionRows {
    /// Each relation's OID, namespace OID and name.
    relations: Vec<(u32, u32, String)>,
    /// Each type's identity row.
    types: Vec<StoredTypeRow>,
    /// Each check constraint's relation, domain, name and node tree, in OID
    /// order.
    checks: Vec<(u32, u32, String, Option<String>)>,
    /// Each column default's relation, column name and node tree.
    column_defaults: Vec<(u32, String, String)>,
}

impl StoredExpressionRows {
    /// Reads the identity row of each type of `scope`.
    pub(crate) fn fetch_types(
        connection: &mut PgConnection,
        scope: RowScope,
    ) -> Result<Vec<StoredTypeRow>, diesel::result::Error> {
        use crate::schema::pg_catalog::pg_type::pg_type;

        pg_type::table
            .filter(scope.holds("pg_type.oid"))
            .select((
                pg_type::oid,
                pg_type::typnamespace,
                pg_type::typname,
                pg_type::typelem,
                pg_type::typbasetype,
                pg_type::typtypmod,
                cached_sql::<Nullable<Text>>("typdefaultbin::text"),
            ))
            .load::<StoredTypeRow>(connection)
    }

    /// Reads the stored nodes and the identities they name beside `types`,
    /// the identity row of every type.
    pub(crate) fn fetch(
        connection: &mut PgConnection,
        types: Vec<StoredTypeRow>,
    ) -> Result<Self, diesel::result::Error> {
        use crate::{
            schema::pg_catalog::pg_attrdef::pg_attrdef,
            shared::schema::pg_catalog::{pg_attribute, pg_class, pg_constraint},
        };
        Ok(Self {
            relations: pg_class::table
                .select((pg_class::oid, pg_class::relnamespace, pg_class::relname))
                .load::<(u32, u32, String)>(connection)?,
            types,
            checks: pg_constraint::table
                .filter(pg_constraint::contype.eq("c"))
                .order(pg_constraint::oid)
                .select((
                    pg_constraint::conrelid,
                    pg_constraint::contypid,
                    pg_constraint::conname,
                    pg_constraint::conbin,
                ))
                .load::<(u32, u32, String, Option<String>)>(connection)?,
            column_defaults: pg_attrdef::table
                .inner_join(
                    pg_attribute::table.on(pg_attribute::attrelid
                        .eq(pg_attrdef::adrelid)
                        .and(pg_attribute::attnum.eq(pg_attrdef::adnum))),
                )
                .select((
                    pg_attrdef::adrelid,
                    pg_attribute::attname,
                    pg_attrdef::adbin,
                ))
                .load::<(u32, String, String)>(connection)?,
        })
    }
}

impl StoredExpressions {
    /// Indexes the stored nodes of `rows` without resolving their printed
    /// names, naming namespaces as `cache` holds them and
    /// holding what `shared` holds unchanged.
    pub(crate) fn from_rows(
        rows: StoredExpressionRows,
        cache: &CatalogCache,
        shared: &mut PgSharedObjects,
    ) -> Self {
        let mut objects: BTreeMap<String, BTreeMap<String, u32>> = BTreeMap::new();
        let mut checks: BTreeMap<u32, BTreeMap<String, String>> = BTreeMap::new();
        let mut columns: BTreeMap<u32, BTreeMap<String, String>> = BTreeMap::new();
        let mut domains: BTreeMap<u32, Vec<String>> = BTreeMap::new();
        let mut defaults: BTreeMap<u32, String> = BTreeMap::new();
        let mut types: BTreeMap<u32, Arc<StoredType>> = BTreeMap::new();
        for (oid, namespace, name) in rows.relations {
            if let Some(schema) = cache.namespace(namespace) {
                objects
                    .entry(schema.to_owned())
                    .or_default()
                    .insert(name, oid);
            }
        }
        for (oid, namespace, name, element, base, modifier, default) in rows.types {
            if let Some(schema) = cache.namespace(namespace) {
                objects
                    .entry(schema.to_owned())
                    .or_default()
                    .entry(name.clone())
                    .or_insert(oid);
                types.insert(
                    oid,
                    shared.share(
                        oid,
                        StoredType {
                            schema: schema.to_owned(),
                            name,
                            element,
                            base,
                            modifier,
                        },
                    ),
                );
                if let Some(default) = default {
                    defaults.insert(oid, default);
                }
            }
        }
        for (relation, domain, name, tree) in rows.checks {
            if let Some(tree) = tree {
                if domain == 0 {
                    checks.entry(relation).or_default().insert(name, tree);
                } else {
                    domains.entry(domain).or_default().push(tree);
                }
            }
        }
        for (relation, name, tree) in rows.column_defaults {
            columns.entry(relation).or_default().insert(name, tree);
        }
        let mut by_relation = |kind: &str, trees: BTreeMap<u32, BTreeMap<String, String>>| {
            trees
                .into_iter()
                .map(|(relation, trees)| (relation, shared.share((kind, relation), trees)))
                .collect()
        };
        let checks = by_relation("checks", checks);
        let columns = by_relation("columns", columns);
        Self {
            objects: objects
                .into_iter()
                .map(|(schema, objects)| {
                    let objects = shared.share(&schema, objects);
                    (schema, objects)
                })
                .collect(),
            checks,
            columns,
            domains: shared.share("domains", domains),
            defaults: shared.share("defaults", defaults),
            types: shared.share("types", types),
        }
    }

    /// Finds a table check's stored node tree.
    pub(crate) fn check(&self, schema: &str, table: &str, name: &str) -> Option<&str> {
        self.checks
            .get(self.objects.get(schema)?.get(table)?)?
            .get(name)
            .map(String::as_str)
    }

    /// Finds a column's stored node tree.
    pub(crate) fn column(&self, schema: &str, table: &str, name: &str) -> Option<&str> {
        self.columns
            .get(self.objects.get(schema)?.get(table)?)?
            .get(name)
            .map(String::as_str)
    }

    /// Returns a domain's check trees and optional default.
    pub(crate) fn domain(&self, schema: &str, name: &str) -> Option<(&[String], Option<&str>)> {
        let oid = self.objects.get(schema)?.get(name)?;
        Some((
            self.domains.get(oid).map_or(&[], Vec::as_slice),
            self.defaults.get(oid).map(String::as_str),
        ))
    }

    /// Records an expression's exact stored operation selections.
    pub(crate) fn bind<'database>(
        &self,
        expression: &Expr,
        tree: &str,
        modifier: Option<i32>,
        database: &'database PgDieselDatabase,
        bindings: &mut ExpressionBindings<'database, PgDieselDatabase>,
    ) {
        if let Ok(node) = node_tree::parse(tree)
            && let Some(conversion) = super::stored_operations::bind_root(
                self, expression, &node, database, bindings, modifier,
            )
        {
            bindings.insert_root_conversion(expression, conversion);
        }
    }

    /// Returns a domain's terminal base.
    pub(super) fn domain_base(&self, mut oid: u32) -> Option<u32> {
        let mut base = self.types.get(&oid)?.base;
        if base == 0 {
            return None;
        }
        while base != 0 {
            oid = base;
            base = self.types.get(&oid)?.base;
        }
        Some(oid)
    }

    /// Returns a domain's declared modifier.
    pub(super) fn domain_modifier(&self, oid: u32) -> Option<i32> {
        let stored = self.types.get(&oid)?;
        (stored.base != 0).then_some(stored.modifier)
    }

    /// Compares printed cast syntax to an already selected catalog type.
    pub(super) fn written_type_matches(
        &self,
        data_type: &sqlparser::ast::DataType,
        oid: u32,
    ) -> bool {
        if let Some(builtin) = sqlparser_expr_eval::builtin_type(data_type) {
            return builtin.oid() == oid;
        }
        let sqlparser::ast::DataType::Custom(name, _) = data_type else {
            return false;
        };
        let Some(stored) = self.types.get(&oid) else {
            return false;
        };
        let mut parts = name.0.iter().rev();
        let matches = |part: &sqlparser::ast::ObjectNamePart, expected: &str| {
            part.as_ident().is_some_and(|ident| {
                sql_traits::utils::identifier_resolution::stored_identifier(
                    &ident.value,
                    ident.quote_style.is_some(),
                ) == expected
            })
        };
        parts.next().is_some_and(|part| matches(part, &stored.name))
            && parts
                .next()
                .is_none_or(|part| matches(part, &stored.schema))
            && parts.next().is_none()
    }

    /// The evaluator identity of a stored type.
    pub(super) fn identity(&self, oid: u32, modifier: i32) -> Option<Type<CatalogType>> {
        let stored = self.types.get(&oid)?;
        if stored.schema == "pg_catalog"
            && let Some(builtin) = BuiltinType::from_oid(oid)
        {
            return builtin.with_typmod(modifier).map(Type::Builtin);
        }
        if stored.element != 0 {
            return match self.identity(stored.element, modifier)? {
                Type::Catalog(element) => Some(Type::Catalog(element.array())),
                Type::Builtin(_) => None,
            };
        }
        Some(Type::Catalog(CatalogType::new(
            &TargetName::new(&stored.name, true).with_schema(&stored.schema, true),
        )))
    }

    /// The element identity of a stored array type.
    pub(super) fn element_identity(&self, oid: u32, modifier: i32) -> Option<Type<CatalogType>> {
        self.identity(self.types.get(&oid)?.element, modifier)
    }

    /// The catalog spelling and modifier of a stored type.
    pub(super) fn operand(&self, oid: u32, modifier: i32) -> OperandType<'static> {
        self.types
            .get(&oid)
            .map_or(OperandType::Unknown, |stored| OperandType::Known {
                type_name: TargetName::new(&stored.name, true)
                    .with_schema(&stored.schema, true)
                    .into_owned(),
                typmod: (modifier >= 0).then_some(modifier),
            })
    }
}
