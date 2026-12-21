//! The functions and operators a selection of relations reaches.

use std::collections::HashSet;

use diesel::{
    BoolExpressionMethods, ExpressionMethods, IntoSql, NullableExpressionMethods, PgConnection,
    QueryDsl, RunQueryDsl, SelectableHelper,
    sql_types::{Array, Bool, Nullable, Oid, Text},
};

use crate::cached_sql::{cached_sql, namespace_name};
use crate::models::{PgOperator, PgProc};

/// The operators sql-traits reaches through syntax naming none, such as
/// `IN`, `BETWEEN`, `LIKE` and `SIMILAR TO`.
const IMPLIED_OPERATORS: [&str; 14] = [
    "=", "<>", "<", "<=", ">", ">=", "~~", "~~*", "!~~", "!~~*", "~", "~*", "!~", "!~*",
];

/// The node tree fields holding the OID of a function a node runs.
const FUNCTION_FIELDS: [&str; 3] = [":funcid ", ":aggfnoid ", ":winfnoid "];

/// The node tree fields holding the OID of an operator a node runs.
const OPERATOR_FIELDS: [&str; 3] = [":opno ", ":eqop ", ":sortop "];

/// The characters `PostgreSQL` spells operator names with.
const OPERATOR_CHARACTERS: &str = "+-*/<>=~!@#%^&|`?";

/// The catalog rows of every function and operator a load reaches.
#[derive(Debug)]
pub(crate) struct CatalogReach {
    /// The reached functions, ordered by name and OID.
    pub(crate) functions: Vec<PgProc>,
    /// The reached operators, ordered by OID.
    pub(crate) operators: Vec<PgOperator>,
}

/// The OIDs and names a reach has met, with those it has yet to read.
#[derive(Default)]
struct Frontier {
    /// Every function OID met.
    function_oids: HashSet<u32>,
    /// Every function name met.
    function_names: HashSet<String>,
    /// Every operator OID met.
    operator_oids: HashSet<u32>,
    /// Every operator name met.
    operator_names: HashSet<String>,
    /// Function OIDs an expression calls, whose overloads resolve the call.
    called_functions: HashSet<u32>,
    /// Operator OIDs an expression applies, whose overloads resolve it.
    called_operators: HashSet<u32>,
    /// Function OIDs met since the last read.
    pending_function_oids: Vec<u32>,
    /// Function names met since the last read.
    pending_function_names: Vec<String>,
    /// Operator OIDs met since the last read.
    pending_operator_oids: Vec<u32>,
    /// Operator names met since the last read.
    pending_operator_names: Vec<String>,
}

impl Frontier {
    /// Records a function OID, zero standing for none.
    fn function(&mut self, oid: u32) {
        if oid != 0 && self.function_oids.insert(oid) {
            self.pending_function_oids.push(oid);
        }
    }

    /// Records a function OID an expression calls, read again when met
    /// before through no call so that its name is read too.
    fn called_function(&mut self, oid: u32) {
        if oid != 0 && self.called_functions.insert(oid) {
            self.function_oids.insert(oid);
            self.pending_function_oids.push(oid);
        }
    }

    /// Records an operator OID an expression applies, read again when met
    /// before through no expression so that its name is read too.
    fn called_operator(&mut self, oid: u32) {
        if oid != 0 && self.called_operators.insert(oid) {
            self.operator_oids.insert(oid);
            self.pending_operator_oids.push(oid);
        }
    }

    /// Records a name a call may reach functions by.
    fn function_name(&mut self, name: &str) {
        if !self.function_names.contains(name) {
            self.function_names.insert(name.to_owned());
            self.pending_function_names.push(name.to_owned());
        }
    }

    /// Records an operator OID, zero standing for none.
    fn operator(&mut self, oid: u32) {
        if oid != 0 && self.operator_oids.insert(oid) {
            self.pending_operator_oids.push(oid);
        }
    }

    /// Records a name an expression may reach operators by.
    fn operator_name(&mut self, name: &str) {
        if !self.operator_names.contains(name) {
            self.operator_names.insert(name.to_owned());
            self.pending_operator_names.push(name.to_owned());
        }
    }

    /// Records the functions and operators the node tree `tree` runs.
    fn tree(&mut self, tree: &str) {
        for oid in tree_oids(tree, &FUNCTION_FIELDS) {
            self.called_function(oid);
        }
        for oid in tree_oids(tree, &OPERATOR_FIELDS) {
            self.called_operator(oid);
        }
    }

    /// Records every name a body stored as text may call a function or an
    /// operator by.
    fn text_body(&mut self, body: &str) {
        for word in body_words(body) {
            self.function_name(word);
            let folded = word.to_lowercase();
            if folded != word {
                self.function_name(&folded);
            }
        }
        for name in body_operator_names(body) {
            self.operator_name(name);
        }
    }

