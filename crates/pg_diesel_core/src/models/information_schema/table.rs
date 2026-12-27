//! Table model and related cached queries.

use std::{collections::HashMap, fmt::Display, sync::Arc};

use diesel::{PgConnection, Queryable, QueryableByName, Selectable};
use sql_traits::{structs::ForeignTableSource, traits::IdentityGeneration};
use sqlparser::{
    ast::{Action, Expr, GeneratedExpressionMode},
    parser::ParserError,
};

use crate::{
    database::{CatalogCache, KeyColumnUsageMetadata, ParsedTexts, PgSharedObjects, ServerVersion},
    impls::string_to_action,
    model_metadata::{
        CheckDefinitionError, ColumnExpression, ColumnMetadata, IndexDefinitionError,
        PgCheckConstraint, PgColumn, PgDataType, PgForeignKey, PgIndexEntry, PgPolicy, PgTable,
        ReplicaIdentitySetting, TableMetadata, TableMetadataDetails, parse_printed_expression,
        storage_option_entries,
    },
};

mod cached_queries;
pub(crate) use cached_queries::*;

/// The table-level privileges the owner's own `pg_class.relacl` entry holds
/// on a server of `version`, every one of them while `PostgreSQL` left the
/// ACL itself implicit.
fn owner_privileges(
    version: ServerVersion,
    acl_is_null: bool,
    owner: u32,
    entries: &[TableAclEntry],
) -> Vec<Action> {
    version
        .table_privileges()
        .iter()
        .filter(|privilege| {
            acl_is_null
                || entries.iter().any(|entry| {
                    entry.grantee == owner && entry.privilege_type.eq_ignore_ascii_case(privilege)
                })
        })
        .filter_map(|privilege| string_to_action(privilege))
        .collect()
}

#[derive(
    Queryable, QueryableByName, PartialEq, Eq, PartialOrd, Ord, Selectable, Debug, Clone, Hash,
)]
#[diesel(table_name = crate::schema::information_schema::tables::tables)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
/// Struct defining the `information_schema.tables` table.
pub struct Table {
    /// The catalog name of the table.
    pub table_catalog: String,
    /// The schema name of the table.
    pub table_schema: String,
    /// The name of the table.
    pub table_name: String,
    /// The type of the table, e.g. `BASE TABLE` or `VIEW`.
    pub table_type: String,
    /// The name of the table that the current table is a temporary table for.
    pub self_referencing_column_name: Option<String>,
    /// The name of the column that is a foreign key to the current table.
    pub reference_generation: Option<String>,
    /// The user-defined type catalog.
    pub user_defined_type_catalog: Option<String>,
    /// The user-defined type schema.
    pub user_defined_type_schema: Option<String>,
    /// The user-defined type name.
    pub user_defined_type_name: Option<String>,
    /// The user-defined type name that the current table is a temporary table
    /// for.
    pub is_insertable_into: String,
    /// Whether the table is typed.
    pub is_typed: String,
    /// Whether the table is updatable.
    pub commit_action: Option<String>,
}

impl Display for Table {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "`{}.{}`", self.table_schema, self.table_name)
    }
}

