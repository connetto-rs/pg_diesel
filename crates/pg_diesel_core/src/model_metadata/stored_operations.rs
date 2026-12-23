//! Aligns deparsed expression occurrences with stored catalog nodes.

use sql_traits::{
    structs::{
        CastHandle, CatalogType, ExpressionBindings, ExpressionOperations, FunctionHandle,
        OperatorHandle,
    },
    traits::{CastLike, DatabaseLike},
};
use sqlparser::ast::{BinaryOperator, Expr, FunctionArg, FunctionArgExpr, FunctionArguments};
use sqlparser_expr_eval::{
    CallArgument, CallCoercions, CallResolution, Coercion, CoercionStep, Evaluation,
    OperatorCoercions, QuantifiedCoercions, QuantifiedElements,
};

use super::{PgFunction, stored_expression::StoredExpressions};
use crate::{PgDieselDatabase, node_tree::Node};

/// One stored input conversion.
type Conversion<'database> = Coercion<CastHandle<'database, PgDieselDatabase>, CatalogType>;

/// A stored call and its argument mappings.
type Call<'database> = CallResolution<
    FunctionHandle<'database, PgDieselDatabase>,
    CastHandle<'database, PgDieselDatabase>,
    CatalogType,
>;

/// Reads an unsigned catalog field.
fn number(node: &Node<'_>, field: &str) -> Option<u32> {
    node.field(field)?.atom()?.parse().ok()
}

/// Returns the function a stored call names by OID.
fn called_function<'database>(
    node: &Node<'_>,
    database: &'database PgDieselDatabase,
) -> Option<&'database PgFunction> {
    database
        .ingestion()
        .as_deref()?
        .function(number(node, "funcid")?)
}

/// Returns a node's result type and modifier.
fn result_type(node: &Node<'_>) -> Option<(u32, i32)> {
    let (field, modifier) = match node.kind()? {
        "VAR" => ("vartype", "vartypmod"),
        "CONST" => ("consttype", "consttypmod"),
        "PARAM" => ("paramtype", "paramtypmod"),
        "FUNCEXPR" => ("funcresulttype", ""),
        "OPEXPR" => ("opresulttype", ""),
        "RELABELTYPE" | "COERCETODOMAIN" | "COERCEVIAIO" | "ARRAYCOERCEEXPR" => {
            ("resulttype", "resulttypmod")
        }
        "COERCETODOMAINVALUE" | "CASETESTEXPR" => ("typeId", "typeMod"),
        "ARRAYEXPR" => ("array_typeid", ""),
        "COALESCEEXPR" => ("coalescetype", ""),
        "CASEEXPR" => ("casetype", ""),
        "MINMAXEXPR" => ("minmaxtype", ""),
        "NULLTEST" | "BOOLEANTEST" | "BOOLEXPR" | "DISTINCTEXPR" | "SCALARARRAYOPEXPR" => {
            return Some((16, -1));
        }
        _ => return None,
    };
    Some((
        number(node, field)?,
        node.field(modifier)
            .and_then(Node::atom)
            .and_then(|value| value.parse().ok())
            .unwrap_or(-1),
    ))
}

/// Returns a node's ordered arguments.
fn arguments<'node, 'text>(node: &'node Node<'text>) -> &'node [Node<'text>] {
    node.field("args").and_then(Node::list).unwrap_or(&[])
}

/// Extracts a written function input.
fn function_argument(argument: &FunctionArg) -> Option<&Expr> {
    match argument {
        FunctionArg::Unnamed(FunctionArgExpr::Expr(expression))
        | FunctionArg::Named {
            arg: FunctionArgExpr::Expr(expression),
            ..
        }
        | FunctionArg::ExprNamed {
            arg: FunctionArgExpr::Expr(expression),
            ..
        } => Some(expression),
        _ => None,
    }
}