    /// Records what `function` reaches.
    fn visit_function(&mut self, function: &PgProc, language: &str) {
        for tree in [&function.prosqlbody, &function.proargdefaults]
            .into_iter()
            .flatten()
        {
            self.tree(tree);
        }
        if function.prosqlbody.is_none() && matches!(language, "sql" | "plpgsql") {
            self.text_body(&function.prosrc);
        }
    }

    /// Records what `operator` reaches.
    fn visit_operator(&mut self, operator: &PgOperator) {
        for function in [operator.oprcode, operator.oprrest, operator.oprjoin] {
            self.function(function);
        }
        for linked in [operator.oprcom, operator.oprnegate] {
            self.operator(linked);
        }
    }
}

/// Returns the OIDs the node tree `tree` stores under any of `fields`.
fn tree_oids<'tree>(
    tree: &'tree str,
    fields: &'tree [&'tree str],
) -> impl Iterator<Item = u32> + 'tree {
    fields.iter().flat_map(move |field| {
        tree.match_indices(field).filter_map(move |(start, _)| {
            let value = &tree[start + field.len()..];
            let digits = value
                .find(|character: char| !character.is_ascii_digit())
                .unwrap_or(value.len());
            value[..digits].parse().ok()
        })
    })
}

/// Returns every identifier `body` writes, quoted ones without their quotes.
///
/// Words inside string literals and comments count too, since a body may
/// build a call in a string.
fn body_words(body: &str) -> Vec<&str> {
    let starts_word = |character: char| character.is_alphabetic() || character == '_';
    let continues_word =
        |character: char| character.is_alphanumeric() || matches!(character, '_' | '$');
    let mut words = Vec::new();
    let mut rest = body;
    while let Some(start) = rest.find(|character: char| character == '"' || starts_word(character))
    {
        rest = &rest[start..];
        if let Some(quoted) = rest.strip_prefix('"') {
            let end = quoted.find('"').unwrap_or(quoted.len());
            words.push(&quoted[..end]);
            rest = quoted.get(end + 1..).unwrap_or_default();
        } else {
            let end = rest
                .find(|character: char| !continues_word(character))
                .unwrap_or(rest.len());
            words.push(&rest[..end]);
            rest = &rest[end..];
        }
    }
    words
}

/// Returns every name an operator written in `body` may have, each
/// substring of a run of operator characters.
fn body_operator_names(body: &str) -> impl Iterator<Item = &str> {
    body.split(|character: char| !OPERATOR_CHARACTERS.contains(character))
        .flat_map(|run| {
            run.char_indices().flat_map(move |(start, _)| {
                let suffix = &run[start..];
                suffix
                    .char_indices()
                    .map(move |(end, character)| &suffix[..end + character.len_utf8()])
            })
        })
}

/// One row of the stored expressions and triggers a reach starts from.
type Seed = (Option<String>, Option<u32>, Option<u32>);

