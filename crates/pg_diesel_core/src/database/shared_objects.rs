//! The objects one catalog read hands to the next.

use std::{
    any::{Any, TypeId},
    collections::HashMap,
    hash::{BuildHasher, BuildHasherDefault, DefaultHasher, Hash},
    mem,
    sync::Arc,
};

use sqlparser::ast::Expr;

use super::builtin_rows::BuiltinRows;

/// The Rust type of an object, and the hash of what identifies it among the
/// objects of that type.
type ObjectKey = (TypeId, u64);

/// The objects of the last catalog read assembled with
/// [`PgCatalogRows::assemble`](super::PgCatalogRows::assemble), which the
/// next one holds again where it reads them unchanged, and the rows of
/// `PostgreSQL`'s own objects, which
/// [`PgDieselDatabaseBuilder::fetch_shared`](super::PgDieselDatabaseBuilder::fetch_shared)
/// reads again only after they changed.
///
/// Reads of one database taken around a statement differ in the few objects
/// the statement changed. Assembled with one value of this type, databases
/// kept side by side take the memory of one plus what differs between them.
/// The value keeps the objects of the last read alive until it is dropped or
/// given another read.
#[derive(Debug, Default)]
pub struct PgSharedObjects {
    /// The objects of the read before, less those the current one took over.
    previous: HashMap<ObjectKey, Arc<dyn Any + Send + Sync>>,
    /// The objects of the current read.
    current: HashMap<ObjectKey, Arc<dyn Any + Send + Sync>>,
    /// The expressions of the read before by the text they were parsed from,
    /// less those the current one took over.
    previous_expressions: HashMap<String, Arc<Expr>>,
    /// The expressions of the current read by the text they were parsed from.
    current_expressions: HashMap<String, Arc<Expr>>,
    /// The rows of the objects `initdb` creates, once a read fetched them.
    pub(super) builtin: Option<BuiltinRows>,
}

impl PgSharedObjects {
    /// Starts a read, whose objects are compared with those of the last one.
    pub(super) fn begin_read(&mut self) {
        self.previous = mem::take(&mut self.current);
        self.previous_expressions = mem::take(&mut self.current_expressions);
    }

    /// Returns the expression this read or the last one parsed from
    /// `printed`, and what `parse` answers for it otherwise.
    pub(super) fn expression(
        &mut self,
        printed: String,
        parse: impl FnOnce(&str) -> Option<Expr>,
    ) -> Option<Arc<Expr>> {
        if let Some(held) = self.current_expressions.get(&printed) {
            return Some(Arc::clone(held));
        }
        let expression = match self.previous_expressions.remove(&printed) {
            Some(held) => held,
            None => Arc::new(parse(&printed)?),
        };
        self.current_expressions
            .insert(printed, Arc::clone(&expression));
        Some(expression)
    }

    /// Returns the last read's object under `key` when it equals `object`,
    /// and `object` otherwise.
    ///
    /// The key only selects what to compare, so two objects of one key cost
    /// sharing and nothing else.
    pub(crate) fn share<T>(&mut self, key: impl Hash, object: T) -> Arc<T>
    where
        T: PartialEq + Send + Sync + 'static,
    {
        let hash = BuildHasherDefault::<DefaultHasher>::default().hash_one(key);
        let key = (TypeId::of::<T>(), hash);
        let shared = self
            .previous
            .remove(&key)
            .and_then(|held| held.downcast::<T>().ok())
            .filter(|held| **held == object)
            .unwrap_or_else(|| Arc::new(object));
        self.current.insert(key, Arc::<T>::clone(&shared));
        shared
    }

    /// [`share`](Self::share) for an object nothing shorter than its whole
    /// value identifies.
    pub(crate) fn share_value<T>(&mut self, object: T) -> Arc<T>
    where
        T: Hash + PartialEq + Send + Sync + 'static,
    {
        let hash = BuildHasherDefault::<DefaultHasher>::default().hash_one(&object);
        self.share(hash, object)
    }
}
