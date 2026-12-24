//! Submodule defining the cached queries methods used in the [`PgProc`] struct.

use diesel::sql_types::Untyped;
use diesel::{
    ExpressionMethods, JoinOnDsl, PgConnection, QueryDsl, RunQueryDsl, SelectableHelper,
    sql_types::{Array, Nullable, Oid, Text},
};

use sql_traits::structs::AggregateKind;

use crate::cached_sql::{cached_sql, visible_source_names, visible_source_schemas};
use crate::{database::RowScope, model_metadata::PgExtensionEntry, models::PgProc};

/// A function's OID, the definition `pg_get_functiondef` prints for its body
/// `PostgreSQL` bound at creation, the relations the definition names that
/// the path it was printed under makes visible, and the schema of each as
/// `quote_ident` prints it.
pub type BoundDefinitionRow = (u32, String, Vec<String>, Vec<String>);

/// The `pg_depend` rows of the `pg_proc` row.
macro_rules! function_dependencies {
    () => {
        "dependency.classid = 'pg_catalog.pg_proc'::regclass \
         AND dependency.objid = pg_proc.oid"
    };
}

/// One row of a function's `pg_proc.proacl` as `aclexplode` reads it, or a
/// row without grantee for an ACL that grants nothing.
#[derive(diesel::QueryableByName, Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ProcAclEntry {
    /// The OID of the function the ACL belongs to.
    #[diesel(sql_type = diesel::sql_types::Oid)]
    pub function_oid: u32,
    /// The OID of the role holding `EXECUTE`, `0` for `PUBLIC`, or `None`
    /// when the ACL is empty.
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Oid>)]
    pub grantee: Option<u32>,
    /// Whether the grant was made `WITH GRANT OPTION`, `None` when the ACL
    /// is empty.
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Bool>)]
    pub grantable: Option<bool>,
}

/// Loads the `pg_proc` rows of `scope` except the procedures, which
/// `PostgreSQL` reads as a different object kind and `sql-traits` has no
/// kind for.
pub(super) fn load_scope(
    conn: &mut PgConnection,
    scope: RowScope,
) -> Result<Vec<PgProc>, diesel::result::Error> {
    use crate::schema::pg_catalog::pg_proc::pg_proc;
    pg_proc::table
        .filter(scope.holds("pg_proc.oid"))
        .filter(pg_proc::prokind.ne("p")) // Exclude procedures
        .order_by(pg_proc::proname.asc())
        .then_order_by(pg_proc::oid.asc())
        .select(PgProc::as_select())
        .load::<PgProc>(conn)
}

/// Loads the `pg_proc` rows of the OIDs `functions` except the procedures.
pub(super) fn load_oids(
    conn: &mut PgConnection,
    functions: &[u32],
) -> Result<Vec<PgProc>, diesel::result::Error> {
    use crate::schema::pg_catalog::pg_proc::pg_proc;
    pg_proc::table
        .filter(pg_proc::oid.eq_any(functions))
        .filter(pg_proc::prokind.ne("p"))
        .order_by(pg_proc::proname.asc())
        .then_order_by(pg_proc::oid.asc())
        .select(PgProc::as_select())
        .load::<PgProc>(conn)
}

/// Loads the `EXECUTE` grants of every function among `functions`, or of
/// every function when `None`, whose `pg_proc.proacl` is set, at least one
/// row per such function.
///
/// `proacl` is an `aclitem` array `diesel` cannot read, so each array goes
/// through `aclexplode` in a raw query, since the DSL cannot place a set
/// returning function in a `FROM`. A function whose `proacl` is `NULL` has
/// no row and holds the default the server starts it with, while an ACL
/// that grants nothing yields one row without grantee.
pub(super) fn load_execute_grants(
    conn: &mut PgConnection,
    functions: Option<&[u32]>,
) -> Result<Vec<ProcAclEntry>, diesel::result::Error> {
    cached_sql::<Untyped>(
        r"
        SELECT
            pro.oid AS function_oid,
            acl.grantee AS grantee,
            acl.is_grantable AS grantable
        FROM pg_catalog.pg_proc AS pro
        LEFT JOIN LATERAL aclexplode(pro.proacl) AS acl (
            grantor,
            grantee,
            privilege_type,
            is_grantable
        ) ON true
        WHERE pro.prokind <> 'p' AND pro.proacl IS NOT NULL
            AND ($1 IS NULL OR pro.oid = ANY($1))
        ORDER BY pro.oid, acl.grantee
        ",
    )
    .bind::<Nullable<Array<Oid>>, _>(functions)
    .load::<ProcAclEntry>(conn)
}

/// Loads the definition `pg_get_functiondef` prints for every function among
/// `functions`, or every function when `None`, whose body `PostgreSQL` bound
/// at creation, beside the function's OID and the relations it names that
/// the session's path makes visible.
///
/// The bound body is stored as a node tree in `prosqlbody`, which only the
/// server can print back as SQL.
pub(super) fn load_bound_definitions(
    conn: &mut PgConnection,
    functions: Option<&[u32]>,
) -> Result<Vec<BoundDefinitionRow>, diesel::result::Error> {
    use crate::schema::pg_catalog::pg_proc::pg_proc;
    let mut query = pg_proc::table
        .filter(pg_proc::prokind.ne("p"))
        .filter(pg_proc::prosqlbody.is_not_null())
        .select((
            pg_proc::oid,
            cached_sql::<Text>("pg_get_functiondef(pg_proc.oid)"),
            cached_sql::<Array<Text>>(visible_source_names!(function_dependencies!())),
            cached_sql::<Array<Text>>(visible_source_schemas!(function_dependencies!())),
        ))
        .into_boxed();
    if let Some(functions) = functions {
        query = query.filter(pg_proc::oid.eq_any(functions));
    }
    query.load(conn)
}