/// Returns the node trees of every stored expression of `relations` and of
/// the domains of `schemas`, beside the function each trigger of
/// `relations` executes and the operators each exclusion constraint names.
#[expect(
    clippy::too_many_lines,
    reason = "one branch per catalog storing an expression or a trigger"
)]
fn seeds(
    connection: &mut PgConnection,
    relations: &[u32],
    schemas: &[String],
) -> Result<Vec<Seed>, diesel::result::Error> {
    use crate::{
        schema::pg_catalog::{
            pg_attrdef::pg_attrdef, pg_namespace::pg_namespace, pg_policy::pg_policy,
            pg_rewrite::pg_rewrite, pg_trigger::pg_trigger, pg_type::pg_type,
        },
        shared::schema::pg_catalog::{pg_constraint, pg_index},
    };
    use diesel::CombineDsl;

    let no_oid = || None::<u32>.into_sql::<Nullable<Oid>>();
    let schema_oids = || {
        pg_namespace::table
            .filter(cached_sql::<Text>(namespace_name!("pg_namespace")).eq_any(schemas))
            .select(pg_namespace::oid)
    };
    pg_attrdef::table
        .filter(pg_attrdef::adrelid.eq_any(relations))
        .select((
            cached_sql::<Nullable<Text>>("pg_attrdef.adbin::text"),
            no_oid(),
            no_oid(),
        ))
        .union_all(
            pg_constraint::table
                .filter(pg_constraint::conbin.is_not_null())
                .filter(
                    pg_constraint::conrelid
                        .eq_any(relations)
                        .or(pg_constraint::contypid
                            .ne(0)
                            .and(pg_constraint::connamespace.eq_any(schema_oids()))),
                )
                .select((
                    cached_sql::<Nullable<Text>>("pg_constraint.conbin::text"),
                    no_oid(),
                    no_oid(),
                )),
        )
        .union_all(
            pg_constraint::table
                .filter(pg_constraint::conrelid.eq_any(relations))
                .filter(pg_constraint::conexclop.is_not_null())
                .select((
                    None::<String>.into_sql::<Nullable<Text>>(),
                    no_oid(),
                    cached_sql::<Nullable<Oid>>("unnest(pg_constraint.conexclop)"),
                )),
        )
        .union_all(
            pg_type::table
                .filter(pg_type::typdefaultbin.is_not_null())
                .filter(pg_type::typtype.eq("d"))
                .filter(pg_type::typnamespace.eq_any(schema_oids()))
                .select((
                    cached_sql::<Nullable<Text>>("pg_type.typdefaultbin::text"),
                    no_oid(),
                    no_oid(),
                )),
        )
        .union_all(
            pg_index::table
                .filter(pg_index::indrelid.eq_any(relations))
                .select((
                    cached_sql::<Nullable<Text>>(
                        "concat_ws(' ', pg_index.indexprs, pg_index.indpred)",
                    ),
                    no_oid(),
                    no_oid(),
                )),
        )
        .union_all(
            pg_policy::table
                .filter(pg_policy::polrelid.eq_any(relations))
                .select((
                    cached_sql::<Nullable<Text>>(
                        "concat_ws(' ', pg_policy.polqual, pg_policy.polwithcheck)",
                    ),
                    no_oid(),
                    no_oid(),
                )),
        )
        .union_all(
            pg_trigger::table
                .filter(pg_trigger::tgrelid.eq_any(relations))
                .filter(
                    pg_trigger::tgisinternal
                        .eq(false)
                        .or(pg_trigger::tgparentid.ne(0)),
                )
                .select((
                    cached_sql::<Nullable<Text>>("pg_trigger.tgqual::text"),
                    pg_trigger::tgfoid.nullable(),
                    no_oid(),
                )),
        )
        .union_all(
            pg_rewrite::table
                .filter(pg_rewrite::ev_class.eq_any(relations))
                .select((
                    cached_sql::<Nullable<Text>>(
                        "concat_ws(' ', pg_rewrite.ev_action, pg_rewrite.ev_qual)",
                    ),
                    no_oid(),
                    no_oid(),
                )),
        )
        .load(connection)
}

/// Returns each function among `oids` or named by one of `names`, every
/// `SECURITY DEFINER` and cast function too when `seeding`, beside the name
/// of its language.
fn read_functions(
    connection: &mut PgConnection,
    oids: &[u32],
    names: &[String],
    seeding: bool,
) -> Result<Vec<(PgProc, String)>, diesel::result::Error> {
    use crate::schema::pg_catalog::{pg_cast::pg_cast, pg_proc::pg_proc};

    // Hashed subqueries spare the planner estimating every array element.
    let mut query = pg_proc::table
        .filter(
            cached_sql::<Bool>(
                "(pg_proc.oid IN (SELECT unnest($1)) \
                 OR pg_proc.proname IN (SELECT unnest($2::name[])))",
            )
            .bind::<Array<Oid>, _>(oids)
            .bind::<Array<Text>, _>(names),
        )
        .select((
            PgProc::as_select(),
            cached_sql::<Text>(
                "(SELECT language.lanname::text FROM pg_catalog.pg_language AS language \
                 WHERE language.oid = pg_proc.prolang)",
            ),
        ))
        .into_boxed();
    if seeding {
        query = query.or_filter(
            pg_proc::prosecdef
                .eq(true)
                .or(pg_proc::oid.eq_any(pg_cast::table.select(pg_cast::castfunc))),
        );
    }
    // A procedure is no function a load holds, so neither is what it reaches.
    query.filter(pg_proc::prokind.ne("p")).load(connection)
}

/// Returns each operator among `oids` or named by one of `names`.
fn read_operators(
    connection: &mut PgConnection,
    oids: &[u32],
    names: &[String],
) -> Result<Vec<PgOperator>, diesel::result::Error> {
    use crate::schema::pg_catalog::pg_operator::pg_operator;

    pg_operator::table
        .filter(
            cached_sql::<Bool>(
                "(pg_operator.oid IN (SELECT unnest($1)) \
                 OR pg_operator.oprname IN (SELECT unnest($2::name[])))",
            )
            .bind::<Array<Oid>, _>(oids)
            .bind::<Array<Text>, _>(names),
        )
        .select(PgOperator::as_select())
        .load(connection)
}