/// Binds stored function arguments in both written and parameter order.
fn bind_call<'database>(
    stored: &StoredExpressions,
    expression: &Expr,
    node: &Node<'_>,
    database: &'database PgDieselDatabase,
    bindings: &mut ExpressionBindings<'database, PgDieselDatabase>,
) -> Option<Call<'database>> {
    let Expr::Function(function) = expression else {
        return None;
    };
    let FunctionArguments::List(written) = &function.args else {
        return None;
    };
    let children = arguments(node);
    if written.args.len() != children.len() {
        return None;
    }
    let function = called_function(node, database)?;
    let named = children
        .iter()
        .any(|child| child.kind() == Some("NAMEDARGEXPR"));
    let mut parameters =
        (named || children.len() != function.model().proargtypes.len()).then(|| {
            function
                .model()
                .proargtypes
                .iter()
                .map(|oid| CallArgument::Default(Evaluation::unknown(stored.identity(*oid, -1))))
                .collect::<Vec<_>>()
        });
    let mut conversions = Vec::with_capacity(children.len());
    for (position, (written, child)) in written.args.iter().zip(children).enumerate() {
        let (child, parameter) = if child.kind() == Some("NAMEDARGEXPR") {
            (
                child.field("arg")?,
                usize::try_from(number(child, "argnumber")?).ok()?,
            )
        } else {
            (child, position)
        };
        if let Some(parameters) = &mut parameters {
            *parameters.get_mut(parameter)? = CallArgument::Written(position);
        }
        conversions.push(bind(
            stored,
            function_argument(written)?,
            child,
            database,
            bindings,
        ));
    }
    Some(CallResolution::Function(CallCoercions {
        function: FunctionHandle::new(function),
        arguments: conversions,
        parameters,
    }))
}

/// Checks a known integer against the server's machine-endian `Datum` bytes.
#[expect(
    clippy::big_endian_bytes,
    reason = "the PostgreSQL server can use either byte order"
)]
fn integer_constant(node: &Node<'_>, expected: i32) -> bool {
    if node.kind() != Some("CONST") || number(node, "consttype") != Some(23) {
        return false;
    }
    let Some(parts) = node.field("constvalue").and_then(Node::list) else {
        return false;
    };
    let Some(bytes) = parts
        .get(1)
        .and_then(Node::list)
        .filter(|bytes| matches!(bytes.len(), 4 | 8))
    else {
        return false;
    };
    let matches = |expected: &[u8]| {
        bytes.iter().zip(expected).all(|(node, expected)| {
            node.atom()
                .and_then(|value| value.parse::<i16>().ok())
                .filter(|value| (-128..=255).contains(value))
                .and_then(|value| u8::try_from(value.rem_euclid(256)).ok())
                == Some(*expected)
        })
    };
    if bytes.len() == 4 {
        matches(&expected.to_le_bytes()) || matches(&expected.to_be_bytes())
    } else {
        matches(&i64::from(expected).to_le_bytes()) || matches(&i64::from(expected).to_be_bytes())
    }
}

/// Captures a function conversion without relying on a surviving cast row.
fn function_conversion<'database>(
    stored: &StoredExpressions,
    node: &Node<'_>,
    database: &'database PgDieselDatabase,
    modifier: Option<i32>,
) -> Option<Conversion<'database>> {
    let function = called_function(node, database)?;
    let children = arguments(node);
    let arity = match function.model().proargtypes.len() {
        1 => sqlparser_expr_eval::CastFunctionArity::Value,
        2 => sqlparser_expr_eval::CastFunctionArity::ValueAndTypeModifier,
        3 => sqlparser_expr_eval::CastFunctionArity::ValueTypeModifierAndExplicitFlag,
        _ => return None,
    };
    if children.len() != function.model().proargtypes.len() {
        return None;
    }
    let modifier = if let Some(argument) = children.get(1) {
        modifier
            .filter(|modifier| integer_constant(argument, *modifier))
            .or_else(|| integer_constant(argument, -1).then_some(-1))?
    } else {
        -1
    };
    let (source, _) = result_type(children.first()?)?;
    let (target, _) = result_type(node)?;
    let cast = CastHandle::from_function(
        FunctionHandle::new(function),
        arity,
        stored.identity(source, -1)?,
        stored.identity(target, -1)?,
    );
    let step = if modifier < 0 {
        CoercionStep::Function(cast)
    } else {
        CoercionStep::LengthCoercion {
            cast,
            typmod: modifier,
        }
    };
    Some(Coercion {
        target: stored.identity(target, modifier)?,
        steps: vec![step],
    })
}

