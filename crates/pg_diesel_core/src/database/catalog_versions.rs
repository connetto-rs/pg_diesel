//! The versions of the catalog rows a read uses, which tell the objects a
//! statement changed from those it left alone.

use std::collections::{HashMap, HashSet};

use diesel::{
    PgConnection, QueryableByName, RunQueryDsl,
    sql_types::{Array, BigInt, Nullable, Oid, Text, Untyped},
};

use super::FIRST_NORMAL_OBJECT_ID;
use crate::cached_sql::cached_sql;

/// How a change to the rows of a catalog is read again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reach {
    /// Any change reads the whole catalog.
    Whole,
    /// A change reads the objects owning the changed rows.
    Owners,
    /// As [`Self::Owners`], each row also naming an object of its own.
    Named,
}

/// A catalog a read uses.
struct Catalog {
    /// The name of the catalog in `pg_catalog`.
    name: &'static str,
    /// The column with the OID of the object a row describes, which tells
    /// the rows of the objects `initdb` creates from the others.
    object: Option<&'static str>,
    /// The condition the counted rows meet.
    rows: &'static str,
    /// How a change to its rows is read again.
    reach: Reach,
}

/// Every catalog a read uses, with its versions read by row.
const CATALOGS: [Catalog; 34] = [
    whole("pg_namespace", Some("oid")),
    whole("pg_operator", Some("oid")),
    whole("pg_collation", Some("oid")),
    whole("pg_cast", Some("oid")),
    whole("pg_language", Some("oid")),
    whole("pg_am", Some("oid")),
    whole("pg_opclass", Some("oid")),
    whole("pg_opfamily", Some("oid")),
    whole("pg_extension", Some("oid")),
    whole("pg_init_privs", None),
    whole("pg_auth_members", None),
    whole("pg_db_role_setting", None),
    whole("pg_shdescription", None),
    whole("pg_foreign_table", None),
    whole("pg_foreign_server", None),
    whole("pg_foreign_data_wrapper", None),
    Catalog {
        name: "pg_depend",
        object: None,
        rows: "refclassid = 'pg_catalog.pg_extension'::regclass AND deptype = 'e'",
        reach: Reach::Whole,
    },
    named("pg_class", "oid"),
    named("pg_proc", "oid"),
    named("pg_type", "oid"),
    owners("pg_attribute", "attrelid"),
    owners("pg_attrdef", "oid"),
    // A constraint trigger's row says nothing its `pg_trigger` row does not.
    Catalog {
        rows: "contype <> 't'",
        ..owners("pg_constraint", "oid")
    },
    owners("pg_index", "indexrelid"),
    owners("pg_policy", "oid"),
    owners("pg_trigger", "oid"),
    owners("pg_rewrite", "oid"),
    owners("pg_sequence", "seqrelid"),
    owners("pg_inherits", "inhrelid"),
    owners("pg_partitioned_table", "partrelid"),
    owners("pg_aggregate", "aggfnoid"),
    owners("pg_enum", "oid"),
    owners("pg_range", "rngtypid"),
    owners("pg_description", "objoid"),
];

/// SQL telling the server and the database from others.
const SERVER: &str = "concat_ws(' ', extract(epoch FROM pg_postmaster_start_time()), \
     (SELECT oid FROM pg_catalog.pg_database WHERE datname = current_database()))";

/// SQL telling the roles of one time from those of another. `pg_authid` is
/// the superuser's alone, so the roles are told apart by what `pg_roles`
/// shows.
const ROLES: &str = "(SELECT concat_ws(':', count(*), \
     md5(string_agg(role::text, ',' ORDER BY role.oid))) \
     FROM pg_catalog.pg_roles AS role)";

/// A catalog any change of which reads the whole catalog.
const fn whole(name: &'static str, object: Option<&'static str>) -> Catalog {
    Catalog {
        name,
        object,
        rows: "true",
        reach: Reach::Whole,
    }
}

/// A catalog whose changed rows read the objects owning them.
const fn owners(name: &'static str, object: &'static str) -> Catalog {
    Catalog {
        name,
        object: Some(object),
        rows: "true",
        reach: Reach::Owners,
    }
}

/// A catalog whose changed rows read the objects owning them, each row
/// naming an object of its own.
const fn named(name: &'static str, object: &'static str) -> Catalog {
    Catalog {
        name,
        object: Some(object),
        rows: "true",
        reach: Reach::Named,
    }
}

/// The version of the rows of one catalog.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CatalogVersion {
    /// The count and the sum of the row versions of the objects `initdb`
    /// creates.
    builtin: String,
    /// The count and the sum of the row versions of every other object.
    declared: String,
}

/// The versions of every catalog row a read uses, as one session saw them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CatalogVersions {
    /// What tells the server and the database from others.
    server: String,
    /// What tells the roles of one time from those of another.
    roles: String,
    /// The versions of each catalog of [`CATALOGS`], in its order.
    catalogs: Vec<CatalogVersion>,
}

