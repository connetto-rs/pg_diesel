//! The sequence a `pg_sequence` row becomes, beside the column that owns it.
//!
//! A sequence has no column recording why it exists, so the origin is read
//! from the column it owns. The catalog ties a sequence to its owning column
//! with a `pg_depend` row of type `a` (a column-owned or `OWNED BY` sequence)
//! or `i` (an identity sequence). A serial column is told by the normal
//! `pg_depend` row from its `pg_attrdef` row on the sequence. The sequence an
//! identity column owns is the one its row of type `i` names, which a
//! partition's or an inheritance child's column has none of, and an
//! `OWNED BY` sequence on an identity column is tied by a row of type `a`.

use std::{
    collections::{HashMap, HashSet},
    ops::ControlFlow,
    sync::Arc,
};

use diesel::{
    BoolExpressionMethods, ExpressionMethods, JoinOnDsl, NullableExpressionMethods, PgConnection,
    QueryDsl, RunQueryDsl,
    sql_types::{Array, Bool, Oid, Text},
};
use sql_traits::{
    structs::{SequenceParameters, SequenceType},
    traits::SequenceOrigin,
};
use sqlparser::ast::{
    Action, DataType, Expr, Function, FunctionArg, FunctionArgExpr, FunctionArguments,
    ObjectNamePart, Value, ValueWithSpan,
};
use sqlparser_walk::walk_expressions;

use crate::cached_sql::{cached_sql, column_readable, namespace_name};
use crate::{
    database::RelationFilter,
    impls::string_to_action,
    schema::pg_catalog::{
        pg_attrdef::pg_attrdef, pg_depend::pg_depend, pg_namespace::pg_namespace,
        pg_sequence::pg_sequence,
    },
    shared::schema::pg_catalog::{pg_attribute, pg_class},
};

/// The sequence rows a read of `pg_sequence` answers.
#[derive(Debug, Clone, diesel::Queryable)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
struct SequenceRow {
    /// The OID of the sequence.
    seqrelid: u32,
    /// The stored name of the sequence.
    relname: String,
    /// The stored name of the schema the sequence lives in.
    nspname: String,
    /// The OID of the type the sequence counts in.
    seqtypid: u32,
    /// The start value of the sequence.
    seqstart: i64,
    /// The increment the sequence steps by.
    seqincrement: i64,
    /// The value the sequence stops at when it steps up.
    seqmax: i64,
    /// The value the sequence stops at when it steps down.
    seqmin: i64,
    /// The number of values allocated from the server per request.
    seqcache: i64,
    /// Whether the sequence restarts at its bound when it reaches the other.
    seqcycle: bool,
    /// The stored name of the role owning the sequence.
    owner_role: String,
    /// The privileges the owning role's own `pg_class.relacl` entry holds.
    owner_entry: Vec<String>,
    /// The text the reading session prints the sequence's `regclass` as.
    regclass: String,
}

/// The owning-column rows a read of `pg_depend` answers, the first row of
/// each sequence being the one its origin reads.
#[derive(Debug, Clone, diesel::Queryable)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
struct OwnerRow {
    /// The OID of the sequence the dependency ties to a column.
    objid: u32,
    /// The position of the owned column in its relation, one-based.
    refobjsubid: i32,
    /// The kind of the dependency, `a` or `i`.
    deptype: String,
    /// The stored name of the owning relation.
    owner_relname: String,
    /// The stored name of the schema the owning relation lives in.
    owner_nspname: String,
    /// The kind of the owning relation.
    owner_relkind: String,
    /// The stored name of the owned column.
    attname: Option<String>,
    /// The OID of the `pg_attrdef` row of the owned column, if it has a
    /// default.
    attrdef_oid: Option<u32>,
    /// Whether the owned column is a table's and the reading role may not see
    /// it.
    hidden: bool,
}

/// The column or view column a sequence is owned by.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct OwnedColumn {
    /// The stored name of the schema the owning relation lives in.
    pub schema: String,
    /// The stored name of the owning relation.
    pub name: String,
    /// Whether the owning relation is a plain view.
    pub is_view: bool,
    /// Whether `pg_depend` ties the sequence to the column with
    /// `deptype = 'i'`, which makes it the sequence the column's identity
    /// owns.
    pub is_identity_sequence: bool,
    /// The position of the owned column in its relation, one-based.
    pub attnum: i32,
    /// The stored name of the owned column.
    pub column: Option<String>,
    /// The OID of the `pg_attrdef` row of the owned column, if it has a
    /// default.
    pub attrdef_oid: Option<u32>,
}

