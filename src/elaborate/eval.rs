use std::collections::{BTreeMap, HashMap};

use crate::ast::{BinaryOp, Expr, ExprKind, UnaryOp};
use crate::diag::{Diagnostic, DiagnosticBag};
use crate::span::Span;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConstVal {
    Int(i128),
    Bool(bool),
    Array(Vec<ConstVal>),
    Object(BTreeMap<String, ConstVal>),
}

impl ConstVal {
    pub fn as_int(&self) -> Option<i128> {
        match self {
            ConstVal::Int(v) => Some(*v),
            _ => None,
        }
    }

    pub fn as_usize(&self) -> Option<usize> {
        match self {
            ConstVal::Int(v) => usize::try_from(*v).ok(),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            ConstVal::Bool(b) => Some(*b),
            _ => None,
        }
    }

    fn type_name(&self) -> &'static str {
        match self {
            ConstVal::Int(_) => "integer",
            ConstVal::Bool(_) => "bool",
            ConstVal::Array(_) => "array",
            ConstVal::Object(_) => "object",
        }
    }

    pub fn from_json(
        val: serde_json::Value,
        span: Span,
        diags: &mut DiagnosticBag,
    ) -> Option<ConstVal> {
        match val {
            serde_json::Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    Some(ConstVal::Int(i128::from(i)))
                } else if let Some(u) = n.as_u64() {
                    Some(ConstVal::Int(i128::from(u)))
                } else {
                    diags.push(
                        Diagnostic::error(
                            "E010",
                            format!("unsupported JSON number `{n}`: only integer values are allowed"),
                            span,
                        )
                        .with_primary_label("floating-point values are not supported in compile-time data"),
                    );
                    None
                }
            }
            serde_json::Value::Bool(b) => Some(ConstVal::Bool(b)),
            serde_json::Value::Array(items) => {
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    out.push(ConstVal::from_json(item, span, diags)?);
                }
                Some(ConstVal::Array(out))
            }
            serde_json::Value::Object(map) => {
                let mut out = BTreeMap::new();
                for (k, v) in map {
                    out.insert(k, ConstVal::from_json(v, span, diags)?);
                }
                Some(ConstVal::Object(out))
            }
            serde_json::Value::String(_) => {
                diags.push(
                    Diagnostic::error(
                        "E010",
                        "unsupported JSON value: strings are not allowed in compile-time data",
                        span,
                    )
                    .with_primary_label("string value found in imported JSON"),
                );
                None
            }
            serde_json::Value::Null => {
                diags.push(
                    Diagnostic::error(
                        "E010",
                        "unsupported JSON value: `null` is not allowed in compile-time data",
                        span,
                    )
                    .with_primary_label("null value found in imported JSON"),
                );
                None
            }
        }
    }

    pub fn from_toml(
        val: toml::Value,
        span: Span,
        diags: &mut DiagnosticBag,
    ) -> Option<ConstVal> {
        match val {
            toml::Value::Integer(i) => Some(ConstVal::Int(i128::from(i))),
            toml::Value::Boolean(b) => Some(ConstVal::Bool(b)),
            toml::Value::Array(items) => {
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    out.push(ConstVal::from_toml(item, span, diags)?);
                }
                Some(ConstVal::Array(out))
            }
            toml::Value::Table(tbl) => {
                let mut out = BTreeMap::new();
                for (k, v) in tbl {
                    out.insert(k, ConstVal::from_toml(v, span, diags)?);
                }
                Some(ConstVal::Object(out))
            }
            toml::Value::Float(f) => {
                diags.push(
                    Diagnostic::error(
                        "E010",
                        format!("unsupported TOML float `{f}`: only integer values are allowed"),
                        span,
                    )
                    .with_primary_label("floating-point values are not supported in compile-time data"),
                );
                None
            }
            toml::Value::String(_) => {
                diags.push(
                    Diagnostic::error(
                        "E010",
                        "unsupported TOML value: strings are not allowed in compile-time data",
                        span,
                    )
                    .with_primary_label("string value found in imported TOML"),
                );
                None
            }
            toml::Value::Datetime(_) => {
                diags.push(
                    Diagnostic::error(
                        "E010",
                        "unsupported TOML value: datetimes are not allowed in compile-time data",
                        span,
                    )
                    .with_primary_label("datetime value found in imported TOML"),
                );
                None
            }
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct ConstEnv {
    scopes: Vec<HashMap<String, ConstVal>>,
}

impl ConstEnv {
    pub fn new() -> Self {
        Self {
            scopes: vec![HashMap::new()],
        }
    }

    pub fn push_scope(&mut self) {
        self.scopes.push(HashMap::new());
    }

    pub fn pop_scope(&mut self) {
        self.scopes.pop();
    }

    pub fn define(&mut self, name: impl Into<String>, val: ConstVal) {
        if self.scopes.is_empty() {
            self.scopes.push(HashMap::new());
        }
        if let Some(scope) = self.scopes.last_mut() {
            scope.insert(name.into(), val);
        }
    }

    pub fn get(&self, name: &str) -> Option<&ConstVal> {
        for scope in self.scopes.iter().rev() {
            if let Some(val) = scope.get(name) {
                return Some(val);
            }
        }
        None
    }
}

fn const_err(diags: &mut DiagnosticBag, span: Span, msg: impl Into<String>) -> Option<ConstVal> {
    diags.push(Diagnostic::error("E014", msg, span));
    None
}

pub fn eval_const_expr(
    expr: &Expr,
    env: &ConstEnv,
    diags: &mut DiagnosticBag,
) -> Option<ConstVal> {
    match &expr.kind {
        ExprKind::Int(v) => match i128::try_from(*v) {
            Ok(i) => Some(ConstVal::Int(i)),
            Err(_) => const_err(
                diags,
                expr.span,
                format!("integer literal `{v}` overflows compile-time signed 128-bit integer"),
            ),
        },
        ExprKind::Bool(b) => Some(ConstVal::Bool(*b)),
        ExprKind::Ident(name) => match env.get(name) {
            Some(val) => Some(val.clone()),
            None => const_err(
                diags,
                expr.span,
                format!("undefined compile-time constant `{name}`"),
            ),
        },
        ExprKind::Unary { op, expr: inner } => {
            let val = eval_const_expr(inner, env, diags)?;
            match op {
                UnaryOp::LogNot => match val {
                    ConstVal::Bool(b) => Some(ConstVal::Bool(!b)),
                    other => const_err(
                        diags,
                        expr.span,
                        format!(
                            "operator `!` requires a bool operand, found {}",
                            other.type_name()
                        ),
                    ),
                },
                UnaryOp::Neg => match val {
                    ConstVal::Int(v) => match v.checked_neg() {
                        Some(neg) => Some(ConstVal::Int(neg)),
                        None => const_err(
                            diags,
                            expr.span,
                            "integer overflow in compile-time unary negation",
                        ),
                    },
                    other => const_err(
                        diags,
                        expr.span,
                        format!(
                            "operator `-` requires an integer operand, found {}",
                            other.type_name()
                        ),
                    ),
                },
                UnaryOp::BitNot => match val {
                    ConstVal::Int(v) => Some(ConstVal::Int(!v)),
                    other => const_err(
                        diags,
                        expr.span,
                        format!(
                            "operator `~` requires an integer operand, found {}",
                            other.type_name()
                        ),
                    ),
                },
            }
        }
        ExprKind::Binary { op, lhs, rhs } => eval_binary(*op, lhs, rhs, expr.span, env, diags),
        ExprKind::Ternary {
            cond,
            then_expr,
            else_expr,
        } => {
            let c = eval_const_expr(cond, env, diags)?;
            match c {
                ConstVal::Bool(true) => eval_const_expr(then_expr, env, diags),
                ConstVal::Bool(false) => eval_const_expr(else_expr, env, diags),
                other => const_err(
                    diags,
                    cond.span,
                    format!(
                        "ternary condition must be a bool, found {}",
                        other.type_name()
                    ),
                ),
            }
        }
        ExprKind::Call { func, args } => eval_call(func, args, expr.span, env, diags),
        ExprKind::Field { base, field } => {
            let base_val = eval_const_expr(base, env, diags)?;
            match base_val {
                ConstVal::Object(map) => match map.get(field) {
                    Some(v) => Some(v.clone()),
                    None => const_err(
                        diags,
                        expr.span,
                        format!("compile-time object has no field `{field}`"),
                    ),
                },
                other => const_err(
                    diags,
                    base.span,
                    format!(
                        "field access `.{field}` requires an object, found {}",
                        other.type_name()
                    ),
                ),
            }
        }
        ExprKind::Index { base, idx } => {
            let base_val = eval_const_expr(base, env, diags)?;
            let ConstVal::Array(arr) = base_val else {
                return const_err(
                    diags,
                    base.span,
                    format!(
                        "indexing requires an array, found {}",
                        base_val.type_name()
                    ),
                );
            };
            let idx_val = eval_const_expr(idx, env, diags)?;
            let ConstVal::Int(i) = idx_val else {
                return const_err(
                    diags,
                    idx.span,
                    format!(
                        "array index must be an integer, found {}",
                        idx_val.type_name()
                    ),
                );
            };
            match usize::try_from(i).ok().and_then(|u| arr.get(u)) {
                Some(elem) => Some(elem.clone()),
                None => const_err(
                    diags,
                    expr.span,
                    format!(
                        "array index {i} is out of bounds for array of length {}",
                        arr.len()
                    ),
                ),
            }
        }
        ExprKind::MethodCall { base, method, args } => {
            if method == "len" {
                if !args.is_empty() {
                    return const_err(
                        diags,
                        expr.span,
                        format!("method `.len()` expects 0 arguments, found {}", args.len()),
                    );
                }
                let base_val = eval_const_expr(base, env, diags)?;
                match base_val {
                    ConstVal::Array(arr) => Some(ConstVal::Int(arr.len() as i128)),
                    other => const_err(
                        diags,
                        base.span,
                        format!(
                            "method `.len()` requires an array, found {}",
                            other.type_name()
                        ),
                    ),
                }
            } else {
                const_err(
                    diags,
                    expr.span,
                    format!("method `.{method}()` is not supported in compile-time expressions"),
                )
            }
        }
        _ => const_err(diags, expr.span, "expression is not a compile-time constant"),
    }
}

fn eval_binary(
    op: BinaryOp,
    lhs: &Expr,
    rhs: &Expr,
    span: Span,
    env: &ConstEnv,
    diags: &mut DiagnosticBag,
) -> Option<ConstVal> {
    match op {
        BinaryOp::LogAnd => {
            let lv = eval_const_expr(lhs, env, diags)?;
            let ConstVal::Bool(lb) = lv else {
                return const_err(
                    diags,
                    lhs.span,
                    format!(
                        "operator `&&` requires bool operands, found {}",
                        lv.type_name()
                    ),
                );
            };
            if !lb {
                return Some(ConstVal::Bool(false));
            }
            let rv = eval_const_expr(rhs, env, diags)?;
            match rv {
                ConstVal::Bool(rb) => Some(ConstVal::Bool(rb)),
                other => const_err(
                    diags,
                    rhs.span,
                    format!(
                        "operator `&&` requires bool operands, found {}",
                        other.type_name()
                    ),
                ),
            }
        }
        BinaryOp::LogOr => {
            let lv = eval_const_expr(lhs, env, diags)?;
            let ConstVal::Bool(lb) = lv else {
                return const_err(
                    diags,
                    lhs.span,
                    format!(
                        "operator `||` requires bool operands, found {}",
                        lv.type_name()
                    ),
                );
            };
            if lb {
                return Some(ConstVal::Bool(true));
            }
            let rv = eval_const_expr(rhs, env, diags)?;
            match rv {
                ConstVal::Bool(rb) => Some(ConstVal::Bool(rb)),
                other => const_err(
                    diags,
                    rhs.span,
                    format!(
                        "operator `||` requires bool operands, found {}",
                        other.type_name()
                    ),
                ),
            }
        }
        _ => {
            let lv = eval_const_expr(lhs, env, diags)?;
            let rv = eval_const_expr(rhs, env, diags)?;
            match op {
                BinaryOp::Eq => match (&lv, &rv) {
                    (ConstVal::Int(a), ConstVal::Int(b)) => Some(ConstVal::Bool(a == b)),
                    (ConstVal::Bool(a), ConstVal::Bool(b)) => Some(ConstVal::Bool(a == b)),
                    _ => const_err(
                        diags,
                        span,
                        format!(
                            "cannot compare {} and {} with `==`",
                            lv.type_name(),
                            rv.type_name()
                        ),
                    ),
                },
                BinaryOp::NotEq => match (&lv, &rv) {
                    (ConstVal::Int(a), ConstVal::Int(b)) => Some(ConstVal::Bool(a != b)),
                    (ConstVal::Bool(a), ConstVal::Bool(b)) => Some(ConstVal::Bool(a != b)),
                    _ => const_err(
                        diags,
                        span,
                        format!(
                            "cannot compare {} and {} with `!=`",
                            lv.type_name(),
                            rv.type_name()
                        ),
                    ),
                },
                BinaryOp::Add
                | BinaryOp::Sub
                | BinaryOp::Mul
                | BinaryOp::Shl
                | BinaryOp::Shr
                | BinaryOp::Lt
                | BinaryOp::LtEq
                | BinaryOp::Gt
                | BinaryOp::GtEq
                | BinaryOp::BitAnd
                | BinaryOp::BitXor
                | BinaryOp::BitOr => {
                    let (ConstVal::Int(a), ConstVal::Int(b)) = (&lv, &rv) else {
                        return const_err(
                            diags,
                            span,
                            format!(
                                "binary integer operator requires integer operands, found {} and {}",
                                lv.type_name(),
                                rv.type_name()
                            ),
                        );
                    };
                    let (a, b) = (*a, *b);
                    match op {
                        BinaryOp::Add => a
                            .checked_add(b)
                            .map(ConstVal::Int)
                            .or_else(|| const_err(diags, span, "integer overflow in `+`")),
                        BinaryOp::Sub => a
                            .checked_sub(b)
                            .map(ConstVal::Int)
                            .or_else(|| const_err(diags, span, "integer overflow in `-`")),
                        BinaryOp::Mul => a
                            .checked_mul(b)
                            .map(ConstVal::Int)
                            .or_else(|| const_err(diags, span, "integer overflow in `*`")),
                        BinaryOp::Shl => {
                            if !(0..=126).contains(&b) {
                                return const_err(
                                    diags,
                                    rhs.span,
                                    format!("shift amount `{b}` out of allowed range 0..=126"),
                                );
                            }
                            let shift = b as u32;
                            let shifted = a.wrapping_shl(shift);
                            if (shifted >> shift) != a {
                                return const_err(diags, span, "integer overflow in `<<`");
                            }
                            Some(ConstVal::Int(shifted))
                        }
                        BinaryOp::Shr => {
                            if !(0..=126).contains(&b) {
                                return const_err(
                                    diags,
                                    rhs.span,
                                    format!("shift amount `{b}` out of allowed range 0..=126"),
                                );
                            }
                            Some(ConstVal::Int(a >> (b as u32)))
                        }
                        BinaryOp::Lt => Some(ConstVal::Bool(a < b)),
                        BinaryOp::LtEq => Some(ConstVal::Bool(a <= b)),
                        BinaryOp::Gt => Some(ConstVal::Bool(a > b)),
                        BinaryOp::GtEq => Some(ConstVal::Bool(a >= b)),
                        BinaryOp::BitAnd => Some(ConstVal::Int(a & b)),
                        BinaryOp::BitXor => Some(ConstVal::Int(a ^ b)),
                        BinaryOp::BitOr => Some(ConstVal::Int(a | b)),
                        BinaryOp::Eq | BinaryOp::NotEq | BinaryOp::LogAnd | BinaryOp::LogOr => {
                            unreachable!()
                        }
                    }
                }
                BinaryOp::LogAnd | BinaryOp::LogOr => unreachable!(),
            }
        }
    }
}

fn eval_call(
    func: &str,
    args: &[Expr],
    span: Span,
    env: &ConstEnv,
    diags: &mut DiagnosticBag,
) -> Option<ConstVal> {
    match func {
        "clog2" => {
            if args.len() != 1 {
                return const_err(
                    diags,
                    span,
                    format!("`clog2` expects 1 argument, found {}", args.len()),
                );
            }
            let val = eval_const_expr(&args[0], env, diags)?;
            let ConstVal::Int(x) = val else {
                return const_err(
                    diags,
                    args[0].span,
                    format!(
                        "`clog2` expects an integer argument, found {}",
                        val.type_name()
                    ),
                );
            };
            if x < 0 {
                return const_err(
                    diags,
                    args[0].span,
                    format!("`clog2` argument must be non-negative, found {x}"),
                );
            }
            let res = if x <= 1 {
                0
            } else {
                ((x - 1) as u128).ilog2() as i128 + 1
            };
            Some(ConstVal::Int(res))
        }
        "max" | "min" => {
            if args.len() != 2 {
                return const_err(
                    diags,
                    span,
                    format!("`{func}` expects 2 arguments, found {}", args.len()),
                );
            }
            let av = eval_const_expr(&args[0], env, diags)?;
            let bv = eval_const_expr(&args[1], env, diags)?;
            let (ConstVal::Int(a), ConstVal::Int(b)) = (av, bv) else {
                return const_err(
                    diags,
                    span,
                    format!("`{func}` expects integer arguments"),
                );
            };
            let res = if func == "max" { a.max(b) } else { a.min(b) };
            Some(ConstVal::Int(res))
        }
        _ => const_err(
            diags,
            span,
            format!("unknown compile-time function `{func}`"),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ast::TopItem;
    use crate::parser::parse_str;
    use crate::span::SourceMap;

    fn parse_const_expr(expr_src: &str) -> Expr {
        let mut sm = SourceMap::new();
        let src = format!("const _X: usize = {expr_src};");
        let fid = sm.add_file("eval_test.shdl", &src);
        let mut diags = DiagnosticBag::new();
        let ast = parse_str(fid, &src, &mut diags);
        assert!(
            !diags.has_errors(),
            "parse errors for `{expr_src}`: {}",
            diags.render_all(&sm)
        );
        match ast.items.into_iter().next().unwrap() {
            TopItem::Const(c) => c.value,
            _ => panic!("expected const item"),
        }
    }

    fn eval_ok(expr_src: &str, env: &ConstEnv) -> ConstVal {
        let expr = parse_const_expr(expr_src);
        let mut diags = DiagnosticBag::new();
        let val = eval_const_expr(&expr, env, &mut diags);
        assert!(
            !diags.has_errors(),
            "unexpected eval errors for `{expr_src}`: {:?}",
            diags.items()
        );
        val.expect("expected Some(ConstVal)")
    }

    fn eval_err_code(expr_src: &str, env: &ConstEnv) -> &'static str {
        let expr = parse_const_expr(expr_src);
        let mut diags = DiagnosticBag::new();
        let val = eval_const_expr(&expr, env, &mut diags);
        assert!(val.is_none(), "expected None for `{expr_src}`");
        assert!(diags.has_errors(), "expected error for `{expr_src}`");
        diags.items()[0].code
    }

    #[test]
    fn clog2_max_min_builtins() {
        let env = ConstEnv::new();
        let expected = [
            (0, 0),
            (1, 0),
            (2, 1),
            (3, 2),
            (4, 2),
            (5, 3),
            (8, 3),
            (9, 4),
        ];
        for (input, out) in expected {
            assert_eq!(
                eval_ok(&format!("clog2({input})"), &env),
                ConstVal::Int(out),
                "clog2({input})"
            );
        }
        assert_eq!(eval_ok("max(3, 7)", &env), ConstVal::Int(7));
        assert_eq!(eval_ok("max(-5, -2)", &env), ConstVal::Int(-2));
        assert_eq!(eval_ok("min(3, 7)", &env), ConstVal::Int(3));
        assert_eq!(eval_ok("min(-5, -2)", &env), ConstVal::Int(-5));
    }

    #[test]
    fn arithmetic_shifts_bitwise_and_comparisons() {
        let env = ConstEnv::new();
        assert_eq!(eval_ok("2 + 3 * 4", &env), ConstVal::Int(14));
        assert_eq!(eval_ok("(10 - 15) * 2", &env), ConstVal::Int(-10));
        assert_eq!(eval_ok("1 << 8", &env), ConstVal::Int(256));
        assert_eq!(eval_ok("256 >> 3", &env), ConstVal::Int(32));
        assert_eq!(eval_ok("0xF0 & 0x3C", &env), ConstVal::Int(0x30));
        assert_eq!(eval_ok("0xF0 | 0x0F", &env), ConstVal::Int(0xFF));
        assert_eq!(eval_ok("0xFF ^ 0x0F", &env), ConstVal::Int(0xF0));
        assert_eq!(eval_ok("~0", &env), ConstVal::Int(-1));
        assert_eq!(eval_ok("3 < 5", &env), ConstVal::Bool(true));
        assert_eq!(eval_ok("5 <= 5", &env), ConstVal::Bool(true));
        assert_eq!(eval_ok("6 > 5", &env), ConstVal::Bool(true));
        assert_eq!(eval_ok("4 >= 5", &env), ConstVal::Bool(false));
        assert_eq!(eval_ok("4 == 4", &env), ConstVal::Bool(true));
        assert_eq!(eval_ok("4 != 5", &env), ConstVal::Bool(true));
        assert_eq!(eval_ok("true == !false", &env), ConstVal::Bool(true));
    }

    #[test]
    fn short_circuit_ternary_and_logical_ops() {
        let env = ConstEnv::new();
        // Untaken branches reference undefined identifiers and must NOT be evaluated.
        assert_eq!(eval_ok("true ? 42 : undef_var", &env), ConstVal::Int(42));
        assert_eq!(eval_ok("false ? undef_var : 99", &env), ConstVal::Int(99));
        assert_eq!(eval_ok("false && undef_var", &env), ConstVal::Bool(false));
        assert_eq!(eval_ok("true || undef_var", &env), ConstVal::Bool(true));
        assert_eq!(eval_ok("true && false", &env), ConstVal::Bool(false));
        assert_eq!(eval_ok("false || true", &env), ConstVal::Bool(true));
    }

    #[test]
    fn json_and_toml_nested_access_and_negative_coeffs() {
        let mut diags = DiagnosticBag::new();
        let json_val: serde_json::Value = serde_json::from_str(
            r#"{
                "enable": true,
                "filter": { "order": 4 },
                "coeffs": [3, -12, 25, -7]
            }"#,
        )
        .unwrap();
        let cfg = ConstVal::from_json(json_val, Span::default(), &mut diags).unwrap();
        assert!(!diags.has_errors());

        let toml_val: toml::Value = toml::from_str(
            r#"
            gain = -12
            [filter]
            order = 6
            taps = [1, -4, 8]
            "#,
        )
        .unwrap();
        let chip = ConstVal::from_toml(toml_val, Span::default(), &mut diags).unwrap();
        assert!(!diags.has_errors());

        let mut env = ConstEnv::new();
        env.define("cfg", cfg);
        env.define("chip", chip);

        assert_eq!(eval_ok("cfg.enable", &env), ConstVal::Bool(true));
        assert_eq!(eval_ok("cfg.filter.order", &env), ConstVal::Int(4));
        assert_eq!(eval_ok("cfg.coeffs[1]", &env), ConstVal::Int(-12));
        assert_eq!(eval_ok("cfg.coeffs[2]", &env), ConstVal::Int(25));
        assert_eq!(eval_ok("cfg.coeffs.len()", &env), ConstVal::Int(4));

        assert_eq!(eval_ok("chip.gain", &env), ConstVal::Int(-12));
        assert_eq!(eval_ok("chip.filter.order", &env), ConstVal::Int(6));
        assert_eq!(eval_ok("chip.filter.taps[1]", &env), ConstVal::Int(-4));
        assert_eq!(eval_ok("chip.filter.taps.len()", &env), ConstVal::Int(3));

        // Scope shadowing
        env.push_scope();
        env.define("i", ConstVal::Int(2));
        assert_eq!(eval_ok("cfg.coeffs[i]", &env), ConstVal::Int(25));
        env.pop_scope();
        assert!(env.get("i").is_none());
    }

    #[test]
    fn const_val_helper_conversions() {
        assert_eq!(ConstVal::Int(10).as_int(), Some(10));
        assert_eq!(ConstVal::Int(10).as_usize(), Some(10));
        assert_eq!(ConstVal::Int(-1).as_usize(), None);
        assert_eq!(ConstVal::Bool(true).as_bool(), Some(true));
        assert_eq!(ConstVal::Bool(true).as_int(), None);
    }

    #[test]
    fn negative_const_eval_errors() {
        let mut diags = DiagnosticBag::new();
        let json_val: serde_json::Value =
            serde_json::from_str(r#"{"coeffs": [1, 2, 3]}"#).unwrap();
        let cfg = ConstVal::from_json(json_val, Span::default(), &mut diags).unwrap();

        let mut env = ConstEnv::new();
        env.define("cfg", cfg);

        assert_eq!(eval_err_code("missing_ident", &env), "E014");
        assert_eq!(eval_err_code("cfg.coeffs[3]", &env), "E014");
        assert_eq!(eval_err_code("cfg.coeffs[-1]", &env), "E014");
        assert_eq!(eval_err_code("cfg.missing_field", &env), "E014");
        assert_eq!(eval_err_code("clog2(-1)", &env), "E014");
        assert_eq!(eval_err_code("1 << 127", &env), "E014");
        assert_eq!(eval_err_code("1 >> -1", &env), "E014");
        assert_eq!(eval_err_code("unknown_fn(1)", &env), "E014");
        assert_eq!(eval_err_code("cfg.coeffs.foo()", &env), "E014");
        assert_eq!(eval_err_code("8'hFF", &env), "E014");

        // Overflow checks
        assert_eq!(eval_ok("1 << 126", &env), ConstVal::Int(1i128 << 126));
        assert_eq!(eval_err_code("2 << 126", &env), "E014");
        assert_eq!(
            eval_err_code("340282366920938463463374607431768211455", &env),
            "E014"
        );
        env.define("MAX_I128", ConstVal::Int(i128::MAX));
        env.define("MIN_I128", ConstVal::Int(i128::MIN));
        assert_eq!(eval_err_code("MAX_I128 + 1", &env), "E014");
        assert_eq!(eval_err_code("MIN_I128 - 1", &env), "E014");
        assert_eq!(eval_err_code("MAX_I128 * 2", &env), "E014");
        assert_eq!(eval_err_code("MAX_I128 << 1", &env), "E014");
        assert_eq!(eval_err_code("-MIN_I128", &env), "E014");
        assert_eq!(eval_err_code("true + 1", &env), "E014");
    }

    #[test]
    fn negative_json_and_toml_unsupported_types() {
        for bad_json in [r#"{"x": 1.5}"#, r#"{"s": "hello"}"#, r#"{"n": null}"#] {
            let mut diags = DiagnosticBag::new();
            let v: serde_json::Value = serde_json::from_str(bad_json).unwrap();
            assert!(ConstVal::from_json(v, Span::default(), &mut diags).is_none());
            assert_eq!(diags.items()[0].code, "E010");
        }

        for bad_toml in [
            "x = 3.14",
            "s = \"hello\"",
            "dt = 2026-12-16T00:00:00Z",
        ] {
            let mut diags = DiagnosticBag::new();
            let v: toml::Value = toml::from_str(bad_toml).unwrap();
            assert!(ConstVal::from_toml(v, Span::default(), &mut diags).is_none());
            assert_eq!(diags.items()[0].code, "E010");
        }
    }
}
