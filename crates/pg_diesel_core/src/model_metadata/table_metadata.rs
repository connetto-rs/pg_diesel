//! Submodule providing the `TableMetadata` struct for a [`PgTable`] model.

use std::{collections::HashMap, sync::Arc};

use sql_traits::structs::ForeignTableSource;
use sqlparser::ast::Action;

use crate::{
    model_metadata::{
        ColumnMetadata, PgCheckConstraint, PgColumn, PgExtensionGrant, PgForeignKey, PgIndexEntry,
        PgPolicy, PgTable,
    },
    models::PgDescription,
};

/// The schema and name a table is recorded under, as the catalogs spell them.
pub type TableIdentity = (String, String);

/// What a table's `UPDATE` and `DELETE` write to the logical replication
/// stream to identify the old row, as `pg_class.relreplident` records it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplicaIdentitySetting {
    /// `d`, the columns of the primary key, and none without one.
    Default,
    /// `n`, no column.
    Nothing,
    /// `f`, every column.
    Full,
    /// `i`, the columns of the index whose `pg_index.indisreplident` is set,
    /// and none once that index is dropped.
    Index,
}

impl ReplicaIdentitySetting {
    /// Reads a `pg_class.relreplident` value, [`None`] for a letter
    /// `PostgreSQL` does not document.
    #[must_use]
    pub fn from_relreplident(letter: &str) -> Option<Self> {
        match letter {
            "d" => Some(Self::Default),
            "n" => Some(Self::Nothing),
            "f" => Some(Self::Full),
            "i" => Some(Self::Index),
            _ => None,
        }
    }
}

/// The `PostgreSQL` catalog facts `TableMetadata` records around its core
/// metadata, each loaded by a separate catalog read.
#[derive(Clone, Debug)]
pub struct TableMetadataDetails {
    /// The description of the table, if any.
    pub description: Option<PgDescription>,
    /// The comment on each constraint of the table, by constraint name.
    pub constraint_descriptions: HashMap<String, String>,
    /// The policies defined on the table.
    pub policies: Vec<Arc<PgPolicy>>,
    /// The tables this one inherits from through `INHERITS`.
    pub parents: Vec<TableIdentity>,
    /// The partitioned table this one is a partition of.
    pub partition_root: Option<TableIdentity>,
    /// The metadata of each column, by the name the column is recorded under.
    pub column_metadata: HashMap<String, ColumnMetadata>,
    /// The table-level privileges the owner's own entry holds.
    pub owner_privileges: Vec<Action>,
    /// The replica identity `pg_class.relreplident` records.
    pub replica_identity: ReplicaIdentitySetting,
}

#[derive(Clone, Debug, PartialEq)]
/// Rich metadata about a `PostgreSQL` table.
pub struct TableMetadata {
    /// The underlying table metadata.
    metadata: sql_traits::structs::TableMetadata<PgTable>,
    /// The description of the table, if any.
    description: Option<PgDescription>,
    /// The comment on each constraint of the table, by constraint name.
    constraint_descriptions: HashMap<String, String>,
    /// The policies defined on the table.
    policies: Vec<Arc<PgPolicy>>,
    /// The tables this one inherits from through `INHERITS`.
    parents: Vec<TableIdentity>,
    /// The partitioned table this one is a partition of.
    partition_root: Option<TableIdentity>,
    /// The metadata of each column, by the name the column is recorded under.
    column_metadata: HashMap<String, ColumnMetadata>,
    /// The table-level privileges the owner's own entry holds.
    owner_privileges: Vec<Action>,
    /// The replica identity `pg_class.relreplident` records.
    replica_identity: ReplicaIdentitySetting,
    /// The name of the extension the table is a member of.
    extension: Option<String>,
    /// The privileges each holder had once the extension was installed, empty
    /// for a table no extension owns.
    extension_grants: Vec<PgExtensionGrant>,
}

impl TableMetadata {
    /// Creates a new `TableMetadata` instance.
    #[must_use]
    pub fn new(
        metadata: sql_traits::structs::TableMetadata<PgTable>,
        details: TableMetadataDetails,
    ) -> Self {
        Self {
            metadata,
            description: details.description,
            constraint_descriptions: details.constraint_descriptions,
            policies: details.policies,
            parents: details.parents,
            partition_root: details.partition_root,
            column_metadata: details.column_metadata,
            owner_privileges: details.owner_privileges,
            replica_identity: details.replica_identity,
            extension: None,
            extension_grants: Vec::new(),
        }
    }

    /// Records the name of the extension the table is a member of, `None`
    /// when no extension owns it.
    #[must_use]
    pub fn with_extension(mut self, extension: Option<String>) -> Self {
        self.extension = extension;
        self
    }

    /// Returns the name of the extension the table is a member of, `None`
    /// when no extension owns it.
    #[must_use]
    pub fn extension(&self) -> Option<&str> {
        self.extension.as_deref()
    }

    /// Records the privileges each holder had once the extension owning the
    /// table was installed.
    #[must_use]
    pub fn with_extension_grants(mut self, extension_grants: Vec<PgExtensionGrant>) -> Self {
        self.extension_grants = extension_grants;
        self
    }

    /// Returns the privileges each holder had once the extension owning the
    /// table was installed, none for a table no extension owns.
    #[must_use]
    pub fn extension_grants(&self) -> &[PgExtensionGrant] {
        &self.extension_grants
    }