/// Builds a conversion captured by a coercion node.
fn conversion<'database>(
    stored: &StoredExpressions,
    node: &Node<'_>,
    database: &'database PgDieselDatabase,
    modifier_hint: Option<i32>,
) -> Option<Conversion<'database>> {
    if node.kind() == Some("FUNCEXPR") {
        return function_conversion(stored, node, database, modifier_hint);
    }
    let (target, modifier) = result_type(node)?;
    let identity = stored.identity(target, modifier)?;
    if node.kind() == Some("ARRAYCOERCEEXPR") {
        return Some(Coercion {
            target: identity,
            steps: vec![CoercionStep::Array {
                element: placeholder_conversion(stored, node.field("elemexpr")?, database)?,
            }],
        });
    }
    let argument = node.field("arg").or_else(|| arguments(node).first())?;
    let (source, _) = result_type(argument)?;
    let source_name = stored.operand(source, -1);
    let target_name = stored.operand(target, -1);
    let sql_traits::structs::OperandType::Known {
        type_name: source_name,
        ..
    } = source_name
    else {
        return None;
    };
    let sql_traits::structs::OperandType::Known {
        type_name: target_name,
        ..
    } = target_name
    else {
        return None;
    };
    let kind = node.kind()?;
    if kind == "COERCETODOMAIN" {
        let sqlparser_expr_eval::Type::Catalog(domain) = identity.clone() else {
            return None;
        };
        return Some(Coercion {
            target: identity,
            steps: vec![CoercionStep::DomainCheck { domain }],
        });
    }
    if kind == "RELABELTYPE" && stored.domain_base(source) == Some(target) {
        return Some(Coercion {
            target: identity.clone(),
            steps: vec![CoercionStep::DomainToBase { base: identity }],
        });
    }
    let cast = database.casts()?.find(|cast| {
        cast.source_type(database) == source_name && cast.target_type(database) == target_name
    });
    let step = match (kind, cast) {
        ("RELABELTYPE", Some(cast)) => CoercionStep::Relabel(CastHandle::new(cast, database)),
        ("COERCEVIAIO", Some(cast)) => CoercionStep::InOut(CastHandle::new(cast, database)),
        ("COERCEVIAIO", None) => CoercionStep::AutomaticInOut {
            target: identity.clone(),
        },
        _ => return None,
    };
    Some(Coercion {
        target: identity,
        steps: vec![step],
    })
}

/// A stored comparison and its operand conversions.
type Comparison<'database> = OperatorCoercions<
    OperatorHandle<'database, PgDieselDatabase>,
    CastHandle<'database, PgDieselDatabase>,
    CatalogType,
>;

/// Reads conversions above a stored element or case-subject placeholder.
fn placeholder_conversion<'database>(
    stored: &StoredExpressions,
    node: &Node<'_>,
    database: &'database PgDieselDatabase,
) -> Option<Conversion<'database>> {
    if node.kind() == Some("CASETESTEXPR") {
        let (oid, modifier) = result_type(node)?;
        return Some(Coercion {
            target: stored.identity(oid, modifier)?,
            steps: Vec::new(),
        });
    }
    let child = node.field("arg").or_else(|| arguments(node).first())?;
    let mut plan = conversion(stored, node, database, None)?;
    let mut steps = placeholder_conversion(stored, child, database)?.steps;
    steps.append(&mut plan.steps);
    plan.steps = steps;
    Some(plan)
}