impl CatalogVersions {
    /// Reads the versions the session behind `connection` sees.
    ///
    /// # Errors
    ///
    /// Returns a `diesel::result::Error` if the query fails.
    pub(super) fn read(connection: &mut PgConnection) -> Result<Self, diesel::result::Error> {
        let mut parts: Vec<String> = vec![SERVER.to_owned(), ROLES.to_owned()];
        for catalog in &CATALOGS {
            let version = "hashtidextended(ctid, xmin::text::bigint)";
            let (builtin, declared) = match catalog.object {
                Some(object) => (
                    format!("{object} < {FIRST_NORMAL_OBJECT_ID}"),
                    format!("{object} >= {FIRST_NORMAL_OBJECT_ID}"),
                ),
                None => ("false".to_owned(), "true".to_owned()),
            };
            let [builtin, declared] = [builtin, declared].map(|scope| {
                format!(
                    "concat_ws(':', count(*) FILTER (WHERE {scope}), \
                     sum({version}) FILTER (WHERE {scope}))"
                )
            });
            parts.push(format!(
                "(SELECT concat({builtin}, ' ', {declared}) FROM pg_catalog.{} WHERE {})",
                catalog.name, catalog.rows
            ));
        }
        let values: Vec<String> = diesel::select(cached_sql::<Array<Text>>(format!(
            "ARRAY[{}]",
            parts.join(", ")
        )))
        .get_result(connection)?;
        let mut values = values.into_iter();
        let server = values.next().unwrap_or_default();
        let roles = values.next().unwrap_or_default();
        let catalogs = values
            .filter_map(|value| {
                let (builtin, declared) = value.split_once(' ')?;
                Some(CatalogVersion {
                    builtin: builtin.to_owned(),
                    declared: declared.to_owned(),
                })
            })
            .collect();
        Ok(Self {
            server,
            roles,
            catalogs,
        })
    }

    /// Returns what tells the rows of the objects `initdb` creates, on this
    /// server and database, from those of another time or place.
    pub(super) fn builtin_fingerprint(&self) -> String {
        let mut fingerprint = self.server.clone();
        for version in &self.catalogs {
            fingerprint.push(' ');
            fingerprint.push_str(&version.builtin);
        }
        fingerprint
    }

    /// Returns the catalogs whose rows moved since `before`, `None` when a
    /// move calls for a whole read.
    fn moved_since(&self, before: &Self) -> Option<Vec<Moved<'_>>> {
        if self.roles != before.roles || self.catalogs.len() != before.catalogs.len() {
            return None;
        }
        let mut moved = Vec::new();
        for ((catalog, now), then) in CATALOGS.iter().zip(&self.catalogs).zip(&before.catalogs) {
            if now == then {
                continue;
            }
            if now.builtin != then.builtin || catalog.reach == Reach::Whole {
                return None;
            }
            moved.push(Moved {
                catalog,
                recent: None,
            });
        }
        Some(moved)
    }
}

/// A catalog whose rows moved between two reads.
struct Moved<'a> {
    /// The catalog.
    catalog: &'static Catalog,
    /// Its count and recent rows, `None` when every row is to be compared.
    recent: Option<&'a CatalogRows>,
}

/// The object a catalog row belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Owner {
    /// The relation of the OID.
    Relation(u32),
    /// The function of the OID.
    Function(u32),
    /// The type of the OID.
    Type(u32),
    /// An object `initdb` created, or one of a kind no partial read covers.
    Other,
}

impl Owner {
    /// Returns the owner the query columns `kind` and `oid` name.
    fn new(kind: &str, oid: u32) -> Self {
        match kind {
            _ if oid < FIRST_NORMAL_OBJECT_ID => Self::Other,
            "r" => Self::Relation(oid),
            "f" => Self::Function(oid),
            "t" => Self::Type(oid),
            _ => Self::Other,
        }
    }
}