/// Why the metadata of a table could not be read.
#[derive(Debug, thiserror::Error)]
pub enum TableMetadataError {
    /// The catalog rows loaded for the table hold no `pg_class` row for it.
    #[error(transparent)]
    Query(#[from] diesel::result::Error),
    /// The type of a column reaches an array element or a domain base the
    /// catalog cache does not hold.
    #[error(
        "the type of column {column} of table {schema}.{table} reaches a type the catalog does not hold"
    )]
    UnresolvedColumnType {
        /// The schema of the table.
        schema: String,
        /// The name of the table.
        table: String,
        /// The name of the column.
        column: String,
    },
    /// The default or generation expression `pg_get_expr` prints for a
    /// column does not parse.
    #[error(
        "the expression `{expression}` of column {column} of table {schema}.{table} does not parse: {source}"
    )]
    UnparsableColumnExpression {
        /// The schema of the table.
        schema: String,
        /// The name of the table.
        table: String,
        /// The name of the column.
        column: String,
        /// The expression as `PostgreSQL` printed it.
        expression: String,
        /// Why the parser rejected it, boxed to keep the error small.
        source: Box<ParserError>,
    },
    /// A `pg_index` row of one of the table's indexes does not read as an
    /// index.
    #[error(transparent)]
    IndexDefinition(#[from] IndexDefinitionError),
    /// A check constraint of the table does not read as one.
    #[error(transparent)]
    CheckDefinition(#[from] CheckDefinitionError),
    /// `pg_class.relreplident` records a replica identity `PostgreSQL` does
    /// not document.
    #[error("table {schema}.{table} records the undocumented replica identity `{letter}`")]
    UnknownReplicaIdentity {
        /// The schema of the table.
        schema: String,
        /// The name of the table.
        table: String,
        /// The `pg_class.relreplident` value.
        letter: String,
    },
    /// `pg_attribute.attgenerated` records a generated column storage
    /// `PostgreSQL` does not document.
    #[error(
        "column {column} of table {schema}.{table} records the undocumented generated column storage `{letter}`"
    )]
    UnknownGenerationStorage {
        /// The schema of the table.
        schema: String,
        /// The name of the table.
        table: String,
        /// The name of the column.
        column: String,
        /// The `pg_attribute.attgenerated` value.
        letter: String,
    },
    /// `pg_attribute.attidentity` records an identity column mode
    /// `PostgreSQL` does not document.
    #[error(
        "column {column} of table {schema}.{table} records the undocumented identity column mode `{letter}`"
    )]
    UnknownIdentityGeneration {
        /// The schema of the table.
        schema: String,
        /// The name of the table.
        table: String,
        /// The name of the column.
        column: String,
        /// The `pg_attribute.attidentity` value.
        letter: String,
    },
}

impl Table {
    /// Reads the expression `attribute` records, as the default of the
    /// column or, when `generation` holds its storage, as its generation
    /// expression, parsing it unless `expressions` holds it.
    ///
    /// # Errors
    ///
    /// Returns [`TableMetadataError::UnparsableColumnExpression`] when the
    /// expression does not parse.
    fn column_expression(
        &self,
        attribute: &AttributeFacts,
        generation: Option<GeneratedExpressionMode>,
        expressions: &mut ParsedTexts<String, Expr>,
    ) -> Result<Option<ColumnExpression>, TableMetadataError> {
        let Some(printed) = &attribute.expression else {
            return Ok(None);
        };
        let expression = expressions
            .parsed(printed.clone(), |printed| parse_printed_expression(printed))
            .map_err(
                |(expression, source)| TableMetadataError::UnparsableColumnExpression {
                    schema: self.table_schema.clone(),
                    table: self.table_name.clone(),
                    column: attribute.name.clone(),
                    expression,
                    source: Box::new(source),
                },
            )?;
        Ok(Some(match generation {
            Some(storage) => ColumnExpression::Generated(expression, storage),
            None => ColumnExpression::Default(expression),
        }))
    }

    /// Reads `letter`, the `pg_attribute.attidentity` the column named
    /// `column` records, `a` for `ALWAYS`, `d` for `BY DEFAULT`, and empty
    /// for a column that is not an identity, which answers [`None`].
    ///
    /// # Errors
    ///
    /// Returns [`TableMetadataError::UnknownIdentityGeneration`] when
    /// `letter` is not one `PostgreSQL` documents.
    fn identity_generation(
        &self,
        column: &str,
        letter: &str,
    ) -> Result<Option<IdentityGeneration>, TableMetadataError> {
        match letter {
            "" => Ok(None),
            "a" => Ok(Some(IdentityGeneration::Always)),
            "d" => Ok(Some(IdentityGeneration::ByDefault)),
            _ => Err(TableMetadataError::UnknownIdentityGeneration {
                schema: self.table_schema.clone(),
                table: self.table_name.clone(),
                column: column.to_owned(),
                letter: letter.to_owned(),
            }),
        }
    }

    /// Reads `letter`, the `pg_class.relreplident` the table records.
    ///
    /// # Errors
    ///
    /// Returns [`TableMetadataError::UnknownReplicaIdentity`] when `letter`
    /// is not one `PostgreSQL` documents.
    fn replica_identity(
        &self,
        letter: String,
    ) -> Result<ReplicaIdentitySetting, TableMetadataError> {
        ReplicaIdentitySetting::from_relreplident(&letter).ok_or_else(|| {
            TableMetadataError::UnknownReplicaIdentity {
                schema: self.table_schema.clone(),
                table: self.table_name.clone(),
                letter,
            }
        })
    }

