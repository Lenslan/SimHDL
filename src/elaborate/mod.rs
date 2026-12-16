pub mod eval;
pub mod lower;
pub mod types;

use std::collections::{HashMap, HashSet};

use crate::ast::{
    BinaryOp, EnumDecl, Expr, ExprKind, ModuleDecl, ModuleItem, ParamDecl, Pattern, PortBinding,
    RegNext, Stmt, TopItem, TypeExpr, UnaryOp,
};
use crate::diag::{Diagnostic, DiagnosticBag};
use crate::elaborate::eval::{eval_const_expr, ConstEnv, ConstVal};
use crate::elaborate::lower::{lower_module, ResolvedPort};
use crate::ir::{DesignIr, EnumIr, ModuleIr, ParamIr};
use crate::loader::LoadedProgram;
use crate::span::{FileId, SourceMap, Span};

const MAX_SPECIALIZATION_DEPTH: usize = 64;

/// Shared context across module specializations during elaboration.
pub(crate) struct Elaborator<'a> {
    pub program: &'a LoadedProgram,
    pub sm: &'a SourceMap,
    pub file_envs: HashMap<FileId, ConstEnv>,
    pub enums: HashMap<String, EnumIr>,
    pub diags: &'a mut DiagnosticBag,
    active_stack: Vec<(String, Vec<i128>)>,
    cache: HashMap<(String, Vec<i128>), CachedModule>,
    specialized: Vec<SpecializedModule>,
    next_spec_id: usize,
}

#[derive(Debug, Clone)]
pub(crate) struct CachedModule {
    pub temp_name: String,
    pub ports: Vec<ResolvedPort>,
}

struct SpecializedModule {
    raw_name: String,
    temp_name: String,
    param_vals: Vec<i128>,
    is_parameterizable: bool,
    ir: ModuleIr,
}

impl<'a> Elaborator<'a> {
    /// Specializes and elaborates a module for the given parameter values.
    /// Children are always elaborated before parents (post-order).
    pub(crate) fn specialize_module(
        &mut self,
        raw_name: &str,
        param_vals: Vec<i128>,
        call_span: Span,
    ) -> Option<CachedModule> {
        let key = (raw_name.to_string(), param_vals);

        if let Some(pos) = self.active_stack.iter().position(|k| k == &key) {
            let mut chain: Vec<String> = self.active_stack[pos..]
                .iter()
                .map(|(n, _)| n.clone())
                .collect();
            chain.push(raw_name.to_string());
            self.diags.push(
                Diagnostic::error(
                    "E100",
                    format!(
                        "recursive module instantiation cycle detected: {}",
                        chain.join(" -> ")
                    ),
                    call_span,
                )
                .with_primary_label("cyclic instantiation here"),
            );
            return None;
        }

        if self.active_stack.len() >= MAX_SPECIALIZATION_DEPTH {
            self.diags.push(
                Diagnostic::error(
                    "E100",
                    format!(
                        "module specialization depth limit ({MAX_SPECIALIZATION_DEPTH}) exceeded while specializing `{raw_name}`"
                    ),
                    call_span,
                )
                .with_primary_label("possible non-terminating parameterized recursion"),
            );
            return None;
        }

        if let Some(cached) = self.cache.get(&key) {
            return Some(cached.clone());
        }

        let program = self.program;
        let Some((mod_fid, mod_decl)) = program.modules.get(raw_name) else {
            self.diags.push(
                Diagnostic::error(
                    "E100",
                    format!("unknown module `{raw_name}`"),
                    call_span,
                )
                .with_primary_label("module not found"),
            );
            return None;
        };
        let mod_fid = *mod_fid;

        let mut mod_env = self
            .file_envs
            .get(&mod_fid)
            .cloned()
            .unwrap_or_else(ConstEnv::new);
        mod_env.push_scope();

        let mut param_summary = Vec::with_capacity(mod_decl.params.len());
        for (p, &v) in mod_decl.params.iter().zip(key.1.iter()) {
            mod_env.define(p.name.clone(), ConstVal::Int(v));
            param_summary.push((p.name.clone(), v));
        }

        let spec_id = self.next_spec_id;
        self.next_spec_id += 1;
        let temp_name = format!("__spec_{spec_id}_{raw_name}");

        let candidate_param_generic = is_verilog_parameterizable(mod_decl, program);

        self.active_stack.push(key.clone());
        let (ir, resolved_ports, still_param_generic) = lower_module(
            self,
            mod_fid,
            mod_decl,
            &temp_name,
            param_summary,
            mod_env,
            candidate_param_generic,
        );
        self.active_stack.pop();

        let cached = CachedModule {
            temp_name: temp_name.clone(),
            ports: resolved_ports,
        };
        let param_vals = key.1.clone();
        self.cache.insert(key, cached.clone());
        self.specialized.push(SpecializedModule {
            raw_name: raw_name.to_string(),
            temp_name,
            param_vals,
            is_parameterizable: candidate_param_generic && still_param_generic,
            ir,
        });

        Some(cached)
    }