/// The SQL resolving the owner of a relation, a type and a constraint, as
/// the common table expressions `relation_owner`, `type_owner` and
/// `constraint_owner`, each with the columns `oid`, `kind` and `owner`.
///
/// An index belongs to its table, a `TOAST` table to the relation it
/// stores values for, and a composite type's relation to its type. An array
/// type and a relation's row type belong to the owner of the element type
/// and of the relation.
const OWNERS: &str = "WITH relation_owner AS (\
     SELECT relation.oid, \
     CASE WHEN target.relkind = 'c' THEN 't' ELSE 'r' END AS kind, \
     CASE WHEN target.relkind = 'c' THEN target.reltype \
          WHEN target.relkind = 't' THEN coalesce(stored.oid, target.oid) \
          ELSE target.oid END AS owner \
     FROM pg_catalog.pg_class AS relation \
     LEFT JOIN pg_catalog.pg_index AS index ON index.indexrelid = relation.oid \
     JOIN pg_catalog.pg_class AS target ON target.oid = coalesce(index.indrelid, relation.oid) \
     LEFT JOIN pg_catalog.pg_class AS stored \
     ON target.relkind = 't' AND stored.reltoastrelid = target.oid), \
     type_owner AS (\
     SELECT type.oid, \
     CASE WHEN element.typrelid <> 0 AND relation.kind = 'r' THEN 'r' ELSE 't' END AS kind, \
     CASE WHEN element.typrelid <> 0 AND relation.kind = 'r' THEN relation.owner \
          ELSE element.oid END AS owner \
     FROM pg_catalog.pg_type AS type \
     LEFT JOIN pg_catalog.pg_type AS array_of ON array_of.typarray = type.oid \
     JOIN pg_catalog.pg_type AS element ON element.oid = coalesce(array_of.oid, type.oid) \
     LEFT JOIN relation_owner AS relation ON relation.oid = element.typrelid), \
     constraint_owner AS (\
     SELECT con.oid, coalesce(relation.kind, type.kind, 'o') AS kind, \
     coalesce(relation.owner, type.owner, 0::oid) AS owner \
     FROM pg_catalog.pg_constraint AS con \
     LEFT JOIN relation_owner AS relation ON con.conrelid <> 0 AND relation.oid = con.conrelid \
     LEFT JOIN type_owner AS type ON con.conrelid = 0 AND type.oid = con.contypid) ";

/// Returns the subquery answering the `kind` and `owner` of the relation
/// `oid`, as `relation_owner` of [`OWNERS`] does, found by OID whatever the
/// statistics say.
fn relation_at(oid: &str) -> String {
    format!(
        "(SELECT CASE WHEN target.relkind = 'c' THEN 't' ELSE 'r' END AS kind, \
         CASE WHEN target.relkind = 'c' THEN target.reltype \
              WHEN target.relkind = 't' THEN coalesce((SELECT stored.oid \
              FROM pg_catalog.pg_class AS stored WHERE stored.reltoastrelid = target.oid), \
              target.oid) \
              ELSE target.oid END AS owner \
         FROM pg_catalog.pg_class AS relation \
         LEFT JOIN pg_catalog.pg_index AS index ON index.indexrelid = relation.oid \
         JOIN pg_catalog.pg_class AS target \
         ON target.oid = coalesce(index.indrelid, relation.oid) \
         WHERE relation.oid = {oid} OFFSET 0)"
    )
}

/// Returns the subquery answering the `kind` and `owner` of the type `oid`,
/// as `type_owner` of [`OWNERS`] does.
fn type_at(oid: &str) -> String {
    let relation = relation_at("element.typrelid");
    format!(
        "(SELECT CASE WHEN element.typrelid <> 0 AND relation.kind = 'r' THEN 'r' ELSE 't' END \
         AS kind, \
         CASE WHEN element.typrelid <> 0 AND relation.kind = 'r' THEN relation.owner \
              ELSE element.oid END AS owner \
         FROM pg_catalog.pg_type AS type \
         LEFT JOIN pg_catalog.pg_type AS array_of \
         ON array_of.oid = type.typelem AND array_of.typarray = type.oid \
         JOIN pg_catalog.pg_type AS element ON element.oid = coalesce(array_of.oid, type.oid) \
         LEFT JOIN LATERAL {relation} AS relation ON true \
         WHERE type.oid = {oid} OFFSET 0)"
    )
}

/// Returns the subquery answering the `kind` and `owner` of the constraint
/// `oid`, as `constraint_owner` of [`OWNERS`] does.
fn constraint_at(oid: &str) -> String {
    let (relation, contained) = (relation_at("con.conrelid"), type_at("con.contypid"));
    format!(
        "(SELECT coalesce(relation.kind, type.kind, 'o') AS kind, \
         coalesce(relation.owner, type.owner, 0::oid) AS owner \
         FROM pg_catalog.pg_constraint AS con \
         LEFT JOIN LATERAL {relation} AS relation ON con.conrelid <> 0 \
         LEFT JOIN LATERAL {contained} AS type ON con.conrelid = 0 \
         WHERE con.oid = {oid} OFFSET 0)"
    )
}