    /// Returns the metadata recorded for the column of the given name.
    #[must_use]
    pub fn column_metadata(&self, column_name: &str) -> Option<&ColumnMetadata> {
        self.column_metadata.get(column_name)
    }

    /// Returns an iterator over the references of columns of the table.
    pub fn columns(&self) -> impl Iterator<Item = &PgColumn> {
        self.metadata.columns()
    }

    /// Returns an iterator over the columns the table declares itself.
    pub fn local_columns(&self) -> impl Iterator<Item = &PgColumn> {
        self.metadata.local_columns()
    }

    /// Returns an iterator over the Arc of columns of the table.
    pub fn column_arcs(&self) -> impl Iterator<Item = &Arc<PgColumn>> {
        self.metadata.column_arcs()
    }

    /// Returns a slice of Arc of columns of the table.
    #[must_use]
    pub fn column_arc_slice(&self) -> &[Arc<PgColumn>] {
        self.metadata.column_arc_slice()
    }

    /// Returns an iterator over the check constraints of the table.
    pub fn check_constraints(&self) -> impl Iterator<Item = &PgCheckConstraint> {
        self.metadata.check_constraints()
    }

    /// Returns an iterator over the Arc of check constraints of the table.
    pub fn check_constraint_arcs(&self) -> impl Iterator<Item = &Arc<PgCheckConstraint>> {
        self.metadata.check_constraint_arcs()
    }

    /// Returns an iterator over the indices of the table.
    pub fn indices(&self) -> impl Iterator<Item = &PgIndexEntry> {
        self.metadata.indices()
    }

    /// Returns an iterator over the Arc of indices of the table.
    pub fn index_arcs(&self) -> impl Iterator<Item = &Arc<PgIndexEntry>> {
        self.metadata.index_arcs()
    }

    /// Returns an iterator over the unique indices of the table.
    pub fn unique_indices(&self) -> impl Iterator<Item = &PgIndexEntry> {
        self.metadata.unique_indices()
    }

    /// Returns an iterator over the Arc of unique indices of the table.
    pub fn unique_index_arcs(&self) -> impl Iterator<Item = &Arc<PgIndexEntry>> {
        self.metadata.unique_index_arcs()
    }

    /// Returns an iterator over the indices the exclusion constraints of the
    /// table build.
    pub fn exclusion_indices(&self) -> impl Iterator<Item = &PgIndexEntry> {
        self.metadata.exclusion_indices()
    }

    /// Returns an iterator over the Arc of the indices the exclusion
    /// constraints of the table build.
    pub fn exclusion_index_arcs(&self) -> impl Iterator<Item = &Arc<PgIndexEntry>> {
        self.metadata.exclusion_index_arcs()
    }

    /// Returns an iterator over the foreign keys of the table.
    pub fn foreign_keys(&self) -> impl Iterator<Item = &PgForeignKey> {
        self.metadata.foreign_keys()
    }

    /// Returns an iterator over the Arc of foreign keys of the table.
    pub fn foreign_key_arcs(&self) -> impl Iterator<Item = &Arc<PgForeignKey>> {
        self.metadata.foreign_key_arcs()
    }

    /// Returns an iterator over the columns composing the primary key of the
    /// table.
    pub fn primary_key_columns(&self) -> impl Iterator<Item = &PgColumn> {
        self.metadata.primary_key_columns()
    }

    /// Returns the description of the table, if any.
    #[must_use]
    pub fn description(&self) -> Option<&PgDescription> {
        self.description.as_ref()
    }

    /// Returns the comment on the constraint `name` of the table, if any.
    #[must_use]
    pub fn constraint_description(&self, name: &str) -> Option<&str> {
        self.constraint_descriptions.get(name).map(String::as_str)
    }

    /// Returns an iterator over the policies of the table.
    pub fn policies(&self) -> impl Iterator<Item = &Arc<PgPolicy>> {
        self.policies.iter()
    }

    /// Returns whether the table has row-level security enabled.
    #[must_use]
    pub fn row_security(&self) -> bool {
        self.metadata.rls_enabled()
    }

    /// Returns whether the table has row-level security forced.
    #[must_use]
    pub fn forced_row_security(&self) -> bool {
        self.metadata.rls_forced()
    }

    /// Returns the replica identity `pg_class.relreplident` records.
    #[must_use]
    pub fn replica_identity(&self) -> ReplicaIdentitySetting {
        self.replica_identity
    }

    /// Returns the role owning the table.
    #[must_use]
    pub fn owner(&self) -> Option<&str> {
        self.metadata.owner()
    }

    /// Returns the tables this one inherits from through `INHERITS`.
    pub fn parents(&self) -> impl Iterator<Item = &TableIdentity> {
        self.parents.iter()
    }

    /// Returns the partitioned table this one is a partition of.
    #[must_use]
    pub fn partition_root(&self) -> Option<&TableIdentity> {
        self.partition_root.as_ref()
    }

    /// Returns the table-level privileges the owner's own entry holds.
    #[must_use]
    pub fn owner_privileges(&self) -> &[Action] {
        &self.owner_privileges
    }

    /// Returns the server the table reads through, when it is a foreign
    /// table.
    #[must_use]
    pub fn foreign_source(&self) -> Option<&ForeignTableSource> {
        self.metadata.foreign_source()
    }
}