    /// Reads `letter`, the `pg_attribute.attgenerated` the column named
    /// `column` records: `s` for `STORED`, `v` for `VIRTUAL`, and empty for
    /// a column that is not generated, which answers [`None`].
    ///
    /// # Errors
    ///
    /// Returns [`TableMetadataError::UnknownGenerationStorage`] when `letter`
    /// is not one `PostgreSQL` documents.
    fn generation_storage(
        &self,
        column: &str,
        letter: &str,
    ) -> Result<Option<GeneratedExpressionMode>, TableMetadataError> {
        match letter {
            "" => Ok(None),
            "s" => Ok(Some(GeneratedExpressionMode::Stored)),
            "v" => Ok(Some(GeneratedExpressionMode::Virtual)),
            _ => Err(TableMetadataError::UnknownGenerationStorage {
                schema: self.table_schema.clone(),
                table: self.table_name.clone(),
                column: column.to_owned(),
                letter: letter.to_owned(),
            }),
        }
    }

    /// Returns the metadata of the table `table` wraps, read from `rows`
    /// loaded from a server of `version`, taking the table's rows out of
    /// them.
    ///
    /// # Errors
    ///
    /// Returns a [`TableMetadataError`] when `rows` holds no facts for the
    /// table, a column's type reaches a type the catalog cache does not hold, a
    /// column's default or generation expression or an index's predicate
    /// does not parse, or the table records an undocumented replica
    /// identity or a column an undocumented generated column storage.
    #[allow(clippy::too_many_lines)]
    pub(crate) fn metadata(
        &self,
        table: &Arc<PgTable>,
        rows: &mut TableRows,
        version: ServerVersion,
        denylist_types: &[String],
        cache: &CatalogCache,
        shared: &mut PgSharedObjects,
    ) -> Result<LoadedTable, TableMetadataError> {
        let oid = rows.oid(self).ok_or(diesel::result::Error::NotFound)?;
        let facts = rows
            .facts
            .remove(&oid)
            .ok_or(diesel::result::Error::NotFound)?;
        let attributes = rows.attributes.remove(&oid).unwrap_or_default();
        let descriptions = rows.descriptions.remove(&oid).unwrap_or_default();
        let constraint_descriptions = rows
            .constraint_descriptions
            .remove(&oid)
            .unwrap_or_default();
        let serial_numbers = rows.serial_attributes.remove(&oid).unwrap_or_default();
        let not_null_names = rows
            .not_null_constraint_names
            .remove(&oid)
            .unwrap_or_default();

        let mut sql_metadata = sql_traits::structs::TableMetadata::default();
        let mut column_metadata = HashMap::new();
        for attribute in attributes.iter().filter(|attribute| attribute.readable) {
            let Some(pg_type) = cache.pg_type(attribute.type_oid) else {
                continue;
            };
            if denylist_types.contains(&pg_type.typname) {
                continue;
            }
            let description = descriptions
                .iter()
                .find(|description| description.objsubid == i32::from(attribute.number))
                .cloned();
            let collation = attribute
                .collation_schema
                .as_deref()
                .zip(attribute.collation_name.as_deref())
                .and_then(|(schema, name)| cache.collation_is_deterministic(schema, name));
            let serial = serial_numbers.contains(&i32::from(attribute.number))
                && PgDataType::is_serial_integer(&pg_type.typname);
            let data_type =
                PgDataType::from_type(pg_type, attribute.typmod, cache, attribute.ndims)
                    .ok_or_else(|| TableMetadataError::UnresolvedColumnType {
                        schema: self.table_schema.clone(),
                        table: self.table_name.clone(),
                        column: attribute.name.clone(),
                    })?;
            let not_null = not_null_names
                .iter()
                .find(|(number, _)| *number == i32::from(attribute.number))
                .map(|(_, name)| name.clone());
            let generation = self.generation_storage(&attribute.name, &attribute.generation)?;
            let expression =
                self.column_expression(attribute, generation, &mut shared.expressions)?;
            let identity = self.identity_generation(&attribute.name, &attribute.identity)?;
            column_metadata.insert(
                attribute.name.clone(),
                ColumnMetadata::new(Arc::clone(table), description, collation),
            );
            sql_metadata.add_column(shared.share(
                (oid, attribute.number),
                PgColumn::new(
                    self, attribute, data_type, not_null, serial, identity, expression,
                ),
            ));
        }
        for check_constraint in PgCheckConstraint::from_rows(
            table,
            rows.check_constraints.remove(&oid).unwrap_or_default(),
            &mut shared.expressions,
        )? {
            sql_metadata.add_check_constraint(shared.share_value(check_constraint));
        }
        let mut foreign_key_constraints = rows
            .foreign_key_constraints
            .remove(&oid)
            .unwrap_or_default();
        let mut foreign_keys = Vec::new();
        for KeyUsage {
            usage,
            host_columns,
        } in rows.key_usages.remove(&oid).unwrap_or_default()
        {
            // A key with no foreign key row is the table's primary or a
            // unique key.
            let Some(constraint) = foreign_key_constraints.remove(&usage.constraint_name) else {
                continue;
            };
            let foreign_key = shared.share_value(PgForeignKey::new(
                constraint.oid,
                usage,
                constraint.referenced_schema,
                constraint.referenced_name,
                constraint.referenced_attnames,
                constraint.validated,
                constraint.enforced,
            ));
            sql_metadata.add_foreign_key(Arc::clone(&foreign_key));
            foreign_keys.push((
                foreign_key,
                KeyColumnUsageMetadata::new(
                    Arc::clone(table),
                    host_columns,
                    constraint.referential_constraint,
                    constraint.deferral,
                ),
            ));
        }
        for row in rows.indices.remove(&oid).unwrap_or_default() {
            if row.constraint_backed {
                let constraint = rows.index_constraints.remove(&row.index.indexrelid);
                let exclusion = row.index.indisexclusion;
                let index = PgIndexEntry::from_catalog(
                    row,
                    self.table_schema.clone(),
                    self.table_name.clone(),
                    &attributes,
                    constraint,
                    shared,
                )?;
                let index = shared.share(index.oid(), index);
                if exclusion {
                    sql_metadata.add_exclusion_index(index);
                } else {
                    sql_metadata.add_unique_index(index);
                }
            } else {
                let index = PgIndexEntry::from_catalog(
                    row,
                    self.table_schema.clone(),
                    self.table_name.clone(),
                    &attributes,
                    None,
                    shared,
                )?;
                sql_metadata.add_index(shared.share(index.oid(), index));
            }
        }
        let mut primary_key_columns = Vec::new();
        for pk_column in rows.primary_key_columns.remove(&oid).unwrap_or_default() {
            primary_key_columns.extend(
                sql_metadata
                    .column_arcs()
                    .filter(|col: &&Arc<PgColumn>| col.as_ref().column_name() == pk_column)
                    .cloned(),
            );
        }
        sql_metadata.set_primary_key(primary_key_columns);

        let mut policies = Vec::new();
        let mut policy_definitions = Vec::new();
        for row in rows.policies.remove(&oid).unwrap_or_default() {
            // `PUBLIC`, OID zero, names no role.
            let roles = row
                .roles
                .iter()
                .filter_map(|oid| cache.role(*oid))
                .map(ToOwned::to_owned)
                .collect();
            let policy = shared.share(
                row.oid,
                PgPolicy::new(
                    row.oid,
                    row.name,
                    &row.command,
                    row.permissive,
                    &row.roles,
                    Arc::clone(table),
                ),
            );
            policies.push(Arc::clone(&policy));
            policy_definitions.push((
                policy,
                PolicyDefinition {
                    using: row.using,
                    check: row.check,
                    roles,
                },
            ));
        }

        sql_metadata.set_rls_enabled(facts.row_security);
        sql_metadata.set_rls_forced(facts.forced_row_security);
        sql_metadata.set_owner(cache.role(facts.owner).map(ToOwned::to_owned));
        if let Some(server_name) = &facts.server_name {
            // Catalog option names are stored unquoted and folded.
            let server_options = storage_option_entries(&facts.server_options);
            sql_metadata.set_foreign_source(Some(ForeignTableSource::new(
                server_name.as_str(),
                false,
                server_options
                    .iter()
                    .map(|(key, value)| (key.as_str(), false, value.as_str())),
            )));
        }
        sql_metadata.set_inherited_column_names(
            attributes
                .iter()
                .filter(|attribute| attribute.inherited)
                .map(|attribute| attribute.name.clone())
                .collect(),
        );

        let ancestors = rows.parents.remove(&oid).unwrap_or_default();
        let (parents, partition_root) = if facts.is_partition {
            (Vec::new(), ancestors.into_iter().next())
        } else {
            (ancestors, None)
        };

        let acl_entries = rows.acl_entries.remove(&oid).unwrap_or_default();

        let replica_identity = self.replica_identity(facts.replica_identity)?;

        Ok(LoadedTable {
            metadata: TableMetadata::new(
                sql_metadata,
                TableMetadataDetails {
                    description: descriptions
                        .into_iter()
                        .find(|description| description.objsubid == 0),
                    constraint_descriptions,
                    policies,
                    parents,
                    partition_root,
                    column_metadata,
                    owner_privileges: owner_privileges(
                        version,
                        facts.acl_is_null,
                        facts.owner,
                        &acl_entries,
                    ),
                    replica_identity,
                },
            ),
            foreign_keys,
            policies: policy_definitions,
        })
    }