    /// Binds module or bundle parameter arguments (with defaults evaluated in `def_fid`'s scope).
    pub(crate) fn bind_params(
        &mut self,
        kind_label: &str,
        item_name: &str,
        def_fid: FileId,
        params: &[ParamDecl],
        arg_vals: &[i128],
        call_span: Span,
    ) -> Option<Vec<i128>> {
        if arg_vals.len() > params.len() {
            self.diags.push(
                Diagnostic::error(
                    "E100",
                    format!(
                        "{kind_label} `{item_name}` expects at most {} parameter(s), found {}",
                        params.len(),
                        arg_vals.len()
                    ),
                    call_span,
                )
                .with_primary_label("too many parameters"),
            );
            return None;
        }

        let mut env = self
            .file_envs
            .get(&def_fid)
            .cloned()
            .unwrap_or_else(ConstEnv::new);
        env.push_scope();

        let mut bound = Vec::with_capacity(params.len());
        let mut ok = true;
        for (idx, param) in params.iter().enumerate() {
            let val = if let Some(&v) = arg_vals.get(idx) {
                Some(v)
            } else if let Some(def_expr) = &param.default {
                match eval_const_expr(def_expr, &env, self.diags) {
                    Some(ConstVal::Int(v)) => Some(v),
                    Some(_) => {
                        self.diags.push(
                            Diagnostic::error(
                                "E100",
                                format!(
                                    "default value for parameter `{}` of {kind_label} `{item_name}` must be an integer",
                                    param.name
                                ),
                                def_expr.span,
                            )
                            .with_primary_label("expected integer default"),
                        );
                        None
                    }
                    None => None,
                }
            } else {
                self.diags.push(
                    Diagnostic::error(
                        "E100",
                        format!(
                            "missing required parameter `{}` for {kind_label} `{item_name}`",
                            param.name
                        ),
                        call_span,
                    )
                    .with_primary_label("missing parameter value"),
                );
                None
            };

            if let Some(v) = val {
                env.define(param.name.clone(), ConstVal::Int(v));
                bound.push(v);
            } else {
                ok = false;
            }
        }

        if ok {
            Some(bound)
        } else {
            None
        }
    }

