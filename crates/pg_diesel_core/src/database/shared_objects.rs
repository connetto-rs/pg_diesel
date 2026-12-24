//! The objects one catalog read hands to the next.

use std::{
    any::{Any, TypeId},
    collections::HashMap,
    hash::{BuildHasher, BuildHasherDefault, DefaultHasher, Hash},
    mem,
    sync::Arc,
};

use sqlparser::ast::{CreateRule, Expr, Query};

use super::{
    builtin_rows::BuiltinRows, extension_grant_rows::FunctionExtensionGrants,
    partial_read::HeldRead,
};
use crate::model_metadata::{BoundBody, IndexKeys, PrintedDefinition};

/// The Rust type of an object, and the hash of what identifies it among the
/// objects of that type.
type ObjectKey = (TypeId, u64);

/// What the texts of one read parse to, each parsed once and taken over by
/// the next read that meets the text again.
#[derive(Debug)]
pub(crate) struct ParsedTexts<K, T> {
    /// The parses of the read before, less those the current one took over.
    previous: HashMap<K, Arc<T>>,
    /// The parses of the current read.
    current: HashMap<K, Arc<T>>,
}

impl<K, T> Default for ParsedTexts<K, T> {
    fn default() -> Self {
        Self {
            previous: HashMap::new(),
            current: HashMap::new(),
        }
    }
}

impl<K: Eq + Hash, T> ParsedTexts<K, T> {
    /// Starts a read, which takes over the parses of the last one.
    fn begin_read(&mut self) {
        self.previous = mem::take(&mut self.current);
    }

    /// Forgets the parses nothing but this value holds.
    fn sweep(&mut self) {
        self.previous.clear();
        self.current
            .retain(|_, parsed| Arc::strong_count(parsed) > 1);
    }

    /// Returns what this read or the last one parsed from `printed`, and
    /// what `parse` answers for it otherwise.
    ///
    /// # Errors
    ///
    /// Returns `printed` beside the error `parse` answers.
    pub(crate) fn parsed<E>(
        &mut self,
        printed: K,
        parse: impl FnOnce(&K) -> Result<T, E>,
    ) -> Result<Arc<T>, (K, E)> {
        if let Some(held) = self.current.get(&printed) {
            return Ok(Arc::clone(held));
        }
        let parsed = match self.previous.remove(&printed) {
            Some(held) => held,
            None => match parse(&printed) {
                Ok(parsed) => Arc::new(parsed),
                Err(error) => return Err((printed, error)),
            },
        };
        self.current.insert(printed, Arc::clone(&parsed));
        Ok(parsed)
    }

    /// Answers as [`Self::parsed`] does, for a `parse` whose error names
    /// `printed` itself.
    ///
    /// # Errors
    ///
    /// Returns the error `parse` answers.
    pub(crate) fn parsed_or_error<E>(
        &mut self,
        printed: K,
        parse: impl FnOnce(&K) -> Result<T, E>,
    ) -> Result<Arc<T>, E> {
        self.parsed(printed, parse).map_err(|(_, error)| error)
    }
}

/// The last database
/// [`PgDieselDatabaseBuilder::read_shared`](super::PgDieselDatabaseBuilder::read_shared)
/// read, with its objects, which the next read holds again where it reads
/// them unchanged, and the rows of `PostgreSQL`'s own objects, which it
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
    /// The policy expressions.
    pub(super) policy_expressions: ParsedTexts<String, Expr>,
    /// The whole expressions `pg_get_expr` printed.
    pub(crate) expressions: ParsedTexts<String, Expr>,
    /// The index keys by the `CREATE INDEX` statement holding them.
    pub(crate) index_keys: ParsedTexts<String, IndexKeys>,
    /// The argument defaults of each function.
    pub(super) argument_defaults: ParsedTexts<String, Vec<Expr>>,
    /// The `WHEN` conditions by the `CREATE TRIGGER` statement holding them.
    pub(super) trigger_conditions: ParsedTexts<String, Expr>,
    /// The function bodies `PostgreSQL` bound at creation.
    pub(super) bound_bodies: ParsedTexts<PrintedDefinition, BoundBody>,
    /// The queries defining the views.
    pub(super) view_queries: ParsedTexts<PrintedDefinition, Query>,
    /// The rewrite rules.
    pub(super) rules: ParsedTexts<PrintedDefinition, CreateRule>,
    /// The rows of the objects `initdb` creates, once a read fetched them.
    pub(super) builtin: Option<BuiltinRows>,
    /// The privileges extensions installed their functions with, once a read
    /// fetched them.
    pub(super) function_extension_grants: Option<FunctionExtensionGrants>,
    /// The last database read whole or in part, with what the next read
    /// needs to read only what changed.
    pub(super) held: Option<HeldRead>,
}

impl PgSharedObjects {
    /// Starts a read, whose objects are compared with those of the last one.
    pub(super) fn begin_read(&mut self) {
        self.previous = mem::take(&mut self.current);
        self.policy_expressions.begin_read();
        self.expressions.begin_read();
        self.index_keys.begin_read();
        self.argument_defaults.begin_read();
        self.trigger_conditions.begin_read();
        self.bound_bodies.begin_read();
        self.view_queries.begin_read();
        self.rules.begin_read();
    }

    /// Forgets the objects and parses nothing but this value holds, once a
    /// partial read replaced them.
    pub(super) fn sweep(&mut self) {
        self.previous.clear();
        self.current
            .retain(|_, object| Arc::strong_count(object) > 1);
        self.policy_expressions.sweep();
        self.expressions.sweep();
        self.index_keys.sweep();
        self.argument_defaults.sweep();
        self.trigger_conditions.sweep();
        self.bound_bodies.sweep();
        self.view_queries.sweep();
        self.rules.sweep();
    }

    /// Returns the object under `key` this read or the last one holds when
    /// it equals `object`, and `object` otherwise.
    ///
    /// The key only selects what to compare, so two objects of one key cost
    /// sharing and nothing else.
    pub(crate) fn share<T>(&mut self, key: impl Hash, object: T) -> Arc<T>
    where
        T: PartialEq + Send + Sync + 'static,
    {
        let hash = BuildHasherDefault::<DefaultHasher>::default().hash_one(key);
        let key = (TypeId::of::<T>(), hash);
        if let Some(held) = self
            .current
            .get(&key)
            .and_then(|held| Arc::clone(held).downcast::<T>().ok())
            .filter(|held| **held == object)
        {
            return held;
        }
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