/// Returns the joins resolving the owner of the object of class `class`
/// and OID `object` beside the expressions of the owner's kind and OID.
///
/// With `each` the owner of each row is looked up by OID, which suits a few
/// rows, and otherwise through the common table expressions of [`OWNERS`].
fn object_owner(class: &str, object: &str, each: bool) -> (String, String, String) {
    let joins = if each {
        let relation = relation_at(&format!(
            "CASE {class} \
             WHEN 'pg_catalog.pg_class'::regclass THEN {object} \
             WHEN 'pg_catalog.pg_trigger'::regclass THEN \
             (SELECT tgrelid FROM pg_catalog.pg_trigger WHERE oid = {object}) \
             WHEN 'pg_catalog.pg_policy'::regclass THEN \
             (SELECT polrelid FROM pg_catalog.pg_policy WHERE oid = {object}) \
             WHEN 'pg_catalog.pg_rewrite'::regclass THEN \
             (SELECT ev_class FROM pg_catalog.pg_rewrite WHERE oid = {object}) \
             WHEN 'pg_catalog.pg_attrdef'::regclass THEN \
             (SELECT adrelid FROM pg_catalog.pg_attrdef WHERE oid = {object}) END"
        ));
        let (contained, con) = (type_at(object), constraint_at(object));
        format!(
            "LEFT JOIN LATERAL {relation} AS relation ON true \
             LEFT JOIN LATERAL {contained} AS type ON {class} = 'pg_catalog.pg_type'::regclass \
             LEFT JOIN LATERAL {con} AS con ON {class} = 'pg_catalog.pg_constraint'::regclass "
        )
    } else {
        format!(
            "LEFT JOIN pg_catalog.pg_trigger AS trigger \
         ON {class} = 'pg_catalog.pg_trigger'::regclass AND trigger.oid = {object} \
         LEFT JOIN pg_catalog.pg_policy AS policy \
         ON {class} = 'pg_catalog.pg_policy'::regclass AND policy.oid = {object} \
         LEFT JOIN pg_catalog.pg_rewrite AS rule \
         ON {class} = 'pg_catalog.pg_rewrite'::regclass AND rule.oid = {object} \
         LEFT JOIN pg_catalog.pg_attrdef AS attribute_default \
         ON {class} = 'pg_catalog.pg_attrdef'::regclass AND attribute_default.oid = {object} \
         LEFT JOIN relation_owner AS relation ON relation.oid = CASE {class} \
         WHEN 'pg_catalog.pg_class'::regclass THEN {object} \
         WHEN 'pg_catalog.pg_trigger'::regclass THEN trigger.tgrelid \
         WHEN 'pg_catalog.pg_policy'::regclass THEN policy.polrelid \
         WHEN 'pg_catalog.pg_rewrite'::regclass THEN rule.ev_class \
         WHEN 'pg_catalog.pg_attrdef'::regclass THEN attribute_default.adrelid END \
         LEFT JOIN type_owner AS type \
         ON {class} = 'pg_catalog.pg_type'::regclass AND type.oid = {object} \
         LEFT JOIN constraint_owner AS con \
         ON {class} = 'pg_catalog.pg_constraint'::regclass AND con.oid = {object} "
        )
    };
    let kind = format!(
        "CASE WHEN {class} = 'pg_catalog.pg_proc'::regclass THEN 'f'::text \
         ELSE coalesce(relation.kind, type.kind, con.kind, 'o') END"
    );
    let owner = format!(
        "CASE WHEN {class} = 'pg_catalog.pg_proc'::regclass THEN {object} \
         ELSE coalesce(relation.owner, type.owner, con.owner, 0::oid) END"
    );
    (joins, kind, owner)
}

/// Returns the `FROM` of the rows of the per-object catalog `catalog`,
/// aliased `entry`, beside the expressions of their owner's kind and OID.
fn owned_rows(catalog: &str, each: bool) -> (String, String, String) {
    let joined =
        |from: String, alias: &str| (from, format!("{alias}.kind"), format!("{alias}.owner"));
    let relation = |column: &str| {
        let from = if each {
            let relation = relation_at(&format!("entry.{column}"));
            format!("pg_catalog.{catalog} AS entry JOIN LATERAL {relation} AS relation ON true")
        } else {
            format!(
                "pg_catalog.{catalog} AS entry \
                 JOIN relation_owner AS relation ON relation.oid = entry.{column}"
            )
        };
        joined(from, "relation")
    };
    let typed = |column: &str| {
        let from = if each {
            let contained = type_at(&format!("entry.{column}"));
            format!("pg_catalog.{catalog} AS entry JOIN LATERAL {contained} AS type ON true")
        } else {
            format!(
                "pg_catalog.{catalog} AS entry \
                 JOIN type_owner AS type ON type.oid = entry.{column}"
            )
        };
        joined(from, "type")
    };
    match catalog {
        "pg_class" => relation("oid"),
        "pg_attribute" => relation("attrelid"),
        "pg_attrdef" => relation("adrelid"),
        "pg_index" => relation("indrelid"),
        "pg_policy" => relation("polrelid"),
        "pg_trigger" => relation("tgrelid"),
        "pg_rewrite" => relation("ev_class"),
        "pg_sequence" => relation("seqrelid"),
        "pg_partitioned_table" => relation("partrelid"),
        "pg_inherits" => joined(
            "(SELECT ctid, xmin, inhrelid AS related, inhseqno::bigint AS part \
             FROM pg_catalog.pg_inherits \
             UNION ALL SELECT ctid, xmin, inhparent, -inhrelid::bigint \
             FROM pg_catalog.pg_inherits) AS entry \
             JOIN relation_owner AS relation ON relation.oid = entry.related"
                .to_owned(),
            "relation",
        ),
        "pg_type" => typed("oid"),
        "pg_enum" => typed("enumtypid"),
        "pg_range" => typed("rngtypid"),
        "pg_constraint" if each => joined(
            format!(
                "pg_catalog.pg_constraint AS entry JOIN LATERAL {} AS con ON true",
                constraint_at("entry.oid")
            ),
            "con",
        ),
        "pg_constraint" => joined(
            "pg_catalog.pg_constraint AS entry \
             JOIN constraint_owner AS con ON con.oid = entry.oid"
                .to_owned(),
            "con",
        ),
        "pg_proc" => (
            "pg_catalog.pg_proc AS entry".to_owned(),
            "'f'::text".to_owned(),
            "entry.oid".to_owned(),
        ),
        "pg_aggregate" => (
            "pg_catalog.pg_aggregate AS entry".to_owned(),
            "'f'::text".to_owned(),
            "entry.aggfnoid".to_owned(),
        ),
        _ => {
            let (joins, kind, owner) = object_owner("entry.classoid", "entry.objoid", each);
            (
                format!("pg_catalog.{catalog} AS entry {joins}"),
                kind,
                owner,
            )
        }
    }
}