/// A sequence read from `pg_sequence`, with its owner and origin resolved.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PgSequenceEntry {
    /// The OID of the sequence.
    oid: u32,
    /// The stored name of the sequence, in exact case.
    name: String,
    /// The stored name of the schema the sequence lives in, in exact case.
    schema: String,
    /// The column the sequence is owned by, if a column owns it.
    owner: Option<OwnedColumn>,
    /// Whether a table column the reading role may not see owns the sequence.
    owner_hidden: bool,
    /// Why the sequence exists, read from the rows of its owning column.
    origin: SequenceOrigin,
    /// The values the sequence counts with, as `pg_sequence` records them.
    parameters: SequenceParameters,
    /// The stored name of the role owning the sequence.
    authorization: String,
    /// The privileges the owning role's own `pg_class.relacl` entry holds.
    authorization_privileges: Vec<Action>,
    /// The text the reading session prints the sequence's `regclass` as,
    /// the spelling `pg_get_expr` gives a constant bound to the sequence.
    regclass: String,
}

impl PgSequenceEntry {
    /// The privileges `GRANT ALL` on a sequence hands over, the full set the
    /// server materializes for it.
    pub(crate) const ALL_PRIVILEGES: [&'static str; 3] = ["USAGE", "SELECT", "UPDATE"];

    /// Returns the OID of the sequence.
    #[must_use]
    pub(crate) fn oid(&self) -> u32 {
        self.oid
    }

    /// Returns the name of the sequence.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the schema the sequence lives in.
    #[must_use]
    pub fn schema(&self) -> &str {
        &self.schema
    }

    /// Returns the column the sequence is owned by, if a column owns it.
    #[must_use]
    pub fn owner(&self) -> Option<&OwnedColumn> {
        self.owner.as_ref()
    }

    /// Returns whether a table column the reading role may not see owns the
    /// sequence.
    #[must_use]
    pub(crate) fn owner_hidden(&self) -> bool {
        self.owner_hidden
    }

    /// Returns why the sequence exists.
    #[must_use]
    pub fn origin(&self) -> SequenceOrigin {
        self.origin
    }

    /// Returns the role owning the sequence.
    #[must_use]
    pub fn authorization(&self) -> &str {
        &self.authorization
    }

    /// Returns the privileges the owning role's own entry holds, in the
    /// order `GRANT ALL` lists them.
    #[must_use]
    pub fn authorization_privileges(&self) -> &[Action] {
        &self.authorization_privileges
    }

    /// Returns the values the sequence counts with, as `pg_sequence`
    /// records them.
    #[must_use]
    pub fn parameters(&self) -> SequenceParameters {
        self.parameters
    }

    /// Builds every sequence `rows` holds, with the owner and origin each
    /// one resolves to.
    pub(crate) fn from_rows(rows: SequenceRows) -> Vec<Self> {
        let SequenceRows {
            sequences,
            owners: owner_rows,
            default_draws,
        } = rows;
        let mut owners: HashMap<u32, OwnerRow> = HashMap::new();
        for row in owner_rows {
            owners.entry(row.objid).or_insert(row);
        }
        let default_draws: HashSet<(u32, u32)> = default_draws.into_iter().collect();
        sequences
            .into_iter()
            .map(|row| {
                let owner = owners.remove(&row.seqrelid);
                let owner_hidden = owner.as_ref().is_some_and(|owner| owner.hidden);
                let owner = owner.map(|owner| OwnedColumn {
                    is_view: owner.owner_relkind == "v",
                    is_identity_sequence: owner.deptype == "i",
                    attnum: owner.refobjsubid,
                    column: owner.attname,
                    schema: owner.owner_nspname,
                    name: owner.owner_relname,
                    attrdef_oid: owner.attrdef_oid,
                });
                let origin = owner.as_ref().map_or(SequenceOrigin::Declared, |owned| {
                    let draws = owned.attrdef_oid.is_some_and(|attrdef_oid| {
                        default_draws.contains(&(attrdef_oid, row.seqrelid))
                    });
                    Self::origin_for(owned, draws)
                });
                let authorization_privileges = Self::ALL_PRIVILEGES
                    .iter()
                    .filter(|privilege| row.owner_entry.iter().any(|entry| entry == *privilege))
                    .filter_map(|privilege| string_to_action(privilege))
                    .collect();
                Self {
                    oid: row.seqrelid,
                    name: row.relname,
                    schema: row.nspname,
                    owner,
                    owner_hidden,
                    origin,
                    authorization: row.owner_role,
                    authorization_privileges,
                    regclass: row.regclass,
                    parameters: SequenceParameters::new(
                        Self::sequence_type(row.seqtypid),
                        row.seqincrement,
                        row.seqmin,
                        row.seqmax,
                        row.seqstart,
                        row.seqcache,
                        row.seqcycle,
                    )
                    .expect("pg_sequence holds consistent sequence parameters"),
                }
            })
            .collect()
    }

    /// The type the sequence `seqtypid` counts in.
    ///
    /// `PostgreSQL` counts sequences only in the three integer types, whose
    /// bootstrap OIDs are stable.
    fn sequence_type(seqtypid: u32) -> SequenceType {
        match seqtypid {
            21 => SequenceType::SmallInt,
            23 => SequenceType::Integer,
            20 => SequenceType::BigInt,
            other => panic!("pg_sequence.seqtypid {other} names no sequence type"),
        }
    }

    /// The sequence's own rows, one per sequence of the requested schemas
    /// and per sequence of any other a column default of the relations
    /// `filter` names draws from.
    ///
    /// # Errors
    ///
    /// Returns a `diesel::result::Error` if the query fails.
    fn sequence_rows(
        schemas: &[String],
        filter: RelationFilter<'_>,
        conn: &mut PgConnection,
    ) -> Result<Vec<SequenceRow>, diesel::result::Error> {
        // `aclexplode` is a table function the DSL cannot place in a `FROM`,
        // so the owner's entry is read through a fragment. `acldefault` stands
        // for the ACL a sequence holds while `relacl` is `NULL`.
        let owner_entry = cached_sql::<Array<Text>>(
            "ARRAY(SELECT entry.privilege_type \
             FROM aclexplode(coalesce(pg_class.relacl, acldefault('s', pg_class.relowner))) AS entry \
             WHERE entry.grantee = pg_class.relowner)",
        );
        let schema = || cached_sql::<Text>(namespace_name!("pg_namespace"));
        pg_sequence::table
            .inner_join(pg_class::table.on(pg_sequence::seqrelid.eq(pg_class::oid)))
            .inner_join(pg_namespace::table.on(pg_class::relnamespace.eq(pg_namespace::oid)))
            .filter(
                schema()
                    .eq_any(schemas)
                    .or(filter.defaults_draw_from(schemas)),
            )
            .select((
                pg_sequence::seqrelid,
                pg_class::relname,
                schema(),
                pg_sequence::seqtypid,
                pg_sequence::seqstart,
                pg_sequence::seqincrement,
                pg_sequence::seqmax,
                pg_sequence::seqmin,
                pg_sequence::seqcache,
                pg_sequence::seqcycle,
                cached_sql::<Text>("pg_get_userbyid(pg_class.relowner)::text"),
                owner_entry,
                cached_sql::<Text>("pg_class.oid::regclass::text"),
            ))
            .load(conn)
    }

    /// The owning-column rows of the sequences `oids` names, ordered so the
    /// first row of a sequence is the one its origin reads.
    ///
    /// # Errors
    ///
    /// Returns a `diesel::result::Error` if the query fails.
    fn owner_rows(
        oids: &[u32],
        conn: &mut PgConnection,
    ) -> Result<Vec<OwnerRow>, diesel::result::Error> {
        pg_depend::table
            .inner_join(pg_class::table.on(pg_depend::refobjid.eq(pg_class::oid)))
            .inner_join(pg_namespace::table.on(pg_class::relnamespace.eq(pg_namespace::oid)))
            // `refobjsubid` is an int4 and `attnum`, `adnum` are int2, a
            // comparison the server coerces and the DSL cannot express.
            .left_join(
                pg_attribute::table.on(pg_depend::refobjid.eq(pg_attribute::attrelid).and(
                    cached_sql::<Bool>("pg_depend.refobjsubid = pg_attribute.attnum"),
                )),
            )
            .left_join(
                pg_attrdef::table.on(pg_depend::refobjid.eq(pg_attrdef::adrelid).and(
                    cached_sql::<Bool>("pg_depend.refobjsubid = pg_attrdef.adnum"),
                )),
            )
            .filter(pg_depend::classid.eq(cached_sql::<Oid>("'pg_class'::regclass")))
            .filter(pg_depend::refclassid.eq(cached_sql::<Oid>("'pg_class'::regclass")))
            .filter(pg_depend::deptype.eq_any(&["a", "i"]))
            .filter(pg_depend::refobjsubid.gt(0))
            .filter(pg_depend::objid.eq_any(oids))
            .order(pg_depend::objid.asc())
            .order(pg_depend::refobjsubid.asc())
            .select((
                pg_depend::objid,
                pg_depend::refobjsubid,
                pg_depend::deptype,
                pg_class::relname,
                cached_sql::<Text>(namespace_name!("pg_namespace")),
                pg_class::relkind,
                pg_attribute::attname.nullable(),
                pg_attrdef::oid.nullable(),
                // False for a dependency on a position holding no column.
                cached_sql::<Bool>(concat!(
                    "(pg_class.relkind <> 'v' AND pg_attribute.attname IS NOT NULL AND NOT ",
                    column_readable!("pg_class", "pg_attribute"),
                    ")"
                )),
            ))
            .load::<OwnerRow>(conn)
    }

    /// The origin a sequence whose owner is `owned` has, given whether the
    /// owner's default draws from the sequence.
    fn origin_for(owned: &OwnedColumn, draws: bool) -> SequenceOrigin {
        if owned.is_identity_sequence {
            return SequenceOrigin::Identity;
        }
        if draws {
            return SequenceOrigin::Serial;
        }
        SequenceOrigin::Declared
    }

    /// The pairs of `pg_attrdef` row and sequence whose default draws from
    /// the sequence, for the sequences `oids` names.
    ///
    /// # Errors
    ///
    /// Returns a `diesel::result::Error` if the query fails.
    fn default_draws(
        oids: &[u32],
        conn: &mut PgConnection,
    ) -> Result<Vec<(u32, u32)>, diesel::result::Error> {
        pg_depend::table
            .filter(pg_depend::classid.eq(cached_sql::<Oid>("'pg_attrdef'::regclass")))
            .filter(pg_depend::deptype.eq("n"))
            .filter(pg_depend::refclassid.eq(cached_sql::<Oid>("'pg_class'::regclass")))
            .filter(pg_depend::refobjid.eq_any(oids))
            .select((pg_depend::objid, pg_depend::refobjid))
            .load::<(u32, u32)>(conn)
    }

    /// Returns the sequences among `sequences` that `default` calls
    /// `nextval` on, each once, in the order the default first calls them.
    ///
    /// `PostgreSQL` binds a `regclass` constant to its sequence by OID, and
    /// `pg_get_expr` prints it the way the reading session prints that
    /// sequence's `regclass`, so the printed text names the bound sequence
    /// whatever it or its schema has been renamed to.
    pub(crate) fn drawn_by(default: Option<&Expr>, sequences: &[Arc<Self>]) -> Vec<Arc<Self>> {
        let mut drawn: Vec<Arc<Self>> = Vec::new();
        if let Some(default) = default {
            let _ = walk_expressions(default, |expression| {
                if let Some(regclass) = Self::nextval_constant(expression)
                    && let Some(sequence) = sequences
                        .iter()
                        .find(|sequence| sequence.regclass == regclass)
                    && !drawn.iter().any(|held| Arc::ptr_eq(held, sequence))
                {
                    drawn.push(Arc::clone(sequence));
                }
                ControlFlow::<()>::Continue(())
            });
        }
        drawn
    }

    /// Returns the identity sequences among `sequences`, keyed by the
    /// schema, table and column whose identity owns each.
    pub(crate) fn identity_sequences(
        sequences: &[Arc<Self>],
    ) -> HashMap<(&str, &str, &str), &Arc<Self>> {
        sequences
            .iter()
            .filter_map(|sequence| {
                let owner = sequence.owner.as_ref()?;
                if !owner.is_identity_sequence {
                    return None;
                }
                Some((
                    (
                        owner.schema.as_str(),
                        owner.name.as_str(),
                        owner.column.as_deref()?,
                    ),
                    sequence,
                ))
            })
            .collect()
    }

    /// Returns the text of the `regclass` constant `expression` calls
    /// `nextval` on, or `None` for any other expression.
    ///
    /// A name cast to `text` is resolved anew on every call, so
    /// `pg_get_expr` prints it as a cast of the `text` constant, which binds
    /// no sequence.
    fn nextval_constant(expression: &Expr) -> Option<&str> {
        let Expr::Function(Function {
            name,
            args: FunctionArguments::List(list),
            ..
        }) = expression
        else {
            return None;
        };
        let calls_nextval = match name.0.as_slice() {
            [ObjectNamePart::Identifier(function)] => function.value == "nextval",
            [
                ObjectNamePart::Identifier(schema),
                ObjectNamePart::Identifier(function),
            ] => schema.value == "pg_catalog" && function.value == "nextval",
            _ => false,
        };
        if !calls_nextval {
            return None;
        }
        let [
            FunctionArg::Unnamed(FunctionArgExpr::Expr(Expr::Cast {
                expr,
                data_type: DataType::Regclass,
                ..
            })),
        ] = list.args.as_slice()
        else {
            return None;
        };
        match expr.as_ref() {
            Expr::Value(ValueWithSpan {
                value: Value::SingleQuotedString(text),
                ..
            }) => Some(text.as_str()),
            _ => None,
        }
    }
}

/// The catalog rows the sequences of a read are built from, as
/// the server returned them.
#[derive(Debug, Clone, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub(crate) struct SequenceRows {
    /// Each sequence's own row.
    sequences: Vec<SequenceRow>,
    /// The owning-column rows of the sequences, the first row of each
    /// sequence being the one its origin reads.
    owners: Vec<OwnerRow>,
    /// The pairs of `pg_attrdef` row and sequence whose default draws from
    /// the sequence.
    default_draws: Vec<(u32, u32)>,
}