    fn finish(mut self, top_temp_name: &str) -> DesignIr {
        let mut counts: HashMap<String, usize> = HashMap::new();
        let mut all_param_generic: HashMap<String, bool> = HashMap::new();
        for spec in &self.specialized {
            *counts.entry(spec.raw_name.clone()).or_insert(0) += 1;
            let entry = all_param_generic.entry(spec.raw_name.clone()).or_insert(true);
            *entry &= spec.is_parameterizable;
        }

        // For Verilog-parameterizable modules whose defaults exist but weren't instantiated directly,
        // try lowering a canonical default specialization so the emitted Verilog has default widths/values.
        let param_generic_names: Vec<String> = all_param_generic
            .iter()
            .filter(|&(_, &ok)| ok)
            .map(|(name, _)| name.clone())
            .collect();

        let mut canonical_defaults: HashMap<String, Vec<ParamIr>> = HashMap::new();
        let mut canonical_irs: HashMap<String, ModuleIr> = HashMap::new();

        for raw_name in &param_generic_names {
            let program = self.program;
            let Some((mod_fid, mod_decl)) = program.modules.get(raw_name.as_str()) else {
                continue;
            };
            let mod_fid = *mod_fid;
            let first_vals = self
                .specialized
                .iter()
                .find(|s| s.raw_name == *raw_name)
                .map(|s| s.param_vals.clone())
                .unwrap_or_default();

            let (param_irs, all_had_defaults) = self.eval_module_param_defaults(
                mod_fid,
                &mod_decl.params,
                &first_vals,
            );
            let default_vals: Vec<i128> = param_irs.iter().map(|p| p.default_val).collect();
            canonical_defaults.insert(raw_name.clone(), param_irs);

            if let Some(existing) = self
                .specialized
                .iter()
                .find(|s| s.raw_name == *raw_name && s.param_vals == default_vals)
            {
                canonical_irs.insert(raw_name.clone(), existing.ir.clone());
            } else if all_had_defaults {
                if let Some(canon_ir) =
                    self.try_lower_canonical_default(raw_name, mod_fid, mod_decl, &default_vals)
                {
                    canonical_irs.insert(raw_name.clone(), canon_ir);
                }
            }
        }

        // Map each temp_name -> (final_module_name, Option<param_args_for_inst>)
        type RewriteTarget = (String, Option<Vec<(String, i128)>>);
        let mut rewrite_map: HashMap<String, RewriteTarget> =
            HashMap::with_capacity(self.specialized.len());
        for spec in &self.specialized {
            if all_param_generic.get(&spec.raw_name).copied().unwrap_or(false) {
                rewrite_map.insert(
                    spec.temp_name.clone(),
                    (spec.raw_name.clone(), Some(spec.ir.param_summary.clone())),
                );
            } else {
                let final_name = if counts[&spec.raw_name] <= 1 {
                    spec.raw_name.clone()
                } else {
                    format_specialized_name(&spec.raw_name, &spec.ir.param_summary)
                };
                rewrite_map.insert(spec.temp_name.clone(), (final_name, None));
            }
        }

        let mut emitted_generic: HashSet<String> = HashSet::new();
        let mut modules: Vec<ModuleIr> = Vec::with_capacity(self.specialized.len());
        for spec in self.specialized {
            let is_generic = all_param_generic.get(&spec.raw_name).copied().unwrap_or(false);
            let mut ir = if is_generic {
                if !emitted_generic.insert(spec.raw_name.clone()) {
                    continue;
                }
                let mut ir = canonical_irs
                    .remove(&spec.raw_name)
                    .unwrap_or(spec.ir);
                if let Some(params) = canonical_defaults.remove(&spec.raw_name) {
                    ir.param_summary = params
                        .iter()
                        .map(|p| (p.name.clone(), p.default_val))
                        .collect();
                    ir.params = params;
                }
                ir.name = spec.raw_name;
                ir
            } else {
                let mut ir = spec.ir;
                if let Some((final_name, _)) = rewrite_map.get(&spec.temp_name) {
                    ir.name = final_name.clone();
                }
                ir.params.clear();
                ir
            };

            for inst in &mut ir.instances {
                if let Some((final_mod, param_args)) = rewrite_map.get(&inst.module_name) {
                    inst.module_name = final_mod.clone();
                    inst.param_args = param_args.clone().unwrap_or_default();
                }
            }
            modules.push(ir);
        }

        let top = rewrite_map
            .get(top_temp_name)
            .map(|(name, _)| name.clone())
            .unwrap_or_else(|| top_temp_name.to_string());

        DesignIr { top, modules }
    }

    fn eval_module_param_defaults(
        &self,
        def_fid: FileId,
        params: &[ParamDecl],
        fallback_vals: &[i128],
    ) -> (Vec<ParamIr>, bool) {
        let mut env = self
            .file_envs
            .get(&def_fid)
            .cloned()
            .unwrap_or_else(ConstEnv::new);
        env.push_scope();
        let mut scratch_diags = DiagnosticBag::new();
        let mut out = Vec::with_capacity(params.len());
        let mut all_had_defaults = true;
        for (i, p) in params.iter().enumerate() {
            let val = if let Some(def_expr) = &p.default {
                match eval_const_expr(def_expr, &env, &mut scratch_diags) {
                    Some(ConstVal::Int(v)) => v,
                    _ => {
                        all_had_defaults = false;
                        fallback_vals.get(i).copied().unwrap_or(0)
                    }
                }
            } else {
                all_had_defaults = false;
                fallback_vals.get(i).copied().unwrap_or(0)
            };
            env.define(p.name.clone(), ConstVal::Int(val));
            out.push(ParamIr {
                name: p.name.clone(),
                default_val: val,
                span: p.span,
            });
        }
        (out, all_had_defaults)
    }

