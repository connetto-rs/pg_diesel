//! Submodule providing [`PgForeignKey`], the foreign key a database holds.

use crate::models::KeyColumnUsage;

/// A `key_column_usage` row paired with the relation and the columns it
/// references, and with the OID, the validity and the enforcement
/// `pg_constraint` records.
///
/// `ForeignKeyLike` asks for the referenced names without handing over a
/// database, and the row describes only the referencing side.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PgForeignKey {
    /// The OID of the constraint.
    oid: u32,
    /// The `information_schema.key_column_usage` row describing the key.
    model: KeyColumnUsage,
    /// The schema of the referenced relation.
    referenced_schema: String,
    /// The name of the referenced relation.
    referenced_name: String,
    /// The `attname` of each referenced column, in the order of `confkey`.
    referenced_attnames: Vec<String>,
    /// Whether the rows the table held when the key arrived have been
    /// checked against it.
    validated: bool,
    /// Whether rows are checked against the key at all.
    enforced: bool,
}

impl PgForeignKey {
    /// Pairs the `key_column_usage` row of the constraint `oid` with the
    /// relation and the columns it references, and with whether the key is validated and enforced.
    #[must_use]
    pub fn new(
        oid: u32,
        model: KeyColumnUsage,
        referenced_schema: String,
        referenced_name: String,
        referenced_attnames: Vec<String>,
        validated: bool,
        enforced: bool,
    ) -> Self {
        Self {
            oid,
            model,
            referenced_schema,
            referenced_name,
            referenced_attnames,
            validated,
            enforced,
        }
    }

    /// Returns the OID of the constraint, `pg_constraint.oid`.
    #[must_use]
    pub fn oid(&self) -> u32 {
        self.oid
    }

    /// Returns the `information_schema.key_column_usage` row.
    #[must_use]
    pub fn model(&self) -> &KeyColumnUsage {
        &self.model
    }

    /// Returns the schema of the referenced relation.
    #[must_use]
    pub fn referenced_schema(&self) -> &str {
        &self.referenced_schema
    }

    /// Returns the name of the referenced relation.
    #[must_use]
    pub fn referenced_name(&self) -> &str {
        &self.referenced_name
    }

    /// Returns the `attname` of each referenced column, in the order the key
    /// pairs them with its host columns.
    #[must_use]
    pub fn referenced_attnames(&self) -> &[String] {
        &self.referenced_attnames
    }

    /// Returns whether the rows the table held when the key arrived have
    /// been checked against it.
    #[must_use]
    pub fn is_validated(&self) -> bool {
        self.validated
    }

    /// Returns whether rows are checked against the key at all.
    #[must_use]
    pub fn is_enforced(&self) -> bool {
        self.enforced
    }
}
