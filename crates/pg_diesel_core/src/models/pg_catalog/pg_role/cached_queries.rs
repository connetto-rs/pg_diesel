//! Cached queries for `PgRole`.

use diesel::{PgConnection, QueryDsl, RunQueryDsl, SelectableHelper};

use crate::models::PgRole;

/// Loads all roles from the `pg_roles` view.
///
/// # Errors
///
/// Returns a `diesel::result::Error` if the query fails.
pub fn load_all(conn: &mut PgConnection) -> Result<Vec<PgRole>, diesel::result::Error> {
    use crate::schema::pg_catalog::pg_roles::pg_roles;

    pg_roles::table.select(PgRole::as_select()).load(conn)
}

/// Returns one `(member, role)` OID pair per membership, in the order
/// `pg_auth_members` holds them.
///
/// # Errors
///
/// Returns a `diesel::result::Error` if the query fails.
pub(crate) fn memberships(
    conn: &mut PgConnection,
) -> Result<Vec<(u32, u32)>, diesel::result::Error> {
    use crate::shared::schema::pg_catalog::pg_auth_members;

    pg_auth_members::table
        .select((pg_auth_members::member, pg_auth_members::roleid))
        .load::<(u32, u32)>(conn)
}