    fn try_lower_canonical_default(
        &mut self,
        raw_name: &str,
        mod_fid: FileId,
        mod_decl: &ModuleDecl,
        default_vals: &[i128],
    ) -> Option<ModuleIr> {
        let mut mod_env = self
            .file_envs
            .get(&mod_fid)
            .cloned()
            .unwrap_or_else(ConstEnv::new);
        mod_env.push_scope();
        let mut param_summary = Vec::with_capacity(mod_decl.params.len());
        for (p, &v) in mod_decl.params.iter().zip(default_vals.iter()) {
            mod_env.define(p.name.clone(), ConstVal::Int(v));
            param_summary.push((p.name.clone(), v));
        }

        let spec_before = self.specialized.len();
        let mut scratch_diags = DiagnosticBag::new();
        std::mem::swap(self.diags, &mut scratch_diags);
        let (ir, _, still_generic) = lower_module(
            self,
            mod_fid,
            mod_decl,
            raw_name,
            param_summary,
            mod_env,
            true,
        );
        std::mem::swap(self.diags, &mut scratch_diags);
        // Never leak errors or extra specializations from speculative canonical default lowering.
        if scratch_diags.has_errors() || !still_generic || self.specialized.len() > spec_before {
            self.specialized.truncate(spec_before);
            return None;
        }
        Some(ir)
    }
}

// =============================================================================
// Verilog-2001 Parameter-Generic Module Eligibility Scan (Item 5)
// =============================================================================

pub(crate) fn expr_uses_any(expr: &Expr, names: &HashSet<String>) -> bool {
    match &expr.kind {
        ExprKind::Int(_) | ExprKind::SizedInt(_) | ExprKind::Bool(_) | ExprKind::EnumVariant { .. } => {
            false
        }
        ExprKind::Ident(n) => names.contains(n),
        ExprKind::Call { args, .. } => args.iter().any(|a| expr_uses_any(a, names)),
        ExprKind::Field { base, .. } => expr_uses_any(base, names),
        ExprKind::Index { base, idx } => expr_uses_any(base, names) || expr_uses_any(idx, names),
        ExprKind::Slice { base, hi, lo } => {
            expr_uses_any(base, names) || expr_uses_any(hi, names) || expr_uses_any(lo, names)
        }
        ExprKind::MethodCall { base, args, .. } => {
            expr_uses_any(base, names) || args.iter().any(|a| expr_uses_any(a, names))
        }
        ExprKind::Concat(items) => items.iter().any(|e| expr_uses_any(e, names)),
        ExprKind::Repeat { count, expr } => {
            expr_uses_any(count, names) || expr_uses_any(expr, names)
        }
        ExprKind::Unary { expr, .. } => expr_uses_any(expr, names),
        ExprKind::Binary { lhs, rhs, .. } => {
            expr_uses_any(lhs, names) || expr_uses_any(rhs, names)
        }
        ExprKind::Ternary {
            cond,
            then_expr,
            else_expr,
        } => {
            expr_uses_any(cond, names)
                || expr_uses_any(then_expr, names)
                || expr_uses_any(else_expr, names)
        }
    }
}

pub(crate) fn is_verilog_param_arith_expr(expr: &Expr) -> bool {
    match &expr.kind {
        ExprKind::Int(_) | ExprKind::Ident(_) => true,
        ExprKind::Unary {
            op: UnaryOp::Neg,
            expr: inner,
        } => is_verilog_param_arith_expr(inner),
        ExprKind::Binary {
            op: BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul,
            lhs,
            rhs,
        } => is_verilog_param_arith_expr(lhs) && is_verilog_param_arith_expr(rhs),
        _ => false,
    }
}

/// Checks whether a parameterized module can be emitted as a single Verilog-2001
/// `#(parameter ...)` module rather than concrete specializations.
fn is_verilog_parameterizable(decl: &ModuleDecl, program: &LoadedProgram) -> bool {
    if decl.params.is_empty() {
        return false;
    }
    let mut tracked: HashSet<String> = decl.params.iter().map(|p| p.name.clone()).collect();

    for p in &decl.ports {
        if !type_expr_is_parameterizable(&p.ty, &tracked, program, &mut Vec::new()) {
            return false;
        }
    }

    items_are_parameterizable(&decl.items, &mut tracked, program)
}