/// Binds the conditions and results of a stored `CASE`.
fn bind_case<'database>(
    stored: &StoredExpressions,
    expression: &Expr,
    node: &Node<'_>,
    database: &'database PgDieselDatabase,
    bindings: &mut ExpressionBindings<'database, PgDieselDatabase>,
) -> Option<Vec<Option<Comparison<'database>>>> {
    let Expr::Case {
        operand,
        conditions,
        else_result,
        ..
    } = expression
    else {
        return None;
    };
    let children = arguments(node);
    if children.len() != conditions.len() {
        return None;
    }
    let mut comparisons = operand
        .as_ref()
        .map(|_| Vec::with_capacity(conditions.len()));
    if let Some(operand) = operand
        && let Some(child) = node.field("arg")
    {
        bind(stored, operand, child, database, bindings);
    }
    for (condition, child) in conditions.iter().zip(children) {
        if let Some(comparisons) = &mut comparisons {
            let comparison = (|| {
                let test = child.field("expr")?;
                if test.kind() != Some("OPEXPR") {
                    return None;
                }
                let [subject, value] = arguments(test) else {
                    return None;
                };
                let operator = database
                    .operators()?
                    .find(|operator| Some(operator.oid()) == number(test, "opno"))?;
                Some(OperatorCoercions {
                    operator: OperatorHandle::new(operator),
                    left: Some(placeholder_conversion(stored, subject, database)?),
                    right: bind(stored, &condition.condition, value, database, bindings),
                })
            })();
            comparisons.push(comparison);
        } else if let Some(test) = child.field("expr") {
            bind(stored, &condition.condition, test, database, bindings);
        }
        if let Some(result) = child.field("result") {
            bind(stored, &condition.result, result, database, bindings);
        }
    }
    if let Some(expression) = else_result
        && let Some(child) = node.field("defresult")
    {
        bind(stored, expression, child, database, bindings);
    }
    comparisons
}

/// Removes parentheses without changing the stored occurrence.
fn unparenthesized(mut expression: &Expr) -> &Expr {
    while let Expr::Nested(inner) = expression {
        expression = inner;
    }
    expression
}

/// Binds an input and the implicit conversions omitted from its printed syntax.
fn bind<'database>(
    stored: &StoredExpressions,
    expression: &Expr,
    node: &Node<'_>,
    database: &'database PgDieselDatabase,
    bindings: &mut ExpressionBindings<'database, PgDieselDatabase>,
) -> Option<Conversion<'database>> {
    bind_root(stored, expression, node, database, bindings, None)
}

/// Preserves hidden output conversions, including a declared root modifier.
pub(super) fn bind_root<'database>(
    stored: &StoredExpressions,
    expression: &Expr,
    node: &Node<'_>,
    database: &'database PgDieselDatabase,
    bindings: &mut ExpressionBindings<'database, PgDieselDatabase>,
    modifier: Option<i32>,
) -> Option<Conversion<'database>> {
    let (target, _) = result_type(node)?;
    let format = match node.kind()? {
        "FUNCEXPR" => "funcformat",
        "RELABELTYPE" => "relabelformat",
        "COERCETODOMAIN" => "coercionformat",
        "COERCEVIAIO" | "ARRAYCOERCEEXPR" => "coerceformat",
        _ => "",
    };
    let visible = matches!(unparenthesized(expression), Expr::Cast { data_type, .. }
        if stored.written_type_matches(data_type, target));
    if number(node, format) == Some(2) && !visible {
        let child = node.field("arg").or_else(|| arguments(node).first())?;
        let mut plan = conversion(stored, node, database, modifier)?;
        let inner = bind_root(
            stored,
            expression,
            child,
            database,
            bindings,
            stored.domain_modifier(target),
        )?;
        let mut steps = inner.steps;
        steps.append(&mut plan.steps);
        plan.steps = steps;
        return Some(plan);
    }
    bind_expression(stored, expression, node, database, bindings)
}