    /// Returns all tables in the database.
    ///
    /// # Errors
    ///
    /// * If the tables cannot be loaded from the database.
    pub fn load_all(
        conn: &mut PgConnection,
        table_catalog: &str,
        table_schema: &str,
    ) -> Result<Vec<Self>, diesel::result::Error> {
        Self::load_filtered(conn, table_catalog, &[table_schema], None)
    }

    /// Loads the tables of `table_schemas`, ordered by schema and name,
    /// optionally restricted to the names `table_names`.
    pub(crate) fn load_filtered(
        conn: &mut PgConnection,
        table_catalog: &str,
        table_schemas: &[&str],
        table_names: Option<&[&str]>,
    ) -> Result<Vec<Self>, diesel::result::Error> {
        load_all_tables(table_catalog, table_schemas, table_names, conn)
    }
}

/// A table's metadata, with the metadata of each of its foreign keys and the
/// definition of each of its policies.
pub(crate) struct LoadedTable {
    /// The table's metadata.
    pub(crate) metadata: TableMetadata,
    /// Each foreign key of the table with its metadata.
    pub(crate) foreign_keys: Vec<(Arc<PgForeignKey>, KeyColumnUsageMetadata)>,
    /// Each policy of the table with its definition.
    pub(crate) policies: Vec<(Arc<PgPolicy>, PolicyDefinition)>,
}