impl SequenceRows {
    /// Reads every sequence of the schemas `schemas` names and every one of
    /// any other schema a column default of the relations `filter` names
    /// draws from, with the rows its owner and origin resolve from.
    ///
    /// # Errors
    ///
    /// Returns a `diesel::result::Error` if a query fails.
    pub(crate) fn fetch(
        schemas: &[String],
        filter: RelationFilter<'_>,
        conn: &mut PgConnection,
    ) -> Result<Self, diesel::result::Error> {
        let sequences = PgSequenceEntry::sequence_rows(schemas, filter, conn)?;
        let oids: Vec<u32> = sequences.iter().map(|row| row.seqrelid).collect();
        Ok(Self {
            owners: PgSequenceEntry::owner_rows(&oids, conn)?,
            default_draws: PgSequenceEntry::default_draws(&oids, conn)?,
            sequences,
        })
    }

    /// Returns the OID of each sequence.
    pub(crate) fn oids(&self) -> impl Iterator<Item = u32> + '_ {
        self.sequences.iter().map(|row| row.seqrelid)
    }

    /// Returns the OIDs of the sequences outside `schemas`.
    pub(crate) fn outside(&self, schemas: &[String]) -> Vec<u32> {
        self.sequences
            .iter()
            .filter(|row| !schemas.contains(&row.nspname))
            .map(|row| row.seqrelid)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_origin_identity_beats_draw() {
        let owned = OwnedColumn {
            schema: "app".to_string(),
            name: "tickets".to_string(),
            is_view: false,
            is_identity_sequence: true,
            attnum: 1,
            column: Some("id".to_string()),
            attrdef_oid: Some(16401),
        };
        assert_eq!(
            PgSequenceEntry::origin_for(&owned, true),
            SequenceOrigin::Identity
        );
    }

    #[test]
    fn test_origin_serial_when_the_default_draws() {
        let owned = OwnedColumn {
            schema: "app".to_string(),
            name: "tickets".to_string(),
            is_view: false,
            is_identity_sequence: false,
            attnum: 2,
            column: Some("n".to_string()),
            attrdef_oid: Some(16402),
        };
        assert_eq!(
            PgSequenceEntry::origin_for(&owned, true),
            SequenceOrigin::Serial
        );
    }

    #[test]
    fn test_origin_declared_when_the_default_draws_elsewhere() {
        let owned = OwnedColumn {
            schema: "app".to_string(),
            name: "tickets".to_string(),
            is_view: false,
            is_identity_sequence: false,
            attnum: 3,
            column: Some("t".to_string()),
            attrdef_oid: Some(16403),
        };
        assert_eq!(
            PgSequenceEntry::origin_for(&owned, false),
            SequenceOrigin::Declared
        );
    }

    #[test]
    #[should_panic(expected = "names no sequence type")]
    fn an_unknown_sequence_type_panics() {
        let _ = PgSequenceEntry::sequence_type(25);
    }
}