/// Binds matching syntax and returns its stored result identity.
#[expect(
    clippy::too_many_lines,
    reason = "Each stored node form is paired with its deparsed syntax."
)]
fn bind_expression<'database>(
    stored: &StoredExpressions,
    expression: &Expr,
    node: &Node<'_>,
    database: &'database PgDieselDatabase,
    bindings: &mut ExpressionBindings<'database, PgDieselDatabase>,
) -> Option<Conversion<'database>> {
    let (oid, modifier) = result_type(node)?;
    let mut operations = ExpressionOperations::new(stored.operand(oid, modifier));
    bindings.insert(
        expression,
        ExpressionOperations::new(sql_traits::structs::OperandType::Unknown),
    );
    if let Expr::Nested(inner) = expression {
        bindings.insert(expression, operations);
        return bind(stored, inner, node, database, bindings);
    }
    let children = arguments(node);
    match (expression, node.kind()?) {
        (
            Expr::AnyOp { left, right, .. } | Expr::AllOp { left, right, .. },
            "SCALARARRAYOPEXPR",
        ) if children.len() == 2 => {
            let left = bind(stored, left, &children[0], database, bindings);
            let array_expression = unparenthesized(right);
            let (array, elements) = if let Expr::Array(array) = array_expression
                && children[1].kind() == Some("ARRAYEXPR")
            {
                let elements = children[1].field("elements")?.list()?;
                if array.elem.len() != elements.len() {
                    return None;
                }
                let (array_type, modifier) = result_type(&children[1])?;
                bindings.insert(
                    right,
                    ExpressionOperations::new(stored.operand(array_type, modifier)),
                );
                bindings.insert(
                    array_expression,
                    ExpressionOperations::new(stored.operand(array_type, modifier)),
                );
                let conversions = array
                    .elem
                    .iter()
                    .zip(elements)
                    .map(|(expression, node)| bind(stored, expression, node, database, bindings))
                    .collect();
                (None, QuantifiedElements::Constructor(conversions))
            } else {
                (
                    bind(stored, right, &children[1], database, bindings),
                    QuantifiedElements::Whole,
                )
            };
            let (array_type, array_modifier) = result_type(&children[1])?;
            let element = stored.element_identity(array_type, array_modifier)?;
            if let Some(operator) = database
                .operators()?
                .find(|operator| Some(operator.oid()) == number(node, "opno"))
            {
                operations = operations.with_quantified(QuantifiedCoercions::Scalar {
                    comparison: OperatorCoercions {
                        operator: OperatorHandle::new(operator),
                        left,
                        right: Some(Coercion {
                            target: element,
                            steps: Vec::new(),
                        }),
                    },
                    elements,
                    array,
                });
            }
        }
        (
            Expr::BinaryOp { left, right, .. }
            | Expr::IsDistinctFrom(left, right)
            | Expr::IsNotDistinctFrom(left, right),
            "OPEXPR" | "DISTINCTEXPR",
        ) if children.len() == 2 => {
            let left = bind(stored, left, &children[0], database, bindings);
            let right = bind(stored, right, &children[1], database, bindings);
            if let Some(operator) = database
                .operators()?
                .find(|operator| Some(operator.oid()) == number(node, "opno"))
            {
                operations = operations.with_operator(OperatorCoercions {
                    operator: OperatorHandle::new(operator),
                    left,
                    right,
                });
            }
        }
        (Expr::UnaryOp { expr, .. }, "OPEXPR") if children.len() == 1 => {
            let right = bind(stored, expr, &children[0], database, bindings);
            if let Some(operator) = database
                .operators()?
                .find(|operator| Some(operator.oid()) == number(node, "opno"))
            {
                operations = operations.with_operator(OperatorCoercions {
                    operator: OperatorHandle::new(operator),
                    left: None,
                    right,
                });
            }
        }
        (Expr::Function(_), "FUNCEXPR") => {
            operations =
                operations.with_call(bind_call(stored, expression, node, database, bindings)?);
        }
        (Expr::Case { .. }, "CASEEXPR") => {
            if let Some(comparisons) = bind_case(stored, expression, node, database, bindings) {
                operations = operations.with_case_comparisons(comparisons);
            }
        }
        (Expr::Function(function), "COALESCEEXPR" | "MINMAXEXPR") => {
            if let FunctionArguments::List(written) = &function.args
                && written.args.len() == children.len()
            {
                for (written, child) in written.args.iter().zip(children) {
                    if let Some(input) = function_argument(written) {
                        bind(stored, input, child, database, bindings);
                    }
                }
            }
        }
        (Expr::Cast { expr, .. }, "CONST") => {
            operations = operations.with_explicit_cast(Coercion {
                target: stored.identity(oid, modifier)?,
                steps: vec![CoercionStep::LiteralInput {
                    type_name: stored.identity(oid, modifier)?,
                }],
            });
            bindings.insert(
                expr,
                ExpressionOperations::new(sql_traits::structs::OperandType::UntypedLiteral),
            );
        }
        (
            Expr::Cast {
                expr, data_type, ..
            },
            "FUNCEXPR" | "RELABELTYPE" | "COERCETODOMAIN" | "COERCEVIAIO" | "ARRAYCOERCEEXPR",
        ) => {
            let child = node.field("arg").or_else(|| children.first())?;
            let inner = bind_root(
                stored,
                expr,
                child,
                database,
                bindings,
                stored.domain_modifier(oid),
            )?;
            let modifier = sqlparser_expr_eval::builtin_type(data_type)
                .map(sql_values::postgres::BuiltinType::typmod);
            let mut plan = conversion(stored, node, database, modifier)?;
            let mut steps = inner.steps;
            steps.append(&mut plan.steps);
            plan.steps = steps;
            operations = operations.with_explicit_cast(plan);
        }
        (
            Expr::BinaryOp {
                op: BinaryOperator::And | BinaryOperator::Or,
                ..
            },
            "BOOLEXPR",
        ) => {
            let mut inputs = Vec::new();
            boolean_inputs(expression, node.field("boolop")?.atom()?, &mut inputs);
            if inputs.len() == children.len() {
                for (input, child) in inputs.into_iter().zip(children) {
                    bind(stored, input, child, database, bindings);
                }
            }
        }
        (Expr::UnaryOp { expr, .. }, "BOOLEXPR") if children.len() == 1 => {
            bind(stored, expr, &children[0], database, bindings);
        }
        (
            Expr::IsNull { expr, .. }
            | Expr::IsNotNull { expr, .. }
            | Expr::IsTrue(expr)
            | Expr::IsNotTrue(expr)
            | Expr::IsFalse(expr)
            | Expr::IsNotFalse(expr)
            | Expr::IsUnknown(expr)
            | Expr::IsNotUnknown(expr),
            "NULLTEST" | "BOOLEANTEST",
        ) => {
            bind(stored, expr, node.field("arg")?, database, bindings);
        }
        (Expr::Array(array), "ARRAYEXPR") => {
            let elements = node.field("elements")?.list()?;
            if array.elem.len() == elements.len() {
                for (input, child) in array.elem.iter().zip(elements) {
                    bind(stored, input, child, database, bindings);
                }
            }
        }
        _ => {}
    }
    bindings.insert(expression, operations);
    Some(Coercion {
        target: stored.identity(oid, modifier)?,
        steps: Vec::new(),
    })
}

