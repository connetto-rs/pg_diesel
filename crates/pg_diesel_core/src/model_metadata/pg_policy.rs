//! Submodule providing [`PgPolicy`], the row security policy a database holds.

use std::sync::Arc;

use sqlparser::ast::{CreatePolicyCommand, CreatePolicyType};

use crate::model_metadata::PgTable;

/// A `pg_policy` row paired with the table its `polrelid` names.
///
/// `PolicyLike` asks for that table without handing over a database.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PgPolicy {
    /// The OID of the policy.
    pub(crate) oid: u32,
    /// The stored name of the policy.
    pub(crate) name: String,
    /// The command the policy applies to.
    pub(crate) command: CreatePolicyCommand,
    /// Whether the policy is permissive or restrictive.
    pub(crate) policy_type: CreatePolicyType,
    /// Whether the policy applies to `PUBLIC`.
    pub(crate) applies_to_public: bool,
    /// The table the policy is declared on.
    table: Arc<PgTable>,
}

impl PgPolicy {
    /// Decodes the `polcmd`, `polpermissive` and `polroles` of a `pg_policy`
    /// row into a policy on the table its `polrelid` names.
    pub(crate) fn new(
        oid: u32,
        name: String,
        polcmd: &str,
        permissive: bool,
        roles: &[u32],
        table: Arc<PgTable>,
    ) -> Self {
        let command = match polcmd {
            "r" => CreatePolicyCommand::Select,
            "a" => CreatePolicyCommand::Insert,
            "w" => CreatePolicyCommand::Update,
            "d" => CreatePolicyCommand::Delete,
            _ => CreatePolicyCommand::All,
        };
        let policy_type = if permissive {
            CreatePolicyType::Permissive
        } else {
            CreatePolicyType::Restrictive
        };
        Self {
            oid,
            name,
            command,
            policy_type,
            // `polroles` holds OID zero for `TO PUBLIC`, and for an absent
            // clause.
            applies_to_public: roles.contains(&0),
            table,
        }
    }

    /// Returns the OID of the policy.
    #[must_use]
    pub fn oid(&self) -> u32 {
        self.oid
    }

    /// Returns the table the policy is declared on.
    #[must_use]
    pub fn table(&self) -> &PgTable {
        &self.table
    }
}