fn type_expr_is_parameterizable(
    ty: &TypeExpr,
    tracked: &HashSet<String>,
    program: &LoadedProgram,
    bundle_stack: &mut Vec<String>,
) -> bool {
    match ty {
        TypeExpr::Bool | TypeExpr::Clock | TypeExpr::Reset { .. } => true,
        TypeExpr::Bits(w) | TypeExpr::UInt(w) | TypeExpr::SInt(w) => {
            !expr_uses_any(w, tracked) || is_verilog_param_arith_expr(w)
        }
        TypeExpr::Vec(elem, len) => {
            !expr_uses_any(len, tracked)
                && type_expr_is_parameterizable(elem, tracked, program, bundle_stack)
        }
        TypeExpr::Named { name, args } => {
            let mut any_arg_tracked = false;
            for a in args {
                if expr_uses_any(a, tracked) {
                    if !is_verilog_param_arith_expr(a) {
                        return false;
                    }
                    any_arg_tracked = true;
                }
            }
            if !any_arg_tracked {
                return true;
            }
            if let Some((_, bundle_decl)) = program.bundles.get(name) {
                if bundle_stack.contains(name) {
                    return false;
                }
                let mut b_tracked = HashSet::new();
                for (idx, bp) in bundle_decl.params.iter().enumerate() {
                    if let Some(arg) = args.get(idx) {
                        if expr_uses_any(arg, tracked) {
                            b_tracked.insert(bp.name.clone());
                        }
                    } else if let Some(def) = &bp.default {
                        if expr_uses_any(def, &b_tracked) {
                            if !is_verilog_param_arith_expr(def) {
                                return false;
                            }
                            b_tracked.insert(bp.name.clone());
                        }
                    }
                }
                bundle_stack.push(name.clone());
                let ok = bundle_decl
                    .fields
                    .iter()
                    .all(|f| type_expr_is_parameterizable(&f.ty, &b_tracked, program, bundle_stack));
                bundle_stack.pop();
                ok
            } else {
                true
            }
        }
    }
}

fn items_are_parameterizable(
    items: &[ModuleItem],
    tracked: &mut HashSet<String>,
    program: &LoadedProgram,
) -> bool {
    for item in items {
        match item {
            ModuleItem::Domain { .. } => {}
            ModuleItem::OnDomain { items: inner, .. } => {
                if !items_are_parameterizable(inner, tracked, program) {
                    return false;
                }
            }
            ModuleItem::Area { items: inner, .. } => {
                let mut local_tracked = tracked.clone();
                if !items_are_parameterizable(inner, &mut local_tracked, program) {
                    return false;
                }
            }
            ModuleItem::Const(c) => {
                if expr_uses_any(&c.value, tracked) {
                    if !is_verilog_param_arith_expr(&c.value) {
                        return false;
                    }
                    tracked.insert(c.name.clone());
                }
            }
            ModuleItem::Signal {
                ty,
                init_expr,
                next,
                init,
                ..
            } => {
                if !type_expr_is_parameterizable(ty, tracked, program, &mut Vec::new()) {
                    return false;
                }
                if let Some(e) = init_expr {
                    if !expr_is_parameterizable(e, tracked) {
                        return false;
                    }
                }
                if let Some(e) = init {
                    if !expr_is_parameterizable(e, tracked) {
                        return false;
                    }
                }
                if let Some(n) = next {
                    match n {
                        RegNext::Next(e) => {
                            if !expr_is_parameterizable(e, tracked) {
                                return false;
                            }
                        }
                        RegNext::NextWhen { cond, val } => {
                            if !expr_is_parameterizable(cond, tracked)
                                || !expr_is_parameterizable(val, tracked)
                            {
                                return false;
                            }
                        }
                    }
                }
            }
            ModuleItem::Inst {
                type_args,
                bindings,
                ..
            } => {
                if type_args.iter().any(|a| expr_uses_any(a, tracked)) {
                    return false;
                }
                for b in bindings {
                    match b {
                        PortBinding::Assign { expr, .. } => {
                            if !expr_is_parameterizable(expr, tracked) {
                                return false;
                            }
                        }
                        PortBinding::Connect { target, .. } => {
                            if !expr_is_parameterizable(target, tracked) {
                                return false;
                            }
                        }
                    }
                }
            }
            ModuleItem::For {
                start, end, body, ..
            } => {
                if expr_uses_any(start, tracked) || expr_uses_any(end, tracked) {
                    return false;
                }
                let mut local_tracked = tracked.clone();
                if !items_are_parameterizable(body, &mut local_tracked, program) {
                    return false;
                }
            }
            ModuleItem::GenIf {
                cond,
                then_items,
                else_items,
                ..
            } => {
                if expr_uses_any(cond, tracked) {
                    return false;
                }
                let mut t_tracked = tracked.clone();
                let mut e_tracked = tracked.clone();
                if !items_are_parameterizable(then_items, &mut t_tracked, program)
                    || !items_are_parameterizable(else_items, &mut e_tracked, program)
                {
                    return false;
                }
            }
            ModuleItem::Stmt(stmt) => {
                if !stmt_is_parameterizable(stmt, tracked) {
                    return false;
                }
            }
        }
    }
    true
}