/// The expressions and roles of a policy, as the catalogs print them.
pub(crate) struct PolicyDefinition {
    /// The `USING` expression, as SQL.
    pub(crate) using: Option<String>,
    /// The `WITH CHECK` expression, as SQL.
    pub(crate) check: Option<String>,
    /// The name of each role the policy applies to.
    pub(crate) roles: Vec<String>,
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use sql_traits::traits::IdentityGeneration;
    use sqlparser::ast::GeneratedExpressionMode;

    use super::{AttributeFacts, ParsedTexts, Table, TableMetadataError};
    use crate::model_metadata::{
        ColumnExpression, ReplicaIdentitySetting, parse_printed_expression,
    };

    /// Returns the `information_schema.tables` row of `app.events`.
    fn events() -> Table {
        Table {
            table_catalog: "catalog".to_owned(),
            table_schema: "app".to_owned(),
            table_name: "events".to_owned(),
            table_type: "BASE TABLE".to_owned(),
            self_referencing_column_name: None,
            reference_generation: None,
            user_defined_type_catalog: None,
            user_defined_type_schema: None,
            user_defined_type_name: None,
            is_insertable_into: "YES".to_owned(),
            is_typed: "NO".to_owned(),
            commit_action: None,
        }
    }

    /// Returns the `pg_attribute` facts of the `integer` column `total`
    /// whose `pg_attrdef` expression prints as `expression`.
    fn total(expression: &str) -> AttributeFacts {
        AttributeFacts {
            name: "total".to_owned(),
            number: 2,
            type_oid: 23,
            typmod: -1,
            ndims: 0,
            fdw_options: None,
            inherited: false,
            generation: String::new(),
            expression: Some(expression.to_owned()),
            not_null: false,
            collation_schema: None,
            collation_name: None,
            identity: String::new(),
            readable: true,
        }
    }