/// Flattens the associative boolean grouping emitted by `pg_get_expr`.
fn boolean_inputs<'expression>(
    expression: &'expression Expr,
    operation: &str,
    inputs: &mut Vec<&'expression Expr>,
) {
    match expression {
        Expr::Nested(inner) => boolean_inputs(inner, operation, inputs),
        Expr::BinaryOp { left, op, right }
            if matches!(
                (operation, op),
                ("and", BinaryOperator::And) | ("or", BinaryOperator::Or)
            ) =>
        {
            boolean_inputs(left, operation, inputs);
            boolean_inputs(right, operation, inputs);
        }
        _ => inputs.push(expression),
    }
}

#[cfg(test)]
mod tests {
    use super::integer_constant;
    use crate::node_tree::parse;

    /// Datum sign extension distinguishes the two machine byte orders.
    #[test]
    fn integer_datums_preserve_full_width_and_sign() {
        for bytes in ["6 0 8 0 0 0 0 0", "0 0 0 0 0 8 0 6", "6 0 8 0", "0 8 0 6"] {
            let text = format!("{{CONST :consttype 23 :constvalue 4 [ {bytes} ]}}");
            let node = parse(&text).expect("datum");
            assert!(integer_constant(&node, 524294));
            assert!(!integer_constant(&node, 0));
        }
        let node = parse("{CONST :consttype 23 :constvalue 4 [ -1 -1 -1 -1 -1 -1 -1 -1 ]}")
            .expect("negative datum");
        assert!(integer_constant(&node, -1));
    }
}