/// What names one row of a catalog, the OID of the object it describes and
/// what tells it from the other rows of that object.
type RowKey = (u32, i64);

/// One row of a per-object catalog, with its owner.
#[derive(Debug, Clone, PartialEq, Eq, QueryableByName)]
struct OwnedRow {
    /// The first half of the [`RowKey`].
    #[diesel(sql_type = Oid)]
    object: u32,
    /// The second half of the [`RowKey`].
    #[diesel(sql_type = BigInt)]
    part: i64,
    /// The kind of the owner, as [`Owner::new`] reads it.
    #[diesel(sql_type = Text)]
    kind: String,
    /// The OID of the owner.
    #[diesel(sql_type = Oid)]
    owner: u32,
    /// The name of the object, empty in a catalog whose rows name none.
    #[diesel(sql_type = Text)]
    name: String,
    /// The OID of the schema of the object, zero in a catalog whose rows
    /// name none.
    #[diesel(sql_type = Oid)]
    namespace: u32,
    /// The version of the row.
    #[diesel(sql_type = BigInt)]
    version: i64,
}

impl OwnedRow {
    /// Returns the owner of the row.
    fn owner(&self) -> Owner {
        Owner::new(&self.kind, self.owner)
    }
}

/// The rows of every per-object catalog, by catalog and key.
#[derive(Debug, Clone, Default)]
pub(super) struct OwnerLists {
    /// The rows of each catalog, by its name.
    lists: HashMap<&'static str, HashMap<RowKey, OwnedRow>>,
}

impl OwnerLists {
    /// Reads the lists of every per-object catalog.
    ///
    /// # Errors
    ///
    /// Returns a `diesel::result::Error` if a query fails.
    pub(super) fn read(connection: &mut PgConnection) -> Result<Self, diesel::result::Error> {
        let mut lists = HashMap::new();
        for catalog in CATALOGS
            .iter()
            .filter(|catalog| catalog.reach != Reach::Whole)
        {
            let rows = read_list(catalog, None, connection)?;
            lists.insert(catalog.name, by_key(rows));
        }
        Ok(Self { lists })
    }
}

/// Returns `rows` by their keys.
fn by_key(rows: Vec<OwnedRow>) -> HashMap<RowKey, OwnedRow> {
    rows.into_iter()
        .map(|row| ((row.object, row.part), row))
        .collect()
}

/// Reads the rows of the per-object catalog `catalog` at the places `places`
/// names, or every row of an object `initdb` did not create when `None`.
///
/// # Errors
///
/// Returns a `diesel::result::Error` if the query fails.
fn read_list(
    catalog: &Catalog,
    places: Option<&str>,
    connection: &mut PgConnection,
) -> Result<Vec<OwnedRow>, diesel::result::Error> {
    let (from, kind, owner) = owned_rows(catalog.name, places.is_some());
    let (object, part) = match catalog.name {
        "pg_inherits" => ("related", "entry.part"),
        "pg_attribute" => ("attrelid", "entry.attnum::bigint"),
        "pg_description" => ("objoid", "entry.classoid::bigint * 65536 + entry.objsubid"),
        _ => (catalog.object.unwrap_or("oid"), "0::bigint"),
    };
    let (name, namespace) = match catalog.name {
        "pg_class" => ("entry.relname::text", "entry.relnamespace"),
        "pg_proc" => ("entry.proname::text", "entry.pronamespace"),
        "pg_type" => ("entry.typname::text", "entry.typnamespace"),
        _ => ("''::text", "0::oid"),
    };
    let (owners, scope) = match places {
        Some(_) => (
            // `pg_inherits` alone is found through both its relations.
            if catalog.name == "pg_inherits" {
                OWNERS.to_owned()
            } else {
                String::new()
            },
            "entry.ctid = ANY($1::tid[])".to_owned(),
        ),
        None => (
            OWNERS.to_owned(),
            format!("entry.{object} >= {FIRST_NORMAL_OBJECT_ID}"),
        ),
    };
    let query = cached_sql::<Untyped>(format!(
        "{owners} SELECT entry.{object}::oid AS object, {part} AS part, {kind} AS kind, \
         {owner} AS owner, {name} AS name, {namespace} AS namespace, \
         hashtidextended(entry.ctid, entry.xmin::text::bigint) AS version \
         FROM {from} WHERE {scope} AND {}",
        catalog.rows
    ));
    match places {
        Some(places) => query.bind::<Text, _>(places).load(connection),
        None => query.load(connection),
    }
}

