//! Schemas for the relation names a definition printed under an empty
//! `search_path` leaves bare.

use core::ops::ControlFlow;
use std::sync::Arc;

use sqlparser::ast::{
    Delete, FromTable, Ident, Insert, ObjectName, ObjectNamePart, Query, Statement, TableFactor,
    TableObject, TableWithJoins, Update, VisitMut, VisitorMut,
};

use super::printed_identifier::printed_identifier;

/// A definition the server printed under an empty `search_path`, beside what
/// [`qualify_sources`] names its relations from.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct PrintedDefinition {
    /// The text of the definition.
    pub(crate) text: String,
    /// Each relation the definition names that the path makes visible, beside
    /// its schema.
    pub(crate) sources: Vec<(String, Ident)>,
    /// The name of the session's temporary schema.
    pub(crate) temporary_schema: Option<Arc<str>>,
}

impl PrintedDefinition {
    /// Names the schema of each relation `node`, parsed from the text, reads
    /// or writes, as [`qualify_sources`] does.
    pub(crate) fn qualify<T: VisitMut + ?Sized>(&self, node: &mut T) {
        qualify_sources(node, &self.sources, self.temporary_schema.as_deref());
    }
}

/// Pairs each of `names`, the relations a definition names that the path it
/// was printed under makes visible, with its schema in `schemas`, each
/// spelt as `quote_ident` prints it.
pub(crate) fn visible_sources(names: Vec<String>, schemas: &[String]) -> Vec<(String, Ident)> {
    names
        .into_iter()
        .zip(schemas.iter().map(String::as_str).map(printed_identifier))
        .collect()
}

/// Names each relation `node` reads or writes with its schema, spelt as
/// every other read of the catalog spells it.
///
/// A definition printed under an empty path writes the schema of a relation
/// unless the relation is visible in `sources` and, where the definition
/// reads it, no `WITH` in scope binds its name. The relation a statement
/// writes is never a `WITH`. Servers before `PostgreSQL` 15 print the
/// reading session's temporary schema as `temporary_schema` where
/// `pg_temp` qualifies a relation.
fn qualify_sources<T: VisitMut + ?Sized>(
    node: &mut T,
    sources: &[(String, Ident)],
    temporary_schema: Option<&str>,
) {
    if sources.is_empty() && temporary_schema.is_none() {
        return;
    }
    let ControlFlow::Continue(()) = node.visit(&mut SourceQualifier {
        sources,
        temporary_schema,
        common_tables: Vec::new(),
    });
}

/// The walk [`qualify_sources`] runs.
struct SourceQualifier<'sources> {
    /// The visible relations, as `(name, schema)` pairs.
    sources: &'sources [(String, Ident)],
    /// The name the server printed for the session's temporary schema.
    temporary_schema: Option<&'sources str>,
    /// The names each enclosing `WITH` binds, innermost last.
    common_tables: Vec<Vec<String>>,
}

impl SourceQualifier<'_> {
    /// Names `name` with its schema, a bare name a `WITH` in scope binds
    /// staying bare where `read` says the definition reads it.
    fn qualify(&self, name: &mut ObjectName, read: bool) {
        let schema = match name.0.as_mut_slice() {
            [ObjectNamePart::Identifier(relation)] => {
                if read
                    && self
                        .common_tables
                        .iter()
                        .flatten()
                        .any(|common_table| *common_table == relation.value)
                {
                    return;
                }
                self.sources
                    .iter()
                    .find(|(source, _)| *source == relation.value)
                    .map(|(_, schema)| schema.clone())
            }
            [
                ObjectNamePart::Identifier(schema),
                ObjectNamePart::Identifier(_),
            ] => {
                if self.temporary_schema == Some(schema.value.as_str()) {
                    "pg_temp".clone_into(&mut schema.value);
                }
                None
            }
            _ => None,
        };
        if let Some(schema) = schema {
            name.0.insert(0, ObjectNamePart::Identifier(schema));
        }
    }

    /// Names with its schema each relation `tables` lists that a statement
    /// writes.
    fn qualify_written(&self, tables: &mut [TableWithJoins]) {
        for table in tables {
            if let TableFactor::Table { name, .. } = &mut table.relation {
                self.qualify(name, false);
            }
        }
    }
}

impl VisitorMut for SourceQualifier<'_> {
    type Break = core::convert::Infallible;

    fn pre_visit_query(&mut self, query: &mut Query) -> ControlFlow<Self::Break> {
        self.common_tables
            .push(query.with.as_ref().map_or_else(Vec::new, |with| {
                with.cte_tables
                    .iter()
                    .map(|table| table.alias.name.value.clone())
                    .collect()
            }));
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, _query: &mut Query) -> ControlFlow<Self::Break> {
        self.common_tables.pop();
        ControlFlow::Continue(())
    }

    fn pre_visit_statement(&mut self, statement: &mut Statement) -> ControlFlow<Self::Break> {
        match statement {
            Statement::Insert(Insert {
                table: TableObject::TableName(name),
                ..
            }) => self.qualify(name, false),
            Statement::Update(Update { table, .. }) => {
                self.qualify_written(core::slice::from_mut(table));
            }
            Statement::Delete(Delete {
                from: FromTable::WithFromKeyword(tables) | FromTable::WithoutKeyword(tables),
                ..
            }) => self.qualify_written(tables),
            _ => {}
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_table_factor(
        &mut self,
        table_factor: &mut TableFactor,
    ) -> ControlFlow<Self::Break> {
        if let TableFactor::Table {
            name, args: None, ..
        } = table_factor
        {
            self.qualify(name, true);
        }
        ControlFlow::Continue(())
    }
}