fn stmt_is_parameterizable(stmt: &Stmt, tracked: &HashSet<String>) -> bool {
    match stmt {
        Stmt::Assign { lhs, rhs, .. } | Stmt::Connect { lhs, rhs, .. } => {
            expr_is_parameterizable(lhs, tracked) && expr_is_parameterizable(rhs, tracked)
        }
        Stmt::MethodAction { expr, .. } => expr_is_parameterizable(expr, tracked),
        Stmt::If {
            cond,
            then_body,
            else_body,
            ..
        } => {
            expr_is_parameterizable(cond, tracked)
                && then_body.iter().all(|s| stmt_is_parameterizable(s, tracked))
                && else_body.iter().all(|s| stmt_is_parameterizable(s, tracked))
        }
        Stmt::Match {
            scrutinee, arms, ..
        } => {
            expr_is_parameterizable(scrutinee, tracked)
                && arms.iter().all(|arm| {
                    let pat_ok = match &arm.pattern {
                        Pattern::Wildcard => true,
                        Pattern::Expr(e) => expr_is_parameterizable(e, tracked),
                    };
                    pat_ok && arm.body.iter().all(|s| stmt_is_parameterizable(s, tracked))
                })
        }
        Stmt::For {
            start, end, body, ..
        } => {
            !expr_uses_any(start, tracked)
                && !expr_uses_any(end, tracked)
                && body.iter().all(|s| stmt_is_parameterizable(s, tracked))
        }
        Stmt::GenIf {
            cond,
            then_body,
            else_body,
            ..
        } => {
            !expr_uses_any(cond, tracked)
                && then_body.iter().all(|s| stmt_is_parameterizable(s, tracked))
                && else_body.iter().all(|s| stmt_is_parameterizable(s, tracked))
        }
    }
}

fn expr_is_parameterizable(expr: &Expr, tracked: &HashSet<String>) -> bool {
    match &expr.kind {
        ExprKind::Int(_) | ExprKind::SizedInt(_) | ExprKind::Bool(_) | ExprKind::Ident(_) | ExprKind::EnumVariant { .. } => {
            true
        }
        ExprKind::Call { func, args } => {
            if func == "cdc_sync" {
                args.iter().all(|a| expr_is_parameterizable(a, tracked))
            } else {
                !args.iter().any(|a| expr_uses_any(a, tracked))
            }
        }
        ExprKind::Field { base, .. } => expr_is_parameterizable(base, tracked),
        ExprKind::Index { base, idx } => {
            expr_is_parameterizable(base, tracked) && !expr_uses_any(idx, tracked)
        }
        ExprKind::Slice { base, hi, lo } => {
            expr_is_parameterizable(base, tracked)
                && !expr_uses_any(hi, tracked)
                && !expr_uses_any(lo, tracked)
        }
        ExprKind::MethodCall { base, method, args } => {
            if !expr_is_parameterizable(base, tracked) {
                return false;
            }
            if method == "setWhen" || method == "clearWhen" {
                return args.iter().all(|a| expr_is_parameterizable(a, tracked));
            }
            if args.iter().any(|a| expr_uses_any(a, tracked)) {
                // Allow `.trunc(WIDTH)` directly on `Add`/`Sub` (dropping only the carry bit).
                method == "trunc"
                    && args.len() == 1
                    && matches!(
                        base.kind,
                        ExprKind::Binary {
                            op: BinaryOp::Add | BinaryOp::Sub,
                            ..
                        }
                    )
            } else {
                args.iter().all(|a| expr_is_parameterizable(a, tracked))
            }
        }
        ExprKind::Concat(items) => items.iter().all(|e| expr_is_parameterizable(e, tracked)),
        ExprKind::Repeat { count, expr } => {
            !expr_uses_any(count, tracked) && expr_is_parameterizable(expr, tracked)
        }
        ExprKind::Unary { expr: inner, .. } => expr_is_parameterizable(inner, tracked),
        ExprKind::Binary { lhs, rhs, .. } => {
            expr_is_parameterizable(lhs, tracked) && expr_is_parameterizable(rhs, tracked)
        }
        ExprKind::Ternary {
            cond,
            then_expr,
            else_expr,
        } => {
            expr_is_parameterizable(cond, tracked)
                && expr_is_parameterizable(then_expr, tracked)
                && expr_is_parameterizable(else_expr, tracked)
        }
    }
}

pub(crate) fn format_const_suffix(v: i128) -> String {
    if v < 0 {
        format!("neg{}", v.unsigned_abs())
    } else {
        v.to_string()
    }
}

fn format_specialized_name(raw_name: &str, params: &[(String, i128)]) -> String {
    let mut out = raw_name.to_string();
    for (p, v) in params {
        out.push('_');
        out.push_str(p);
        out.push('_');
        out.push_str(&format_const_suffix(*v));
    }
    out
}