/// The count of the rows of one catalog, and the rows recent transactions
/// wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CatalogRows {
    /// The count of every row.
    count: usize,
    /// The count of the rows of the objects `initdb` creates.
    builtin: usize,
    /// The places of the rows a transaction not older than the horizon asked
    /// for wrote, as a `tid[]` prints, `None` without any.
    recent: Option<String>,
}

/// What a read compares with the one before to tell the rows written since.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RecentRows {
    /// What tells the server and the database from others.
    server: String,
    /// What tells the roles of one time from those of another.
    roles: String,
    /// The oldest transaction whose rows this session may not see yet, so a
    /// row a later read sees and this one did not is not older.
    horizon: String,
    /// Whether the transaction reading had written.
    written: bool,
    /// The versions of every row, read in and right after a transaction that
    /// had written, whose rollback can bring back rows older than the
    /// horizon.
    every: Option<CatalogVersions>,
    /// The rows of each catalog of [`CATALOGS`], in its order.
    catalogs: Vec<CatalogRows>,
}

impl RecentRows {
    /// Reads the counts, and the rows written since `before` when given.
    ///
    /// # Errors
    ///
    /// Returns a `diesel::result::Error` if the query fails.
    pub(super) fn read(
        before: Option<&Self>,
        connection: &mut PgConnection,
    ) -> Result<Self, diesel::result::Error> {
        let mut parts: Vec<String> = vec![
            SERVER.to_owned(),
            ROLES.to_owned(),
            "pg_snapshot_xmin(pg_current_snapshot())::text".to_owned(),
            "(pg_current_xact_id_if_assigned() IS NOT NULL)::text".to_owned(),
        ];
        for catalog in &CATALOGS {
            let builtin = catalog.object.map_or_else(
                || "0".to_owned(),
                |object| format!("count(*) FILTER (WHERE {object} < {FIRST_NORMAL_OBJECT_ID})"),
            );
            parts.push(format!(
                "(SELECT concat_ws(' ', count(*), {builtin}, \
                 array_agg(ctid) FILTER (WHERE age(xmin) <= age($1::xid8::xid))) \
                 FROM pg_catalog.{} WHERE {})",
                catalog.name, catalog.rows
            ));
        }
        let query = cached_sql::<Array<Text>>(format!("ARRAY[{}]", parts.join(", ")))
            .bind::<Nullable<Text>, _>(before.map(|before| before.horizon.as_str()));
        let values: Vec<String> = diesel::select(query).get_result(connection)?;
        let mut values = values.into_iter();
        let server = values.next().unwrap_or_default();
        let roles = values.next().unwrap_or_default();
        let horizon = values.next().unwrap_or_default();
        let written = values.next().is_none_or(|written| written != "false");
        let catalogs = values
            .filter_map(|value| {
                let mut fields = value.splitn(3, ' ');
                Some(CatalogRows {
                    count: fields.next()?.parse().ok()?,
                    builtin: fields.next()?.parse().ok()?,
                    recent: fields.next().map(ToOwned::to_owned),
                })
            })
            .collect();
        Ok(Self {
            server,
            roles,
            horizon,
            written,
            every: if written || before.is_some_and(|before| before.every.is_some()) {
                Some(CatalogVersions::read(connection)?)
            } else {
                None
            },
            catalogs,
        })
    }

    /// Returns whether these rows were read from the server and the database
    /// `other` was.
    pub(super) fn same_server(&self, other: &Self) -> bool {
        self.server == other.server
    }

    /// Returns what tells the rows of the objects `initdb` creates from those
    /// of another time or place.
    ///
    /// # Errors
    ///
    /// Returns a `diesel::result::Error` if a query fails.
    pub(super) fn builtin_fingerprint(
        &self,
        connection: &mut PgConnection,
    ) -> Result<String, diesel::result::Error> {
        match &self.every {
            Some(every) => Ok(every.builtin_fingerprint()),
            None => Ok(CatalogVersions::read(connection)?.builtin_fingerprint()),
        }
    }

    /// Returns what the next read compares with, which takes the versions of
    /// every row only after a transaction that had written.
    pub(super) fn into_held(mut self) -> Self {
        if !self.written {
            self.every = None;
        }
        self
    }

