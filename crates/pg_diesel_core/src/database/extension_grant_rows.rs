//! The privileges extensions installed their functions with, which one read
//! hands to the next.

use std::collections::HashSet;

use diesel::{PgConnection, RunQueryDsl, sql_types::Text};

use super::{AclExtensionGrant, builtin_rows::BuiltinRows};
use crate::{
    cached_sql::cached_sql,
    models::{PgProc, PgRole},
};

/// Everything [`AclExtensionGrant::load_functions`] reads, as one server's
/// database held it at one time.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct FunctionExtensionGrantSources {
    /// What tells the server and the database from others.
    builtin: String,
    /// The OID and the owner of each function an extension owns, whose
    /// privileges start from its owner's.
    functions: Vec<(u32, u32)>,
    /// The OID and the name of each role, sorted.
    roles: Vec<(u32, String)>,
    /// The version of each `pg_init_privs` row.
    initial_privileges: String,
}

impl FunctionExtensionGrantSources {
    /// Reads the version of the `pg_init_privs` rows beside what the rows
    /// already read tell, `memberships` pairing each function an extension
    /// owns with its name.
    ///
    /// # Errors
    ///
    /// Returns a `diesel::result::Error` if the query fails.
    pub(super) fn read(
        builtin: &BuiltinRows,
        functions: &[PgProc],
        memberships: &[(u32, String)],
        roles: &[PgRole],
        connection: &mut PgConnection,
    ) -> Result<Self, diesel::result::Error> {
        let members: HashSet<u32> = memberships.iter().map(|(function, _)| *function).collect();
        let mut roles: Vec<(u32, String)> = roles
            .iter()
            .filter_map(|role| Some((role.oid?, role.name().to_owned())))
            .collect();
        roles.sort_unstable();
        Ok(Self {
            builtin: builtin.fingerprint.clone(),
            functions: functions
                .iter()
                .filter(|function| members.contains(&function.oid))
                .map(|function| (function.oid, function.proowner))
                .collect(),
            roles,
            initial_privileges: diesel::select(cached_sql::<Text>(
                "(SELECT concat_ws(':', count(*), \
                 sum(hashtidextended(ctid, xmin::text::bigint))) \
                 FROM pg_catalog.pg_init_privs)",
            ))
            .get_result(connection)?,
        })
    }
}

/// The privileges extensions installed their functions with.
#[derive(Debug)]
pub(super) struct FunctionExtensionGrants {
    /// What the privileges were read from.
    sources: FunctionExtensionGrantSources,
    /// The privileges.
    grants: Vec<AclExtensionGrant>,
}

impl FunctionExtensionGrants {
    /// Returns the privileges `held` keeps when they come from `sources`,
    /// and reads them into it otherwise.
    ///
    /// `sources` is read ahead of the privileges, so a change made between
    /// the two makes the next read differ from it.
    ///
    /// # Errors
    ///
    /// Returns a `diesel::result::Error` if a query fails.
    pub(super) fn refresh(
        held: &mut Option<Self>,
        sources: FunctionExtensionGrantSources,
        connection: &mut PgConnection,
    ) -> Result<Vec<AclExtensionGrant>, diesel::result::Error> {
        let grants = match held.take() {
            Some(held) if held.sources == sources => held.grants,
            _ => AclExtensionGrant::load_functions(None, connection)?,
        };
        Ok(held.insert(Self { sources, grants }).grants.clone())
    }
}