impl CatalogReach {
    /// Reads every function and operator the stored expressions and
    /// triggers of `relations` and of the domains of `schemas` reach, with
    /// every `SECURITY DEFINER` function, every cast function and what those
    /// reach.
    ///
    /// A call reached brings every function or operator sharing its name,
    /// so overload resolution among the loaded ones answers as it would
    /// among the whole catalog.
    ///
    /// # Errors
    ///
    /// Returns a `diesel::result::Error` if a query fails.
    pub(crate) fn load(
        connection: &mut PgConnection,
        relations: &[u32],
        schemas: &[String],
    ) -> Result<Self, diesel::result::Error> {
        let mut frontier = Frontier::default();
        for (tree, function, operator) in seeds(connection, relations, schemas)? {
            if let Some(tree) = tree {
                frontier.tree(&tree);
            }
            frontier.function(function.unwrap_or_default());
            frontier.operator(operator.unwrap_or_default());
        }
        for name in IMPLIED_OPERATORS {
            frontier.operator_name(name);
        }

        let mut functions: Vec<PgProc> = Vec::new();
        let mut operators: Vec<PgOperator> = Vec::new();
        let mut read_function_oids: HashSet<u32> = HashSet::new();
        let mut read_operator_oids: HashSet<u32> = HashSet::new();
        let mut seeding = true;
        while seeding
            || !(frontier.pending_function_oids.is_empty()
                && frontier.pending_function_names.is_empty()
                && frontier.pending_operator_oids.is_empty()
                && frontier.pending_operator_names.is_empty())
        {
            let oids = std::mem::take(&mut frontier.pending_function_oids);
            let names = std::mem::take(&mut frontier.pending_function_names);
            if seeding || !(oids.is_empty() && names.is_empty()) {
                for (function, language) in read_functions(connection, &oids, &names, seeding)? {
                    if frontier.called_functions.contains(&function.oid) {
                        frontier.function_name(&function.proname);
                    }
                    if read_function_oids.insert(function.oid) {
                        frontier.function_oids.insert(function.oid);
                        frontier.visit_function(&function, &language);
                        functions.push(function);
                    }
                }
            }
            seeding = false;
            let oids = std::mem::take(&mut frontier.pending_operator_oids);
            let names = std::mem::take(&mut frontier.pending_operator_names);
            if !(oids.is_empty() && names.is_empty()) {
                for operator in read_operators(connection, &oids, &names)? {
                    if frontier.called_operators.contains(&operator.oid) {
                        frontier.operator_name(&operator.oprname);
                    }
                    if read_operator_oids.insert(operator.oid) {
                        frontier.operator_oids.insert(operator.oid);
                        frontier.visit_operator(&operator);
                        operators.push(operator);
                    }
                }
            }
        }
        functions.sort_unstable_by(|left, right| {
            (&left.proname, left.oid).cmp(&(&right.proname, right.oid))
        });
        operators.sort_unstable_by_key(|operator| operator.oid);
        Ok(Self {
            functions,
            operators,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tree_oids_read_each_field_and_skip_lists() {
        let tree = "({OPEXPR :opno 96 :opfuncid 65 :args ({FUNCEXPR :funcid 2282 :args <>}) \
                    :opnos (o 97 98)} {SORTGROUPCLAUSE :eqop 96 :sortop 97})";
        let functions: Vec<u32> = tree_oids(tree, &FUNCTION_FIELDS).collect();
        let operators: Vec<u32> = tree_oids(tree, &OPERATOR_FIELDS).collect();
        assert_eq!(functions, [2282]);
        assert_eq!(operators, [96, 96, 97]);
    }

    #[test]
    fn body_words_unquote_and_keep_case() {
        let body = r#"BEGIN RETURN "Auth".setting_ID('a.b') + coalesce(x$1, 0); END"#;
        assert_eq!(
            body_words(body),
            [
                "BEGIN",
                "RETURN",
                "Auth",
                "setting_ID",
                "a",
                "b",
                "coalesce",
                "x$1",
                "END"
            ]
        );
    }

    #[test]
    fn body_words_end_at_an_unclosed_quote() {
        assert_eq!(body_words(r#"f("open"#), ["f", "open"]);
    }

    #[test]
    fn body_operator_names_cover_every_substring_of_a_run() {
        let names: Vec<&str> = body_operator_names("a <-> b || c").collect();
        assert_eq!(names, ["<", "<-", "<->", "-", "->", ">", "|", "||", "|"]);
    }

    #[test]
    fn text_body_folds_unquoted_words() {
        let mut frontier = Frontier::default();
        frontier.text_body("SELECT Now()");
        let mut names: Vec<&str> = frontier
            .pending_function_names
            .iter()
            .map(String::as_str)
            .collect();
        names.sort_unstable();
        assert_eq!(names, ["Now", "SELECT", "now", "select"]);
    }
}