    /// Returns the catalogs whose rows moved since `before`, `None` when a
    /// move calls for a whole read.
    fn moved_since(&self, before: &Self) -> Option<Vec<Moved<'_>>> {
        if let (Some(now), Some(then)) = (&self.every, &before.every) {
            return now.moved_since(then);
        }
        if self.roles != before.roles || self.catalogs.len() != before.catalogs.len() {
            return None;
        }
        let mut moved = Vec::new();
        for ((catalog, now), then) in CATALOGS.iter().zip(&self.catalogs).zip(&before.catalogs) {
            if now.builtin != then.builtin {
                return None;
            }
            if now.recent.is_some() || now.count != then.count {
                if catalog.reach == Reach::Whole {
                    return None;
                }
                moved.push(Moved {
                    catalog,
                    recent: Some(now),
                });
            }
        }
        Some(moved)
    }

    /// Returns whether no row moved since `before`.
    pub(super) fn unmoved_since(&self, before: &Self) -> bool {
        self.moved_since(before)
            .is_some_and(|moved| moved.is_empty())
    }
}

/// The catalogs whose rows name objects, as [`name_clashes`] reads them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum NamedCatalog {
    /// `pg_class`.
    Relations,
    /// `pg_proc`.
    Functions,
    /// `pg_type`.
    Types,
}

impl NamedCatalog {
    /// Returns the catalog of the name `name`.
    fn of(name: &str) -> Self {
        match name {
            "pg_class" => Self::Relations,
            "pg_proc" => Self::Functions,
            _ => Self::Types,
        }
    }

    /// Returns the name of the catalog and of its name column.
    fn columns(self) -> (&'static str, &'static str) {
        match self {
            Self::Relations => ("pg_class", "relname"),
            Self::Functions => ("pg_proc", "proname"),
            Self::Types => ("pg_type", "typname"),
        }
    }
}

/// What changed since the lists a read holds, read from the moved catalogs.
#[derive(Debug, Default)]
pub(super) struct Changes {
    /// The objects owning changed rows.
    pub(super) owners: HashSet<Owner>,
    /// The relations whose attributes changed.
    pub(super) attributes: HashSet<u32>,
    /// The relations of which nothing but the triggers changed, which
    /// `owners` leaves out.
    pub(super) triggers: HashSet<u32>,
    /// The catalogs whose rows moved.
    pub(super) moved: HashSet<&'static str>,
    /// The rows created, dropped, renamed or moved to another schema, by
    /// catalog, with their names before and after.
    pub(super) renamed: HashMap<NamedCatalog, (HashSet<u32>, HashSet<String>)>,
}

impl Changes {
    /// Adds the change of a row of the catalog `catalog` from `old` to `new`,
    /// `None` for a row created or dropped.
    fn add(&mut self, catalog: &'static str, old: Option<&OwnedRow>, new: Option<&OwnedRow>) {
        for row in old.into_iter().chain(new) {
            match (catalog, row.owner()) {
                ("pg_trigger", Owner::Relation(oid)) => {
                    self.triggers.insert(oid);
                }
                (_, owner) => {
                    self.owners.insert(owner);
                    if catalog == "pg_attribute"
                        && let Owner::Relation(oid) = owner
                    {
                        self.attributes.insert(oid);
                    }
                }
            }
        }
        if matches!(catalog, "pg_class" | "pg_proc" | "pg_type") {
            let renamed = match (old, new) {
                (Some(old), Some(new)) => old.name != new.name || old.namespace != new.namespace,
                _ => true,
            };
            if renamed {
                let (rows, names) = self.renamed.entry(NamedCatalog::of(catalog)).or_default();
                for row in old.into_iter().chain(new) {
                    rows.insert(row.object);
                    names.insert(row.name.clone());
                }
            }
        }
    }

    /// Returns whether any change calls for a whole read.
    pub(super) fn needs_whole_read(&self) -> bool {
        self.owners.contains(&Owner::Other)
    }
}

/// Returns what changed between the versions `before` and `now`, reading
/// the lists of the moved catalogs into `lists`, or `None` when a change
/// calls for a whole read.
///
/// # Errors
///
/// Returns a `diesel::result::Error` if a query fails.
pub(super) fn changes(
    before: &RecentRows,
    now: &RecentRows,
    lists: &mut OwnerLists,
    connection: &mut PgConnection,
) -> Result<Option<Changes>, diesel::result::Error> {
    let Some(moved) = now.moved_since(before) else {
        return Ok(None);
    };
    let mut changes = Changes::default();
    for Moved { catalog, recent } in moved {
        changes.moved.insert(catalog.name);
        let Some(held) = lists.lists.get_mut(catalog.name) else {
            return Ok(None);
        };
        if let Some(rows) = recent {
            if let Some(places) = &rows.recent {
                for row in read_list(catalog, Some(places), connection)? {
                    if row.object < FIRST_NORMAL_OBJECT_ID {
                        return Ok(None);
                    }
                    let old = held.insert((row.object, row.part), row.clone());
                    if old.as_ref() != Some(&row) {
                        changes.add(catalog.name, old.as_ref(), Some(&row));
                    }
                }
            }
            // `pg_inherits` lists each row under both its relations.
            let listed = if catalog.name == "pg_inherits" { 2 } else { 1 };
            if held.len() == (rows.count - rows.builtin) * listed {
                continue;
            }
        }
        let now = by_key(read_list(catalog, None, connection)?);
        for (key, row) in &now {
            let old = held.get(key);
            if old != Some(row) {
                changes.add(catalog.name, old, Some(row));
            }
        }
        for (key, row) in &*held {
            if !now.contains_key(key) {
                changes.add(catalog.name, Some(row), None);
            }
        }
        *held = now;
    }
    let owners = &changes.owners;
    changes
        .triggers
        .retain(|oid| !owners.contains(&Owner::Relation(*oid)));
    Ok(Some(changes))
}

