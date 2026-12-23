//! Submodule providing [`PgExtensionGrant`], the privileges one holder had on
//! an extension's object once the extension was installed.

use std::{borrow::Cow, collections::HashMap};

use sql_traits::structs::{ExtensionGrant, PrivilegeHolder};
use sqlparser::ast::{Action, Ident};

use crate::{
    database::{AclExtensionGrant, PgDatabaseBuildError},
    impls::string_to_action,
};

/// The privileges one holder had on an extension's relation or function once
/// the extension was installed.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PgExtensionGrant {
    /// The role that held them, `None` for the `PUBLIC` pseudo-role.
    holder: Option<String>,
    /// The privileges held, one on a column naming it.
    privileges: Vec<Action>,
    /// The privileges held `WITH GRANT OPTION`.
    grantable: Vec<Action>,
}

/// Returns the action `row` names, on its column when it reaches one.
fn installed_action(row: &AclExtensionGrant) -> Result<Action, PgDatabaseBuildError> {
    let mut action = match row.privilege_type.as_str() {
        "EXECUTE" => Some(Action::Execute { obj_type: None }),
        privilege => string_to_action(privilege),
    }
    .ok_or_else(|| PgDatabaseBuildError::UnrepresentablePrivilege {
        object: format!("the extension object with OID {}", row.object_oid),
        privilege: row.privilege_type.clone(),
    })?;
    if let Some(column) = &row.column_name
        && let Action::Select { columns }
        | Action::Insert { columns }
        | Action::Update { columns }
        | Action::References { columns } = &mut action
    {
        *columns = Some(vec![Ident::with_quote('"', column)]);
    }
    Ok(action)
}

impl PgExtensionGrant {
    /// Groups `rows`, in which those of one object and holder are adjacent,
    /// into the grants of each object, by its OID.
    ///
    /// # Errors
    ///
    /// Returns [`PgDatabaseBuildError::UnrepresentablePrivilege`] for a
    /// privilege the AST has no action for.
    pub(crate) fn by_object(
        rows: Vec<AclExtensionGrant>,
    ) -> Result<HashMap<u32, Vec<Self>>, PgDatabaseBuildError> {
        let mut grants: HashMap<u32, Vec<Self>> = HashMap::new();
        for row in rows {
            let action = installed_action(&row)?;
            let grantable = row.is_grantable.then(|| action.clone());
            let object = grants.entry(row.object_oid).or_default();
            match object.last_mut() {
                Some(grant) if grant.holder == row.grantee => {
                    grant.privileges.push(action);
                    grant.grantable.extend(grantable);
                }
                _ => object.push(Self {
                    holder: row.grantee,
                    privileges: vec![action],
                    grantable: grantable.into_iter().collect(),
                }),
            }
        }
        Ok(grants)
    }

    /// Returns the grant as `sql-traits` reads it.
    pub(crate) fn as_extension_grant(&self) -> ExtensionGrant<'_> {
        ExtensionGrant::new(
            self.holder
                .as_deref()
                .map_or(PrivilegeHolder::Public, |role| {
                    PrivilegeHolder::Role(Cow::Borrowed(role))
                }),
            self.privileges.clone(),
            self.grantable.clone(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_privilege_the_ast_has_no_action_for_is_refused() {
        let refused = PgExtensionGrant::by_object(vec![AclExtensionGrant {
            object_oid: 7,
            grantee: None,
            column_name: None,
            privilege_type: "SOMETP".to_owned(),
            is_grantable: false,
        }]);
        assert_eq!(
            refused.expect_err("no action spells it").to_string(),
            "The privilege SOMETP on the extension object with OID 7 has no sqlparser action"
        );
    }
}