    #[test]
    fn a_column_expression_reads_as_the_generation_expression_only_when_the_column_is_generated() {
        let table = events();
        let attribute = total("(price * 2)");
        let expression =
            Arc::new(parse_printed_expression("(price * 2)").expect("the expression parses"));
        assert_eq!(
            table
                .column_expression(&attribute, None, &mut ParsedTexts::default())
                .expect("the expression parses"),
            Some(ColumnExpression::Default(Arc::clone(&expression)))
        );
        assert_eq!(
            table
                .column_expression(
                    &attribute,
                    Some(GeneratedExpressionMode::Stored),
                    &mut ParsedTexts::default(),
                )
                .expect("the expression parses"),
            Some(ColumnExpression::Generated(
                expression,
                GeneratedExpressionMode::Stored
            ))
        );
    }

    #[test]
    fn an_unparsable_column_expression_fails_the_load_naming_the_column() {
        let error = events()
            .column_expression(&total("(price *"), None, &mut ParsedTexts::default())
            .expect_err("the expression is cut short");
        assert!(matches!(
            &error,
            TableMetadataError::UnparsableColumnExpression { schema, table, column, expression, .. }
                if schema == "app" && table == "events" && column == "total" && expression == "(price *"
        ));
        assert!(error.to_string().starts_with(
            "the expression `(price *` of column total of table app.events does not parse: "
        ));
    }

    #[test]
    fn every_documented_identity_letter_reads() {
        let table = events();
        for (letter, identity) in [
            ("", None),
            ("a", Some(IdentityGeneration::Always)),
            ("d", Some(IdentityGeneration::ByDefault)),
        ] {
            assert_eq!(
                table
                    .identity_generation("total", letter)
                    .expect("PostgreSQL documents the letter"),
                identity
            );
        }
    }

    #[test]
    fn an_undocumented_identity_letter_fails_the_load_naming_the_column() {
        let error = events()
            .identity_generation("total", "x")
            .expect_err("PostgreSQL documents no `x` identity column mode");
        assert!(matches!(
            &error,
            TableMetadataError::UnknownIdentityGeneration { schema, table, column, letter }
                if schema == "app" && table == "events" && column == "total" && letter == "x"
        ));
        assert_eq!(
            error.to_string(),
            "column total of table app.events records the undocumented identity column mode `x`"
        );
    }

    #[test]
    fn every_documented_replica_identity_letter_reads() {
        let table = events();
        for (letter, setting) in [
            ("d", ReplicaIdentitySetting::Default),
            ("n", ReplicaIdentitySetting::Nothing),
            ("f", ReplicaIdentitySetting::Full),
            ("i", ReplicaIdentitySetting::Index),
        ] {
            assert_eq!(
                table
                    .replica_identity(letter.to_owned())
                    .expect("PostgreSQL documents the letter"),
                setting
            );
        }
    }

    #[test]
    fn an_undocumented_replica_identity_letter_fails_the_load_naming_the_table() {
        let error = events()
            .replica_identity("x".to_owned())
            .expect_err("PostgreSQL documents no `x` replica identity");
        assert!(matches!(
            &error,
            TableMetadataError::UnknownReplicaIdentity { schema, table, letter }
                if schema == "app" && table == "events" && letter == "x"
        ));
        assert_eq!(
            error.to_string(),
            "table app.events records the undocumented replica identity `x`"
        );
    }

    #[test]
    fn every_documented_generated_column_storage_letter_reads() {
        let table = events();
        for (letter, storage) in [
            ("", None),
            ("s", Some(GeneratedExpressionMode::Stored)),
            ("v", Some(GeneratedExpressionMode::Virtual)),
        ] {
            assert_eq!(
                table
                    .generation_storage("total", letter)
                    .expect("PostgreSQL documents the letter"),
                storage
            );
        }
    }

    #[test]
    fn an_undocumented_generated_column_storage_letter_fails_the_load_naming_the_column() {
        let error = events()
            .generation_storage("total", "x")
            .expect_err("PostgreSQL documents no `x` generated column storage");
        assert!(matches!(
            &error,
            TableMetadataError::UnknownGenerationStorage { schema, table, column, letter }
                if schema == "app" && table == "events" && column == "total" && letter == "x"
        ));
        assert_eq!(
            error.to_string(),
            "column total of table app.events records the undocumented generated column storage `x`"
        );
    }
}