fn build_file_envs(program: &LoadedProgram, diags: &mut DiagnosticBag) -> HashMap<FileId, ConstEnv> {
    let mut global_consts: Vec<(String, ConstVal)> = Vec::new();
    let mut seen_consts: HashSet<String> = HashSet::new();

    for (fid, ast) in &program.files {
        let mut env = ConstEnv::new();
        for (k, v) in &global_consts {
            env.define(k.clone(), v.clone());
        }
        if let Some(imports) = program.data_imports.get(fid) {
            env.push_scope();
            for (alias, val) in imports {
                env.define(alias.clone(), val.clone());
            }
        }

        for item in &ast.items {
            if let TopItem::Const(c) = item {
                if !seen_consts.insert(c.name.clone()) {
                    continue;
                }
                if let Some(val) = eval_const_expr(&c.value, &env, diags) {
                    env.define(c.name.clone(), val.clone());
                    global_consts.push((c.name.clone(), val));
                }
            }
        }
    }

    let mut file_envs = HashMap::with_capacity(program.files.len());
    for (fid, _) in &program.files {
        let mut env = ConstEnv::new();
        for (k, v) in &global_consts {
            env.define(k.clone(), v.clone());
        }
        if let Some(imports) = program.data_imports.get(fid) {
            env.push_scope();
            for (alias, val) in imports {
                env.define(alias.clone(), val.clone());
            }
        }
        file_envs.insert(*fid, env);
    }

    file_envs
}

fn resolve_enums(
    program: &LoadedProgram,
    file_envs: &HashMap<FileId, ConstEnv>,
    diags: &mut DiagnosticBag,
) -> HashMap<String, EnumIr> {
    let mut resolved = HashMap::new();

    for (fid, ast) in &program.files {
        let env = file_envs.get(fid).expect("file env must exist");
        for item in &ast.items {
            let TopItem::Enum(decl) = item else {
                continue;
            };
            if resolved.contains_key(&decl.name) {
                continue;
            }
            if let Some(ir) = resolve_one_enum(decl, env, diags) {
                resolved.insert(decl.name.clone(), ir);
            }
        }
    }

    resolved
}