/// Returns the objects other than `changed` of the catalog `catalog` named
/// one of `names`, `None` when one of them is an object `initdb` created.
///
/// # Errors
///
/// Returns a `diesel::result::Error` if the query fails.
pub(super) fn name_clashes(
    catalog: NamedCatalog,
    names: &HashSet<String>,
    changed: &HashSet<u32>,
    connection: &mut PgConnection,
) -> Result<Option<Vec<u32>>, diesel::result::Error> {
    let (table, column) = catalog.columns();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let changed: Vec<u32> = changed.iter().copied().collect();
    let others: Vec<u32> = cached_sql::<Untyped>(format!(
        "SELECT oid FROM pg_catalog.{table} WHERE {column}::text = ANY($1) AND oid <> ALL($2)"
    ))
    .bind::<Array<Text>, _>(&names)
    .bind::<Array<Oid>, _>(&changed)
    .load::<ClashRow>(connection)?
    .into_iter()
    .map(|row| row.oid)
    .collect();
    if others.iter().any(|oid| *oid < FIRST_NORMAL_OBJECT_ID) {
        return Ok(None);
    }
    Ok(Some(others))
}

/// One OID a query lists.
#[derive(Debug, QueryableByName)]
struct ClashRow {
    /// The OID.
    #[diesel(sql_type = Oid)]
    oid: u32,
}

/// One object depending on another, by the object it belongs to.
#[derive(Debug, QueryableByName)]
pub(super) struct Dependent {
    /// The OID of the object depended on.
    #[diesel(sql_type = Oid)]
    pub(super) referenced: u32,
    /// The kind of the dependent's owner, as [`Owner::new`] reads it.
    #[diesel(sql_type = Text)]
    kind: String,
    /// The OID of the dependent's owner.
    #[diesel(sql_type = Oid)]
    owner: u32,
}

impl Dependent {
    /// Returns the object the dependent belongs to.
    pub(super) fn owner(&self) -> Owner {
        Owner::new(&self.kind, self.owner)
    }
}

/// Returns the objects `pg_depend` records as depending on the relations,
/// functions and types of the OIDs `referenced`, by what they belong to.
///
/// # Errors
///
/// Returns a `diesel::result::Error` if the query fails.
pub(super) fn dependents(
    referenced: &[u32],
    connection: &mut PgConnection,
) -> Result<Vec<Dependent>, diesel::result::Error> {
    let (joins, kind, owner) = object_owner("dependency.classid", "dependency.objid", true);
    cached_sql::<Untyped>(format!(
        "SELECT DISTINCT dependency.refobjid AS referenced, \
         {kind} AS kind, {owner} AS owner \
         FROM pg_catalog.pg_depend AS dependency {joins}\
         WHERE dependency.refclassid IN ('pg_catalog.pg_class'::regclass, \
         'pg_catalog.pg_proc'::regclass, 'pg_catalog.pg_type'::regclass) \
         AND dependency.refobjid = ANY($1) AND dependency.deptype NOT IN ('e', 'x', 'p')"
    ))
    .bind::<Array<Oid>, _>(referenced)
    .load(connection)
}

/// Returns the row type and its array type of each relation of `relations`,
/// and the array type of each type of `types`.
///
/// # Errors
///
/// Returns a `diesel::result::Error` if the query fails.
pub(super) fn related_types(
    relations: &[u32],
    types: &[u32],
    connection: &mut PgConnection,
) -> Result<Vec<u32>, diesel::result::Error> {
    let rows: Vec<ClashRow> = cached_sql::<Untyped>(
        "SELECT oid FROM (\
         SELECT relation.reltype AS oid FROM pg_catalog.pg_class AS relation \
         WHERE relation.oid = ANY($1) \
         UNION ALL SELECT type.typarray FROM pg_catalog.pg_class AS relation \
         JOIN pg_catalog.pg_type AS type ON type.oid = relation.reltype \
         WHERE relation.oid = ANY($1) \
         UNION ALL SELECT typarray FROM pg_catalog.pg_type WHERE oid = ANY($2)) AS related \
         WHERE oid <> 0",
    )
    .bind::<Array<Oid>, _>(relations)
    .bind::<Array<Oid>, _>(types)
    .load(connection)?;
    Ok(rows.into_iter().map(|row| row.oid).collect())
}
