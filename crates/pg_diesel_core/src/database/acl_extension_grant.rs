//! One row the raw read of the privileges an extension's install script left
//! yields, through `aclexplode`.

use diesel::sql_types::{Array, Nullable, Oid, Untyped};
use diesel::{PgConnection, QueryableByName};

use crate::cached_sql::cached_sql;

/// One privilege a holder had on an extension's object, or on one column of
/// it, once the extension was installed.
#[derive(Debug, Clone, QueryableByName)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct AclExtensionGrant {
    /// The OID of the relation or function the privilege reaches.
    #[diesel(sql_type = diesel::sql_types::Oid)]
    pub object_oid: u32,
    /// The role that held it, `None` for the `PUBLIC` pseudo-role.
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Text>)]
    pub grantee: Option<String>,
    /// The column the privilege reaches, `None` for the whole object.
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Text>)]
    pub column_name: Option<String>,
    /// The privilege, spelled as `PostgreSQL` names it.
    #[diesel(sql_type = diesel::sql_types::Text)]
    pub privilege_type: String,
    /// Whether the privilege was held `WITH GRANT OPTION`.
    #[diesel(sql_type = diesel::sql_types::Bool)]
    pub is_grantable: bool,
}

/// The query reading the installed privileges of the extension members in
/// `$catalog`, whose owner column is `$owner`, whose `acldefault` kind is
/// `$kind` and which `$filter` keeps, restricted to the OIDs `$1` lists unless
/// it is `NULL`.
///
/// `pg_init_privs` holds a row for an object, or for a column under its
/// `objsubid`, only once the install script granted or revoked on it. An object
/// without one started from `acldefault`, and a column without one from no
/// privilege. The rows of one object and grantee are adjacent.
macro_rules! installed_privileges {
    ($catalog:literal, $owner:literal, $kind:literal, $filter:literal) => {
        concat!(
            "SELECT object.oid AS object_oid, grantee.rolname::text AS grantee, \
             attribute.attname::text AS column_name, \
             entry.privilege_type AS privilege_type, \
             bool_or(entry.is_grantable) AS is_grantable \
             FROM pg_catalog.pg_depend AS dependency \
             JOIN pg_catalog.",
            $catalog,
            " AS object ON object.oid = dependency.objid \
             CROSS JOIN LATERAL ( \
                 SELECT 0 AS objsubid, coalesce( \
                     (SELECT initial.initprivs FROM pg_catalog.pg_init_privs AS initial \
                      WHERE initial.objoid = object.oid \
                        AND initial.classoid = dependency.classid \
                        AND initial.objsubid = 0 AND initial.privtype = 'e'), \
                     acldefault('",
            $kind,
            "', object.",
            $owner,
            ")) AS acl \
                 UNION ALL \
                 SELECT initial.objsubid, initial.initprivs \
                 FROM pg_catalog.pg_init_privs AS initial \
                 WHERE initial.objoid = object.oid \
                   AND initial.classoid = dependency.classid \
                   AND initial.objsubid > 0 AND initial.privtype = 'e' \
             ) AS installed \
             CROSS JOIN LATERAL aclexplode(installed.acl) AS entry \
             LEFT JOIN pg_catalog.pg_roles AS grantee ON grantee.oid = entry.grantee \
             LEFT JOIN pg_catalog.pg_attribute AS attribute \
                 ON attribute.attrelid = object.oid \
                 AND attribute.attnum = installed.objsubid \
                 AND NOT attribute.attisdropped \
             WHERE dependency.classid = 'pg_catalog.",
            $catalog,
            "'::regclass \
               AND dependency.refclassid = 'pg_catalog.pg_extension'::regclass \
               AND dependency.deptype = 'e' \
               AND ",
            $filter,
            " AND ($1 IS NULL OR object.oid = ANY($1)) \
               AND (entry.grantee = 0 OR grantee.oid IS NOT NULL) \
               AND (installed.objsubid = 0 OR attribute.attnum IS NOT NULL) \
             GROUP BY object.oid, entry.grantee, grantee.rolname, installed.objsubid, \
                      attribute.attname, entry.privilege_type \
             ORDER BY object.oid, entry.grantee, installed.objsubid, entry.privilege_type",
        )
    };
}

impl AclExtensionGrant {
    /// Loads the installed privileges of every table and view an extension
    /// owns, and of their columns.
    ///
    /// Raw SQL, since the DSL cannot place `aclexplode` in a `FROM`.
    ///
    /// # Errors
    ///
    /// Returns an error if the database query fails.
    pub fn load_relations(
        relations: Option<&[u32]>,
        conn: &mut PgConnection,
    ) -> Result<Vec<Self>, diesel::result::Error> {
        Self::load(
            installed_privileges!(
                "pg_class",
                "relowner",
                "r",
                "object.relkind IN ('r', 'p', 'v', 'm', 'f')"
            ),
            relations,
            conn,
        )
    }

    /// Loads the installed privileges of every function among `functions`, or
    /// of every function when `None`, an extension owns.
    ///
    /// # Errors
    ///
    /// Returns an error if the database query fails.
    pub fn load_functions(
        functions: Option<&[u32]>,
        conn: &mut PgConnection,
    ) -> Result<Vec<Self>, diesel::result::Error> {
        Self::load(
            installed_privileges!("pg_proc", "proowner", "f", "object.prokind <> 'p'"),
            functions,
            conn,
        )
    }

    /// Runs `query` restricted to `objects`.
    fn load(
        query: &'static str,
        objects: Option<&[u32]>,
        conn: &mut PgConnection,
    ) -> Result<Vec<Self>, diesel::result::Error> {
        use diesel::RunQueryDsl;

        cached_sql::<Untyped>(query)
            .bind::<Nullable<Array<Oid>>, _>(objects)
            .load::<Self>(conn)
    }
}