fn resolve_one_enum(
    decl: &EnumDecl,
    env: &ConstEnv,
    diags: &mut DiagnosticBag,
) -> Option<EnumIr> {
    if decl.variants.is_empty() {
        diags.push(
            Diagnostic::error(
                "E108",
                format!("enum `{}` must declare at least one variant", decl.name),
                decl.span,
            )
            .with_primary_label("empty enum declaration"),
        );
        return None;
    }

    let explicit_width = if let Some(w_expr) = &decl.width {
        match eval_const_expr(w_expr, env, diags) {
            Some(ConstVal::Int(w)) if w >= 1 => match usize::try_from(w) {
                Ok(u) => Some(u),
                Err(_) => {
                    diags.push(
                        Diagnostic::error(
                            "E102",
                            format!("enum `{}` width `{w}` is too large", decl.name),
                            w_expr.span,
                        )
                        .with_primary_label("width out of range"),
                    );
                    return None;
                }
            },
            Some(ConstVal::Int(w)) => {
                diags.push(
                    Diagnostic::error(
                        "E102",
                        format!("enum `{}` width must be positive, found {w}", decl.name),
                        w_expr.span,
                    )
                    .with_primary_label("width must be >= 1"),
                );
                return None;
            }
            Some(_) => {
                diags.push(
                    Diagnostic::error(
                        "E102",
                        format!("enum `{}` width must be an integer", decl.name),
                        w_expr.span,
                    )
                    .with_primary_label("expected integer width"),
                );
                return None;
            }
            None => return None,
        }
    } else {
        None
    };

    let mut seen_variants: HashMap<String, Span> = HashMap::new();
    let mut variants: Vec<(String, u128)> = Vec::with_capacity(decl.variants.len());
    let mut next_val: Option<i128> = Some(0);
    let mut max_val: u128 = 0;
    let mut ok = true;

    for var in &decl.variants {
        if let Some(&prev_span) = seen_variants.get(&var.name) {
            diags.push(
                Diagnostic::error(
                    "E108",
                    format!(
                        "duplicate variant `{}` in enum `{}`",
                        var.name, decl.name
                    ),
                    var.span,
                )
                .with_primary_label("duplicate variant here")
                .with_secondary_label(prev_span, "first declared here"),
            );
            ok = false;
            continue;
        }
        seen_variants.insert(var.name.clone(), var.span);

        let val_i128 = if let Some(val_expr) = &var.value {
            match eval_const_expr(val_expr, env, diags) {
                Some(ConstVal::Int(v)) => v,
                Some(_) => {
                    diags.push(
                        Diagnostic::error(
                            "E103",
                            format!(
                                "enum variant `{}::{}` value must be an integer",
                                decl.name, var.name
                            ),
                            val_expr.span,
                        )
                        .with_primary_label("expected integer value"),
                    );
                    ok = false;
                    continue;
                }
                None => {
                    ok = false;
                    continue;
                }
            }
        } else {
            let Some(v) = next_val else {
                diags.push(
                    Diagnostic::error(
                        "E103",
                        format!(
                            "enum variant `{}::{}` auto-assigned value overflows 128-bit integer",
                            decl.name, var.name
                        ),
                        var.span,
                    )
                    .with_primary_label("enum value overflow"),
                );
                ok = false;
                continue;
            };
            v
        };

        if val_i128 < 0 {
            diags.push(
                Diagnostic::error(
                    "E103",
                    format!(
                        "enum variant `{}::{}` value `{val_i128}` cannot be negative",
                        decl.name, var.name
                    ),
                    var.span,
                )
                .with_primary_label("enum values must be non-negative"),
            );
            ok = false;
            continue;
        }

        let val_u128 = val_i128 as u128;
        next_val = val_i128.checked_add(1);

        if let Some(w) = explicit_width {
            if w < 128 && val_u128 >= (1u128 << w) {
                diags.push(
                    Diagnostic::error(
                        "E103",
                        format!(
                            "enum variant `{}::{}` value `{val_u128}` overflows explicit width `UInt<{w}>`",
                            decl.name, var.name
                        ),
                        var.span,
                    )
                    .with_primary_label(format!("value must be < {}", 1u128 << w)),
                );
                ok = false;
                continue;
            }
        }

        max_val = max_val.max(val_u128);
        variants.push((var.name.clone(), val_u128));
    }

    if !ok {
        return None;
    }

    let width = explicit_width.unwrap_or_else(|| {
        if max_val == 0 {
            1
        } else {
            (max_val.ilog2() as usize) + 1
        }
    });

    Some(EnumIr {
        name: decl.name.clone(),
        width,
        variants,
        comments: decl.comments.clone(),
        span: decl.span,
    })
}

pub fn elaborate_program(
    program: &LoadedProgram,
    sm: &SourceMap,
    top_name: Option<&str>,
    diags: &mut DiagnosticBag,
) -> Option<DesignIr> {
    let entry_fid = program.entry_file?;

    let file_envs = build_file_envs(program, diags);
    let enums = resolve_enums(program, &file_envs, diags);

    let top_mod_name = match top_name {
        Some(name) => {
            if !program.modules.contains_key(name) {
                diags.push(
                    Diagnostic::error(
                        "E100",
                        format!("top module `{name}` not found"),
                        Span::new(entry_fid, 0, 0),
                    )
                    .with_primary_label("module not defined"),
                );
                return None;
            }
            name.to_string()
        }
        None => {
            let entry_ast = program
                .files
                .iter()
                .find(|(fid, _)| *fid == entry_fid)
                .map(|(_, ast)| ast)?;
            let last_mod = entry_ast.items.iter().rev().find_map(|item| match item {
                TopItem::Module(m) => Some(m.name.clone()),
                _ => None,
            });
            match last_mod {
                Some(name) => name,
                None => {
                    diags.push(
                        Diagnostic::error(
                            "E100",
                            "no module declaration found in entry file",
                            Span::new(entry_fid, 0, 0),
                        )
                        .with_primary_label("expected at least one `module` definition"),
                    );
                    return None;
                }
            }
        }
    };

    let (top_fid, top_decl) = program.modules.get(&top_mod_name)?;
    let top_fid = *top_fid;
    let top_span = top_decl.span;
    let top_params = top_decl.params.clone();

    let mut elaborator = Elaborator {
        program,
        sm,
        file_envs,
        enums,
        diags,
        active_stack: Vec::new(),
        cache: HashMap::new(),
        specialized: Vec::new(),
        next_spec_id: 0,
    };

    let bound_top_params =
        elaborator.bind_params("module", &top_mod_name, top_fid, &top_params, &[], top_span)?;
    let top_cached = elaborator.specialize_module(&top_mod_name, bound_top_params, top_span)?;

    if elaborator.diags.has_errors() {
        return None;
    }

    Some(elaborator.finish(&top_cached.temp_name))
}