/// Loads the defaults `pg_get_expr` prints for every function among
/// `functions`, or every function when `None`, that declares any, beside the
/// function's OID.
///
/// `proargdefaults` is a node tree, which `pg_get_expr` prints as one
/// comma-separated list of the trailing input arguments' defaults.
pub(super) fn load_argument_defaults(
    conn: &mut PgConnection,
    functions: Option<&[u32]>,
) -> Result<Vec<(u32, String)>, diesel::result::Error> {
    use crate::schema::pg_catalog::pg_proc::pg_proc;
    let mut query = pg_proc::table
        .filter(pg_proc::prokind.ne("p"))
        .filter(pg_proc::proargdefaults.is_not_null())
        .select((
            pg_proc::oid,
            cached_sql::<Text>("pg_get_expr(pg_proc.proargdefaults, 0)"),
        ))
        .into_boxed();
    if let Some(functions) = functions {
        query = query.filter(pg_proc::oid.eq_any(functions));
    }
    query.load(conn)
}

/// Loads the function each bound body among `functions`, or every bound
/// body when `None`, reached, as `(function, reached)` OID pairs in the
/// order `pg_depend` lists them.
///
/// Binding a body records a normal dependency from the function on every
/// function its calls resolved to.
pub(super) fn load_bound_dependencies(
    conn: &mut PgConnection,
    functions: Option<&[u32]>,
) -> Result<Vec<(u32, u32)>, diesel::result::Error> {
    use crate::schema::pg_catalog::{pg_depend::pg_depend, pg_proc::pg_proc};
    let mut query = pg_depend::table
        .inner_join(pg_proc::table.on(pg_proc::oid.eq(pg_depend::objid)))
        .filter(pg_proc::prosqlbody.is_not_null())
        .filter(pg_depend::classid.eq(cached_sql::<Oid>("'pg_proc'::regclass")))
        .filter(pg_depend::refclassid.eq(cached_sql::<Oid>("'pg_proc'::regclass")))
        .filter(pg_depend::deptype.eq("n"))
        .select((pg_depend::objid, pg_depend::refobjid))
        .into_boxed();
    if let Some(functions) = functions {
        query = query.filter(pg_depend::objid.eq_any(functions));
    }
    query.load(conn)
}

/// Loads the extension each extension member function among `functions`, or
/// every one when `None`, belongs to, as `(function, extension name)` pairs.
///
/// An install script records an `e` dependency from each function it creates
/// on the extension, while `ALTER FUNCTION ... DEPENDS ON EXTENSION` records
/// an `x` one, which leaves the function to the schema.
pub(super) fn load_extension_memberships(
    conn: &mut PgConnection,
    functions: Option<&[u32]>,
) -> Result<Vec<(u32, String)>, diesel::result::Error> {
    PgExtensionEntry::load_members("pg_proc", functions, conn)
}

/// Loads the `COMMENT ON` text of every documented `pg_proc` row of `scope`
/// among `functions`, or every one when `None`, as `(function, description)`
/// pairs.
pub(super) fn load_descriptions(
    conn: &mut PgConnection,
    functions: Option<&[u32]>,
    scope: RowScope,
) -> Result<Vec<(u32, String)>, diesel::result::Error> {
    use crate::schema::pg_catalog::pg_description::pg_description;
    let mut query = pg_description::table
        .filter(pg_description::classoid.eq(cached_sql::<Oid>("'pg_catalog.pg_proc'::regclass")))
        .filter(scope.holds("pg_description.objoid"))
        .filter(pg_description::objsubid.eq(0))
        .select((pg_description::objoid, pg_description::description))
        .into_boxed();
    if let Some(functions) = functions {
        query = query.filter(pg_description::objoid.eq_any(functions));
    }
    query.load(conn)
}

/// Loads the `aggkind` and `aggnumdirectargs` of every aggregate
/// `pg_aggregate` records among `functions`, or every one when `None`,
/// beside the OID of its `pg_proc` row.
pub(super) fn load_aggregate_kinds(
    conn: &mut PgConnection,
    functions: Option<&[u32]>,
) -> Result<Vec<(u32, String, i16)>, diesel::result::Error> {
    use crate::schema::pg_catalog::pg_aggregate::pg_aggregate;
    let mut query = pg_aggregate::table
        .select((
            pg_aggregate::aggfnoid,
            pg_aggregate::aggkind,
            pg_aggregate::aggnumdirectargs,
        ))
        .into_boxed();
    if let Some(functions) = functions {
        query = query.filter(pg_aggregate::aggfnoid.eq_any(functions));
    }
    query.load(conn)
}

/// Returns the kind an aggregate whose `pg_aggregate` row holds `aggkind`
/// and `aggnumdirectargs` has.
pub(crate) fn aggregate_kind(aggkind: &str, aggnumdirectargs: i16) -> AggregateKind {
    let direct_arguments = usize::try_from(aggnumdirectargs).unwrap_or_default();
    match aggkind {
        "o" => AggregateKind::OrderedSet { direct_arguments },
        "h" => AggregateKind::HypotheticalSet { direct_arguments },
        _ => AggregateKind::Normal,
    }
}
