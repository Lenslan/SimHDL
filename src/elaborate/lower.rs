use std::collections::{HashMap, HashSet};

use crate::ast::{
    BinaryOp, Expr, ExprKind, MatchArm, ModuleDecl, ModuleItem, Pattern, PortBinding, PortDir,
    RegNext, Stmt, TypeExpr, UnaryOp,
};
use crate::diag::{Diagnostic, DiagnosticBag};
use crate::elaborate::eval::{eval_const_expr, ConstEnv, ConstVal};
use crate::elaborate::types::{
    flatten_port, flatten_signal_type, BundleField, FieldDir, FlatPortType, ResetKind,
    ResolvedBundle, ResolvedType, ScalarType,
};
use crate::elaborate::{
    expr_uses_any, format_const_suffix, is_verilog_param_arith_expr, Elaborator,
};
use crate::ir::{
    AreaIr, AssignIr, CastKind, ClockDomainIr, CombBlockIr, EnumIr, ExprIr, ExprIrKind,
    InstConnRhs, InstIr, InstPortConn, LValueIr, MatchArmIr, MatchPatIr, ModuleIr, PortIr,
    SeqBlockIr, SignalIr, SignalKind, StmtIr,
};
use crate::lexer::{IntBase, SizedInt};
use crate::span::{FileId, Span};

/// Resolved structured port metadata returned for submodule instantiations.
#[derive(Debug, Clone)]
pub(crate) struct ResolvedPort {
    pub name: String,
    pub dir: PortDir,
    pub ty: ResolvedType,
}

#[derive(Debug, Clone)]
enum SymbolEntry {
    Port {
        name: String,
        dir: PortDir,
        ty: ResolvedType,
    },
    Signal {
        verilog_prefix: String,
        ty: ResolvedType,
        is_reg: bool,
        domain: Option<String>,
    },
    Instance(usize),
}

#[derive(Debug, Clone)]
enum RefKind {
    Port(FieldDir),
    Wire,
    Reg { domain: String },
    InstPort {
        inst_idx: usize,
        flat_port: String,
        child_dir: FieldDir,
    },
}

#[derive(Debug, Clone)]
enum CompositeSource {
    Port(FieldDir),
    Signal(RefKind),
    InstPort {
        inst_idx: usize,
        child_dir: FieldDir,
    },
}

#[derive(Debug, Clone)]
enum ValueRef {
    Scalar {
        name: String,
        ty: ScalarType,
        kind: RefKind,
    },
    NativeArray {
        name: String,
        elem_ty: ScalarType,
        len: usize,
        kind: RefKind,
    },
    Composite {
        prefix: String,
        ty: ResolvedType,
        source: CompositeSource,
    },
    Instance(usize),
    ClockOrReset {
        name: String,
        ty: FlatPortType,
        inst_port: Option<(usize, String, FieldDir)>,
    },
}

#[derive(Debug, Clone)]
struct AreaExport {
    verilog_prefix: String,
    ty: ResolvedType,
    is_reg: bool,
    domain: Option<String>,
}

enum PathOutcome {
    Resolved(ValueRef),
    NotAPath,
    Error,
}

#[derive(Debug, Clone)]
struct InstFlatPort {
    dir: FieldDir,
    ty: FlatPortType,
    bound_rhs: Option<InstConnRhs>,
    inline_bound: bool,
    direct_post_segment: Option<usize>,
    comments: Vec<String>,
    trailing_comment: Option<String>,
    span: Span,
}

struct InstanceRecord {
    name: String,
    raw_module_name: String,
    module_name: String,
    ports: Vec<ResolvedPort>,
    flat_ports: HashMap<String, InstFlatPort>,
    port_order: Vec<String>,
    trailing_body_comments: Vec<String>,
    comments: Vec<String>,
    trailing_comment: Option<String>,
    span: Span,
}

/// A leaf endpoint collected during bundle `<>` connection.
#[derive(Debug, Clone)]
struct ConnectLeaf {
    rel_path: String,
    ty: FlatPortType,
    /// Direction in the bundle's nominal orientation (`Port`/`InstPort` use their effective
    /// module-local direction; internal `Wire`/`Reg` use the bundle's master-orientation field dir).
    dir: FieldDir,
    /// Whether this leaf has a hard port/instance direction (`true`) or is a bidirectional internal wire (`false`).
    has_fixed_dir: bool,
    endpoint: LeafEndpoint,
}

#[derive(Debug, Clone)]
enum LeafEndpoint {
    Signal(String),
    ArrayElem {
        signal: String,
        idx: usize,
        array_len: usize,
    },
    InstPort {
        inst_idx: usize,
        flat_port: String,
    },
}

/// Items produced by Pass 1 registration (forward-reference support) before Pass 2 lowering.
enum DeferredItem<'ast> {
    WireInit {
        verilog_name: String,
        ty: ResolvedType,
        init_expr: &'ast Expr,
        comments: &'ast [String],
        trailing_comment: &'ast Option<String>,
        span: Span,
    },
    RegNext {
        verilog_name: String,
        ty: ResolvedType,
        domain: String,
        init_ir: Option<ExprIr>,
        next: &'ast RegNext,
        comments: &'ast [String],
        trailing_comment: &'ast Option<String>,
        span: Span,
    },
    InstBindings {
        inst_idx: usize,
        bindings: &'ast [PortBinding],
    },
    OnDomain {
        domain: Option<String>,
        items: Vec<DeferredItem<'ast>>,
    },
    Area {
        name: Option<&'ast str>,
        items: &'ast [ModuleItem],
        comments: &'ast [String],
        span: Span,
    },
    For {
        var: &'ast str,
        start: &'ast Expr,
        end: &'ast Expr,
        inclusive: bool,
        body: &'ast [ModuleItem],
        span: Span,
    },
    Stmt(&'ast Stmt),
}

enum AreaEntry {
    WireInit(AssignIr),
    Stmt(StmtIr),
}

#[derive(Default)]
struct AreaWork {
    local_signals: Vec<String>,
    entries: Vec<AreaEntry>,
    reg_next_blocks: Vec<SeqBlockIr>,
}

/// Public internal entry point called by `Elaborator::specialize_module`.
pub(crate) fn lower_module(
    elab: &mut Elaborator<'_>,
    mod_fid: FileId,
    decl: &ModuleDecl,
    temp_name: &str,
    param_summary: Vec<(String, i128)>,
    const_env: ConstEnv,
    emit_param_refs: bool,
) -> (ModuleIr, Vec<ResolvedPort>, bool) {
    let source_file = elab
        .sm
        .try_get(mod_fid)
        .map(|f| f.path.display().to_string())
        .unwrap_or_default();

    let mut param_subst = HashMap::new();
    if emit_param_refs {
        for p in &decl.params {
            param_subst.insert(p.name.clone(), p.name.clone());
        }
    }

    let mut lowerer = ModuleLowerer {
        elab,
        const_env,
        param_subst,
        emit_param_refs,
        used_non_generic_param_cast: false,
        loop_vars: HashMap::new(),
        active_for_loops: Vec::new(),
        domains: Vec::new(),
        current_domain: None,
        ports: Vec::new(),
        port_index: HashMap::new(),
        resolved_ports: Vec::new(),
        signals: Vec::new(),
        signal_index: HashMap::new(),
        symbol_scopes: vec![HashMap::new()],
        area_exports: HashMap::new(),
        instances: Vec::new(),
        areas: Vec::new(),
        top_entries: Vec::new(),
        top_segment_id: 0,
    };

    lowerer.lower_ports(&decl.ports);
    lowerer.collect_domains(&decl.items);

    if lowerer.domains.len() == 1 {
        lowerer.current_domain = Some(lowerer.domains[0].name.clone());
    }

    let deferred = lowerer.register_top_items(&decl.items);
    lowerer.lower_deferred_top_items(deferred);
    lowerer.flush_top_segment();

    let instances = lowerer.finalize_instances();
    let resolved_ports = lowerer.resolved_ports.clone();
    let still_param_generic = emit_param_refs && !lowerer.used_non_generic_param_cast;

    let mut module_ir = ModuleIr {
        name: temp_name.to_string(),
        source_file,
        params: Vec::new(),
        param_summary,
        comments: decl.comments.clone(),
        span: decl.span,
        enums: Vec::new(),
        domains: lowerer.domains,
        ports: lowerer.ports,
        signals: lowerer.signals,
        areas: lowerer.areas,
        instances,
    };

    module_ir.enums = collect_used_enums(&module_ir, &lowerer.elab.enums);

    (module_ir, resolved_ports, still_param_generic)
}

struct ModuleLowerer<'a, 'b> {
    elab: &'b mut Elaborator<'a>,
    const_env: ConstEnv,
    param_subst: HashMap<String, String>,
    emit_param_refs: bool,
    used_non_generic_param_cast: bool,
    loop_vars: HashMap<String, usize>,
    active_for_loops: Vec<(String, i128)>,
    domains: Vec<ClockDomainIr>,
    current_domain: Option<String>,
    ports: Vec<PortIr>,
    port_index: HashMap<String, usize>,
    resolved_ports: Vec<ResolvedPort>,
    signals: Vec<SignalIr>,
    signal_index: HashMap<String, usize>,
    symbol_scopes: Vec<HashMap<String, SymbolEntry>>,
    area_exports: HashMap<String, HashMap<String, AreaExport>>,
    instances: Vec<InstanceRecord>,
    areas: Vec<AreaIr>,
    top_entries: Vec<AreaEntry>,
    top_segment_id: usize,
}

// =============================================================================
// 1. Type & Bundle Resolution
// =============================================================================

fn contains_bundle(ty: &ResolvedType) -> bool {
    match ty {
        ResolvedType::Bundle(_) => true,
        ResolvedType::Vec { elem, .. } => contains_bundle(elem),
        ResolvedType::Scalar(_) | ResolvedType::Clock | ResolvedType::Reset(_) => false,
    }
}

fn resolve_type(
    elab: &mut Elaborator<'_>,
    ty: &TypeExpr,
    ty_span: Span,
    env: &ConstEnv,
    bundle_stack: &mut Vec<String>,
) -> Option<ResolvedType> {
    match ty {
        TypeExpr::Bool => Some(ResolvedType::Scalar(ScalarType::Bool)),
        TypeExpr::Clock => Some(ResolvedType::Clock),
        TypeExpr::Reset { sync, active_high } => Some(ResolvedType::Reset(ResetKind {
            sync: *sync,
            active_high: *active_high,
        })),
        TypeExpr::Bits(w_expr) => {
            let w = eval_positive_usize_in_env(elab.diags, env, w_expr, "bit width")?;
            Some(ResolvedType::Scalar(ScalarType::Bits(w)))
        }
        TypeExpr::UInt(w_expr) => {
            let w = eval_positive_usize_in_env(elab.diags, env, w_expr, "bit width")?;
            Some(ResolvedType::Scalar(ScalarType::UInt(w)))
        }
        TypeExpr::SInt(w_expr) => {
            let w = eval_positive_usize_in_env(elab.diags, env, w_expr, "bit width")?;
            Some(ResolvedType::Scalar(ScalarType::SInt(w)))
        }
        TypeExpr::Vec(elem_ty, len_expr) => {
            let elem = resolve_type(elab, elem_ty, ty_span, env, bundle_stack)?;
            let len = eval_positive_usize_in_env(elab.diags, env, len_expr, "vector length")?;
            Some(ResolvedType::Vec {
                elem: Box::new(elem),
                len,
            })
        }
        TypeExpr::Named { name, args } => {
            if let Some(enum_ir) = elab.enums.get(name) {
                if !args.is_empty() {
                    elab.diags.push(
                        Diagnostic::error(
                            "E101",
                            format!("enum `{name}` does not accept type arguments"),
                            ty_span,
                        )
                        .with_primary_label("unexpected type arguments"),
                    );
                }
                return Some(ResolvedType::Scalar(ScalarType::Enum {
                    name: enum_ir.name.clone(),
                    width: enum_ir.width,
                }));
            }

            let program = elab.program;
            if let Some((bundle_fid, bundle_decl)) = program.bundles.get(name) {
                let bundle_fid = *bundle_fid;
                if let Some(pos) = bundle_stack.iter().position(|b| b == name) {
                    let mut chain: Vec<String> = bundle_stack[pos..].to_vec();
                    chain.push(name.clone());
                    elab.diags.push(
                        Diagnostic::error(
                            "E100",
                            format!("recursive bundle cycle detected: {}", chain.join(" -> ")),
                            ty_span,
                        )
                        .with_primary_label("cyclic bundle reference"),
                    );
                    return None;
                }

                let mut arg_vals = Vec::with_capacity(args.len());
                for a in args {
                    match eval_const_expr(a, env, elab.diags) {
                        Some(ConstVal::Int(v)) => arg_vals.push(v),
                        Some(_) => {
                            elab.diags.push(
                                Diagnostic::error(
                                    "E101",
                                    format!("bundle `{name}` parameter argument must be an integer"),
                                    a.span,
                                )
                                .with_primary_label("expected integer argument"),
                            );
                            return None;
                        }
                        None => return None,
                    }
                }

                let bound = elab.bind_params(
                    "bundle",
                    name,
                    bundle_fid,
                    &bundle_decl.params,
                    &arg_vals,
                    ty_span,
                )?;

                let mut b_env = elab
                    .file_envs
                    .get(&bundle_fid)
                    .cloned()
                    .unwrap_or_else(ConstEnv::new);
                b_env.push_scope();
                for (p, &v) in bundle_decl.params.iter().zip(bound.iter()) {
                    b_env.define(p.name.clone(), ConstVal::Int(v));
                }

                bundle_stack.push(name.clone());
                let mut fields = Vec::with_capacity(bundle_decl.fields.len());
                let mut seen_fields = HashSet::new();
                let mut ok = true;
                for f in &bundle_decl.fields {
                    if !seen_fields.insert(f.name.clone()) {
                        elab.diags.push(
                            Diagnostic::error(
                                "E601",
                                format!("duplicate field `{}` in bundle `{name}`", f.name),
                                f.span,
                            )
                            .with_primary_label("duplicate field"),
                        );
                        ok = false;
                        continue;
                    }
                    if let Some(fty) =
                        resolve_type(elab, &f.ty, f.ty_span, &b_env, bundle_stack)
                    {
                        validate_port_dir_and_type(elab.diags, &f.name, f.dir, &fty, f.span);
                        fields.push(BundleField {
                            name: f.name.clone(),
                            dir: FieldDir::from_port_dir(f.dir),
                            ty: fty,
                        });
                    } else {
                        ok = false;
                    }
                }
                bundle_stack.pop();

                if !ok {
                    return None;
                }
                return Some(ResolvedType::Bundle(ResolvedBundle {
                    name: bundle_decl.name.clone(),
                    fields,
                }));
            }

            elab.diags.push(
                Diagnostic::error("E101", format!("unknown type `{name}`"), ty_span)
                    .with_primary_label("type not found"),
            );
            None
        }
    }
}

fn eval_positive_usize_in_env(
    diags: &mut DiagnosticBag,
    env: &ConstEnv,
    expr: &Expr,
    label: &str,
) -> Option<usize> {
    match eval_const_expr(expr, env, diags) {
        Some(ConstVal::Int(v)) if v >= 1 => match usize::try_from(v) {
            Ok(u) => Some(u),
            Err(_) => {
                diags.push(
                    Diagnostic::error("E102", format!("{label} `{v}` is too large"), expr.span)
                        .with_primary_label("out of range"),
                );
                None
            }
        },
        Some(ConstVal::Int(v)) => {
            diags.push(
                Diagnostic::error(
                    "E102",
                    format!("{label} must be positive (>= 1), found {v}"),
                    expr.span,
                )
                .with_primary_label("must be >= 1"),
            );
            None
        }
        Some(_) => {
            diags.push(
                Diagnostic::error("E102", format!("{label} must be an integer"), expr.span)
                    .with_primary_label("expected integer"),
            );
            None
        }
        None => None,
    }
}

fn validate_port_dir_and_type(
    diags: &mut DiagnosticBag,
    name: &str,
    dir: PortDir,
    ty: &ResolvedType,
    span: Span,
) {
    let has_bundle = contains_bundle(ty);
    match dir {
        PortDir::Master | PortDir::Slave if !has_bundle => {
            diags.push(
                Diagnostic::error(
                    "E601",
                    format!(
                        "port `{name}` with direction `{}` requires a `bundle` type",
                        port_dir_str(dir)
                    ),
                    span,
                )
                .with_primary_label("use `in` or `out` for non-bundle types"),
            );
        }
        PortDir::In | PortDir::Out if has_bundle => {
            diags.push(
                Diagnostic::error(
                    "E601",
                    format!(
                        "bundle port `{name}` cannot use direction `{}`",
                        port_dir_str(dir)
                    ),
                    span,
                )
                .with_primary_label("use `master` or `slave` for bundle ports"),
            );
        }
        _ => {}
    }
}

fn port_dir_str(dir: PortDir) -> &'static str {
    match dir {
        PortDir::In => "in",
        PortDir::Out => "out",
        PortDir::Master => "master",
        PortDir::Slave => "slave",
    }
}

impl<'a, 'b> ModuleLowerer<'a, 'b> {
    fn resolve_ty(&mut self, ty: &TypeExpr, ty_span: Span) -> Option<ResolvedType> {
        let mut stack = Vec::new();
        resolve_type(self.elab, ty, ty_span, &self.const_env, &mut stack)
    }

    fn collect_width_exprs(&self, ty: &TypeExpr, is_signal: bool) -> Vec<Option<String>> {
        if !self.emit_param_refs || self.param_subst.is_empty() {
            return Vec::new();
        }
        collect_type_width_exprs(self.elab, ty, &self.param_subst, &self.const_env, is_signal)
    }

    fn lower_ports(&mut self, port_decls: &[crate::ast::PortDecl]) {
        for p in port_decls {
            let Some(ty) = self.resolve_ty(&p.ty, p.ty_span) else {
                continue;
            };
            validate_port_dir_and_type(self.elab.diags, &p.name, p.dir, &ty, p.span);

            let width_exprs = self.collect_width_exprs(&p.ty, false);
            let flat = flatten_port(&p.name, p.dir, &ty);
            for (idx, fp) in flat.into_iter().enumerate() {
                let port_idx = self.ports.len();
                self.port_index.insert(fp.name.clone(), port_idx);
                self.ports.push(PortIr {
                    name: fp.name,
                    dir: fp.dir,
                    ty: fp.ty,
                    width_expr: width_exprs.get(idx).cloned().flatten(),
                    is_comb_reg: false,
                    comments: if idx == 0 {
                        p.comments.clone()
                    } else {
                        Vec::new()
                    },
                    trailing_comment: if idx == 0 {
                        p.trailing_comment.clone()
                    } else {
                        None
                    },
                    span: p.span,
                });
            }

            self.resolved_ports.push(ResolvedPort {
                name: p.name.clone(),
                dir: p.dir,
                ty: ty.clone(),
            });
            self.define_symbol(
                p.name.clone(),
                SymbolEntry::Port {
                    name: p.name.clone(),
                    dir: p.dir,
                    ty,
                },
            );
        }
    }

    fn collect_domains(&mut self, items: &[ModuleItem]) {
        let mut seen: HashMap<String, Span> = HashMap::new();
        for item in items {
            let ModuleItem::Domain {
                name,
                clk,
                rst,
                span,
                ..
            } = item
            else {
                continue;
            };

            if let Some(&prev) = seen.get(name) {
                self.elab.diags.push(
                    Diagnostic::error(
                        "E602",
                        format!("duplicate clock domain `{name}`"),
                        *span,
                    )
                    .with_primary_label("duplicate domain here")
                    .with_secondary_label(prev, "first declared here"),
                );
                continue;
            }
            seen.insert(name.clone(), *span);

            let clk_ok = match self.port_index.get(clk).map(|&i| &self.ports[i]) {
                Some(p) if matches!(p.ty, FlatPortType::Clock) => true,
                Some(_) => {
                    self.elab.diags.push(
                        Diagnostic::error(
                            "E601",
                            format!("domain `{name}` clock `{clk}` must have type `Clock`"),
                            *span,
                        )
                        .with_primary_label("expected a `Clock` port"),
                    );
                    false
                }
                None => {
                    self.elab.diags.push(
                        Diagnostic::error(
                            "E601",
                            format!("domain `{name}` references unknown clock port `{clk}`"),
                            *span,
                        )
                        .with_primary_label("clock port not found"),
                    );
                    false
                }
            };

            let rst_info = if let Some(rst_name) = rst {
                match self.port_index.get(rst_name).map(|&i| &self.ports[i]) {
                    Some(p) => match p.ty {
                        FlatPortType::Reset(rk) => Some(Some((rst_name.clone(), rk))),
                        _ => {
                            self.elab.diags.push(
                                Diagnostic::error(
                                    "E601",
                                    format!(
                                        "domain `{name}` reset `{rst_name}` must have type `Reset(...)`"
                                    ),
                                    *span,
                                )
                                .with_primary_label("expected a `Reset` port"),
                            );
                            None
                        }
                    },
                    None => {
                        self.elab.diags.push(
                            Diagnostic::error(
                                "E601",
                                format!(
                                    "domain `{name}` references unknown reset port `{rst_name}`"
                                ),
                                *span,
                            )
                            .with_primary_label("reset port not found"),
                        );
                        None
                    }
                }
            } else {
                Some(None)
            };

            if clk_ok {
                if let Some(rst_val) = rst_info {
                    self.domains.push(ClockDomainIr {
                        name: name.clone(),
                        clk: clk.clone(),
                        rst: rst_val,
                        span: *span,
                    });
                }
            }
        }
    }

    // =========================================================================
    // 2. Scoping & Symbol Helpers
    // =========================================================================

    fn push_scopes(&mut self) {
        self.const_env.push_scope();
        self.symbol_scopes.push(HashMap::new());
    }

    fn pop_scopes(&mut self) {
        self.const_env.pop_scope();
        self.symbol_scopes.pop();
    }

    fn define_symbol(&mut self, name: String, entry: SymbolEntry) {
        if let Some(scope) = self.symbol_scopes.last_mut() {
            scope.insert(name, entry);
        }
    }

    fn lookup_symbol(&self, name: &str) -> Option<&SymbolEntry> {
        for scope in self.symbol_scopes.iter().rev() {
            if let Some(e) = scope.get(name) {
                return Some(e);
            }
        }
        None
    }

    fn push_loop_var(&mut self, var: &str, val: i128) {
        self.const_env.push_scope();
        self.const_env.define(var.to_string(), ConstVal::Int(val));
        *self.loop_vars.entry(var.to_string()).or_insert(0) += 1;
    }

    fn pop_loop_var(&mut self, var: &str) {
        self.const_env.pop_scope();
        if let Some(cnt) = self.loop_vars.get_mut(var) {
            *cnt = cnt.saturating_sub(1);
            if *cnt == 0 {
                self.loop_vars.remove(var);
            }
        }
    }

    fn is_active_loop_var(&self, name: &str) -> bool {
        self.loop_vars.contains_key(name)
    }

    fn find_domain(&self, name: &str) -> Option<&ClockDomainIr> {
        self.domains.iter().find(|d| d.name == name)
    }

    fn append_loop_suffix(&self, base: &str, start_depth: usize) -> String {
        if start_depth >= self.active_for_loops.len() {
            return base.to_string();
        }
        let mut out = base.to_string();
        for (_, v) in &self.active_for_loops[start_depth..] {
            out.push('_');
            out.push_str(&format_const_suffix(*v));
        }
        out
    }

    #[allow(clippy::too_many_arguments)]
    fn register_signal_ir(
        &mut self,
        source_name: &str,
        verilog_prefix: &str,
        ty: &ResolvedType,
        kind: SignalKind,
        area_name: Option<String>,
        width_exprs: &[Option<String>],
        comments: &[String],
        trailing_comment: &Option<String>,
        span: Span,
    ) -> Vec<String> {
        let flat = flatten_signal_type(verilog_prefix, ty);
        let mut names = Vec::with_capacity(flat.len());
        let is_reg = matches!(kind, SignalKind::Reg { .. });
        let domain = match &kind {
            SignalKind::Reg { domain, .. } => Some(domain.clone()),
            SignalKind::Wire => None,
        };

        for (idx, fs) in flat.into_iter().enumerate() {
            let sig_idx = self.signals.len();
            self.signal_index.insert(fs.name.clone(), sig_idx);
            names.push(fs.name.clone());
            self.signals.push(SignalIr {
                name: fs.name,
                kind: kind.clone(),
                ty: fs.ty,
                width_expr: width_exprs.get(idx).cloned().flatten(),
                array_len: fs.array_len,
                array_len_expr: None,
                is_comb_reg: false,
                area: area_name.clone(),
                comments: if idx == 0 {
                    comments.to_vec()
                } else {
                    Vec::new()
                },
                trailing_comment: if idx == 0 {
                    trailing_comment.clone()
                } else {
                    None
                },
                span,
            });
        }

        if let Some(ref aname) = area_name {
            self.area_exports
                .entry(aname.clone())
                .or_default()
                .insert(
                    source_name.to_string(),
                    AreaExport {
                        verilog_prefix: verilog_prefix.to_string(),
                        ty: ty.clone(),
                        is_reg,
                        domain: domain.clone(),
                    },
                );
        }

        self.define_symbol(
            source_name.to_string(),
            SymbolEntry::Signal {
                verilog_prefix: verilog_prefix.to_string(),
                ty: ty.clone(),
                is_reg,
                domain,
            },
        );

        names
    }

    /// Pre-registers explicit `ModuleItem::Signal` declarations inside a named `area`
    /// into `area_exports` during Pass 1 so forward references (`area_name.sig`) work.
    fn preregister_area_exports(&mut self, area_name: &str, items: &[ModuleItem]) {
        self.const_env.push_scope();
        let saved_subst = self.param_subst.clone();
        self.preregister_area_exports_inner(area_name, items);
        self.param_subst = saved_subst;
        self.const_env.pop_scope();
    }

    fn preregister_area_exports_inner(&mut self, area_name: &str, items: &[ModuleItem]) {
        for item in items {
            match item {
                ModuleItem::Const(c) => {
                    let mut scratch = DiagnosticBag::new();
                    if let Some(val) = eval_const_expr(&c.value, &self.const_env, &mut scratch) {
                        self.const_env.define(c.name.clone(), val);
                    }
                }
                ModuleItem::GenIf {
                    cond,
                    then_items,
                    else_items,
                    ..
                } => {
                    let mut scratch = DiagnosticBag::new();
                    if let Some(ConstVal::Bool(taken)) =
                        eval_const_expr(cond, &self.const_env, &mut scratch)
                    {
                        let branch = if taken { then_items } else { else_items };
                        self.preregister_area_exports_inner(area_name, branch);
                    }
                }
                ModuleItem::Signal {
                    name,
                    ty,
                    ty_span,
                    as_reg,
                    next,
                    init,
                    ..
                } => {
                    let mut scratch = DiagnosticBag::new();
                    std::mem::swap(self.elab.diags, &mut scratch);
                    let rty = self.resolve_ty(ty, *ty_span);
                    std::mem::swap(self.elab.diags, &mut scratch);
                    if let Some(rty) = rty {
                        if !rty.contains_clock_or_reset() {
                            let is_reg = *as_reg || init.is_some() || next.is_some();
                            let verilog_prefix = format!("{area_name}_{name}");
                            self.area_exports
                                .entry(area_name.to_string())
                                .or_default()
                                .insert(
                                    name.clone(),
                                    AreaExport {
                                        verilog_prefix,
                                        ty: rty,
                                        is_reg,
                                        domain: if is_reg {
                                            self.current_domain.clone()
                                        } else {
                                            None
                                        },
                                    },
                                );
                        }
                    }
                }
                _ => {}
            }
        }
    }

    // =========================================================================
    // 3. Pass 1 Registration & Pass 2 Lowering (Module & Area Items)
    // =========================================================================

    fn register_top_items<'ast>(&mut self, items: &'ast [ModuleItem]) -> Vec<DeferredItem<'ast>> {
        let mut out = Vec::new();
        for item in items {
            match item {
                ModuleItem::Domain { .. } => {
                    // Already collected in `collect_domains`.
                }
                ModuleItem::Const(c) => {
                    if let Some(val) = eval_const_expr(&c.value, &self.const_env, self.elab.diags) {
                        if self.emit_param_refs && expr_uses_any_key(&c.value, &self.param_subst) {
                            if let Some(formatted) = format_verilog_param_expr(
                                &c.value,
                                &self.param_subst,
                                &self.const_env,
                            ) {
                                self.param_subst.insert(c.name.clone(), formatted);
                            }
                        }
                        self.const_env.define(c.name.clone(), val);
                    }
                }
                ModuleItem::OnDomain {
                    domain,
                    items: inner,
                    span,
                    ..
                } => {
                    let prev = self.current_domain.clone();
                    let valid = if self.find_domain(domain).is_some() {
                        self.current_domain = Some(domain.clone());
                        Some(domain.clone())
                    } else {
                        self.elab.diags.push(
                            Diagnostic::error(
                                "E602",
                                format!("unknown clock domain `{domain}`"),
                                *span,
                            )
                            .with_primary_label("domain not declared in this module"),
                        );
                        self.current_domain = None;
                        None
                    };
                    let inner_deferred = self.register_top_items(inner);
                    self.current_domain = prev;
                    out.push(DeferredItem::OnDomain {
                        domain: valid,
                        items: inner_deferred,
                    });
                }
                ModuleItem::GenIf {
                    cond,
                    then_items,
                    else_items,
                    ..
                } => {
                    if let Some(taken) = self.eval_gen_if_cond(cond) {
                        let branch = if taken { then_items } else { else_items };
                        let mut branch_deferred = self.register_top_items(branch);
                        out.append(&mut branch_deferred);
                    }
                }
                ModuleItem::Signal {
                    name,
                    ty,
                    ty_span,
                    init_expr,
                    as_reg,
                    next,
                    init,
                    comments,
                    trailing_comment,
                    span,
                } => {
                    let is_reg = *as_reg || init.is_some() || next.is_some();
                    let verilog_name = self.append_loop_suffix(name, 0);
                    if is_reg {
                        if let Some(def) = self.register_reg_decl(
                            name,
                            &verilog_name,
                            ty,
                            *ty_span,
                            next,
                            init,
                            None,
                            comments,
                            trailing_comment,
                            *span,
                        ) {
                            out.push(def);
                        }
                    } else if let Some(rty) = self.resolve_ty(ty, *ty_span) {
                        if rty.contains_clock_or_reset() {
                            self.elab.diags.push(
                                Diagnostic::error(
                                    "E101",
                                    format!("wire `{name}` cannot contain `Clock` or `Reset`"),
                                    *ty_span,
                                )
                                .with_primary_label("invalid wire type"),
                            );
                            continue;
                        }
                        let width_exprs = self.collect_width_exprs(ty, true);
                        self.register_signal_ir(
                            name,
                            &verilog_name,
                            &rty,
                            SignalKind::Wire,
                            None,
                            &width_exprs,
                            comments,
                            trailing_comment,
                            *span,
                        );
                        if let Some(init) = init_expr {
                            out.push(DeferredItem::WireInit {
                                verilog_name,
                                ty: rty,
                                init_expr: init,
                                comments,
                                trailing_comment,
                                span: *span,
                            });
                        }
                    }
                }
                ModuleItem::Inst {
                    name,
                    module,
                    type_args,
                    bindings,
                    trailing_body_comments,
                    comments,
                    trailing_comment,
                    span,
                } => {
                    if let Some(inst_idx) = self.register_inst(
                        name,
                        module,
                        type_args,
                        trailing_body_comments,
                        comments,
                        trailing_comment,
                        *span,
                    ) {
                        out.push(DeferredItem::InstBindings { inst_idx, bindings });
                    }
                }
                ModuleItem::Area {
                    name,
                    items: area_items,
                    comments,
                    span,
                } => {
                    if let Some(raw_name) = name {
                        let final_name = self.append_loop_suffix(raw_name, 0);
                        self.preregister_area_exports(&final_name, area_items);
                    }
                    out.push(DeferredItem::Area {
                        name: name.as_deref(),
                        items: area_items,
                        comments,
                        span: *span,
                    });
                }
                ModuleItem::For {
                    var,
                    start,
                    end,
                    inclusive,
                    body,
                    span,
                    ..
                } => {
                    out.push(DeferredItem::For {
                        var,
                        start,
                        end,
                        inclusive: *inclusive,
                        body,
                        span: *span,
                    });
                }
                ModuleItem::Stmt(stmt) => {
                    out.push(DeferredItem::Stmt(stmt));
                }
            }
        }
        out
    }

    #[allow(clippy::too_many_arguments)]
    fn register_reg_decl<'ast>(
        &mut self,
        source_name: &str,
        verilog_prefix: &str,
        ty: &TypeExpr,
        ty_span: Span,
        next: &'ast Option<RegNext>,
        init: &Option<Expr>,
        area_name: Option<String>,
        comments: &'ast [String],
        trailing_comment: &'ast Option<String>,
        span: Span,
    ) -> Option<DeferredItem<'ast>> {
        let rty = self.resolve_ty(ty, ty_span)?;
        if rty.contains_clock_or_reset() {
            self.elab.diags.push(
                Diagnostic::error(
                    "E101",
                    format!("reg `{source_name}` cannot contain `Clock` or `Reset`"),
                    ty_span,
                )
                .with_primary_label("invalid reg type"),
            );
            return None;
        }

        let Some(dom_name) = self.current_domain.clone() else {
            let msg = if self.domains.is_empty() {
                format!("cannot declare reg `{source_name}`: module has no `domain` declaration")
            } else {
                format!(
                    "reg `{source_name}` in multi-domain module must be declared inside `on <domain> {{ ... }}`"
                )
            };
            self.elab.diags.push(
                Diagnostic::error("E602", msg, span)
                    .with_primary_label("missing active clock domain"),
            );
            return None;
        };

        let init_ir = if let Some(init_expr) = init {
            let dom_has_rst = self
                .find_domain(&dom_name)
                .is_some_and(|d| d.rst.is_some());
            if !dom_has_rst {
                self.elab.diags.push(
                    Diagnostic::error(
                        "E603",
                        format!(
                            "cannot specify `init(...)` for reg `{source_name}` in resetless domain `{dom_name}`"
                        ),
                        init_expr.span,
                    )
                    .with_primary_label("domain has no reset signal"),
                );
                None
            } else {
                self.lower_reg_init_expr(source_name, &rty, init_expr)
            }
        } else {
            None
        };

        let width_exprs = self.collect_width_exprs(ty, true);
        self.register_signal_ir(
            source_name,
            verilog_prefix,
            &rty,
            SignalKind::Reg {
                domain: dom_name.clone(),
                init: init_ir.clone(),
            },
            area_name,
            &width_exprs,
            comments,
            trailing_comment,
            span,
        );

        next.as_ref().map(|n| DeferredItem::RegNext {
            verilog_name: verilog_prefix.to_string(),
            ty: rty,
            domain: dom_name,
            init_ir,
            next: n,
            comments,
            trailing_comment,
            span,
        })
    }

    fn lower_reg_init_expr(
        &mut self,
        reg_name: &str,
        rty: &ResolvedType,
        init_expr: &Expr,
    ) -> Option<ExprIr> {
        let elem_scalar = match rty {
            ResolvedType::Scalar(s) => s,
            ResolvedType::Vec { elem, .. } => match elem.as_ref() {
                ResolvedType::Scalar(s) => s,
                _ => {
                    self.elab.diags.push(
                        Diagnostic::error(
                            "E101",
                            format!(
                                "`init(...)` on reg `{reg_name}` is only supported for scalar or 1D scalar `Vec` registers"
                            ),
                            init_expr.span,
                        )
                        .with_primary_label("unsupported register type for `init`"),
                    );
                    return None;
                }
            },
            _ => {
                self.elab.diags.push(
                    Diagnostic::error(
                        "E101",
                        format!(
                            "`init(...)` on reg `{reg_name}` is only supported for scalar or 1D scalar `Vec` registers"
                        ),
                        init_expr.span,
                    )
                    .with_primary_label("unsupported register type for `init`"),
                );
                return None;
            }
        };

        let ir = self.lower_expr(init_expr, Some(elem_scalar))?;
        self.check_scalar_type_match(elem_scalar, &ir.ty, init_expr.span, "register `init` value");
        if !is_const_expr_ir(&ir) {
            self.elab.diags.push(
                Diagnostic::error(
                    "E101",
                    format!("`init(...)` expression for reg `{reg_name}` must be a compile-time constant"),
                    init_expr.span,
                )
                .with_primary_label("not a compile-time constant"),
            );
            return None;
        }
        Some(ir)
    }

    #[allow(clippy::too_many_arguments)]
    fn register_inst(
        &mut self,
        source_name: &str,
        module: &str,
        type_args: &[Expr],
        trailing_body_comments: &[String],
        comments: &[String],
        trailing_comment: &Option<String>,
        span: Span,
    ) -> Option<usize> {
        let mut eval_args = Vec::with_capacity(type_args.len());
        for a in type_args {
            match eval_const_expr(a, &self.const_env, self.elab.diags) {
                Some(ConstVal::Int(v)) => eval_args.push(v),
                Some(_) => {
                    self.elab.diags.push(
                        Diagnostic::error(
                            "E101",
                            format!("module `{module}` parameter argument must be an integer"),
                            a.span,
                        )
                        .with_primary_label("expected integer argument"),
                    );
                    return None;
                }
                None => return None,
            }
        }

        let program = self.elab.program;
        let Some((child_fid, child_decl)) = program.modules.get(module) else {
            self.elab.diags.push(
                Diagnostic::error("E100", format!("unknown module `{module}`"), span)
                    .with_primary_label("module not found"),
            );
            return None;
        };
        let child_fid = *child_fid;
        let child_params = &child_decl.params;

        let bound_params = self.elab.bind_params(
            "module",
            module,
            child_fid,
            child_params,
            &eval_args,
            span,
        )?;
        let cached = self.elab.specialize_module(module, bound_params, span)?;

        let verilog_inst_name = self.append_loop_suffix(source_name, 0);

        let mut flat_ports = HashMap::new();
        let mut port_order = Vec::new();
        for p in &cached.ports {
            for fp in flatten_port(&p.name, p.dir, &p.ty) {
                port_order.push(fp.name.clone());
                flat_ports.insert(
                    fp.name,
                    InstFlatPort {
                        dir: fp.dir,
                        ty: fp.ty,
                        bound_rhs: None,
                        inline_bound: false,
                        direct_post_segment: None,
                        comments: Vec::new(),
                        trailing_comment: None,
                        span,
                    },
                );
            }
        }

        let inst_idx = self.instances.len();
        self.instances.push(InstanceRecord {
            name: verilog_inst_name,
            raw_module_name: module.to_string(),
            module_name: cached.temp_name,
            ports: cached.ports,
            flat_ports,
            port_order,
            trailing_body_comments: trailing_body_comments.to_vec(),
            comments: comments.to_vec(),
            trailing_comment: trailing_comment.clone(),
            span,
        });
        self.define_symbol(source_name.to_string(), SymbolEntry::Instance(inst_idx));
        Some(inst_idx)
    }

    fn lower_deferred_top_items(&mut self, items: Vec<DeferredItem<'_>>) {
        for item in items {
            match item {
                DeferredItem::WireInit {
                    verilog_name,
                    ty,
                    init_expr,
                    comments,
                    trailing_comment,
                    span,
                } => {
                    if let Some(assign) = self.lower_wire_init_assign(
                        &verilog_name,
                        &ty,
                        init_expr,
                        comments,
                        trailing_comment,
                        span,
                    ) {
                        self.top_entries.push(AreaEntry::WireInit(assign));
                    }
                }
                DeferredItem::RegNext {
                    verilog_name,
                    ty,
                    domain,
                    init_ir,
                    next,
                    comments,
                    trailing_comment,
                    span,
                } => {
                    if let Some(seq) = self.lower_reg_next_block(
                        &verilog_name,
                        &ty,
                        domain,
                        init_ir,
                        next,
                        comments,
                        trailing_comment,
                        span,
                    ) {
                        self.flush_top_segment();
                        self.areas.push(AreaIr {
                            name: None,
                            comments: Vec::new(),
                            local_signals: Vec::new(),
                            assigns: Vec::new(),
                            comb_blocks: Vec::new(),
                            seq_blocks: vec![seq],
                            span,
                        });
                    }
                }
                DeferredItem::InstBindings { inst_idx, bindings } => {
                    self.lower_inst_bindings(inst_idx, bindings);
                }
                DeferredItem::OnDomain { domain, items: inner } => {
                    self.flush_top_segment();
                    let prev = self.current_domain.clone();
                    self.current_domain = domain;
                    self.lower_deferred_top_items(inner);
                    self.flush_top_segment();
                    self.current_domain = prev;
                }
                DeferredItem::Area {
                    name,
                    items: area_items,
                    comments,
                    span,
                } => {
                    self.flush_top_segment();
                    self.lower_area(name, area_items, comments, span);
                }
                DeferredItem::For {
                    var,
                    start,
                    end,
                    inclusive,
                    body,
                    span,
                } => {
                    self.lower_top_for(var, start, end, inclusive, body, span);
                }
                DeferredItem::Stmt(stmt) => {
                    let mut stmts = Vec::new();
                    let mut inferred_seqs = Vec::new();
                    self.lower_stmt_with_ctx(
                        stmt,
                        true,
                        true,
                        None,
                        0,
                        None,
                        &mut inferred_seqs,
                        &mut stmts,
                    );
                    for s in stmts {
                        self.top_entries.push(AreaEntry::Stmt(s));
                    }
                    if !inferred_seqs.is_empty() {
                        self.flush_top_segment();
                        for seq in inferred_seqs {
                            let span = seq.span;
                            self.areas.push(AreaIr {
                                name: None,
                                comments: Vec::new(),
                                local_signals: Vec::new(),
                                assigns: Vec::new(),
                                comb_blocks: Vec::new(),
                                seq_blocks: vec![seq],
                                span,
                            });
                        }
                    }
                }
            }
        }
    }

    fn lower_top_for(
        &mut self,
        var: &str,
        start_expr: &Expr,
        end_expr: &Expr,
        inclusive: bool,
        body: &[ModuleItem],
        _span: Span,
    ) {
        let Some((start, end)) = self.eval_for_bounds(start_expr, end_expr) else {
            return;
        };
        let end_excl = if inclusive {
            end.saturating_add(1)
        } else {
            end
        };

        let mut i = start;
        while i < end_excl {
            self.push_loop_var(var, i);
            self.symbol_scopes.push(HashMap::new());
            self.active_for_loops.push((var.to_string(), i));

            let deferred = self.register_top_items(body);
            self.lower_deferred_top_items(deferred);

            self.active_for_loops.pop();
            self.symbol_scopes.pop();
            self.pop_loop_var(var);
            i += 1;
        }
    }

    fn lower_area(
        &mut self,
        raw_name: Option<&str>,
        items: &[ModuleItem],
        comments: &[String],
        span: Span,
    ) {
        let final_name: Option<String> = raw_name.map(|n| self.append_loop_suffix(n, 0));
        let area_loop_depth = if raw_name.is_some() {
            self.active_for_loops.len()
        } else {
            0
        };

        let mut area_comments: Vec<String> = self
            .active_for_loops
            .iter()
            .map(|(var, val)| format!("[{var} = {val}]"))
            .collect();
        area_comments.extend(comments.iter().cloned());

        let saved_subst = self.param_subst.clone();
        self.push_scopes();

        let mut work = AreaWork::default();
        let deferred =
            self.register_area_items(items, final_name.as_deref(), area_loop_depth, &mut work);
        self.lower_deferred_area_items(
            deferred,
            final_name.as_deref(),
            area_loop_depth,
            &mut work,
        );

        self.pop_scopes();
        self.param_subst = saved_subst;

        let area_ir = self.project_area(final_name, area_comments, work, span);
        self.areas.push(area_ir);
    }

    fn register_area_items<'ast>(
        &mut self,
        items: &'ast [ModuleItem],
        area_name: Option<&str>,
        area_loop_depth: usize,
        work: &mut AreaWork,
    ) -> Vec<DeferredItem<'ast>> {
        let mut out = Vec::new();
        for item in items {
            match item {
                ModuleItem::Domain { span, .. } => {
                    self.elab.diags.push(
                        Diagnostic::error(
                            "E602",
                            "`domain` declarations must appear at module top level",
                            *span,
                        )
                        .with_primary_label("invalid inside `area`"),
                    );
                }
                ModuleItem::OnDomain { span, .. } => {
                    self.elab.diags.push(
                        Diagnostic::error(
                            "E602",
                            "`on <domain>` blocks must wrap `area`, not appear inside `area`",
                            *span,
                        )
                        .with_primary_label("invalid inside `area`"),
                    );
                }
                ModuleItem::Area { span, .. } => {
                    self.elab.diags.push(
                        Diagnostic::error("E100", "nested `area` blocks are not allowed", *span)
                            .with_primary_label("nested `area` here"),
                    );
                }
                ModuleItem::Inst { span, .. } => {
                    self.elab.diags.push(
                        Diagnostic::error(
                            "E100",
                            "submodule `inst` declarations must appear at module top level",
                            *span,
                        )
                        .with_primary_label("invalid inside `area`"),
                    );
                }
                ModuleItem::Const(c) => {
                    if let Some(val) = eval_const_expr(&c.value, &self.const_env, self.elab.diags) {
                        if self.emit_param_refs && expr_uses_any_key(&c.value, &self.param_subst) {
                            if let Some(formatted) = format_verilog_param_expr(
                                &c.value,
                                &self.param_subst,
                                &self.const_env,
                            ) {
                                self.param_subst.insert(c.name.clone(), formatted);
                            }
                        }
                        self.const_env.define(c.name.clone(), val);
                    }
                }
                ModuleItem::GenIf {
                    cond,
                    then_items,
                    else_items,
                    ..
                } => {
                    if let Some(taken) = self.eval_gen_if_cond(cond) {
                        let branch = if taken { then_items } else { else_items };
                        let mut branch_deferred = self.register_area_items(
                            branch,
                            area_name,
                            area_loop_depth,
                            work,
                        );
                        out.append(&mut branch_deferred);
                    }
                }
                ModuleItem::Signal {
                    name,
                    ty,
                    ty_span,
                    init_expr,
                    as_reg,
                    next,
                    init,
                    comments,
                    trailing_comment,
                    span,
                } => {
                    let is_reg = *as_reg || init.is_some() || next.is_some();
                    let base_name = match area_name {
                        Some(a) => format!("{a}_{name}"),
                        None => name.clone(),
                    };
                    let verilog_name = self.append_loop_suffix(&base_name, area_loop_depth);
                    if is_reg {
                        let before_len = self.signals.len();
                        if let Some(def) = self.register_reg_decl(
                            name,
                            &verilog_name,
                            ty,
                            *ty_span,
                            next,
                            init,
                            area_name.map(ToString::to_string),
                            comments,
                            trailing_comment,
                            *span,
                        ) {
                            out.push(def);
                        }
                        for sig in &self.signals[before_len..] {
                            work.local_signals.push(sig.name.clone());
                        }
                    } else if let Some(rty) = self.resolve_ty(ty, *ty_span) {
                        if rty.contains_clock_or_reset() {
                            self.elab.diags.push(
                                Diagnostic::error(
                                    "E101",
                                    format!("wire `{name}` cannot contain `Clock` or `Reset`"),
                                    *ty_span,
                                )
                                .with_primary_label("invalid wire type"),
                            );
                            continue;
                        }
                        let width_exprs = self.collect_width_exprs(ty, true);
                        let flat_names = self.register_signal_ir(
                            name,
                            &verilog_name,
                            &rty,
                            SignalKind::Wire,
                            area_name.map(ToString::to_string),
                            &width_exprs,
                            comments,
                            trailing_comment,
                            *span,
                        );
                        work.local_signals.extend(flat_names);
                        if let Some(init) = init_expr {
                            out.push(DeferredItem::WireInit {
                                verilog_name,
                                ty: rty,
                                init_expr: init,
                                comments,
                                trailing_comment,
                                span: *span,
                            });
                        }
                    }
                }
                ModuleItem::For {
                    var,
                    start,
                    end,
                    inclusive,
                    body,
                    span,
                    ..
                } => {
                    out.push(DeferredItem::For {
                        var,
                        start,
                        end,
                        inclusive: *inclusive,
                        body,
                        span: *span,
                    });
                }
                ModuleItem::Stmt(stmt) => {
                    out.push(DeferredItem::Stmt(stmt));
                }
            }
        }
        out
    }

    fn lower_deferred_area_items(
        &mut self,
        items: Vec<DeferredItem<'_>>,
        area_name: Option<&str>,
        area_loop_depth: usize,
        work: &mut AreaWork,
    ) {
        for item in items {
            match item {
                DeferredItem::WireInit {
                    verilog_name,
                    ty,
                    init_expr,
                    comments,
                    trailing_comment,
                    span,
                } => {
                    if let Some(assign) = self.lower_wire_init_assign(
                        &verilog_name,
                        &ty,
                        init_expr,
                        comments,
                        trailing_comment,
                        span,
                    ) {
                        work.entries.push(AreaEntry::WireInit(assign));
                    }
                }
                DeferredItem::RegNext {
                    verilog_name,
                    ty,
                    domain,
                    init_ir,
                    next,
                    comments,
                    trailing_comment,
                    span,
                } => {
                    if let Some(seq) = self.lower_reg_next_block(
                        &verilog_name,
                        &ty,
                        domain,
                        init_ir,
                        next,
                        comments,
                        trailing_comment,
                        span,
                    ) {
                        work.reg_next_blocks.push(seq);
                    }
                }
                DeferredItem::For {
                    var,
                    start,
                    end,
                    inclusive,
                    body,
                    ..
                } => {
                    if let Some((s, e)) = self.eval_for_bounds(start, end) {
                        let end_excl = if inclusive { e.saturating_add(1) } else { e };
                        let mut i = s;
                        while i < end_excl {
                            self.push_loop_var(var, i);
                            self.symbol_scopes.push(HashMap::new());
                            self.active_for_loops.push((var.to_string(), i));
                            let inner = self.register_area_items(
                                body,
                                area_name,
                                area_loop_depth,
                                work,
                            );
                            self.lower_deferred_area_items(
                                inner,
                                area_name,
                                area_loop_depth,
                                work,
                            );
                            self.active_for_loops.pop();
                            self.symbol_scopes.pop();
                            self.pop_loop_var(var);
                            i += 1;
                        }
                    }
                }
                DeferredItem::Stmt(stmt) => {
                    let mut lowered = Vec::new();
                    self.lower_stmt_with_ctx(
                        stmt,
                        true,
                        true,
                        area_name,
                        area_loop_depth,
                        Some(&mut work.local_signals),
                        &mut work.reg_next_blocks,
                        &mut lowered,
                    );
                    for s in lowered {
                        work.entries.push(AreaEntry::Stmt(s));
                    }
                }
                DeferredItem::InstBindings { .. }
                | DeferredItem::OnDomain { .. }
                | DeferredItem::Area { .. } => {}
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn lower_wire_init_assign(
        &mut self,
        verilog_name: &str,
        ty: &ResolvedType,
        init_expr: &Expr,
        comments: &[String],
        trailing_comment: &Option<String>,
        span: Span,
    ) -> Option<AssignIr> {
        let Some(scalar_ty) = ty.as_scalar() else {
            self.elab.diags.push(
                Diagnostic::error(
                    "E101",
                    format!(
                        "inline wire initialization `= expr` is only supported for scalar wires (`{verilog_name}`)"
                    ),
                    span,
                )
                .with_primary_label("non-scalar wire initializer"),
            );
            return None;
        };

        let rhs = self.lower_expr(init_expr, Some(scalar_ty))?;
        self.check_scalar_type_match(scalar_ty, &rhs.ty, init_expr.span, "wire initialization");
        Some(AssignIr {
            lhs: LValueIr::Signal(verilog_name.to_string()),
            rhs,
            comments: comments.to_vec(),
            trailing_comment: trailing_comment.clone(),
            span,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn lower_reg_next_block(
        &mut self,
        verilog_name: &str,
        ty: &ResolvedType,
        domain: String,
        init_ir: Option<ExprIr>,
        next: &RegNext,
        comments: &[String],
        trailing_comment: &Option<String>,
        span: Span,
    ) -> Option<SeqBlockIr> {
        let Some(scalar_ty) = ty.as_scalar() else {
            self.elab.diags.push(
                Diagnostic::error(
                    "E101",
                    format!("`next`/`next_when` is only supported on scalar registers (`{verilog_name}`)"),
                    span,
                )
                .with_primary_label("non-scalar register"),
            );
            return None;
        };

        let lv = LValueIr::Signal(verilog_name.to_string());
        let stmts = match next {
            RegNext::Next(d_expr) => {
                let d_ir = self.lower_expr(d_expr, Some(scalar_ty))?;
                self.check_scalar_type_match(scalar_ty, &d_ir.ty, d_expr.span, "`next(...)` expression");
                vec![StmtIr::Assign {
                    lhs: lv.clone(),
                    rhs: d_ir,
                    comments: Vec::new(),
                    trailing_comment: trailing_comment.clone(),
                    span,
                }]
            }
            RegNext::NextWhen { cond, val } => {
                let c_ir = self.lower_expr(cond, Some(&ScalarType::Bool))?;
                if c_ir.ty != ScalarType::Bool {
                    self.elab.diags.push(
                        Diagnostic::error(
                            "E101",
                            format!(
                                "`next_when` condition must be `Bool`, found `{}`",
                                c_ir.ty
                            ),
                            cond.span,
                        )
                        .with_primary_label("expected `Bool`"),
                    );
                    return None;
                }
                let d_ir = self.lower_expr(val, Some(scalar_ty))?;
                self.check_scalar_type_match(
                    scalar_ty,
                    &d_ir.ty,
                    val.span,
                    "`next_when(...)` value",
                );
                vec![StmtIr::If {
                    cond: c_ir,
                    then_body: vec![StmtIr::Assign {
                        lhs: lv.clone(),
                        rhs: d_ir,
                        comments: Vec::new(),
                        trailing_comment: trailing_comment.clone(),
                        span,
                    }],
                    else_body: Vec::new(),
                    else_comments: Vec::new(),
                    comments: Vec::new(),
                    span,
                }]
            }
        };

        let has_reset = init_ir.is_some();
        let resets = init_ir.into_iter().map(|i| (lv.clone(), i)).collect();

        Some(SeqBlockIr {
            domain,
            has_reset,
            resets,
            stmts,
            comments: comments.to_vec(),
            span,
        })
    }

    fn is_simple_top_comb_assign(&self, lv: &LValueIr) -> bool {
        if self.is_reg_signal(lv.signal_name()) {
            return false;
        }
        match lv {
            LValueIr::Signal(_) => true,
            LValueIr::Index { idx, .. } => matches!(idx.kind, ExprIrKind::Lit { .. }),
        }
    }

    /// Flushes the current contiguous top-level segment (Item 13 — confirmed 2B semantics):
    /// - Simple unconditional wire assigns whose signal is NOT also written by any control/reg/dynamic
    ///   statement remain clean `AssignIr`s (preserving `E201` for duplicate unconditional assigns).
    /// - Control statements (`If`, `Match`, `MethodAction`), reg assigns, dynamic-index assigns, and
    ///   default unconditional wire assigns for signals overridden by control statements are partitioned
    ///   into connected components by written signal name and projected as individual `AreaIr`s in
    ///   exact source order.
    fn flush_top_segment(&mut self) {
        self.top_segment_id += 1;
        if self.top_entries.is_empty() {
            return;
        }
        let entries = std::mem::take(&mut self.top_entries);
        let n = entries.len();

        let mut is_simple_comb = vec![false; n];
        let mut entry_sigs: Vec<Vec<String>> = Vec::with_capacity(n);
        let mut complex_written_sigs: HashSet<String> = HashSet::new();

        for (i, entry) in entries.iter().enumerate() {
            match entry {
                AreaEntry::WireInit(assign) => {
                    is_simple_comb[i] = true;
                    entry_sigs.push(vec![assign.lhs.signal_name().to_string()]);
                }
                AreaEntry::Stmt(stmt) => {
                    let simple = matches!(
                        stmt,
                        StmtIr::Assign { lhs, .. } if self.is_simple_top_comb_assign(lhs)
                    );
                    is_simple_comb[i] = simple;
                    let mut sigs = Vec::new();
                    collect_written_signals(std::slice::from_ref(stmt), &mut sigs);
                    if !simple {
                        for s in &sigs {
                            complex_written_sigs.insert(s.clone());
                        }
                    }
                    entry_sigs.push(sigs);
                }
            }
        }

        // Determine which entries belong to connected-component grouping vs plain `assign`.
        let mut is_grouped = vec![false; n];
        for i in 0..n {
            if !is_simple_comb[i]
                || entry_sigs[i]
                    .iter()
                    .any(|s| complex_written_sigs.contains(s))
            {
                is_grouped[i] = true;
            }
        }

        // Union-Find over grouped entries sharing any written signal name.
        let mut parent: Vec<usize> = (0..n).collect();
        fn uf_find(parent: &mut [usize], mut x: usize) -> usize {
            while parent[x] != x {
                parent[x] = parent[parent[x]];
                x = parent[x];
            }
            x
        }
        fn uf_union(parent: &mut [usize], a: usize, b: usize) {
            let ra = uf_find(parent, a);
            let rb = uf_find(parent, b);
            if ra != rb {
                if ra < rb {
                    parent[rb] = ra;
                } else {
                    parent[ra] = rb;
                }
            }
        }

        let mut sig_owner: HashMap<&str, usize> = HashMap::new();
        for i in 0..n {
            if !is_grouped[i] {
                continue;
            }
            for sig in &entry_sigs[i] {
                if let Some(&prev) = sig_owner.get(sig.as_str()) {
                    uf_union(&mut parent, prev, i);
                } else {
                    sig_owner.insert(sig.as_str(), i);
                }
            }
        }

        // Group member indices by canonical root (which is always the smallest index in the component).
        let mut comp_members: HashMap<usize, Vec<usize>> = HashMap::new();
        for (i, &grouped) in is_grouped.iter().enumerate() {
            if grouped {
                let root = uf_find(&mut parent, i);
                comp_members.entry(root).or_default().push(i);
            }
        }

        let mut entry_slots: Vec<Option<AreaEntry>> = entries.into_iter().map(Some).collect();
        let mut pending_assigns: Vec<AssignIr> = Vec::new();
        let mut pending_span: Option<Span> = None;

        let flush_plain = |areas: &mut Vec<AreaIr>,
                           pending: &mut Vec<AssignIr>,
                           pspan: &mut Option<Span>| {
            if pending.is_empty() {
                return;
            }
            areas.push(AreaIr {
                name: None,
                comments: Vec::new(),
                local_signals: Vec::new(),
                assigns: std::mem::take(pending),
                comb_blocks: Vec::new(),
                seq_blocks: Vec::new(),
                span: pspan.take().unwrap_or_default(),
            });
        };

        for i in 0..n {
            if !is_grouped[i] {
                let Some(entry) = entry_slots[i].take() else {
                    continue;
                };
                let assign = match entry {
                    AreaEntry::WireInit(a) => a,
                    AreaEntry::Stmt(StmtIr::Assign {
                        lhs,
                        rhs,
                        comments,
                        trailing_comment,
                        span,
                    }) => AssignIr {
                        lhs,
                        rhs,
                        comments,
                        trailing_comment,
                        span,
                    },
                    _ => unreachable!(),
                };
                pending_span = Some(match pending_span {
                    Some(prev) => prev.merge(assign.span),
                    None => assign.span,
                });
                pending_assigns.push(assign);
            } else if let Some(members) = comp_members.remove(&i) {
                flush_plain(&mut self.areas, &mut pending_assigns, &mut pending_span);
                let mut comp_entries = Vec::with_capacity(members.len());
                let mut comp_span: Option<Span> = None;
                for idx in members {
                    if let Some(e) = entry_slots[idx].take() {
                        let es = match &e {
                            AreaEntry::WireInit(a) => a.span,
                            AreaEntry::Stmt(s) => stmt_ir_span(s),
                        };
                        comp_span = Some(match comp_span {
                            Some(prev) => prev.merge(es),
                            None => es,
                        });
                        comp_entries.push(e);
                    }
                }
                let work = AreaWork {
                    entries: comp_entries,
                    ..AreaWork::default()
                };
                let area_ir = self.project_area(
                    None,
                    Vec::new(),
                    work,
                    comp_span.unwrap_or_default(),
                );
                if !area_ir.assigns.is_empty()
                    || !area_ir.comb_blocks.is_empty()
                    || !area_ir.seq_blocks.is_empty()
                {
                    self.areas.push(area_ir);
                }
            }
        }

        flush_plain(&mut self.areas, &mut pending_assigns, &mut pending_span);
    }

    fn eval_gen_if_cond(&mut self, cond: &Expr) -> Option<bool> {
        match eval_const_expr(cond, &self.const_env, self.elab.diags)? {
            ConstVal::Bool(b) => Some(b),
            _ => {
                self.elab.diags.push(
                    Diagnostic::error(
                        "E101",
                        "`gen if` condition must evaluate to a compile-time `Bool`",
                        cond.span,
                    )
                    .with_primary_label("expected `Bool`"),
                );
                None
            }
        }
    }

    fn eval_for_bounds(&mut self, start: &Expr, end: &Expr) -> Option<(i128, i128)> {
        let s = match eval_const_expr(start, &self.const_env, self.elab.diags)? {
            ConstVal::Int(v) => v,
            _ => {
                self.elab.diags.push(
                    Diagnostic::error(
                        "E101",
                        "`for` loop start bound must be a compile-time integer",
                        start.span,
                    )
                    .with_primary_label("expected integer"),
                );
                return None;
            }
        };
        let e = match eval_const_expr(end, &self.const_env, self.elab.diags)? {
            ConstVal::Int(v) => v,
            _ => {
                self.elab.diags.push(
                    Diagnostic::error(
                        "E101",
                        "`for` loop end bound must be a compile-time integer",
                        end.span,
                    )
                    .with_primary_label("expected integer"),
                );
                return None;
            }
        };
        Some((s, e))
    }

    // =========================================================================
    // 4. Submodule Instantiation Bindings & Bundle `<>` Lowering
    // =========================================================================

    fn lower_inst_bindings(&mut self, inst_idx: usize, bindings: &[PortBinding]) {
        for b in bindings {
            match b {
                PortBinding::Assign {
                    port,
                    expr,
                    comments,
                    trailing_comment,
                    span,
                } => {
                    self.lower_inst_assign_binding(
                        inst_idx,
                        port,
                        expr,
                        comments,
                        trailing_comment,
                        *span,
                    );
                }
                PortBinding::Connect {
                    port,
                    target,
                    comments,
                    trailing_comment,
                    span,
                } => {
                    self.lower_inst_connect_binding(
                        inst_idx,
                        port,
                        target,
                        comments,
                        trailing_comment,
                        *span,
                    );
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn lower_inst_assign_binding(
        &mut self,
        inst_idx: usize,
        port_name: &str,
        expr: &Expr,
        comments: &[String],
        trailing_comment: &Option<String>,
        span: Span,
    ) {
        let child_port = self.instances[inst_idx]
            .ports
            .iter()
            .find(|p| p.name == port_name)
            .cloned();
        let Some(cp) = child_port else {
            let mod_name = self.instances[inst_idx].raw_module_name.clone();
            self.elab.diags.push(
                Diagnostic::error(
                    "E601",
                    format!("submodule `{mod_name}` has no port `{port_name}`"),
                    span,
                )
                .with_primary_label("unknown port"),
            );
            return;
        };

        if contains_bundle(&cp.ty) {
            self.elab.diags.push(
                Diagnostic::error(
                    "E601",
                    format!(
                        "bundle port `{port_name}` must be connected using `<>` instead of `=`"
                    ),
                    span,
                )
                .with_primary_label("use `<>` for bundle ports"),
            );
            return;
        }

        let child_dir = FieldDir::from_port_dir(cp.dir);
        match &cp.ty {
            ResolvedType::Clock => {
                if let PathOutcome::Resolved(ValueRef::ClockOrReset {
                    name,
                    ty: FlatPortType::Clock,
                    ..
                }) = self.resolve_value_path(expr)
                {
                    self.bind_inst_flat_port_rhs(
                        inst_idx,
                        port_name,
                        InstConnRhs::Signal(name),
                        true,
                        None,
                        comments,
                        trailing_comment,
                        span,
                    );
                } else {
                    self.elab.diags.push(
                        Diagnostic::error(
                            "E101",
                            format!("port `{port_name}` expects a `Clock` signal"),
                            expr.span,
                        )
                        .with_primary_label("expected `Clock`"),
                    );
                }
            }
            ResolvedType::Reset(child_rk) => {
                if let PathOutcome::Resolved(ValueRef::ClockOrReset {
                    name,
                    ty: FlatPortType::Reset(parent_rk),
                    ..
                }) = self.resolve_value_path(expr)
                {
                    if parent_rk != *child_rk {
                        self.elab.diags.push(
                            Diagnostic::error(
                                "E101",
                                format!("reset kind mismatch for port `{port_name}`"),
                                expr.span,
                            )
                            .with_primary_label("incompatible `Reset` polarity/sync mode"),
                        );
                    } else {
                        self.bind_inst_flat_port_rhs(
                            inst_idx,
                            port_name,
                            InstConnRhs::Signal(name),
                            true,
                            None,
                            comments,
                            trailing_comment,
                            span,
                        );
                    }
                } else {
                    self.elab.diags.push(
                        Diagnostic::error(
                            "E101",
                            format!("port `{port_name}` expects a `Reset` signal"),
                            expr.span,
                        )
                        .with_primary_label("expected `Reset`"),
                    );
                }
            }
            ResolvedType::Scalar(child_scalar) => match child_dir {
                FieldDir::In => {
                    // Direct signal/port binding: zero extra wires!
                    if let PathOutcome::Resolved(ValueRef::Scalar { name, ty, kind }) =
                        self.resolve_value_path(expr)
                    {
                        if self.check_scalar_type_match(
                            child_scalar,
                            &ty,
                            expr.span,
                            "port binding",
                        ) {
                            let actual_sig = match kind {
                                RefKind::InstPort {
                                    inst_idx: other_inst,
                                    flat_port,
                                    ..
                                } => self.ensure_inst_port_wire(other_inst, &flat_port, expr.span),
                                _ => name,
                            };
                            self.bind_inst_flat_port_rhs(
                                inst_idx,
                                port_name,
                                InstConnRhs::Signal(actual_sig),
                                true,
                                None,
                                comments,
                                trailing_comment,
                                span,
                            );
                        }
                        return;
                    }

                    // Complex expression: bind directly as `InstConnRhs::Expr` (Item 3, zero intermediate wire!).
                    if let Some(rhs) = self.lower_expr(expr, Some(child_scalar)) {
                        if self.check_scalar_type_match(
                            child_scalar,
                            &rhs.ty,
                            expr.span,
                            "port binding",
                        ) {
                            self.bind_inst_flat_port_rhs(
                                inst_idx,
                                port_name,
                                InstConnRhs::Expr(rhs),
                                true,
                                None,
                                comments,
                                trailing_comment,
                                span,
                            );
                        }
                    }
                }
                FieldDir::Out => {
                    if let PathOutcome::Resolved(ValueRef::Scalar { name, ty, kind }) =
                        self.resolve_value_path(expr)
                    {
                        match kind {
                            RefKind::Port(FieldDir::In) => {
                                self.elab.diags.push(
                                    Diagnostic::error(
                                        "E601",
                                        format!("cannot bind submodule output `{port_name}` to input port `{name}`"),
                                        expr.span,
                                    )
                                    .with_primary_label("cannot drive input port"),
                                );
                                return;
                            }
                            RefKind::Reg { .. } => {
                                self.elab.diags.push(
                                    Diagnostic::error(
                                        "E601",
                                        format!("cannot bind submodule output `{port_name}` directly to reg `{name}`"),
                                        expr.span,
                                    )
                                    .with_primary_label("use a `wire` or assign inside an `area`"),
                                );
                                return;
                            }
                            RefKind::InstPort {
                                child_dir: FieldDir::Out,
                                ..
                            } => {
                                self.elab.diags.push(
                                    Diagnostic::error(
                                        "E601",
                                        format!("cannot bind submodule output `{port_name}` to another submodule output"),
                                        expr.span,
                                    )
                                    .with_primary_label("conflicting output drivers"),
                                );
                                return;
                            }
                            _ => {}
                        }
                        if self.check_scalar_type_match(
                            &ty,
                            child_scalar,
                            expr.span,
                            "output port binding",
                        ) {
                            let target_sig = match kind {
                                RefKind::InstPort {
                                    inst_idx: other_inst,
                                    flat_port,
                                    ..
                                } => {
                                    if !self.check_not_inline_bound(other_inst, &flat_port, expr.span)
                                    {
                                        return;
                                    }
                                    self.ensure_inst_port_wire(other_inst, &flat_port, expr.span)
                                }
                                _ => name,
                            };
                            self.bind_inst_flat_port_rhs(
                                inst_idx,
                                port_name,
                                InstConnRhs::Signal(target_sig),
                                true,
                                None,
                                comments,
                                trailing_comment,
                                span,
                            );
                        }
                    } else if let Some((lv, lv_ty, is_reg)) = self.lower_lvalue(expr) {
                        if is_reg {
                            self.elab.diags.push(
                                Diagnostic::error(
                                    "E601",
                                    format!("cannot bind submodule output `{port_name}` directly to a `reg`"),
                                    expr.span,
                                )
                                .with_primary_label("expected a `wire` or `out` port"),
                            );
                            return;
                        }
                        if self.check_scalar_type_match(
                            &lv_ty,
                            child_scalar,
                            expr.span,
                            "output port binding",
                        ) {
                            if !self.check_not_inline_bound(inst_idx, port_name, span) {
                                return;
                            }
                            let wire_name = self.ensure_inst_port_wire(inst_idx, port_name, span);
                            if let Some(fp) = self.instances[inst_idx].flat_ports.get_mut(port_name)
                            {
                                fp.inline_bound = true;
                                fp.comments = comments.to_vec();
                                fp.trailing_comment = trailing_comment.clone();
                                fp.span = span;
                            }
                            self.top_entries.push(AreaEntry::WireInit(AssignIr {
                                lhs: lv,
                                rhs: ExprIr::new(
                                    ExprIrKind::Signal(wire_name),
                                    child_scalar.clone(),
                                    span,
                                ),
                                comments: Vec::new(),
                                trailing_comment: None,
                                span,
                            }));
                        }
                    }
                }
            },
            ResolvedType::Vec { .. } => {
                // Non-bundle Vec port binding (e.g. `data = vec_sig`).
                let lhs_ref = ValueRef::Composite {
                    prefix: cp.name.clone(),
                    ty: cp.ty.clone(),
                    source: CompositeSource::InstPort {
                        inst_idx,
                        child_dir,
                    },
                };
                match self.resolve_value_path(expr) {
                    PathOutcome::Resolved(rhs_ref) => {
                        let mut stmts = Vec::new();
                        self.lower_connect_refs(
                            &lhs_ref,
                            &rhs_ref,
                            true,
                            true,
                            comments,
                            trailing_comment,
                            span,
                            &mut stmts,
                        );
                        for s in stmts {
                            self.top_entries.push(AreaEntry::Stmt(s));
                        }
                    }
                    PathOutcome::NotAPath => {
                        self.elab.diags.push(
                            Diagnostic::error(
                                "E101",
                                format!("vector port `{port_name}` must be bound to a matching vector signal or port"),
                                expr.span,
                            )
                            .with_primary_label("expected vector signal/port"),
                        );
                    }
                    PathOutcome::Error => {}
                }
            }
            ResolvedType::Bundle(_) => unreachable!("checked above"),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn lower_inst_connect_binding(
        &mut self,
        inst_idx: usize,
        port_name: &str,
        target: &Expr,
        comments: &[String],
        trailing_comment: &Option<String>,
        span: Span,
    ) {
        let child_port = self.instances[inst_idx]
            .ports
            .iter()
            .find(|p| p.name == port_name)
            .cloned();
        let Some(cp) = child_port else {
            let mod_name = self.instances[inst_idx].raw_module_name.clone();
            self.elab.diags.push(
                Diagnostic::error(
                    "E601",
                    format!("submodule `{mod_name}` has no port `{port_name}`"),
                    span,
                )
                .with_primary_label("unknown port"),
            );
            return;
        };

        if !contains_bundle(&cp.ty) {
            self.elab.diags.push(
                Diagnostic::error(
                    "E107",
                    format!("port `{port_name}` is not a bundle; use `=` instead of `<>`"),
                    span,
                )
                .with_primary_label("not a bundle port"),
            );
            return;
        }

        let lhs_ref = ValueRef::Composite {
            prefix: cp.name.clone(),
            ty: cp.ty.clone(),
            source: CompositeSource::InstPort {
                inst_idx,
                child_dir: FieldDir::from_port_dir(cp.dir),
            },
        };

        match self.resolve_value_path(target) {
            PathOutcome::Resolved(rhs_ref) => {
                let mut stmts = Vec::new();
                self.lower_connect_refs(
                    &lhs_ref,
                    &rhs_ref,
                    true,
                    true,
                    comments,
                    trailing_comment,
                    span,
                    &mut stmts,
                );
                for s in stmts {
                    self.top_entries.push(AreaEntry::Stmt(s));
                }
            }
            PathOutcome::NotAPath => {
                self.elab.diags.push(
                    Diagnostic::error(
                        "E107",
                        format!("`<>` target for port `{port_name}` must be a bundle signal or port"),
                        target.span,
                    )
                    .with_primary_label("expected bundle"),
                );
            }
            PathOutcome::Error => {}
        }
    }

    fn check_not_inline_bound(&mut self, inst_idx: usize, flat_port: &str, span: Span) -> bool {
        if let Some(fp) = self.instances[inst_idx].flat_ports.get(flat_port) {
            if fp.bound_rhs.is_some() && fp.inline_bound {
                let prev = fp.span;
                let inst_name = self.instances[inst_idx].name.clone();
                self.elab.diags.push(
                    Diagnostic::error(
                        "E201",
                        format!("duplicate binding for port `{flat_port}` of instance `{inst_name}`"),
                        span,
                    )
                    .with_primary_label("second binding here")
                    .with_secondary_label(prev, "first bound here"),
                );
                return false;
            }
        }
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn bind_inst_flat_port_rhs(
        &mut self,
        inst_idx: usize,
        flat_port: &str,
        rhs: InstConnRhs,
        inline: bool,
        direct_post_segment: Option<usize>,
        comments: &[String],
        trailing_comment: &Option<String>,
        span: Span,
    ) {
        if !self.check_not_inline_bound(inst_idx, flat_port, span) {
            return;
        }
        if let Some(fp) = self.instances[inst_idx].flat_ports.get_mut(flat_port) {
            fp.bound_rhs = Some(rhs);
            fp.inline_bound = inline;
            fp.direct_post_segment = direct_post_segment;
            fp.comments = comments.to_vec();
            fp.trailing_comment = trailing_comment.clone();
            fp.span = span;
        }
    }

    fn create_inst_port_wire_signal(&mut self, inst_idx: usize, flat_port: &str, span: Span) -> String {
        let inst_name = self.instances[inst_idx].name.clone();
        let wire_name = format!("{inst_name}_{flat_port}");
        let fp_ty = self.instances[inst_idx]
            .flat_ports
            .get(flat_port)
            .map(|fp| fp.ty.clone());

        if let Some(FlatPortType::Scalar(scalar_ty)) = fp_ty {
            if !self.signal_index.contains_key(&wire_name) {
                let sig_idx = self.signals.len();
                self.signal_index.insert(wire_name.clone(), sig_idx);
                self.signals.push(SignalIr {
                    name: wire_name.clone(),
                    kind: SignalKind::Wire,
                    ty: scalar_ty,
                    width_expr: None,
                    array_len: None,
                    array_len_expr: None,
                    is_comb_reg: false,
                    area: None,
                    comments: Vec::new(),
                    trailing_comment: None,
                    span,
                });
            }
        }
        wire_name
    }

    fn ensure_inst_port_wire(&mut self, inst_idx: usize, flat_port: &str, span: Span) -> String {
        if let Some(existing) = self.instances[inst_idx]
            .flat_ports
            .get(flat_port)
            .and_then(|fp| fp.bound_rhs.clone())
        {
            match existing {
                InstConnRhs::Signal(s) => return s,
                InstConnRhs::Expr(expr_ir) => {
                    let wire_name = self.create_inst_port_wire_signal(inst_idx, flat_port, span);
                    let prev_span = self.instances[inst_idx].flat_ports[flat_port].span;
                    if let Some(fp) = self.instances[inst_idx].flat_ports.get_mut(flat_port) {
                        fp.bound_rhs = Some(InstConnRhs::Signal(wire_name.clone()));
                        fp.direct_post_segment = None;
                    }
                    self.top_entries.push(AreaEntry::WireInit(AssignIr {
                        lhs: LValueIr::Signal(wire_name.clone()),
                        rhs: expr_ir,
                        comments: Vec::new(),
                        trailing_comment: None,
                        span: prev_span,
                    }));
                    return wire_name;
                }
            }
        }

        let wire_name = self.create_inst_port_wire_signal(inst_idx, flat_port, span);
        if let Some(fp) = self.instances[inst_idx].flat_ports.get_mut(flat_port) {
            fp.bound_rhs = Some(InstConnRhs::Signal(wire_name.clone()));
            fp.span = span;
        }
        wire_name
    }

    /// Demotes a post-instantiation direct-bound `In` port back to a wire + `StmtIr::Assign`
    /// inside `top_entries` when a conditional override follows in the same top-level segment.
    fn demote_direct_post_inst_port(&mut self, inst_idx: usize, flat_port: &str, span: Span) -> String {
        let prev_info = self.instances[inst_idx].flat_ports.get(flat_port).map(|fp| {
            (
                fp.bound_rhs.clone(),
                fp.ty.clone(),
                fp.comments.clone(),
                fp.trailing_comment.clone(),
                fp.span,
            )
        });
        let wire_name = self.create_inst_port_wire_signal(inst_idx, flat_port, span);
        if let Some(fp) = self.instances[inst_idx].flat_ports.get_mut(flat_port) {
            fp.bound_rhs = Some(InstConnRhs::Signal(wire_name.clone()));
            fp.direct_post_segment = None;
            fp.comments.clear();
            fp.trailing_comment = None;
        }
        if let Some((Some(prev_rhs), FlatPortType::Scalar(scalar_ty), comments, trailing_comment, prev_span)) =
            prev_info
        {
            let rhs_ir = match prev_rhs {
                InstConnRhs::Signal(s) => ExprIr::new(ExprIrKind::Signal(s), scalar_ty, prev_span),
                InstConnRhs::Expr(e) => e,
            };
            self.top_entries.push(AreaEntry::Stmt(StmtIr::Assign {
                lhs: LValueIr::Signal(wire_name.clone()),
                rhs: rhs_ir,
                comments,
                trailing_comment,
                span: prev_span,
            }));
        }
        wire_name
    }

    #[allow(clippy::too_many_arguments)]
    fn lower_connect_stmt(
        &mut self,
        lhs: &Expr,
        rhs: &Expr,
        is_unconditional: bool,
        comments: &[String],
        trailing_comment: &Option<String>,
        span: Span,
        out_stmts: &mut Vec<StmtIr>,
    ) {
        let lhs_ref = match self.resolve_value_path(lhs) {
            PathOutcome::Resolved(v) => v,
            PathOutcome::NotAPath => {
                self.elab.diags.push(
                    Diagnostic::error(
                        "E107",
                        "left-hand side of `<>` must be a bundle signal or port",
                        lhs.span,
                    )
                    .with_primary_label("expected bundle"),
                );
                return;
            }
            PathOutcome::Error => return,
        };
        let rhs_ref = match self.resolve_value_path(rhs) {
            PathOutcome::Resolved(v) => v,
            PathOutcome::NotAPath => {
                self.elab.diags.push(
                    Diagnostic::error(
                        "E107",
                        "right-hand side of `<>` must be a bundle signal or port",
                        rhs.span,
                    )
                    .with_primary_label("expected bundle"),
                );
                return;
            }
            PathOutcome::Error => return,
        };

        self.lower_connect_refs(
            &lhs_ref,
            &rhs_ref,
            is_unconditional,
            false,
            comments,
            trailing_comment,
            span,
            out_stmts,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn lower_connect_refs(
        &mut self,
        lhs: &ValueRef,
        rhs: &ValueRef,
        is_unconditional: bool,
        is_inline_inst_binding: bool,
        comments: &[String],
        trailing_comment: &Option<String>,
        span: Span,
        out_stmts: &mut Vec<StmtIr>,
    ) {
        let lhs_leaves = collect_connect_leaves(lhs);
        let rhs_leaves = collect_connect_leaves(rhs);

        if lhs_leaves.is_empty() || lhs_leaves.len() != rhs_leaves.len() {
            self.elab.diags.push(
                Diagnostic::error(
                    "E107",
                    "cannot connect bundles with incompatible structures",
                    span,
                )
                .with_primary_label("mismatched bundle structure"),
            );
            return;
        }

        for (l, r) in lhs_leaves.iter().zip(rhs_leaves.iter()) {
            if l.rel_path != r.rel_path || l.ty != r.ty {
                self.elab.diags.push(
                    Diagnostic::error(
                        "E107",
                        format!(
                            "bundle connection mismatch at field `{}` vs `{}`",
                            l.rel_path, r.rel_path
                        ),
                        span,
                    )
                    .with_primary_label("incompatible bundle fields or types"),
                );
                return;
            }
            if l.has_fixed_dir && r.has_fixed_dir && l.dir == r.dir {
                self.elab.diags.push(
                    Diagnostic::error(
                        "E107",
                        format!(
                            "conflicting directions for field `{}` in `<>` connection",
                            l.rel_path
                        ),
                        span,
                    )
                    .with_primary_label("both endpoints have the same direction"),
                );
                return;
            }
        }

        let mut attached_comments = comments.to_vec();
        let mut attached_trailing = trailing_comment.clone();
        for (l, r) in lhs_leaves.into_iter().zip(rhs_leaves.into_iter()) {
            if !self.check_inst_out_not_reg(&l.endpoint, &r.endpoint, span)
                || !self.check_inst_out_not_reg(&r.endpoint, &l.endpoint, span)
            {
                continue;
            }

            if is_inline_inst_binding {
                if let LeafEndpoint::InstPort {
                    inst_idx,
                    flat_port,
                } = &l.endpoint
                {
                    if !self.check_not_inline_bound(*inst_idx, flat_port, span) {
                        continue;
                    }
                }
            }

            // Fast path: direct InstPort <-> plain Signal/Port binding with zero extra wires.
            if is_unconditional {
                if let (
                    LeafEndpoint::InstPort {
                        inst_idx,
                        flat_port,
                    },
                    LeafEndpoint::Signal(target_sig),
                ) = (&l.endpoint, &r.endpoint)
                {
                    if self.instances[*inst_idx]
                        .flat_ports
                        .get(flat_port)
                        .is_some_and(|fp| fp.bound_rhs.is_none())
                    {
                        let c = std::mem::take(&mut attached_comments);
                        let tc = attached_trailing.take();
                        self.bind_inst_flat_port_rhs(
                            *inst_idx,
                            flat_port,
                            InstConnRhs::Signal(target_sig.clone()),
                            is_inline_inst_binding,
                            None,
                            &c,
                            &tc,
                            span,
                        );
                        continue;
                    }
                }
                if let (
                    LeafEndpoint::Signal(target_sig),
                    LeafEndpoint::InstPort {
                        inst_idx,
                        flat_port,
                    },
                ) = (&l.endpoint, &r.endpoint)
                {
                    if self.instances[*inst_idx]
                        .flat_ports
                        .get(flat_port)
                        .is_some_and(|fp| fp.bound_rhs.is_none())
                    {
                        let c = std::mem::take(&mut attached_comments);
                        let tc = attached_trailing.take();
                        self.bind_inst_flat_port_rhs(
                            *inst_idx,
                            flat_port,
                            InstConnRhs::Signal(target_sig.clone()),
                            false,
                            None,
                            &c,
                            &tc,
                            span,
                        );
                        continue;
                    }
                }
                // InstPort <-> InstPort when both unbound: share a single clean wire!
                if let (
                    LeafEndpoint::InstPort {
                        inst_idx: i1,
                        flat_port: p1,
                    },
                    LeafEndpoint::InstPort {
                        inst_idx: i2,
                        flat_port: p2,
                    },
                ) = (&l.endpoint, &r.endpoint)
                {
                    let b1 = self.instances[*i1]
                        .flat_ports
                        .get(p1)
                        .and_then(|fp| fp.bound_rhs.as_ref());
                    let b2 = self.instances[*i2]
                        .flat_ports
                        .get(p2)
                        .and_then(|fp| fp.bound_rhs.as_ref());
                    if b1.is_none() && b2.is_none() {
                        let c = std::mem::take(&mut attached_comments);
                        let tc = attached_trailing.take();
                        let shared = self.ensure_inst_port_wire(*i1, p1, span);
                        if let Some(fp) = self.instances[*i1].flat_ports.get_mut(p1) {
                            if is_inline_inst_binding {
                                fp.inline_bound = true;
                            }
                            fp.comments = c;
                            fp.trailing_comment = tc;
                            fp.span = span;
                        }
                        self.bind_inst_flat_port_rhs(
                            *i2,
                            p2,
                            InstConnRhs::Signal(shared),
                            false,
                            None,
                            &[],
                            &None,
                            span,
                        );
                        continue;
                    }
                }
            }

            let FlatPortType::Scalar(scalar_ty) = l.ty.clone() else {
                self.elab.diags.push(
                    Diagnostic::error(
                        "E101",
                        format!(
                            "bundle field `{}` of type `Clock`/`Reset` can only be connected via unconditional direct port binding",
                            l.rel_path
                        ),
                        span,
                    )
                    .with_primary_label("cannot emit data assignment for `Clock`/`Reset`"),
                );
                continue;
            };

            let lhs_is_sink = if l.has_fixed_dir {
                l.dir == FieldDir::Out
            } else if r.has_fixed_dir {
                r.dir == FieldDir::In
            } else {
                l.dir == FieldDir::In
            };

            let (sink_ep, src_ep) = if lhs_is_sink {
                (l.endpoint, r.endpoint)
            } else {
                (r.endpoint, l.endpoint)
            };

            // Validate clock domain when `<>` drives a register sink.
            if let LeafEndpoint::Signal(sig) | LeafEndpoint::ArrayElem { signal: sig, .. } =
                &sink_ep
            {
                if let Some((domain, _, _)) = self.reg_info(sig) {
                    if !self.validate_reg_domain(sig, &domain, span) {
                        continue;
                    }
                }
            }

            // Check peer `InstPort` sink for duplicate inline binding.
            if !(is_inline_inst_binding && lhs_is_sink) {
                if let LeafEndpoint::InstPort {
                    inst_idx,
                    flat_port,
                } = &sink_ep
                {
                    if !self.check_not_inline_bound(*inst_idx, flat_port, span) {
                        continue;
                    }
                }
            }

            if is_inline_inst_binding {
                let inline_ep = if lhs_is_sink { &sink_ep } else { &src_ep };
                if let LeafEndpoint::InstPort {
                    inst_idx,
                    flat_port,
                } = inline_ep
                {
                    let _ = self.ensure_inst_port_wire(*inst_idx, flat_port, span);
                    if let Some(fp) = self.instances[*inst_idx].flat_ports.get_mut(flat_port) {
                        fp.inline_bound = true;
                        fp.span = span;
                    }
                }
            }

            let sink_lv = self.endpoint_to_lvalue(sink_ep, span);
            let src_expr = self.endpoint_to_expr(src_ep, scalar_ty, span);
            let stmt_comments = std::mem::take(&mut attached_comments);
            let stmt_trailing = attached_trailing.take();
            out_stmts.push(StmtIr::Assign {
                lhs: sink_lv,
                rhs: src_expr,
                comments: stmt_comments,
                trailing_comment: stmt_trailing,
                span,
            });
        }
    }

    fn check_inst_out_not_reg(
        &mut self,
        inst_ep: &LeafEndpoint,
        peer_ep: &LeafEndpoint,
        span: Span,
    ) -> bool {
        let LeafEndpoint::InstPort {
            inst_idx,
            flat_port,
        } = inst_ep
        else {
            return true;
        };
        let is_child_out = self.instances[*inst_idx]
            .flat_ports
            .get(flat_port)
            .is_some_and(|fp| fp.dir == FieldDir::Out);
        if !is_child_out {
            return true;
        }
        let target_sig = match peer_ep {
            LeafEndpoint::Signal(s) | LeafEndpoint::ArrayElem { signal: s, .. } => s,
            LeafEndpoint::InstPort { .. } => return true,
        };
        if self.is_reg_signal(target_sig) {
            let inst_name = self.instances[*inst_idx].name.clone();
            self.elab.diags.push(
                Diagnostic::error(
                    "E601",
                    format!(
                        "cannot connect submodule output `{inst_name}.{flat_port}` directly to reg `{target_sig}`"
                    ),
                    span,
                )
                .with_primary_label("submodule outputs cannot drive a `reg` directly"),
            );
            return false;
        }
        true
    }

    fn endpoint_to_lvalue(&mut self, ep: LeafEndpoint, span: Span) -> LValueIr {
        match ep {
            LeafEndpoint::Signal(s) => LValueIr::Signal(s),
            LeafEndpoint::ArrayElem {
                signal,
                idx,
                array_len,
            } => LValueIr::Index {
                signal,
                idx: Box::new(make_const_index_lit(idx, array_len, span)),
            },
            LeafEndpoint::InstPort {
                inst_idx,
                flat_port,
                ..
            } => {
                let wire = self.ensure_inst_port_wire(inst_idx, &flat_port, span);
                LValueIr::Signal(wire)
            }
        }
    }

    fn endpoint_to_expr(&mut self, ep: LeafEndpoint, ty: ScalarType, span: Span) -> ExprIr {
        match ep {
            LeafEndpoint::Signal(s) => ExprIr::new(ExprIrKind::Signal(s), ty, span),
            LeafEndpoint::ArrayElem {
                signal,
                idx,
                array_len,
            } => ExprIr::new(
                ExprIrKind::Index {
                    signal,
                    idx: Box::new(make_const_index_lit(idx, array_len, span)),
                    is_array: true,
                },
                ty,
                span,
            ),
            LeafEndpoint::InstPort {
                inst_idx,
                flat_port,
                ..
            } => {
                let wire = self.ensure_inst_port_wire(inst_idx, &flat_port, span);
                ExprIr::new(ExprIrKind::Signal(wire), ty, span)
            }
        }
    }

    fn finalize_instances(&self) -> Vec<InstIr> {
        self.instances
            .iter()
            .map(|inst| {
                let mut connections = Vec::new();
                for pname in &inst.port_order {
                    if let Some(fp) = inst.flat_ports.get(pname) {
                        if let Some(rhs) = &fp.bound_rhs {
                            connections.push(InstPortConn {
                                port_name: pname.clone(),
                                dir: fp.dir,
                                rhs: rhs.clone(),
                                comments: fp.comments.clone(),
                                trailing_comment: fp.trailing_comment.clone(),
                                span: fp.span,
                            });
                        }
                    }
                }
                InstIr {
                    name: inst.name.clone(),
                    module_name: inst.module_name.clone(),
                    param_args: Vec::new(),
                    connections,
                    trailing_body_comments: inst.trailing_body_comments.clone(),
                    comments: inst.comments.clone(),
                    trailing_comment: inst.trailing_comment.clone(),
                    span: inst.span,
                }
            })
            .collect()
    }

    // =========================================================================
    // 5. Value Path Resolution
    // =========================================================================

    fn resolve_value_path(&mut self, expr: &Expr) -> PathOutcome {
        match &expr.kind {
            ExprKind::Ident(name) => {
                if self.is_active_loop_var(name) {
                    return PathOutcome::NotAPath;
                }
                let Some(entry) = self.lookup_symbol(name).cloned() else {
                    return PathOutcome::NotAPath;
                };
                match entry {
                    SymbolEntry::Port { name, dir, ty } => {
                        let fdir = FieldDir::from_port_dir(dir);
                        PathOutcome::Resolved(make_value_ref(
                            name,
                            ty,
                            CompositeSource::Port(fdir),
                        ))
                    }
                    SymbolEntry::Signal {
                        verilog_prefix,
                        ty,
                        is_reg,
                        domain,
                    } => {
                        let rk = if is_reg {
                            RefKind::Reg {
                                domain: domain.unwrap_or_default(),
                            }
                        } else {
                            RefKind::Wire
                        };
                        PathOutcome::Resolved(make_value_ref(
                            verilog_prefix,
                            ty,
                            CompositeSource::Signal(rk),
                        ))
                    }
                    SymbolEntry::Instance(idx) => PathOutcome::Resolved(ValueRef::Instance(idx)),
                }
            }
            ExprKind::Field { base, field } => {
                // Item 11: External access to named `area` variables via `area_name.sig`.
                if let ExprKind::Ident(area_name) = &base.kind {
                    if !self.is_active_loop_var(area_name)
                        && self.lookup_symbol(area_name).is_none()
                        && self.const_env.get(area_name).is_none()
                        && self.area_exports.contains_key(area_name)
                    {
                        if let Some(export) = self
                            .area_exports
                            .get(area_name)
                            .and_then(|m| m.get(field))
                            .cloned()
                        {
                            let rk = if export.is_reg {
                                RefKind::Reg {
                                    domain: export.domain.unwrap_or_default(),
                                }
                            } else {
                                RefKind::Wire
                            };
                            return PathOutcome::Resolved(make_value_ref(
                                export.verilog_prefix,
                                export.ty,
                                CompositeSource::Signal(rk),
                            ));
                        } else {
                            self.elab.diags.push(
                                Diagnostic::error(
                                    "E101",
                                    format!("area `{area_name}` has no signal `{field}`"),
                                    expr.span,
                                )
                                .with_primary_label("unknown area signal"),
                            );
                            return PathOutcome::Error;
                        }
                    }
                }

                let base_ref = match self.resolve_value_path(base) {
                    PathOutcome::Resolved(r) => r,
                    other => return other,
                };
                match base_ref {
                    ValueRef::Instance(inst_idx) => {
                        let port = self.instances[inst_idx]
                            .ports
                            .iter()
                            .find(|p| p.name == *field)
                            .cloned();
                        let Some(cp) = port else {
                            let inst_name = self.instances[inst_idx].name.clone();
                            self.elab.diags.push(
                                Diagnostic::error(
                                    "E601",
                                    format!("instance `{inst_name}` has no port `{field}`"),
                                    expr.span,
                                )
                                .with_primary_label("unknown port"),
                            );
                            return PathOutcome::Error;
                        };
                        let child_dir = FieldDir::from_port_dir(cp.dir);
                        PathOutcome::Resolved(make_value_ref(
                            cp.name,
                            cp.ty,
                            CompositeSource::InstPort {
                                inst_idx,
                                child_dir,
                            },
                        ))
                    }
                    ValueRef::Composite {
                        prefix,
                        ty: ResolvedType::Bundle(bundle),
                        source,
                    } => {
                        let Some(bf) = bundle.fields.iter().find(|f| f.name == *field) else {
                            self.elab.diags.push(
                                Diagnostic::error(
                                    "E101",
                                    format!("bundle `{}` has no field `{field}`", bundle.name),
                                    expr.span,
                                )
                                .with_primary_label("unknown bundle field"),
                            );
                            return PathOutcome::Error;
                        };
                        let child_prefix = format!("{prefix}_{field}");
                        let child_source = match source {
                            CompositeSource::Port(parent_dir) => {
                                let d = if parent_dir == FieldDir::In {
                                    bf.dir.flip()
                                } else {
                                    bf.dir
                                };
                                CompositeSource::Port(d)
                            }
                            CompositeSource::InstPort {
                                inst_idx,
                                child_dir: parent_dir,
                            } => {
                                let d = if parent_dir == FieldDir::In {
                                    bf.dir.flip()
                                } else {
                                    bf.dir
                                };
                                CompositeSource::InstPort {
                                    inst_idx,
                                    child_dir: d,
                                }
                            }
                            CompositeSource::Signal(rk) => CompositeSource::Signal(rk),
                        };
                        PathOutcome::Resolved(make_value_ref(
                            child_prefix,
                            bf.ty.clone(),
                            child_source,
                        ))
                    }
                    _ => {
                        self.elab.diags.push(
                            Diagnostic::error(
                                "E101",
                                format!("cannot access field `.{field}` on non-bundle value"),
                                expr.span,
                            )
                            .with_primary_label("expected a bundle or submodule instance"),
                        );
                        PathOutcome::Error
                    }
                }
            }
            ExprKind::Index { base, idx } => {
                // Only handle constant-indexed flattened Vec paths here;
                // native arrays, dynamic flattened Vecs, and scalar bit-indexing are handled in lower_expr/lower_lvalue.
                let base_ref = match self.resolve_value_path(base) {
                    PathOutcome::Resolved(r) => r,
                    other => return other,
                };
                match base_ref {
                    ValueRef::Composite {
                        prefix,
                        ty: ResolvedType::Vec { elem, len },
                        source,
                    } => {
                        if self.is_const_rooted(idx) {
                            let Some(i) = self.eval_const_index(idx, len, "vector") else {
                                return PathOutcome::Error;
                            };
                            let child_prefix = format!("{prefix}_{i}");
                            PathOutcome::Resolved(make_value_ref(child_prefix, *elem, source))
                        } else {
                            PathOutcome::NotAPath
                        }
                    }
                    _ => PathOutcome::NotAPath,
                }
            }
            _ => PathOutcome::NotAPath,
        }
    }

    // =========================================================================
    // 6. Strict Bidirectional Expression Lowering (`E1xx`)
    // =========================================================================

    fn is_const_rooted(&self, expr: &Expr) -> bool {
        match &expr.kind {
            ExprKind::Int(_) => true,
            ExprKind::Ident(name) => {
                if self.is_active_loop_var(name) {
                    return true;
                }
                self.lookup_symbol(name).is_none() && self.const_env.get(name).is_some()
            }
            ExprKind::Field { base, .. } | ExprKind::Index { base, .. } => {
                self.is_const_rooted(base)
            }
            ExprKind::MethodCall { base, method, .. } => {
                method == "len" && self.is_const_rooted(base)
            }
            ExprKind::Call { func, .. } => matches!(func.as_str(), "clog2" | "max" | "min"),
            ExprKind::Unary { op, expr: inner } => {
                matches!(op, UnaryOp::Neg | UnaryOp::LogNot) && self.is_const_rooted(inner)
            }
            ExprKind::Binary { lhs, rhs, .. } => {
                self.is_const_rooted(lhs) && self.is_const_rooted(rhs)
            }
            _ => false,
        }
    }

    fn lower_expr(&mut self, expr: &Expr, expected: Option<&ScalarType>) -> Option<ExprIr> {
        match &expr.kind {
            ExprKind::Int(v) => self.lower_unsized_u128(*v, false, expected, expr.span),

            ExprKind::SizedInt(si) => self.lower_sized_int(*si, false, expected, expr.span),

            ExprKind::Bool(b) => Some(ExprIr::new(
                ExprIrKind::BoolLit(*b),
                ScalarType::Bool,
                expr.span,
            )),

            ExprKind::EnumVariant { enum_name, variant } => {
                let Some(enum_ir) = self.elab.enums.get(enum_name) else {
                    self.elab.diags.push(
                        Diagnostic::error(
                            "E108",
                            format!("unknown enum `{enum_name}`"),
                            expr.span,
                        )
                        .with_primary_label("enum not found"),
                    );
                    return None;
                };
                if !enum_ir.variants.iter().any(|(v, _)| v == variant) {
                    self.elab.diags.push(
                        Diagnostic::error(
                            "E108",
                            format!("enum `{enum_name}` has no variant `{variant}`"),
                            expr.span,
                        )
                        .with_primary_label("unknown variant"),
                    );
                    return None;
                }
                let ty = ScalarType::Enum {
                    name: enum_ir.name.clone(),
                    width: enum_ir.width,
                };
                Some(ExprIr::new(
                    ExprIrKind::EnumLit {
                        enum_name: enum_name.clone(),
                        variant: variant.clone(),
                    },
                    ty,
                    expr.span,
                ))
            }

            ExprKind::Unary {
                op: UnaryOp::Neg,
                expr: inner,
            } => match &inner.kind {
                ExprKind::Int(v) => self.lower_unsized_u128(*v, true, expected, expr.span),
                ExprKind::SizedInt(si) => self.lower_sized_int(*si, true, expected, expr.span),
                _ if self.is_const_rooted(inner) => self.lower_const_fallback(expr, expected),
                _ => {
                    let inner_ir = self.lower_expr(inner, expected)?;
                    if !matches!(inner_ir.ty, ScalarType::SInt(_)) {
                        self.elab.diags.push(
                            Diagnostic::error(
                                "E101",
                                format!(
                                    "unary `-` requires `SInt` operand, found `{}`",
                                    inner_ir.ty
                                ),
                                expr.span,
                            )
                            .with_primary_label("expected `SInt`"),
                        );
                        return None;
                    }
                    let ty = inner_ir.ty.clone();
                    Some(ExprIr::new(
                        ExprIrKind::Unary {
                            op: UnaryOp::Neg,
                            expr: Box::new(inner_ir),
                        },
                        ty,
                        expr.span,
                    ))
                }
            },

            ExprKind::Unary { op, expr: inner } => {
                if *op == UnaryOp::LogNot && self.is_const_rooted(inner) {
                    return self.lower_const_fallback(expr, expected);
                }
                match op {
                    UnaryOp::LogNot => {
                        let inner_ir = self.lower_expr(inner, Some(&ScalarType::Bool))?;
                        if inner_ir.ty != ScalarType::Bool {
                            self.elab.diags.push(
                                Diagnostic::error(
                                    "E101",
                                    format!(
                                        "operator `!` requires `Bool` operand, found `{}`",
                                        inner_ir.ty
                                    ),
                                    expr.span,
                                )
                                .with_primary_label("expected `Bool`"),
                            );
                            return None;
                        }
                        Some(ExprIr::new(
                            ExprIrKind::Unary {
                                op: UnaryOp::LogNot,
                                expr: Box::new(inner_ir),
                            },
                            ScalarType::Bool,
                            expr.span,
                        ))
                    }
                    UnaryOp::BitNot => {
                        let inner_ir = self.lower_expr(inner, expected)?;
                        if !matches!(
                            inner_ir.ty,
                            ScalarType::Bits(_) | ScalarType::UInt(_) | ScalarType::SInt(_)
                        ) {
                            self.elab.diags.push(
                                Diagnostic::error(
                                    "E101",
                                    format!(
                                        "operator `~` requires `Bits`, `UInt`, or `SInt` operand, found `{}`",
                                        inner_ir.ty
                                    ),
                                    expr.span,
                                )
                                .with_primary_label("invalid operand for `~`"),
                            );
                            return None;
                        }
                        let ty = inner_ir.ty.clone();
                        Some(ExprIr::new(
                            ExprIrKind::Unary {
                                op: UnaryOp::BitNot,
                                expr: Box::new(inner_ir),
                            },
                            ty,
                            expr.span,
                        ))
                    }
                    UnaryOp::Neg => unreachable!(),
                }
            }

            ExprKind::Binary { op, lhs, rhs } => {
                if self.is_const_rooted(lhs) && self.is_const_rooted(rhs) {
                    return self.lower_const_fallback(expr, expected);
                }
                self.lower_binary(*op, lhs, rhs, expected, expr.span)
            }

            ExprKind::Ternary {
                cond,
                then_expr,
                else_expr,
            } => {
                let cond_ir = self.lower_expr(cond, Some(&ScalarType::Bool))?;
                if cond_ir.ty != ScalarType::Bool {
                    self.elab.diags.push(
                        Diagnostic::error(
                            "E101",
                            format!("ternary condition must be `Bool`, found `{}`", cond_ir.ty),
                            cond.span,
                        )
                        .with_primary_label("expected `Bool`"),
                    );
                    return None;
                }
                let (then_ir, else_ir) =
                    self.lower_peer_pair(then_expr, else_expr, expected)?;
                if !self.check_scalar_type_match(
                    &then_ir.ty,
                    &else_ir.ty,
                    expr.span,
                    "ternary branches",
                ) {
                    return None;
                }
                let ty = then_ir.ty.clone();
                Some(ExprIr::new(
                    ExprIrKind::Ternary {
                        cond: Box::new(cond_ir),
                        then_expr: Box::new(then_ir),
                        else_expr: Box::new(else_ir),
                    },
                    ty,
                    expr.span,
                ))
            }

            ExprKind::Concat(items) => {
                if items.is_empty() {
                    self.elab.diags.push(
                        Diagnostic::error("E102", "concatenation cannot be empty", expr.span)
                            .with_primary_label("empty concatenation"),
                    );
                    return None;
                }
                let mut lowered = Vec::with_capacity(items.len());
                let mut total_w = 0usize;
                for item in items {
                    let ir = self.lower_expr(item, None)?;
                    total_w = match total_w.checked_add(ir.ty.width()) {
                        Some(w) => w,
                        None => {
                            self.elab.diags.push(
                                Diagnostic::error(
                                    "E102",
                                    "concatenation total width overflows maximum width",
                                    expr.span,
                                )
                                .with_primary_label("width overflow"),
                            );
                            return None;
                        }
                    };
                    lowered.push(ir);
                }
                Some(ExprIr::new(
                    ExprIrKind::Concat(lowered),
                    ScalarType::Bits(total_w),
                    expr.span,
                ))
            }

            ExprKind::Repeat { count, expr: inner } => {
                let n = eval_positive_usize_in_env(
                    self.elab.diags,
                    &self.const_env,
                    count,
                    "repeat count",
                )?;
                let inner_ir = self.lower_expr(inner, None)?;
                let Some(total_w) = n.checked_mul(inner_ir.ty.width()) else {
                    self.elab.diags.push(
                        Diagnostic::error(
                            "E102",
                            "repeat total width overflows maximum width",
                            expr.span,
                        )
                        .with_primary_label("width overflow"),
                    );
                    return None;
                };
                Some(ExprIr::new(
                    ExprIrKind::Repeat {
                        count: n,
                        expr: Box::new(inner_ir),
                    },
                    ScalarType::Bits(total_w),
                    expr.span,
                ))
            }

            ExprKind::Call { func, args } => {
                if func == "cdc_sync" {
                    if args.len() != 1 {
                        self.elab.diags.push(
                            Diagnostic::error(
                                "E101",
                                format!("`cdc_sync` expects 1 argument, found {}", args.len()),
                                expr.span,
                            )
                            .with_primary_label("wrong argument count"),
                        );
                        return None;
                    }
                    let inner = self.lower_expr(&args[0], expected)?;
                    let ty = inner.ty.clone();
                    Some(ExprIr::new(ExprIrKind::CdcSync(Box::new(inner)), ty, expr.span))
                } else if matches!(func.as_str(), "clog2" | "max" | "min") {
                    self.lower_const_fallback(expr, expected)
                } else {
                    self.elab.diags.push(
                        Diagnostic::error("E101", format!("unknown function `{func}`"), expr.span)
                            .with_primary_label("function not found"),
                    );
                    None
                }
            }

            ExprKind::Slice { base, hi, lo } => {
                let base_ir = self.lower_expr(base, None)?;
                if !matches!(
                    base_ir.ty,
                    ScalarType::Bits(_) | ScalarType::UInt(_) | ScalarType::SInt(_)
                ) {
                    self.elab.diags.push(
                        Diagnostic::error(
                            "E101",
                            format!("cannot slice value of type `{}`", base_ir.ty),
                            expr.span,
                        )
                        .with_primary_label("expected `Bits`, `UInt`, or `SInt`"),
                    );
                    return None;
                }
                let w = base_ir.ty.width();
                let hi_v = match eval_const_expr(hi, &self.const_env, self.elab.diags)? {
                    ConstVal::Int(v) => v,
                    _ => {
                        self.elab.diags.push(
                            Diagnostic::error("E105", "slice upper bound must be an integer", hi.span)
                                .with_primary_label("expected integer"),
                        );
                        return None;
                    }
                };
                let lo_v = match eval_const_expr(lo, &self.const_env, self.elab.diags)? {
                    ConstVal::Int(v) => v,
                    _ => {
                        self.elab.diags.push(
                            Diagnostic::error("E105", "slice lower bound must be an integer", lo.span)
                                .with_primary_label("expected integer"),
                        );
                        return None;
                    }
                };
                if lo_v < 0 || hi_v < lo_v || (hi_v as u128) >= (w as u128) {
                    self.elab.diags.push(
                        Diagnostic::error(
                            "E105",
                            format!(
                                "slice `[{hi_v}:{lo_v}]` out of bounds for `{}` (valid range 0..{w})",
                                base_ir.ty
                            ),
                            expr.span,
                        )
                        .with_primary_label("slice bounds out of range"),
                    );
                    return None;
                }
                let hi_u = hi_v as usize;
                let lo_u = lo_v as usize;
                Some(ExprIr::new(
                    ExprIrKind::Slice {
                        base: Box::new(base_ir),
                        hi: hi_u,
                        lo: lo_u,
                    },
                    ScalarType::Bits(hi_u - lo_u + 1),
                    expr.span,
                ))
            }

            ExprKind::MethodCall { base, method, args } => {
                if method == "len" && self.is_const_rooted(base) {
                    return self.lower_const_fallback(expr, expected);
                }
                self.lower_method_call(base, method, args, expr.span)
            }

            ExprKind::Ident(_) | ExprKind::Field { .. } => {
                if self.is_const_rooted(expr) {
                    return self.lower_const_fallback(expr, expected);
                }
                match self.resolve_value_path(expr) {
                    PathOutcome::Resolved(vref) => self.value_ref_to_rvalue(vref, expr.span),
                    PathOutcome::NotAPath => {
                        if let ExprKind::Ident(name) = &expr.kind {
                            self.elab.diags.push(
                                Diagnostic::error(
                                    "E101",
                                    format!("undefined signal or constant `{name}`"),
                                    expr.span,
                                )
                                .with_primary_label("not found in scope"),
                            );
                        } else {
                            self.elab.diags.push(
                                Diagnostic::error(
                                    "E101",
                                    "invalid field access expression",
                                    expr.span,
                                )
                                .with_primary_label("cannot resolve field access"),
                            );
                        }
                        None
                    }
                    PathOutcome::Error => None,
                }
            }

            ExprKind::Index { base, idx } => {
                if self.is_const_rooted(expr) {
                    return self.lower_const_fallback(expr, expected);
                }
                self.lower_index_expr(base, idx, expr.span)
            }
        }
    }

    fn lower_const_fallback(
        &mut self,
        expr: &Expr,
        expected: Option<&ScalarType>,
    ) -> Option<ExprIr> {
        let val = eval_const_expr(expr, &self.const_env, self.elab.diags)?;
        match val {
            ConstVal::Int(v) => {
                let lit_ir = self.lower_unsized_i128(v, expected, expr.span)?;
                if self.emit_param_refs && expr_uses_any_key(expr, &self.param_subst) {
                    if let Some(param_expr_str) =
                        format_verilog_param_expr(expr, &self.param_subst, &self.const_env)
                    {
                        return Some(ExprIr::new(
                            ExprIrKind::ParamRef {
                                name: param_expr_str,
                                value: v,
                            },
                            lit_ir.ty,
                            expr.span,
                        ));
                    }
                }
                Some(lit_ir)
            }
            ConstVal::Bool(b) => Some(ExprIr::new(
                ExprIrKind::BoolLit(b),
                ScalarType::Bool,
                expr.span,
            )),
            _ => {
                self.elab.diags.push(
                    Diagnostic::error(
                        "E101",
                        "compile-time array or object cannot be used directly as a hardware value",
                        expr.span,
                    )
                    .with_primary_label("expected scalar value"),
                );
                None
            }
        }
    }

    fn lower_unsized_i128(
        &mut self,
        val: i128,
        expected: Option<&ScalarType>,
        span: Span,
    ) -> Option<ExprIr> {
        if val < 0 {
            self.lower_unsized_u128(val.unsigned_abs(), true, expected, span)
        } else {
            self.lower_unsized_u128(val as u128, false, expected, span)
        }
    }

    fn lower_unsized_u128(
        &mut self,
        mag: u128,
        neg: bool,
        expected: Option<&ScalarType>,
        span: Span,
    ) -> Option<ExprIr> {
        let Some(exp) = expected else {
            self.elab.diags.push(
                Diagnostic::error(
                    "E104",
                    "ambiguous unsized integer literal; explicit width required in this context",
                    span,
                )
                .with_primary_label("use a sized literal such as `8'd0` or `4'b0000`"),
            );
            return None;
        };

        let is_negative = neg && mag != 0;
        match exp {
            ScalarType::UInt(w) | ScalarType::Bits(w) => {
                let w = *w;
                if is_negative {
                    self.elab.diags.push(
                        Diagnostic::error(
                            "E103",
                            format!("negative integer `-{mag}` cannot fit in unsigned type `{exp}`"),
                            span,
                        )
                        .with_primary_label("negative literal in unsigned context"),
                    );
                    return None;
                }
                if w < 128 && mag >= (1u128 << w) {
                    self.elab.diags.push(
                        Diagnostic::error(
                            "E103",
                            format!(
                                "integer literal `{mag}` overflows `{exp}` (valid range 0..{})",
                                1u128 << w
                            ),
                            span,
                        )
                        .with_primary_label("literal out of range"),
                    );
                    return None;
                }
                Some(ExprIr::new(
                    ExprIrKind::Lit {
                        value: mag,
                        width: w,
                        signed: false,
                        base: IntBase::Dec,
                    },
                    exp.clone(),
                    span,
                ))
            }
            ScalarType::SInt(w) => {
                let w = *w;
                let fits = if is_negative {
                    if w == 0 {
                        false
                    } else if w <= 128 {
                        mag <= (1u128 << (w - 1))
                    } else {
                        true
                    }
                } else if w <= 1 {
                    mag == 0
                } else if w <= 128 {
                    mag < (1u128 << (w - 1))
                } else {
                    true
                };
                if !fits {
                    let disp = if is_negative {
                        format!("-{mag}")
                    } else {
                        mag.to_string()
                    };
                    self.elab.diags.push(
                        Diagnostic::error(
                            "E103",
                            format!("integer literal `{disp}` overflows signed type `{exp}`"),
                            span,
                        )
                        .with_primary_label("literal out of range"),
                    );
                    return None;
                }
                let lit = ExprIr::new(
                    ExprIrKind::Lit {
                        value: mag,
                        width: w,
                        signed: true,
                        base: IntBase::Dec,
                    },
                    ScalarType::SInt(w),
                    span,
                );
                if is_negative {
                    Some(ExprIr::new(
                        ExprIrKind::Unary {
                            op: UnaryOp::Neg,
                            expr: Box::new(lit),
                        },
                        ScalarType::SInt(w),
                        span,
                    ))
                } else {
                    Some(lit)
                }
            }
            ScalarType::Bool | ScalarType::Enum { .. } => {
                self.elab.diags.push(
                    Diagnostic::error(
                        "E101",
                        format!("integer literal cannot be used where `{exp}` is expected"),
                        span,
                    )
                    .with_primary_label(format!("expected `{exp}`")),
                );
                None
            }
        }
    }

    fn lower_sized_int(
        &mut self,
        si: SizedInt,
        neg: bool,
        expected: Option<&ScalarType>,
        span: Span,
    ) -> Option<ExprIr> {
        if si.width == 0 {
            self.elab.diags.push(
                Diagnostic::error("E102", "sized literal width must be >= 1", span)
                    .with_primary_label("invalid zero width"),
            );
            return None;
        }

        if neg && !si.signed {
            self.elab.diags.push(
                Diagnostic::error(
                    "E101",
                    format!(
                        "unary `-` requires a signed literal (`{}'sd...`), found unsigned literal",
                        si.width
                    ),
                    span,
                )
                .with_primary_label("cannot negate unsigned literal"),
            );
            return None;
        }

        if si.signed {
            let is_negative = neg && si.value != 0;
            let fits = if is_negative {
                if si.width <= 128 {
                    si.value <= (1u128 << (si.width - 1))
                } else {
                    true
                }
            } else if si.width == 1 {
                si.value == 0
            } else if si.width <= 128 {
                si.value < (1u128 << (si.width - 1))
            } else {
                true
            };
            if !fits {
                let sign = if is_negative { "-" } else { "" };
                let lit_disp = format_sized_lit(si);
                self.elab.diags.push(
                    Diagnostic::error(
                        "E103",
                        format!(
                            "signed literal `{sign}{lit_disp}` overflows `SInt<{}>`",
                            si.width
                        ),
                        span,
                    )
                    .with_primary_label("literal out of range"),
                );
                return None;
            }
            let lit = ExprIr::new(
                ExprIrKind::Lit {
                    value: si.value,
                    width: si.width,
                    signed: true,
                    base: si.base,
                },
                ScalarType::SInt(si.width),
                span,
            );
            if is_negative {
                Some(ExprIr::new(
                    ExprIrKind::Unary {
                        op: UnaryOp::Neg,
                        expr: Box::new(lit),
                    },
                    ScalarType::SInt(si.width),
                    span,
                ))
            } else {
                Some(lit)
            }
        } else {
            if si.width < 128 && si.value >= (1u128 << si.width) {
                self.elab.diags.push(
                    Diagnostic::error(
                        "E103",
                        format!(
                            "literal value `{}` overflows {}-bit width",
                            si.value, si.width
                        ),
                        span,
                    )
                    .with_primary_label("literal out of range"),
                );
                return None;
            }
            let ty = match expected {
                Some(ScalarType::UInt(_)) => ScalarType::UInt(si.width),
                _ => ScalarType::Bits(si.width),
            };
            Some(ExprIr::new(
                ExprIrKind::Lit {
                    value: si.value,
                    width: si.width,
                    signed: false,
                    base: si.base,
                },
                ty,
                span,
            ))
        }
    }

    fn is_unsigned_sized_int(expr: &Expr) -> bool {
        matches!(expr.kind, ExprKind::SizedInt(si) if !si.signed)
    }

    fn uint_hint_for_sized(expr: &Expr) -> Option<ScalarType> {
        match expr.kind {
            ExprKind::SizedInt(si) if !si.signed => Some(ScalarType::UInt(si.width)),
            _ => None,
        }
    }

    fn lower_peer_pair(
        &mut self,
        lhs: &Expr,
        rhs: &Expr,
        expected: Option<&ScalarType>,
    ) -> Option<(ExprIr, ExprIr)> {
        let l_unsized = self.is_const_rooted(lhs);
        let r_unsized = self.is_const_rooted(rhs);

        if l_unsized && !r_unsized {
            let rhs_ir = self.lower_expr(rhs, expected)?;
            let lhs_ir = self.lower_expr(lhs, Some(&rhs_ir.ty))?;
            return Some((lhs_ir, rhs_ir));
        }
        if !l_unsized && r_unsized {
            let lhs_ir = self.lower_expr(lhs, expected)?;
            let rhs_ir = self.lower_expr(rhs, Some(&lhs_ir.ty))?;
            return Some((lhs_ir, rhs_ir));
        }

        let l_sized = Self::is_unsigned_sized_int(lhs);
        let r_sized = Self::is_unsigned_sized_int(rhs);

        if l_sized && !r_sized {
            let rhs_ir = self.lower_expr(rhs, expected)?;
            let lhs_ir = self.lower_expr(lhs, Some(&rhs_ir.ty))?;
            return Some((lhs_ir, rhs_ir));
        }
        if !l_sized && r_sized {
            let lhs_ir = self.lower_expr(lhs, expected)?;
            let rhs_ir = self.lower_expr(rhs, Some(&lhs_ir.ty))?;
            return Some((lhs_ir, rhs_ir));
        }

        let lhs_ir = self.lower_expr(lhs, expected)?;
        let rhs_ir = self.lower_expr(rhs, expected)?;
        Some((lhs_ir, rhs_ir))
    }

    fn lower_binary(
        &mut self,
        op: BinaryOp,
        lhs: &Expr,
        rhs: &Expr,
        expected: Option<&ScalarType>,
        span: Span,
    ) -> Option<ExprIr> {
        match op {
            BinaryOp::Add | BinaryOp::Sub => {
                let op_expected = expected.and_then(shrink_arith_by_1);
                let (l, r) = self.lower_peer_pair(lhs, rhs, op_expected.as_ref())?;
                match (&l.ty, &r.ty) {
                    (ScalarType::UInt(w1), ScalarType::UInt(w2))
                    | (ScalarType::SInt(w1), ScalarType::SInt(w2)) => {
                        if w1 != w2 {
                            self.elab.diags.push(
                                Diagnostic::error(
                                    "E102",
                                    format!(
                                        "width mismatch in `{}`: `{}` vs `{}`",
                                        binop_str(op),
                                        l.ty,
                                        r.ty
                                    ),
                                    span,
                                )
                                .with_primary_label("operands must have identical widths"),
                            );
                            return None;
                        }
                        let Some(ext_w) = w1.checked_add(1) else {
                            self.elab.diags.push(
                                Diagnostic::error(
                                    "E102",
                                    format!(
                                        "`{}` result width overflows maximum width",
                                        binop_str(op)
                                    ),
                                    span,
                                )
                                .with_primary_label("width overflow"),
                            );
                            return None;
                        };
                        let res_ty = rewidth_scalar(&l.ty, ext_w);
                        let kind = if op == BinaryOp::Add {
                            ExprIrKind::AddExt {
                                lhs: Box::new(l),
                                rhs: Box::new(r),
                            }
                        } else {
                            ExprIrKind::SubExt {
                                lhs: Box::new(l),
                                rhs: Box::new(r),
                            }
                        };
                        Some(ExprIr::new(kind, res_ty, span))
                    }
                    _ => {
                        self.elab.diags.push(
                            Diagnostic::error(
                                "E101",
                                format!(
                                    "operator `{}` requires matching `UInt` or `SInt` operands, found `{}` and `{}`",
                                    binop_str(op),
                                    l.ty,
                                    r.ty
                                ),
                                span,
                            )
                            .with_primary_label("invalid operand types"),
                        );
                        None
                    }
                }
            }

            BinaryOp::Mul => {
                // Do not pass outer `expected` (width W1+W2) down to operands.
                let (l, r) = self.lower_peer_pair(lhs, rhs, None)?;
                let res_ty = match (&l.ty, &r.ty) {
                    (ScalarType::UInt(w1), ScalarType::UInt(w2)) => {
                        let Some(sum_w) = w1.checked_add(*w2) else {
                            self.elab.diags.push(
                                Diagnostic::error(
                                    "E102",
                                    "multiplication result width overflows maximum width",
                                    span,
                                )
                                .with_primary_label("width overflow"),
                            );
                            return None;
                        };
                        ScalarType::UInt(sum_w)
                    }
                    (ScalarType::SInt(w1), ScalarType::SInt(w2)) => {
                        let Some(sum_w) = w1.checked_add(*w2) else {
                            self.elab.diags.push(
                                Diagnostic::error(
                                    "E102",
                                    "multiplication result width overflows maximum width",
                                    span,
                                )
                                .with_primary_label("width overflow"),
                            );
                            return None;
                        };
                        ScalarType::SInt(sum_w)
                    }
                    _ => {
                        self.elab.diags.push(
                            Diagnostic::error(
                                "E101",
                                format!(
                                    "operator `*` requires both `UInt` or both `SInt` operands, found `{}` and `{}`",
                                    l.ty, r.ty
                                ),
                                span,
                            )
                            .with_primary_label("invalid operand types for `*`"),
                        );
                        return None;
                    }
                };
                Some(ExprIr::new(
                    ExprIrKind::Binary {
                        op,
                        lhs: Box::new(l),
                        rhs: Box::new(r),
                    },
                    res_ty,
                    span,
                ))
            }

            BinaryOp::Shl | BinaryOp::Shr => {
                let l = self.lower_expr(lhs, expected)?;
                let w = match l.ty {
                    ScalarType::Bits(w) | ScalarType::UInt(w) | ScalarType::SInt(w) => w,
                    _ => {
                        self.elab.diags.push(
                            Diagnostic::error(
                                "E101",
                                format!(
                                    "operator `{}` requires `Bits`, `UInt`, or `SInt` left operand, found `{}`",
                                    binop_str(op),
                                    l.ty
                                ),
                                lhs.span,
                            )
                            .with_primary_label("invalid shift target"),
                        );
                        return None;
                    }
                };

                let r = if self.is_const_rooted(rhs) {
                    let k = match eval_const_expr(rhs, &self.const_env, self.elab.diags)? {
                        ConstVal::Int(v) => v,
                        _ => {
                            self.elab.diags.push(
                                Diagnostic::error(
                                    "E101",
                                    "shift amount must be an integer or `UInt`",
                                    rhs.span,
                                )
                                .with_primary_label("expected integer"),
                            );
                            return None;
                        }
                    };
                    if k < 0 || (k as u128) >= (w as u128) {
                        self.elab.diags.push(
                            Diagnostic::error(
                                "E102",
                                format!(
                                    "constant shift amount `{k}` out of bounds for `{}` (must be 0..{w})",
                                    l.ty
                                ),
                                rhs.span,
                            )
                            .with_primary_label("shift amount out of range"),
                        );
                        return None;
                    }
                    let ku = k as u128;
                    let lit_w = if ku == 0 {
                        1
                    } else {
                        (ku.ilog2() as usize) + 1
                    };
                    ExprIr::new(
                        ExprIrKind::Lit {
                            value: ku,
                            width: lit_w,
                            signed: false,
                            base: IntBase::Dec,
                        },
                        ScalarType::UInt(lit_w),
                        rhs.span,
                    )
                } else {
                    let hint = Self::uint_hint_for_sized(rhs);
                    let r_ir = self.lower_expr(rhs, hint.as_ref())?;
                    if !matches!(r_ir.ty, ScalarType::UInt(_)) {
                        self.elab.diags.push(
                            Diagnostic::error(
                                "E101",
                                format!(
                                    "dynamic shift amount must be `UInt`, found `{}`",
                                    r_ir.ty
                                ),
                                rhs.span,
                            )
                            .with_primary_label("expected `UInt`"),
                        );
                        return None;
                    }
                    r_ir
                };

                let ty = l.ty.clone();
                Some(ExprIr::new(
                    ExprIrKind::Binary {
                        op,
                        lhs: Box::new(l),
                        rhs: Box::new(r),
                    },
                    ty,
                    span,
                ))
            }

            BinaryOp::BitAnd | BinaryOp::BitOr | BinaryOp::BitXor => {
                let (l, r) = self.lower_peer_pair(lhs, rhs, expected)?;
                match (&l.ty, &r.ty) {
                    (ScalarType::Bits(w1), ScalarType::Bits(w2))
                    | (ScalarType::UInt(w1), ScalarType::UInt(w2))
                    | (ScalarType::SInt(w1), ScalarType::SInt(w2)) => {
                        if w1 != w2 {
                            self.elab.diags.push(
                                Diagnostic::error(
                                    "E102",
                                    format!(
                                        "width mismatch in `{}`: `{}` vs `{}`",
                                        binop_str(op),
                                        l.ty,
                                        r.ty
                                    ),
                                    span,
                                )
                                .with_primary_label("operands must have identical widths"),
                            );
                            return None;
                        }
                        let ty = l.ty.clone();
                        Some(ExprIr::new(
                            ExprIrKind::Binary {
                                op,
                                lhs: Box::new(l),
                                rhs: Box::new(r),
                            },
                            ty,
                            span,
                        ))
                    }
                    _ => {
                        self.elab.diags.push(
                            Diagnostic::error(
                                "E101",
                                format!(
                                    "bitwise operator `{}` requires matching `Bits`, `UInt`, or `SInt` operands, found `{}` and `{}`",
                                    binop_str(op),
                                    l.ty,
                                    r.ty
                                ),
                                span,
                            )
                            .with_primary_label("invalid operand types"),
                        );
                        None
                    }
                }
            }

            BinaryOp::Eq | BinaryOp::NotEq => {
                let (l, r) = self.lower_peer_pair(lhs, rhs, None)?;
                if !self.check_scalar_type_match(&l.ty, &r.ty, span, "equality comparison") {
                    return None;
                }
                Some(ExprIr::new(
                    ExprIrKind::Binary {
                        op,
                        lhs: Box::new(l),
                        rhs: Box::new(r),
                    },
                    ScalarType::Bool,
                    span,
                ))
            }

            BinaryOp::Lt | BinaryOp::LtEq | BinaryOp::Gt | BinaryOp::GtEq => {
                let (l, r) = self.lower_peer_pair(lhs, rhs, None)?;
                match (&l.ty, &r.ty) {
                    (ScalarType::UInt(w1), ScalarType::UInt(w2))
                    | (ScalarType::SInt(w1), ScalarType::SInt(w2)) => {
                        if w1 != w2 {
                            self.elab.diags.push(
                                Diagnostic::error(
                                    "E102",
                                    format!(
                                        "width mismatch in `{}`: `{}` vs `{}`",
                                        binop_str(op),
                                        l.ty,
                                        r.ty
                                    ),
                                    span,
                                )
                                .with_primary_label("operands must have identical widths"),
                            );
                            return None;
                        }
                        Some(ExprIr::new(
                            ExprIrKind::Binary {
                                op,
                                lhs: Box::new(l),
                                rhs: Box::new(r),
                            },
                            ScalarType::Bool,
                            span,
                        ))
                    }
                    _ => {
                        self.elab.diags.push(
                            Diagnostic::error(
                                "E101",
                                format!(
                                    "comparison `{}` requires matching `UInt` or `SInt` operands, found `{}` and `{}`",
                                    binop_str(op),
                                    l.ty,
                                    r.ty
                                ),
                                span,
                            )
                            .with_primary_label("invalid operand types"),
                        );
                        None
                    }
                }
            }

            BinaryOp::LogAnd | BinaryOp::LogOr => {
                let l = self.lower_expr(lhs, Some(&ScalarType::Bool))?;
                let r = self.lower_expr(rhs, Some(&ScalarType::Bool))?;
                if l.ty != ScalarType::Bool || r.ty != ScalarType::Bool {
                    self.elab.diags.push(
                        Diagnostic::error(
                            "E101",
                            format!(
                                "logical operator `{}` requires `Bool` operands, found `{}` and `{}`",
                                binop_str(op),
                                l.ty,
                                r.ty
                            ),
                            span,
                        )
                        .with_primary_label("expected `Bool` operands"),
                    );
                    return None;
                }
                Some(ExprIr::new(
                    ExprIrKind::Binary {
                        op,
                        lhs: Box::new(l),
                        rhs: Box::new(r),
                    },
                    ScalarType::Bool,
                    span,
                ))
            }
        }
    }

    fn lower_index_expr(&mut self, base: &Expr, idx: &Expr, span: Span) -> Option<ExprIr> {
        match self.resolve_value_path(base) {
            PathOutcome::Resolved(ValueRef::NativeArray {
                name,
                elem_ty,
                len,
                ..
            }) => {
                let idx_ir = self.lower_array_index(idx, len, "array")?;
                Some(ExprIr::new(
                    ExprIrKind::Index {
                        signal: name,
                        idx: Box::new(idx_ir),
                        is_array: true,
                    },
                    elem_ty,
                    span,
                ))
            }
            PathOutcome::Resolved(ValueRef::Composite {
                prefix,
                ty: ResolvedType::Vec { elem, len },
                source,
            }) => {
                if self.is_const_rooted(idx) {
                    let i = self.eval_const_index(idx, len, "vector")?;
                    let elem_ref = make_value_ref(format!("{prefix}_{i}"), *elem, source);
                    return self.value_ref_to_rvalue(elem_ref, span);
                }

                // Dynamic index on a flattened Vec<Scalar, N> -> nested Ternary select!
                let Some(scalar_ty) = elem.as_scalar().cloned() else {
                    self.elab.diags.push(
                        Diagnostic::error(
                            "E101",
                            "dynamic indexing on a vector of bundles/nested vectors is not supported",
                            span,
                        )
                        .with_primary_label("index must be a compile-time constant"),
                    );
                    return None;
                };
                let hint = Self::uint_hint_for_sized(idx);
                let idx_ir = self.lower_expr(idx, hint.as_ref())?;
                let ScalarType::UInt(idx_w) = idx_ir.ty else {
                    self.elab.diags.push(
                        Diagnostic::error(
                            "E101",
                            format!("dynamic vector index must be `UInt`, found `{}`", idx_ir.ty),
                            idx.span,
                        )
                        .with_primary_label("expected `UInt`"),
                    );
                    return None;
                };

                let max_reachable = if idx_w >= (usize::BITS as usize) {
                    len - 1
                } else {
                    (len - 1).min(((1u128 << idx_w) - 1) as usize)
                };

                let mut elem_exprs = Vec::with_capacity(max_reachable + 1);
                for i in 0..=max_reachable {
                    let eref = make_value_ref(
                        format!("{prefix}_{i}"),
                        ResolvedType::Scalar(scalar_ty.clone()),
                        source.clone(),
                    );
                    elem_exprs.push(self.value_ref_to_rvalue(eref, span)?);
                }

                let mut acc = elem_exprs.pop()?;
                for (i, e) in elem_exprs.into_iter().enumerate().rev() {
                    let cmp = ExprIr::new(
                        ExprIrKind::Binary {
                            op: BinaryOp::Eq,
                            lhs: Box::new(idx_ir.clone()),
                            rhs: Box::new(ExprIr::new(
                                ExprIrKind::Lit {
                                    value: i as u128,
                                    width: idx_w,
                                    signed: false,
                                    base: IntBase::Dec,
                                },
                                ScalarType::UInt(idx_w),
                                span,
                            )),
                        },
                        ScalarType::Bool,
                        span,
                    );
                    acc = ExprIr::new(
                        ExprIrKind::Ternary {
                            cond: Box::new(cmp),
                            then_expr: Box::new(e),
                            else_expr: Box::new(acc),
                        },
                        scalar_ty.clone(),
                        span,
                    );
                }
                Some(acc)
            }
            PathOutcome::Error => None,
            _ => {
                // Scalar bit-indexing: `a[idx]` -> `Bool`.
                let base_ir = self.lower_expr(base, None)?;
                let w = match base_ir.ty {
                    ScalarType::Bits(w) | ScalarType::UInt(w) | ScalarType::SInt(w) => w,
                    _ => {
                        self.elab.diags.push(
                            Diagnostic::error(
                                "E101",
                                format!("cannot index value of type `{}`", base_ir.ty),
                                span,
                            )
                            .with_primary_label("expected vector, `Bits`, `UInt`, or `SInt`"),
                        );
                        return None;
                    }
                };
                if self.is_const_rooted(idx) {
                    let i = self.eval_const_index(idx, w, "bit")?;
                    match base_ir.kind {
                        ExprIrKind::Signal(sig_name) => Some(ExprIr::new(
                            ExprIrKind::Index {
                                signal: sig_name,
                                idx: Box::new(make_const_index_lit(i, w, idx.span)),
                                is_array: false,
                            },
                            ScalarType::Bool,
                            span,
                        )),
                        _ => Some(ExprIr::new(
                            ExprIrKind::Slice {
                                base: Box::new(base_ir),
                                hi: i,
                                lo: i,
                            },
                            ScalarType::Bool,
                            span,
                        )),
                    }
                } else {
                    let hint = Self::uint_hint_for_sized(idx);
                    let idx_ir = self.lower_expr(idx, hint.as_ref())?;
                    if !matches!(idx_ir.ty, ScalarType::UInt(_)) {
                        self.elab.diags.push(
                            Diagnostic::error(
                                "E101",
                                format!("dynamic bit index must be `UInt`, found `{}`", idx_ir.ty),
                                idx.span,
                            )
                            .with_primary_label("expected `UInt`"),
                        );
                        return None;
                    }
                    match base_ir.kind {
                        ExprIrKind::Signal(sig_name) => Some(ExprIr::new(
                            ExprIrKind::Index {
                                signal: sig_name,
                                idx: Box::new(idx_ir),
                                is_array: false,
                            },
                            ScalarType::Bool,
                            span,
                        )),
                        _ => {
                            self.elab.diags.push(
                                Diagnostic::error(
                                    "E101",
                                    "dynamic bit indexing is only supported directly on signals",
                                    span,
                                )
                                .with_primary_label("assign expression to a `wire` first"),
                            );
                            None
                        }
                    }
                }
            }
        }
    }

    fn lower_method_call(
        &mut self,
        base: &Expr,
        method: &str,
        args: &[Expr],
        span: Span,
    ) -> Option<ExprIr> {
        let base_ir = self.lower_expr(base, None)?;
        let w = base_ir.ty.width();

        match method {
            "as_bits" => {
                if !args.is_empty() {
                    self.emit_method_arg_err(method, 0, args.len(), span);
                    return None;
                }
                if base_ir.ty.is_signed() {
                    Some(ExprIr::new(
                        ExprIrKind::Cast {
                            expr: Box::new(base_ir),
                            kind: CastKind::UnsignedWrap,
                        },
                        ScalarType::Bits(w),
                        span,
                    ))
                } else {
                    Some(ExprIr::new(base_ir.kind, ScalarType::Bits(w), span))
                }
            }
            "as_uint" => {
                if !args.is_empty() {
                    self.emit_method_arg_err(method, 0, args.len(), span);
                    return None;
                }
                if base_ir.ty.is_signed() {
                    Some(ExprIr::new(
                        ExprIrKind::Cast {
                            expr: Box::new(base_ir),
                            kind: CastKind::UnsignedWrap,
                        },
                        ScalarType::UInt(w),
                        span,
                    ))
                } else {
                    Some(ExprIr::new(base_ir.kind, ScalarType::UInt(w), span))
                }
            }
            "as_sint" => {
                if !args.is_empty() {
                    self.emit_method_arg_err(method, 0, args.len(), span);
                    return None;
                }
                if !base_ir.ty.is_signed() {
                    Some(ExprIr::new(
                        ExprIrKind::Cast {
                            expr: Box::new(base_ir),
                            kind: CastKind::SignedWrap,
                        },
                        ScalarType::SInt(w),
                        span,
                    ))
                } else {
                    Some(ExprIr::new(base_ir.kind, ScalarType::SInt(w), span))
                }
            }
            "as_bool" => {
                if !args.is_empty() {
                    self.emit_method_arg_err(method, 0, args.len(), span);
                    return None;
                }
                if w != 1 {
                    self.elab.diags.push(
                        Diagnostic::error(
                            "E106",
                            format!(
                                "`.as_bool()` requires a 1-bit operand, found `{}` (width {w})",
                                base_ir.ty
                            ),
                            span,
                        )
                        .with_primary_label("width must be 1"),
                    );
                    return None;
                }
                if base_ir.ty.is_signed() {
                    Some(ExprIr::new(
                        ExprIrKind::Cast {
                            expr: Box::new(base_ir),
                            kind: CastKind::UnsignedWrap,
                        },
                        ScalarType::Bool,
                        span,
                    ))
                } else {
                    Some(ExprIr::new(base_ir.kind, ScalarType::Bool, span))
                }
            }
            "trunc" => {
                if args.len() != 1 {
                    self.emit_method_arg_err(method, 1, args.len(), span);
                    return None;
                }
                if !matches!(
                    base_ir.ty,
                    ScalarType::Bits(_) | ScalarType::UInt(_) | ScalarType::SInt(_)
                ) {
                    self.elab.diags.push(
                        Diagnostic::error(
                            "E106",
                            format!(
                                "`.trunc()` requires `Bits`, `UInt`, or `SInt`, found `{}`",
                                base_ir.ty
                            ),
                            span,
                        )
                        .with_primary_label("invalid receiver for `.trunc()`"),
                    );
                    return None;
                }
                let target = self.eval_method_width_arg(&args[0], "trunc")?;
                if target == 0 || target > w {
                    self.elab.diags.push(
                        Diagnostic::error(
                            "E106",
                            format!(
                                "`.trunc({target})` target width must be in 1..={w}"
                            ),
                            span,
                        )
                        .with_primary_label("invalid truncation width"),
                    );
                    return None;
                }
                if self.emit_param_refs && expr_uses_any_key(&args[0], &self.param_subst) {
                    let is_carry_drop = matches!(
                        &base_ir.kind,
                        ExprIrKind::AddExt { lhs, rhs } | ExprIrKind::SubExt { lhs, rhs }
                            if lhs.ty.width() == target && rhs.ty.width() == target
                    );
                    if !is_carry_drop {
                        self.used_non_generic_param_cast = true;
                    }
                }
                let res_ty = rewidth_scalar(&base_ir.ty, target);
                if target == w {
                    Some(base_ir)
                } else {
                    Some(ExprIr::new(
                        ExprIrKind::Cast {
                            expr: Box::new(base_ir),
                            kind: CastKind::Trunc { to: target },
                        },
                        res_ty,
                        span,
                    ))
                }
            }
            "resize" => {
                if args.len() != 1 {
                    self.emit_method_arg_err(method, 1, args.len(), span);
                    return None;
                }
                if !matches!(
                    base_ir.ty,
                    ScalarType::Bits(_) | ScalarType::UInt(_) | ScalarType::SInt(_)
                ) {
                    self.elab.diags.push(
                        Diagnostic::error(
                            "E106",
                            format!(
                                "`.resize()` requires `Bits`, `UInt`, or `SInt`, found `{}`",
                                base_ir.ty
                            ),
                            span,
                        )
                        .with_primary_label("invalid receiver for `.resize()`"),
                    );
                    return None;
                }
                let target = self.eval_method_width_arg(&args[0], "resize")?;
                if target == 0 {
                    self.elab.diags.push(
                        Diagnostic::error(
                            "E106",
                            "`.resize()` target width must be >= 1",
                            span,
                        )
                        .with_primary_label("width must be positive"),
                    );
                    return None;
                }
                let res_ty = rewidth_scalar(&base_ir.ty, target);
                if target == w {
                    Some(base_ir)
                } else if target < w {
                    Some(ExprIr::new(
                        ExprIrKind::Cast {
                            expr: Box::new(base_ir),
                            kind: CastKind::ResizeLow {
                                from: w,
                                to: target,
                            },
                        },
                        res_ty,
                        span,
                    ))
                } else {
                    let kind = if base_ir.ty.is_signed() {
                        CastKind::Sext {
                            from: w,
                            to: target,
                        }
                    } else {
                        CastKind::Zext {
                            from: w,
                            to: target,
                        }
                    };
                    Some(ExprIr::new(
                        ExprIrKind::Cast {
                            expr: Box::new(base_ir),
                            kind,
                        },
                        res_ty,
                        span,
                    ))
                }
            }
            "round" => {
                if args.len() != 1 {
                    self.emit_method_arg_err(method, 1, args.len(), span);
                    return None;
                }
                if !base_ir.ty.is_arithmetic() {
                    self.elab.diags.push(
                        Diagnostic::error(
                            "E106",
                            format!(
                                "`.round()` requires `UInt` or `SInt`, found `{}`",
                                base_ir.ty
                            ),
                            span,
                        )
                        .with_primary_label("expected `UInt` or `SInt`"),
                    );
                    return None;
                }
                let target = self.eval_method_width_arg(&args[0], "round")?;
                if target == 0 || target > w {
                    self.elab.diags.push(
                        Diagnostic::error(
                            "E106",
                            format!(
                                "`.round({target})` target width must be in 1..={w}"
                            ),
                            span,
                        )
                        .with_primary_label("invalid rounding width"),
                    );
                    return None;
                }
                let res_ty = rewidth_scalar(&base_ir.ty, target);
                if target == w {
                    Some(base_ir)
                } else {
                    Some(ExprIr::new(
                        ExprIrKind::Cast {
                            expr: Box::new(base_ir),
                            kind: CastKind::Round {
                                from: w,
                                to: target,
                            },
                        },
                        res_ty,
                        span,
                    ))
                }
            }
            "sat" => {
                if args.len() != 1 {
                    self.emit_method_arg_err(method, 1, args.len(), span);
                    return None;
                }
                if !base_ir.ty.is_arithmetic() {
                    self.elab.diags.push(
                        Diagnostic::error(
                            "E106",
                            format!(
                                "`.sat()` requires `UInt` or `SInt`, found `{}`",
                                base_ir.ty
                            ),
                            span,
                        )
                        .with_primary_label("expected `UInt` or `SInt`"),
                    );
                    return None;
                }
                let target = self.eval_method_width_arg(&args[0], "sat")?;
                if target == 0 || target > w {
                    self.elab.diags.push(
                        Diagnostic::error(
                            "E106",
                            format!(
                                "`.sat({target})` target width must be in 1..={w}"
                            ),
                            span,
                        )
                        .with_primary_label("invalid saturation width"),
                    );
                    return None;
                }
                let res_ty = rewidth_scalar(&base_ir.ty, target);
                if target == w {
                    Some(base_ir)
                } else {
                    Some(ExprIr::new(
                        ExprIrKind::Cast {
                            expr: Box::new(base_ir),
                            kind: CastKind::Sat {
                                from: w,
                                to: target,
                            },
                        },
                        res_ty,
                        span,
                    ))
                }
            }
            _ => {
                self.elab.diags.push(
                    Diagnostic::error("E106", format!("unknown method `.{method}()`"), span)
                        .with_primary_label("method not supported"),
                );
                None
            }
        }
    }

    fn eval_method_width_arg(&mut self, arg: &Expr, method: &str) -> Option<usize> {
        match eval_const_expr(arg, &self.const_env, self.elab.diags)? {
            ConstVal::Int(v) if v >= 0 => match usize::try_from(v) {
                Ok(u) => Some(u),
                Err(_) => {
                    self.elab.diags.push(
                        Diagnostic::error(
                            "E106",
                            format!("`.{method}()` target width `{v}` is too large"),
                            arg.span,
                        )
                        .with_primary_label("width out of range"),
                    );
                    None
                }
            },
            ConstVal::Int(v) => {
                self.elab.diags.push(
                    Diagnostic::error(
                        "E106",
                        format!("`.{method}()` target width cannot be negative (`{v}`)"),
                        arg.span,
                    )
                    .with_primary_label("must be positive"),
                );
                None
            }
            _ => {
                self.elab.diags.push(
                    Diagnostic::error(
                        "E106",
                        format!("`.{method}()` argument must be a compile-time integer"),
                        arg.span,
                    )
                    .with_primary_label("expected integer"),
                );
                None
            }
        }
    }

    fn emit_method_arg_err(&mut self, method: &str, expected: usize, found: usize, span: Span) {
        self.elab.diags.push(
            Diagnostic::error(
                "E106",
                format!("`.{method}()` expects {expected} argument(s), found {found}"),
                span,
            )
            .with_primary_label("wrong argument count"),
        );
    }

    fn value_ref_to_rvalue(&mut self, vref: ValueRef, span: Span) -> Option<ExprIr> {
        match vref {
            ValueRef::Scalar { name, ty, kind } => {
                let sig = match kind {
                    RefKind::InstPort {
                        inst_idx,
                        flat_port,
                        ..
                    } => self.ensure_inst_port_wire(inst_idx, &flat_port, span),
                    _ => name,
                };
                Some(ExprIr::new(ExprIrKind::Signal(sig), ty, span))
            }
            ValueRef::ClockOrReset { name, .. } => {
                self.elab.diags.push(
                    Diagnostic::error(
                        "E101",
                        format!("`Clock`/`Reset` signal `{name}` cannot be used in a data expression"),
                        span,
                    )
                    .with_primary_label("invalid use of clock/reset"),
                );
                None
            }
            ValueRef::NativeArray { name, .. } | ValueRef::Composite { prefix: name, .. } => {
                self.elab.diags.push(
                    Diagnostic::error(
                        "E101",
                        format!("composite signal `{name}` cannot be used as a scalar expression"),
                        span,
                    )
                    .with_primary_label("select a field or index an element"),
                );
                None
            }
            ValueRef::Instance(idx) => {
                let name = self.instances[idx].name.clone();
                self.elab.diags.push(
                    Diagnostic::error(
                        "E101",
                        format!("instance `{name}` cannot be used directly as a value"),
                        span,
                    )
                    .with_primary_label("select a port such as `u.port`"),
                );
                None
            }
        }
    }

    fn eval_const_index(&mut self, idx: &Expr, len: usize, label: &str) -> Option<usize> {
        let v = match eval_const_expr(idx, &self.const_env, self.elab.diags)? {
            ConstVal::Int(v) => v,
            _ => {
                self.elab.diags.push(
                    Diagnostic::error("E105", format!("{label} index must be an integer"), idx.span)
                        .with_primary_label("expected integer"),
                );
                return None;
            }
        };
        if v < 0 || (v as u128) >= (len as u128) {
            self.elab.diags.push(
                Diagnostic::error(
                    "E105",
                    format!("{label} index `{v}` out of bounds (valid range 0..{len})"),
                    idx.span,
                )
                .with_primary_label("index out of bounds"),
            );
            return None;
        }
        Some(v as usize)
    }

    fn lower_array_index(&mut self, idx: &Expr, len: usize, label: &str) -> Option<ExprIr> {
        if self.is_const_rooted(idx) {
            let i = self.eval_const_index(idx, len, label)?;
            Some(make_const_index_lit(i, len, idx.span))
        } else {
            let hint = Self::uint_hint_for_sized(idx);
            let ir = self.lower_expr(idx, hint.as_ref())?;
            if !matches!(ir.ty, ScalarType::UInt(_)) {
                self.elab.diags.push(
                    Diagnostic::error(
                        "E101",
                        format!("dynamic {label} index must be `UInt`, found `{}`", ir.ty),
                        idx.span,
                    )
                    .with_primary_label("expected `UInt`"),
                );
                return None;
            }
            Some(ir)
        }
    }

    fn check_scalar_type_match(
        &mut self,
        expected: &ScalarType,
        actual: &ScalarType,
        span: Span,
        context: &str,
    ) -> bool {
        if expected == actual {
            return true;
        }
        let same_kind = matches!(
            (expected, actual),
            (ScalarType::Bits(_), ScalarType::Bits(_))
                | (ScalarType::UInt(_), ScalarType::UInt(_))
                | (ScalarType::SInt(_), ScalarType::SInt(_))
        );
        if same_kind {
            self.elab.diags.push(
                Diagnostic::error(
                    "E102",
                    format!("width mismatch in {context}: expected `{expected}`, found `{actual}`"),
                    span,
                )
                .with_primary_label(format!("expected `{expected}`, found `{actual}`")),
            );
        } else {
            self.elab.diags.push(
                Diagnostic::error(
                    "E101",
                    format!("type mismatch in {context}: expected `{expected}`, found `{actual}`"),
                    span,
                )
                .with_primary_label(format!("expected `{expected}`, found `{actual}`")),
            );
        }
        false
    }

    // =========================================================================
    // 7. Statement & LValue Lowering
    // =========================================================================

    fn lower_lvalue(&mut self, expr: &Expr) -> Option<(LValueIr, ScalarType, bool)> {
        if let ExprKind::Index { base, idx } = &expr.kind {
            match self.resolve_value_path(base) {
                PathOutcome::Resolved(ValueRef::NativeArray {
                    name,
                    elem_ty,
                    len,
                    kind,
                }) => {
                    let is_reg = self.validate_writable_ref(&name, &kind, expr.span)?;
                    let idx_ir = self.lower_array_index(idx, len, "array")?;
                    return Some((
                        LValueIr::Index {
                            signal: name,
                            idx: Box::new(idx_ir),
                        },
                        elem_ty,
                        is_reg,
                    ));
                }
                PathOutcome::Resolved(ValueRef::Composite {
                    prefix,
                    ty: ResolvedType::Vec { elem, len },
                    source,
                }) => {
                    if !self.is_const_rooted(idx) {
                        self.elab.diags.push(
                            Diagnostic::error(
                                "E101",
                                "dynamic indexing on flattened vector target is not supported",
                                expr.span,
                            )
                            .with_primary_label("index must be a compile-time constant"),
                        );
                        return None;
                    }
                    let i = self.eval_const_index(idx, len, "vector")?;
                    let elem_ref = make_value_ref(format!("{prefix}_{i}"), *elem, source);
                    return self.value_ref_to_lvalue(elem_ref, expr.span);
                }
                PathOutcome::Resolved(ValueRef::Scalar { name, ty, kind }) => {
                    let is_reg = self.validate_writable_ref(&name, &kind, expr.span)?;
                    let w = match ty {
                        ScalarType::Bits(w) | ScalarType::UInt(w) | ScalarType::SInt(w) => w,
                        _ => {
                            self.elab.diags.push(
                                Diagnostic::error(
                                    "E101",
                                    format!("cannot bit-index target of type `{ty}`"),
                                    expr.span,
                                )
                                .with_primary_label("not indexable"),
                            );
                            return None;
                        }
                    };
                    let idx_ir = self.lower_array_index(idx, w, "bit")?;
                    let sig = match kind {
                        RefKind::InstPort {
                            inst_idx,
                            flat_port,
                            ..
                        } => self.ensure_inst_port_wire(inst_idx, &flat_port, expr.span),
                        _ => name,
                    };
                    return Some((
                        LValueIr::Index {
                            signal: sig,
                            idx: Box::new(idx_ir),
                        },
                        ScalarType::Bool,
                        is_reg,
                    ));
                }
                PathOutcome::Error => return None,
                _ => {}
            }
        }

        match self.resolve_value_path(expr) {
            PathOutcome::Resolved(vref) => self.value_ref_to_lvalue(vref, expr.span),
            PathOutcome::NotAPath => {
                self.elab.diags.push(
                    Diagnostic::error("E101", "invalid assignment target", expr.span)
                        .with_primary_label("cannot assign to this expression"),
                );
                None
            }
            PathOutcome::Error => None,
        }
    }

    fn value_ref_to_lvalue(
        &mut self,
        vref: ValueRef,
        span: Span,
    ) -> Option<(LValueIr, ScalarType, bool)> {
        match vref {
            ValueRef::Scalar { name, ty, kind } => {
                let is_reg = self.validate_writable_ref(&name, &kind, span)?;
                let sig = match kind {
                    RefKind::InstPort {
                        inst_idx,
                        flat_port,
                        ..
                    } => {
                        let is_same_seg_post = self.instances[inst_idx]
                            .flat_ports
                            .get(&flat_port)
                            .and_then(|fp| fp.direct_post_segment)
                            .is_some_and(|seg| seg == self.top_segment_id);
                        if is_same_seg_post {
                            self.demote_direct_post_inst_port(inst_idx, &flat_port, span)
                        } else {
                            self.ensure_inst_port_wire(inst_idx, &flat_port, span)
                        }
                    }
                    _ => name,
                };
                Some((LValueIr::Signal(sig), ty, is_reg))
            }
            _ => {
                self.elab.diags.push(
                    Diagnostic::error(
                        "E101",
                        "assignment target must be a scalar signal or output port",
                        span,
                    )
                    .with_primary_label("invalid assignment target"),
                );
                None
            }
        }
    }

    /// Validates that `kind` can be assigned to. Returns `Some(is_reg)` if valid.
    fn validate_writable_ref(
        &mut self,
        name: &str,
        kind: &RefKind,
        span: Span,
    ) -> Option<bool> {
        match kind {
            RefKind::Port(FieldDir::In) => {
                self.elab.diags.push(
                    Diagnostic::error("E601", format!("cannot assign to input port `{name}`"), span)
                        .with_primary_label("input port is read-only"),
                );
                None
            }
            RefKind::Port(FieldDir::Out) | RefKind::Wire => Some(false),
            RefKind::InstPort {
                inst_idx,
                flat_port,
                child_dir,
            } => match child_dir {
                FieldDir::In => {
                    if let Some(fp) = self.instances[*inst_idx].flat_ports.get(flat_port) {
                        if fp.inline_bound {
                            let prev = fp.span;
                            self.elab.diags.push(
                                Diagnostic::error(
                                    "E201",
                                    format!(
                                        "submodule port `{}.{flat_port}` was already bound inline",
                                        self.instances[*inst_idx].name
                                    ),
                                    span,
                                )
                                .with_primary_label("second driver here")
                                .with_secondary_label(prev, "inline binding here"),
                            );
                            return None;
                        }
                        if let Some(seg) = fp.direct_post_segment {
                            if seg != self.top_segment_id {
                                let prev = fp.span;
                                self.elab.diags.push(
                                    Diagnostic::error(
                                        "E201",
                                        format!(
                                            "submodule port `{}.{flat_port}` was already driven",
                                            self.instances[*inst_idx].name
                                        ),
                                        span,
                                    )
                                    .with_primary_label("second driver here")
                                    .with_secondary_label(prev, "first driver here"),
                                );
                                return None;
                            }
                        }
                    }
                    Some(false)
                }
                FieldDir::Out => {
                    self.elab.diags.push(
                        Diagnostic::error(
                            "E601",
                            format!(
                                "cannot assign to submodule output port `{}.{flat_port}`",
                                self.instances[*inst_idx].name
                            ),
                            span,
                        )
                        .with_primary_label("submodule output port is read-only"),
                    );
                    None
                }
            },
            RefKind::Reg { domain } => {
                if !self.validate_reg_domain(name, domain, span) {
                    return None;
                }
                Some(true)
            }
        }
    }

    fn validate_reg_domain(&mut self, name: &str, domain: &str, span: Span) -> bool {
        if self.domains.len() > 1 {
            match &self.current_domain {
                None => {
                    self.elab.diags.push(
                        Diagnostic::error(
                            "E602",
                            format!(
                                "assignment to reg `{name}` in multi-domain module must be inside `on {domain} {{ ... }}`"
                            ),
                            span,
                        )
                        .with_primary_label("missing `on <domain>` block"),
                    );
                    return false;
                }
                Some(cur) if cur != domain => {
                    self.elab.diags.push(
                        Diagnostic::error(
                            "E604",
                            format!(
                                "reg `{name}` belongs to domain `{domain}`, cannot be assigned inside `on {cur}`"
                            ),
                            span,
                        )
                        .with_primary_label("clock domain mismatch"),
                    );
                    return false;
                }
                _ => {}
            }
        }
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn lower_stmts_with_ctx(
        &mut self,
        stmts: &[Stmt],
        is_unconditional: bool,
        allow_infer: bool,
        area_name: Option<&str>,
        area_loop_depth: usize,
        mut local_signals: Option<&mut Vec<String>>,
        inferred_seqs: &mut Vec<SeqBlockIr>,
        out: &mut Vec<StmtIr>,
    ) {
        for s in stmts {
            self.lower_stmt_with_ctx(
                s,
                is_unconditional,
                allow_infer,
                area_name,
                area_loop_depth,
                local_signals.as_deref_mut(),
                inferred_seqs,
                out,
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn lower_stmt_with_ctx(
        &mut self,
        stmt: &Stmt,
        is_unconditional: bool,
        allow_infer: bool,
        area_name: Option<&str>,
        area_loop_depth: usize,
        local_signals: Option<&mut Vec<String>>,
        inferred_seqs: &mut Vec<SeqBlockIr>,
        out: &mut Vec<StmtIr>,
    ) {
        match stmt {
            Stmt::Assign {
                lhs,
                rhs,
                comments,
                trailing_comment,
                span,
            } => {
                // Item 8: Type-inferred signal declarations at module top-level or `area` top-level.
                if allow_infer {
                    if let ExprKind::Ident(name) = &lhs.kind {
                        if self.lookup_symbol(name).is_none()
                            && !self.is_active_loop_var(name)
                            && self.const_env.get(name).is_none()
                        {
                            self.lower_inferred_signal_assign(
                                name,
                                rhs,
                                area_name,
                                area_loop_depth,
                                local_signals,
                                inferred_seqs,
                                comments,
                                trailing_comment,
                                *span,
                                out,
                            );
                            return;
                        }
                    }
                }

                // Item 3: Direct post-instantiation top-level unconditional `u_inst.port = expr;`.
                if is_unconditional
                    && area_name.is_none()
                    && self.try_direct_post_inst_assign(lhs, rhs, comments, trailing_comment, *span)
                {
                    return;
                }

                let Some((lv, lv_ty, _)) = self.lower_lvalue(lhs) else {
                    return;
                };
                let Some(rhs_ir) = self.lower_expr(rhs, Some(&lv_ty)) else {
                    return;
                };
                if self.check_scalar_type_match(&lv_ty, &rhs_ir.ty, *span, "assignment") {
                    out.push(StmtIr::Assign {
                        lhs: lv,
                        rhs: rhs_ir,
                        comments: comments.clone(),
                        trailing_comment: trailing_comment.clone(),
                        span: *span,
                    });
                }
            }
            Stmt::Connect {
                lhs,
                rhs,
                comments,
                trailing_comment,
                span,
            } => {
                self.lower_connect_stmt(
                    lhs,
                    rhs,
                    is_unconditional,
                    comments,
                    trailing_comment,
                    *span,
                    out,
                );
            }
            Stmt::MethodAction {
                expr,
                comments,
                trailing_comment,
                span,
            } => {
                self.lower_method_action_stmt(expr, comments, trailing_comment, *span, out);
            }
            Stmt::If {
                cond,
                then_body,
                else_body,
                else_comments,
                comments,
                span,
            } => {
                let Some(cond_ir) = self.lower_expr(cond, Some(&ScalarType::Bool)) else {
                    return;
                };
                if cond_ir.ty != ScalarType::Bool {
                    self.elab.diags.push(
                        Diagnostic::error(
                            "E101",
                            format!("`if` condition must be `Bool`, found `{}`", cond_ir.ty),
                            cond.span,
                        )
                        .with_primary_label("expected `Bool`"),
                    );
                    return;
                }
                let mut then_ir = Vec::new();
                self.lower_stmts_with_ctx(
                    then_body,
                    false,
                    false,
                    area_name,
                    area_loop_depth,
                    None,
                    inferred_seqs,
                    &mut then_ir,
                );
                let mut else_ir = Vec::new();
                self.lower_stmts_with_ctx(
                    else_body,
                    false,
                    false,
                    area_name,
                    area_loop_depth,
                    None,
                    inferred_seqs,
                    &mut else_ir,
                );
                out.push(StmtIr::If {
                    cond: cond_ir,
                    then_body: then_ir,
                    else_body: else_ir,
                    else_comments: else_comments.clone(),
                    comments: comments.clone(),
                    span: *span,
                });
            }
            Stmt::Match {
                scrutinee,
                arms,
                comments,
                span,
            } => {
                let Some(scrut_ir) = self.lower_expr(scrutinee, None) else {
                    return;
                };
                let mut arms_ir = Vec::with_capacity(arms.len());
                for arm in arms {
                    if let Some(a) = self.lower_match_arm(
                        arm,
                        &scrut_ir.ty,
                        area_name,
                        area_loop_depth,
                        inferred_seqs,
                    ) {
                        arms_ir.push(a);
                    }
                }
                out.push(StmtIr::Match {
                    scrutinee: scrut_ir,
                    arms: arms_ir,
                    comments: comments.clone(),
                    span: *span,
                });
            }
            Stmt::For {
                var,
                start,
                end,
                inclusive,
                body,
                ..
            } => {
                let Some((s, e)) = self.eval_for_bounds(start, end) else {
                    return;
                };
                let end_excl = if *inclusive { e.saturating_add(1) } else { e };
                let mut i = s;
                let mut local_signals = local_signals;
                while i < end_excl {
                    self.push_loop_var(var, i);
                    self.lower_stmts_with_ctx(
                        body,
                        is_unconditional,
                        allow_infer,
                        area_name,
                        area_loop_depth,
                        local_signals.as_deref_mut(),
                        inferred_seqs,
                        out,
                    );
                    self.pop_loop_var(var);
                    i += 1;
                }
            }
            Stmt::GenIf {
                cond,
                then_body,
                else_body,
                ..
            } => {
                if let Some(taken) = self.eval_gen_if_cond(cond) {
                    let branch = if taken { then_body } else { else_body };
                    self.lower_stmts_with_ctx(
                        branch,
                        is_unconditional,
                        allow_infer,
                        area_name,
                        area_loop_depth,
                        local_signals,
                        inferred_seqs,
                        out,
                    );
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn lower_inferred_signal_assign(
        &mut self,
        name: &str,
        rhs: &Expr,
        area_name: Option<&str>,
        area_loop_depth: usize,
        local_signals: Option<&mut Vec<String>>,
        inferred_seqs: &mut Vec<SeqBlockIr>,
        comments: &[String],
        trailing_comment: &Option<String>,
        span: Span,
        out: &mut Vec<StmtIr>,
    ) {
        let verilog_name = match area_name {
            Some(a) => self.append_loop_suffix(&format!("{a}_{name}"), area_loop_depth),
            None => self.append_loop_suffix(name, 0),
        };

        // Check `name = expr.asReg();`
        if let ExprKind::MethodCall { base, method, args } = &rhs.kind {
            if method == "asReg" {
                if !args.is_empty() {
                    self.emit_method_arg_err("asReg", 0, args.len(), rhs.span);
                    return;
                }
                let Some(base_ir) = self.lower_expr(base, None) else {
                    return;
                };
                let Some(dom_name) = self.current_domain.clone() else {
                    let msg = if self.domains.is_empty() {
                        format!(
                            "cannot declare reg `{name}` via `.asReg()`: module has no `domain` declaration"
                        )
                    } else {
                        format!(
                            "reg `{name}` in multi-domain module must be declared inside `on <domain> {{ ... }}`"
                        )
                    };
                    self.elab.diags.push(
                        Diagnostic::error("E602", msg, span)
                            .with_primary_label("missing active clock domain"),
                    );
                    return;
                };
                let width_expr = self.infer_expr_width_expr(&base_ir);
                let rty = ResolvedType::Scalar(base_ir.ty.clone());
                let flat_names = self.register_signal_ir(
                    name,
                    &verilog_name,
                    &rty,
                    SignalKind::Reg {
                        domain: dom_name.clone(),
                        init: None,
                    },
                    area_name.map(ToString::to_string),
                    &[width_expr],
                    comments,
                    trailing_comment,
                    span,
                );
                if let Some(ls) = local_signals {
                    ls.extend(flat_names);
                }
                inferred_seqs.push(SeqBlockIr {
                    domain: dom_name,
                    has_reset: false,
                    resets: Vec::new(),
                    stmts: vec![StmtIr::Assign {
                        lhs: LValueIr::Signal(verilog_name),
                        rhs: base_ir,
                        comments: Vec::new(),
                        trailing_comment: trailing_comment.clone(),
                        span,
                    }],
                    comments: comments.to_vec(),
                    span,
                });
                return;
            }
        }

        // Plain type-inferred wire: `name = rhs;`
        let Some(rhs_ir) = self.lower_expr(rhs, None) else {
            return;
        };
        let width_expr = self.infer_expr_width_expr(&rhs_ir);
        let rty = ResolvedType::Scalar(rhs_ir.ty.clone());
        let flat_names = self.register_signal_ir(
            name,
            &verilog_name,
            &rty,
            SignalKind::Wire,
            area_name.map(ToString::to_string),
            &[width_expr],
            comments,
            trailing_comment,
            span,
        );
        if let Some(ls) = local_signals {
            ls.extend(flat_names);
        }
        out.push(StmtIr::Assign {
            lhs: LValueIr::Signal(verilog_name),
            rhs: rhs_ir,
            comments: comments.to_vec(),
            trailing_comment: trailing_comment.clone(),
            span,
        });
    }

    /// Handles post-instantiation top-level unconditional `u_inst.port = expr;` directly on
    /// `InstPortConn` without emitting an intermediate wire or `assign` (Item 3).
    /// Returns `true` if `lhs` was a direct `InstPort` `In` target and was handled.
    fn try_direct_post_inst_assign(
        &mut self,
        lhs: &Expr,
        rhs: &Expr,
        comments: &[String],
        trailing_comment: &Option<String>,
        span: Span,
    ) -> bool {
        let PathOutcome::Resolved(vref) = self.resolve_value_path(lhs) else {
            return false;
        };
        match vref {
            ValueRef::ClockOrReset {
                ty: child_ty,
                inst_port: Some((inst_idx, flat_port, FieldDir::In)),
                ..
            } => {
                if let Some(fp) = self.instances[inst_idx].flat_ports.get(&flat_port) {
                    if fp.bound_rhs.is_some() {
                        let prev = fp.span;
                        let inst_name = self.instances[inst_idx].name.clone();
                        self.elab.diags.push(
                            Diagnostic::error(
                                "E201",
                                format!("duplicate binding for port `{flat_port}` of instance `{inst_name}`"),
                                span,
                            )
                            .with_primary_label("second driver here")
                            .with_secondary_label(prev, "first bound here"),
                        );
                        return true;
                    }
                }
                match child_ty {
                    FlatPortType::Clock => {
                        if let PathOutcome::Resolved(ValueRef::ClockOrReset {
                            name,
                            ty: FlatPortType::Clock,
                            ..
                        }) = self.resolve_value_path(rhs)
                        {
                            self.bind_inst_flat_port_rhs(
                                inst_idx,
                                &flat_port,
                                InstConnRhs::Signal(name),
                                false,
                                Some(self.top_segment_id),
                                comments,
                                trailing_comment,
                                span,
                            );
                        } else {
                            self.elab.diags.push(
                                Diagnostic::error(
                                    "E101",
                                    format!("port `{flat_port}` expects a `Clock` signal"),
                                    rhs.span,
                                )
                                .with_primary_label("expected `Clock`"),
                            );
                        }
                    }
                    FlatPortType::Reset(child_rk) => {
                        if let PathOutcome::Resolved(ValueRef::ClockOrReset {
                            name,
                            ty: FlatPortType::Reset(parent_rk),
                            ..
                        }) = self.resolve_value_path(rhs)
                        {
                            if parent_rk != child_rk {
                                self.elab.diags.push(
                                    Diagnostic::error(
                                        "E101",
                                        format!("reset kind mismatch for port `{flat_port}`"),
                                        rhs.span,
                                    )
                                    .with_primary_label("incompatible `Reset` polarity/sync mode"),
                                );
                            } else {
                                self.bind_inst_flat_port_rhs(
                                    inst_idx,
                                    &flat_port,
                                    InstConnRhs::Signal(name),
                                    false,
                                    Some(self.top_segment_id),
                                    comments,
                                    trailing_comment,
                                    span,
                                );
                            }
                        } else {
                            self.elab.diags.push(
                                Diagnostic::error(
                                    "E101",
                                    format!("port `{flat_port}` expects a `Reset` signal"),
                                    rhs.span,
                                )
                                .with_primary_label("expected `Reset`"),
                            );
                        }
                    }
                    FlatPortType::Scalar(_) => unreachable!(),
                }
                true
            }
            ValueRef::Scalar {
                ty: child_scalar,
                kind:
                    RefKind::InstPort {
                        inst_idx,
                        flat_port,
                        child_dir: FieldDir::In,
                    },
                ..
            } => {
                if let Some(fp) = self.instances[inst_idx].flat_ports.get(&flat_port) {
                    if fp.bound_rhs.is_some() {
                        let prev = fp.span;
                        let inst_name = self.instances[inst_idx].name.clone();
                        self.elab.diags.push(
                            Diagnostic::error(
                                "E201",
                                format!(
                                    "submodule port `{inst_name}.{flat_port}` was already bound"
                                ),
                                span,
                            )
                            .with_primary_label("second driver here")
                            .with_secondary_label(prev, "first bound here"),
                        );
                        return true;
                    }
                }

                // Direct scalar signal/port on RHS -> `InstConnRhs::Signal(sig)`
                if let PathOutcome::Resolved(ValueRef::Scalar {
                    name,
                    ty,
                    kind,
                }) = self.resolve_value_path(rhs)
                {
                    if self.check_scalar_type_match(&child_scalar, &ty, rhs.span, "assignment") {
                        let actual_sig = match kind {
                            RefKind::InstPort {
                                inst_idx: other_inst,
                                flat_port: other_port,
                                ..
                            } => self.ensure_inst_port_wire(other_inst, &other_port, rhs.span),
                            _ => name,
                        };
                        self.bind_inst_flat_port_rhs(
                            inst_idx,
                            &flat_port,
                            InstConnRhs::Signal(actual_sig),
                            false,
                            Some(self.top_segment_id),
                            comments,
                            trailing_comment,
                            span,
                        );
                    }
                    return true;
                }

                // Complex expression on RHS -> `InstConnRhs::Expr(expr_ir)` (zero intermediate wire!)
                if let Some(rhs_ir) = self.lower_expr(rhs, Some(&child_scalar)) {
                    if self.check_scalar_type_match(&child_scalar, &rhs_ir.ty, span, "assignment") {
                        self.bind_inst_flat_port_rhs(
                            inst_idx,
                            &flat_port,
                            InstConnRhs::Expr(rhs_ir),
                            false,
                            Some(self.top_segment_id),
                            comments,
                            trailing_comment,
                            span,
                        );
                    }
                }
                true
            }
            _ => false,
        }
    }

    fn lower_method_action_stmt(
        &mut self,
        expr: &Expr,
        comments: &[String],
        trailing_comment: &Option<String>,
        span: Span,
        out: &mut Vec<StmtIr>,
    ) {
        let mut calls: Vec<(&str, &[Expr], Span)> = Vec::new();
        let mut cur = expr;
        while let ExprKind::MethodCall { base, method, args } = &cur.kind {
            if method == "setWhen" || method == "clearWhen" {
                calls.push((method.as_str(), args.as_slice(), cur.span));
                cur = base;
            } else {
                break;
            }
        }
        calls.reverse();

        if calls.is_empty() {
            self.elab.diags.push(
                Diagnostic::error(
                    "E106",
                    "method action statement must invoke `.setWhen(...)` or `.clearWhen(...)`",
                    span,
                )
                .with_primary_label("invalid method action"),
            );
            return;
        }

        let Some((lv, lv_ty, _)) = self.lower_lvalue(cur) else {
            return;
        };

        let last_idx = calls.len() - 1;
        for (idx, (method_name, args, call_span)) in calls.into_iter().enumerate() {
            if args.len() != 1 {
                self.emit_method_arg_err(method_name, 1, args.len(), call_span);
                continue;
            }
            let Some(cond_ir) = self.lower_expr(&args[0], Some(&ScalarType::Bool)) else {
                continue;
            };
            if cond_ir.ty != ScalarType::Bool {
                self.elab.diags.push(
                    Diagnostic::error(
                        "E101",
                        format!(
                            "`.{method_name}()` condition must be `Bool`, found `{}`",
                            cond_ir.ty
                        ),
                        args[0].span,
                    )
                    .with_primary_label("expected `Bool`"),
                );
                continue;
            }

            let val_ir = match (method_name, &lv_ty) {
                ("setWhen", ScalarType::Bool) => {
                    ExprIr::new(ExprIrKind::BoolLit(true), ScalarType::Bool, call_span)
                }
                ("setWhen", ScalarType::Bits(w) | ScalarType::UInt(w)) => {
                    let w = *w;
                    let all_ones = if w >= 128 {
                        u128::MAX
                    } else {
                        (1u128 << w) - 1
                    };
                    ExprIr::new(
                        ExprIrKind::Lit {
                            value: all_ones,
                            width: w,
                            signed: false,
                            base: IntBase::Hex,
                        },
                        lv_ty.clone(),
                        call_span,
                    )
                }
                ("setWhen", _) => {
                    self.elab.diags.push(
                        Diagnostic::error(
                            "E106",
                            format!(
                                "`.setWhen()` is only supported on `Bool`, `Bits`, or `UInt` targets, found `{lv_ty}`"
                            ),
                            call_span,
                        )
                        .with_primary_label("unsupported target type for `.setWhen()`"),
                    );
                    continue;
                }
                ("clearWhen", ScalarType::Bool) => {
                    ExprIr::new(ExprIrKind::BoolLit(false), ScalarType::Bool, call_span)
                }
                ("clearWhen", ScalarType::Bits(w) | ScalarType::UInt(w)) => ExprIr::new(
                    ExprIrKind::Lit {
                        value: 0,
                        width: *w,
                        signed: false,
                        base: IntBase::Dec,
                    },
                    lv_ty.clone(),
                    call_span,
                ),
                ("clearWhen", ScalarType::SInt(w)) => ExprIr::new(
                    ExprIrKind::Lit {
                        value: 0,
                        width: *w,
                        signed: true,
                        base: IntBase::Dec,
                    },
                    lv_ty.clone(),
                    call_span,
                ),
                ("clearWhen", _) => {
                    self.elab.diags.push(
                        Diagnostic::error(
                            "E106",
                            format!(
                                "`.clearWhen()` is not supported on target of type `{lv_ty}`"
                            ),
                            call_span,
                        )
                        .with_primary_label("unsupported target type for `.clearWhen()`"),
                    );
                    continue;
                }
                _ => unreachable!(),
            };

            out.push(StmtIr::If {
                cond: cond_ir,
                then_body: vec![StmtIr::Assign {
                    lhs: lv.clone(),
                    rhs: val_ir,
                    comments: Vec::new(),
                    trailing_comment: if idx == last_idx {
                        trailing_comment.clone()
                    } else {
                        None
                    },
                    span: call_span,
                }],
                else_body: Vec::new(),
                else_comments: Vec::new(),
                comments: if idx == 0 {
                    comments.to_vec()
                } else {
                    Vec::new()
                },
                span: call_span,
            });
        }
    }

    fn infer_expr_width_expr(&self, expr: &ExprIr) -> Option<String> {
        if !self.emit_param_refs {
            return None;
        }
        match &expr.kind {
            ExprIrKind::Signal(name) => {
                if let Some(&idx) = self.signal_index.get(name) {
                    return self.signals[idx].width_expr.clone();
                }
                if let Some(&idx) = self.port_index.get(name) {
                    return self.ports[idx].width_expr.clone();
                }
                None
            }
            ExprIrKind::AddExt { lhs, rhs } | ExprIrKind::SubExt { lhs, rhs } => {
                let w = self
                    .infer_expr_width_expr(lhs)
                    .or_else(|| self.infer_expr_width_expr(rhs))?;
                Some(format!("{w} + 1"))
            }
            ExprIrKind::Binary { op, lhs, rhs } => match op {
                BinaryOp::Mul => {
                    let lw = self.infer_expr_width_expr(lhs);
                    let rw = self.infer_expr_width_expr(rhs);
                    match (lw, rw) {
                        (Some(a), Some(b)) => Some(format!("{a} + {b}")),
                        (Some(a), None) => Some(format!("{a} + {}", rhs.ty.width())),
                        (None, Some(b)) => Some(format!("{} + {b}", lhs.ty.width())),
                        (None, None) => None,
                    }
                }
                BinaryOp::BitAnd
                | BinaryOp::BitOr
                | BinaryOp::BitXor
                | BinaryOp::Shl
                | BinaryOp::Shr
                | BinaryOp::Add
                | BinaryOp::Sub => self
                    .infer_expr_width_expr(lhs)
                    .or_else(|| self.infer_expr_width_expr(rhs)),
                _ => None,
            },
            ExprIrKind::Unary {
                op: UnaryOp::BitNot | UnaryOp::Neg,
                expr: inner,
            } => self.infer_expr_width_expr(inner),
            ExprIrKind::Ternary {
                then_expr,
                else_expr,
                ..
            } => self
                .infer_expr_width_expr(then_expr)
                .or_else(|| self.infer_expr_width_expr(else_expr)),
            ExprIrKind::Cast { expr: inner, kind } => match kind {
                CastKind::SignedWrap | CastKind::UnsignedWrap => self.infer_expr_width_expr(inner),
                CastKind::Trunc { to } => {
                    if let ExprIrKind::AddExt { lhs, .. } | ExprIrKind::SubExt { lhs, .. } =
                        &inner.kind
                    {
                        if lhs.ty.width() == *to {
                            return self.infer_expr_width_expr(lhs);
                        }
                    }
                    None
                }
                _ => None,
            },
            ExprIrKind::CdcSync(inner) => self.infer_expr_width_expr(inner),
            _ => None,
        }
    }

    fn lower_match_arm(
        &mut self,
        arm: &MatchArm,
        scrut_ty: &ScalarType,
        area_name: Option<&str>,
        area_loop_depth: usize,
        inferred_seqs: &mut Vec<SeqBlockIr>,
    ) -> Option<MatchArmIr> {
        let pat_ir = match &arm.pattern {
            Pattern::Wildcard => MatchPatIr::Wildcard,
            Pattern::Expr(pexpr) => {
                let ir = self.lower_expr(pexpr, Some(scrut_ty))?;
                if !self.check_scalar_type_match(scrut_ty, &ir.ty, pexpr.span, "`match` pattern") {
                    return None;
                }
                if !is_const_expr_ir(&ir) {
                    self.elab.diags.push(
                        Diagnostic::error(
                            "E101",
                            "`match` pattern must be a compile-time constant",
                            pexpr.span,
                        )
                        .with_primary_label("not a constant pattern"),
                    );
                    return None;
                }
                MatchPatIr::Expr(ir)
            }
        };
        let mut body_ir = Vec::new();
        self.lower_stmts_with_ctx(
            &arm.body,
            false,
            false,
            area_name,
            area_loop_depth,
            None,
            inferred_seqs,
            &mut body_ir,
        );
        Some(MatchArmIr {
            pattern: pat_ir,
            body: body_ir,
            comments: arm.comments.clone(),
            span: arm.span,
        })
    }

    // =========================================================================
    // 8. Area Comb/Seq Projection (Spec §4.2)
    // =========================================================================

    fn is_reg_signal(&self, name: &str) -> bool {
        self.signal_index
            .get(name)
            .is_some_and(|&i| matches!(self.signals[i].kind, SignalKind::Reg { .. }))
    }

    fn reg_info(&self, name: &str) -> Option<(String, Option<ExprIr>, Option<usize>)> {
        let &idx = self.signal_index.get(name)?;
        let sig = &self.signals[idx];
        match &sig.kind {
            SignalKind::Reg { domain, init } => Some((domain.clone(), init.clone(), sig.array_len)),
            SignalKind::Wire => None,
        }
    }

    fn mark_comb_reg(&mut self, name: &str) {
        if let Some(&idx) = self.signal_index.get(name) {
            self.signals[idx].is_comb_reg = true;
        }
        if let Some(&idx) = self.port_index.get(name) {
            self.ports[idx].is_comb_reg = true;
        }
    }

    fn project_area(
        &mut self,
        name: Option<String>,
        comments: Vec<String>,
        work: AreaWork,
        span: Span,
    ) -> AreaIr {
        // 1. Analyze comb writes across all statement entries.
        let mut comb_sig_writes: HashMap<String, usize> = HashMap::new();
        let mut comb_key_writes: HashMap<LValueKey, usize> = HashMap::new();
        let mut comb_in_branch: HashSet<String> = HashSet::new();
        for entry in &work.entries {
            if let AreaEntry::Stmt(s) = entry {
                collect_comb_writes(
                    std::slice::from_ref(s),
                    false,
                    &|sig| !self.is_reg_signal(sig),
                    &mut comb_sig_writes,
                    &mut comb_key_writes,
                    &mut comb_in_branch,
                );
            }
        }

        let mut wire_init_in_comb: HashSet<String> = HashSet::new();
        for entry in &work.entries {
            if let AreaEntry::WireInit(wi) = entry {
                let sname = wi.lhs.signal_name();
                if comb_sig_writes.contains_key(sname) {
                    wire_init_in_comb.insert(sname.to_string());
                }
            }
        }

        // 2. Partition entries in exact source order: untouched wire inits and simple root-level
        //    comb assignments go to `assigns`; everything else stays in `remaining_stmts` in order.
        let mut assigns = Vec::new();
        let mut remaining_stmts = Vec::with_capacity(work.entries.len());
        for entry in work.entries {
            match entry {
                AreaEntry::WireInit(wi) => {
                    if wire_init_in_comb.contains(wi.lhs.signal_name()) {
                        remaining_stmts.push(StmtIr::Assign {
                            lhs: wi.lhs,
                            rhs: wi.rhs,
                            comments: wi.comments,
                            trailing_comment: wi.trailing_comment,
                            span: wi.span,
                        });
                    } else {
                        assigns.push(wi);
                    }
                }
                AreaEntry::Stmt(stmt) => {
                    let is_simple_assign = match &stmt {
                        StmtIr::Assign { lhs, .. } => {
                            let sname = lhs.signal_name();
                            if self.is_reg_signal(sname)
                                || wire_init_in_comb.contains(sname)
                                || comb_in_branch.contains(sname)
                            {
                                false
                            } else {
                                match lvalue_key(lhs) {
                                    LValueKey::Whole(_) => {
                                        comb_sig_writes.get(sname).copied() == Some(1)
                                    }
                                    LValueKey::ConstIndex(_, _) => {
                                        !comb_key_writes
                                            .contains_key(&LValueKey::Whole(sname.to_string()))
                                            && !comb_key_writes.contains_key(
                                                &LValueKey::DynamicIndex(sname.to_string()),
                                            )
                                            && comb_key_writes.get(&lvalue_key(lhs)).copied()
                                                == Some(1)
                                    }
                                    LValueKey::DynamicIndex(_) => false,
                                }
                            }
                        }
                        _ => false,
                    };

                    if is_simple_assign {
                        if let StmtIr::Assign {
                            lhs,
                            rhs,
                            comments: s_comments,
                            trailing_comment: s_trailing,
                            span: s_span,
                        } = stmt
                        {
                            assigns.push(AssignIr {
                                lhs,
                                rhs,
                                comments: s_comments,
                                trailing_comment: s_trailing,
                                span: s_span,
                            });
                        }
                    } else {
                        remaining_stmts.push(stmt);
                    }
                }
            }
        }

        // 3. Project remaining comb statements into CombBlockIr (preserving declaration order).
        let mut comb_blocks = Vec::new();
        let comb_stmts = project_stmts(&remaining_stmts, &|lv| {
            !self.is_reg_signal(lv.signal_name())
        });
        if !comb_stmts.is_empty() {
            let mut written_comb = Vec::new();
            collect_written_signals(&comb_stmts, &mut written_comb);
            for s in written_comb {
                self.mark_comb_reg(&s);
            }
            comb_blocks.push(CombBlockIr {
                stmts: comb_stmts,
                comments: Vec::new(),
                span,
            });
        }

        // 4. Project seq (`reg`) statements into SeqBlockIr(s).
        let mut seq_blocks = work.reg_next_blocks;
        let mut written_regs: Vec<(String, Span)> = Vec::new();
        let mut seen_regs: HashSet<String> = HashSet::new();
        collect_written_regs(
            &remaining_stmts,
            &|s| self.is_reg_signal(s),
            &mut seen_regs,
            &mut written_regs,
        );

        if !written_regs.is_empty() {
            let mut area_domain: Option<String> = None;
            let mut reset_regs: Vec<(String, ExprIr, Option<usize>)> = Vec::new();
            let mut reset_set: HashSet<String> = HashSet::new();
            let mut no_reset_set: HashSet<String> = HashSet::new();
            let mut domain_ok = true;

            for (rname, rspan) in &written_regs {
                let Some((dom, init_opt, arr_len)) = self.reg_info(rname) else {
                    continue;
                };
                match &area_domain {
                    None => area_domain = Some(dom),
                    Some(prev_dom) if prev_dom != &dom => {
                        self.elab.diags.push(
                            Diagnostic::error(
                                "E604",
                                format!(
                                    "area drives registers from multiple clock domains (`{prev_dom}` and `{dom}`)"
                                ),
                                *rspan,
                            )
                            .with_primary_label(format!("reg `{rname}` belongs to domain `{dom}`")),
                        );
                        domain_ok = false;
                    }
                    _ => {}
                }
                if let Some(init_ir) = init_opt {
                    reset_set.insert(rname.clone());
                    reset_regs.push((rname.clone(), init_ir, arr_len));
                } else {
                    no_reset_set.insert(rname.clone());
                }
            }

            if domain_ok {
                if let Some(domain) = area_domain {
                    if !reset_set.is_empty() && !no_reset_set.is_empty() {
                        self.elab.diags.push(
                            Diagnostic::warning(
                                "W601",
                                "area mixes resettable and non-resettable registers; splitting into separate sequential blocks",
                                span,
                            )
                            .with_primary_label("consider separating reset and non-reset registers into distinct `area`s"),
                        );
                    }

                    if !reset_set.is_empty() {
                        let stmts = project_stmts(&remaining_stmts, &|lv| {
                            reset_set.contains(lv.signal_name())
                        });
                        let mut resets = Vec::new();
                        for (rname, init_ir, arr_len) in reset_regs {
                            if let Some(len) = arr_len {
                                for i in 0..len {
                                    resets.push((
                                        LValueIr::Index {
                                            signal: rname.clone(),
                                            idx: Box::new(make_const_index_lit(i, len, span)),
                                        },
                                        init_ir.clone(),
                                    ));
                                }
                            } else {
                                resets.push((LValueIr::Signal(rname), init_ir));
                            }
                        }
                        seq_blocks.push(SeqBlockIr {
                            domain: domain.clone(),
                            has_reset: true,
                            resets,
                            stmts,
                            comments: Vec::new(),
                            span,
                        });
                    }

                    if !no_reset_set.is_empty() {
                        let stmts = project_stmts(&remaining_stmts, &|lv| {
                            no_reset_set.contains(lv.signal_name())
                        });
                        seq_blocks.push(SeqBlockIr {
                            domain,
                            has_reset: false,
                            resets: Vec::new(),
                            stmts,
                            comments: Vec::new(),
                            span,
                        });
                    }
                }
            }
        }

        AreaIr {
            name,
            comments,
            local_signals: work.local_signals,
            assigns,
            comb_blocks,
            seq_blocks,
            span,
        }
    }
}

// =============================================================================
// Standalone Pure Helpers
// =============================================================================

fn make_value_ref(prefix: String, ty: ResolvedType, source: CompositeSource) -> ValueRef {
    match ty {
        ResolvedType::Scalar(s) => {
            let kind = match source {
                CompositeSource::Port(d) => RefKind::Port(d),
                CompositeSource::Signal(rk) => rk,
                CompositeSource::InstPort {
                    inst_idx,
                    child_dir,
                } => RefKind::InstPort {
                    inst_idx,
                    flat_port: prefix.clone(),
                    child_dir,
                },
            };
            ValueRef::Scalar {
                name: prefix,
                ty: s,
                kind,
            }
        }
        ResolvedType::Clock => {
            let inst_port = match source {
                CompositeSource::InstPort {
                    inst_idx,
                    child_dir,
                } => Some((inst_idx, prefix.clone(), child_dir)),
                _ => None,
            };
            ValueRef::ClockOrReset {
                name: prefix,
                ty: FlatPortType::Clock,
                inst_port,
            }
        }
        ResolvedType::Reset(rk_val) => {
            let inst_port = match source {
                CompositeSource::InstPort {
                    inst_idx,
                    child_dir,
                } => Some((inst_idx, prefix.clone(), child_dir)),
                _ => None,
            };
            ValueRef::ClockOrReset {
                name: prefix,
                ty: FlatPortType::Reset(rk_val),
                inst_port,
            }
        }
        ResolvedType::Vec { elem, len } => {
            if let CompositeSource::Signal(rk) = &source {
                if let ResolvedType::Scalar(s) = elem.as_ref() {
                    return ValueRef::NativeArray {
                        name: prefix,
                        elem_ty: s.clone(),
                        len,
                        kind: rk.clone(),
                    };
                }
            }
            ValueRef::Composite {
                prefix,
                ty: ResolvedType::Vec { elem, len },
                source,
            }
        }
        ResolvedType::Bundle(b) => ValueRef::Composite {
            prefix,
            ty: ResolvedType::Bundle(b),
            source,
        },
    }
}

fn collect_connect_leaves(vref: &ValueRef) -> Vec<ConnectLeaf> {
    let mut out = Vec::new();
    match vref {
        ValueRef::Composite { prefix, ty, source } => {
            collect_leaves_rec("", prefix, ty, source, FieldDir::Out, &mut out);
        }
        ValueRef::NativeArray {
            name,
            elem_ty,
            len,
            ..
        } => {
            for i in 0..*len {
                out.push(ConnectLeaf {
                    rel_path: format!("[{i}]"),
                    ty: FlatPortType::Scalar(elem_ty.clone()),
                    dir: FieldDir::Out,
                    has_fixed_dir: false,
                    endpoint: LeafEndpoint::ArrayElem {
                        signal: name.clone(),
                        idx: i,
                        array_len: *len,
                    },
                });
            }
        }
        _ => {}
    }
    out
}

fn collect_leaves_rec(
    rel_path: &str,
    prefix: &str,
    ty: &ResolvedType,
    source: &CompositeSource,
    nominal_dir: FieldDir,
    out: &mut Vec<ConnectLeaf>,
) {
    match ty {
        ResolvedType::Scalar(_) | ResolvedType::Clock | ResolvedType::Reset(_) => {
            let flat_ty = match ty {
                ResolvedType::Scalar(s) => FlatPortType::Scalar(s.clone()),
                ResolvedType::Clock => FlatPortType::Clock,
                ResolvedType::Reset(rk) => FlatPortType::Reset(*rk),
                _ => unreachable!(),
            };
            let (dir, has_fixed_dir, endpoint) = match source {
                CompositeSource::Port(d) => (*d, true, LeafEndpoint::Signal(prefix.to_string())),
                CompositeSource::InstPort {
                    inst_idx,
                    child_dir,
                } => (
                    // Parent-effective direction is flipped relative to child's port direction.
                    child_dir.flip(),
                    true,
                    LeafEndpoint::InstPort {
                        inst_idx: *inst_idx,
                        flat_port: prefix.to_string(),
                    },
                ),
                CompositeSource::Signal(_) => (
                    nominal_dir,
                    false,
                    LeafEndpoint::Signal(prefix.to_string()),
                ),
            };
            out.push(ConnectLeaf {
                rel_path: rel_path.to_string(),
                ty: flat_ty,
                dir,
                has_fixed_dir,
                endpoint,
            });
        }
        ResolvedType::Bundle(bundle) => {
            for bf in &bundle.fields {
                let child_rel = if rel_path.is_empty() {
                    bf.name.clone()
                } else {
                    format!("{rel_path}.{}", bf.name)
                };
                let child_prefix = format!("{prefix}_{}", bf.name);
                let child_nominal = if nominal_dir == FieldDir::In {
                    bf.dir.flip()
                } else {
                    bf.dir
                };
                let child_source = match source {
                    CompositeSource::Port(pd) => {
                        let d = if *pd == FieldDir::In {
                            bf.dir.flip()
                        } else {
                            bf.dir
                        };
                        CompositeSource::Port(d)
                    }
                    CompositeSource::InstPort {
                        inst_idx,
                        child_dir: pd,
                    } => {
                        let d = if *pd == FieldDir::In {
                            bf.dir.flip()
                        } else {
                            bf.dir
                        };
                        CompositeSource::InstPort {
                            inst_idx: *inst_idx,
                            child_dir: d,
                        }
                    }
                    CompositeSource::Signal(rk) => CompositeSource::Signal(rk.clone()),
                };
                collect_leaves_rec(
                    &child_rel,
                    &child_prefix,
                    &bf.ty,
                    &child_source,
                    child_nominal,
                    out,
                );
            }
        }
        ResolvedType::Vec { elem, len } => {
            if let CompositeSource::Signal(_) = source {
                if let ResolvedType::Scalar(s) = elem.as_ref() {
                    for i in 0..*len {
                        out.push(ConnectLeaf {
                            rel_path: format!("{rel_path}[{i}]"),
                            ty: FlatPortType::Scalar(s.clone()),
                            dir: nominal_dir,
                            has_fixed_dir: false,
                            endpoint: LeafEndpoint::ArrayElem {
                                signal: prefix.to_string(),
                                idx: i,
                                array_len: *len,
                            },
                        });
                    }
                    return;
                }
            }
            for i in 0..*len {
                let child_rel = format!("{rel_path}[{i}]");
                let child_prefix = format!("{prefix}_{i}");
                collect_leaves_rec(&child_rel, &child_prefix, elem, source, nominal_dir, out);
            }
        }
    }
}

fn make_const_index_lit(idx: usize, len: usize, span: Span) -> ExprIr {
    let w = if len <= 1 {
        1
    } else {
        ((len - 1) as u128).ilog2() as usize + 1
    };
    ExprIr::new(
        ExprIrKind::Lit {
            value: idx as u128,
            width: w,
            signed: false,
            base: IntBase::Dec,
        },
        ScalarType::UInt(w),
        span,
    )
}

fn rewidth_scalar(ty: &ScalarType, width: usize) -> ScalarType {
    match ty {
        ScalarType::Bits(_) => ScalarType::Bits(width),
        ScalarType::UInt(_) => ScalarType::UInt(width),
        ScalarType::SInt(_) => ScalarType::SInt(width),
        other => other.clone(),
    }
}

fn shrink_arith_by_1(ty: &ScalarType) -> Option<ScalarType> {
    match ty {
        ScalarType::UInt(w) if *w > 1 => Some(ScalarType::UInt(w - 1)),
        ScalarType::SInt(w) if *w > 1 => Some(ScalarType::SInt(w - 1)),
        _ => None,
    }
}

fn expr_uses_any_key(expr: &Expr, map: &HashMap<String, String>) -> bool {
    if map.is_empty() {
        return false;
    }
    let keys: HashSet<String> = map.keys().cloned().collect();
    expr_uses_any(expr, &keys)
}

fn format_verilog_param_expr(
    expr: &Expr,
    subst: &HashMap<String, String>,
    const_env: &ConstEnv,
) -> Option<String> {
    if !is_verilog_param_arith_expr(expr) {
        return None;
    }
    format_verilog_param_expr_prec(expr, subst, const_env, 0)
}

fn format_verilog_param_expr_prec(
    expr: &Expr,
    subst: &HashMap<String, String>,
    const_env: &ConstEnv,
    parent_prec: u8,
) -> Option<String> {
    match &expr.kind {
        ExprKind::Int(v) => Some(v.to_string()),
        ExprKind::Ident(name) => {
            if let Some(sym) = subst.get(name) {
                Some(sym.clone())
            } else if let Some(ConstVal::Int(v)) = const_env.get(name) {
                Some(v.to_string())
            } else {
                None
            }
        }
        ExprKind::Unary {
            op: UnaryOp::Neg,
            expr: inner,
        } => {
            let s = format_verilog_param_expr_prec(inner, subst, const_env, 3)?;
            let out = format!("-{s}");
            if parent_prec > 2 {
                Some(format!("({out})"))
            } else {
                Some(out)
            }
        }
        ExprKind::Binary { op, lhs, rhs } => {
            let (op_str, prec, rhs_prec) = match op {
                BinaryOp::Add => ("+", 1, 1),
                BinaryOp::Sub => ("-", 1, 2),
                BinaryOp::Mul => ("*", 2, 2),
                _ => return None,
            };
            let l = format_verilog_param_expr_prec(lhs, subst, const_env, prec)?;
            let r = format_verilog_param_expr_prec(rhs, subst, const_env, rhs_prec)?;
            let out = format!("{l} {op_str} {r}");
            if prec < parent_prec {
                Some(format!("({out})"))
            } else {
                Some(out)
            }
        }
        _ => None,
    }
}

fn collect_type_width_exprs(
    elab: &Elaborator<'_>,
    ty: &TypeExpr,
    subst: &HashMap<String, String>,
    const_env: &ConstEnv,
    is_signal: bool,
) -> Vec<Option<String>> {
    match ty {
        TypeExpr::Bool => vec![None],
        TypeExpr::Clock | TypeExpr::Reset { .. } => {
            if is_signal {
                Vec::new()
            } else {
                vec![None]
            }
        }
        TypeExpr::Bits(w) | TypeExpr::UInt(w) | TypeExpr::SInt(w) => {
            let expr_str = if expr_uses_any_key(w, subst) {
                format_verilog_param_expr(w, subst, const_env)
            } else {
                None
            };
            vec![expr_str]
        }
        TypeExpr::Vec(elem, len_expr) => {
            let mut scratch = DiagnosticBag::new();
            let len = match eval_const_expr(len_expr, const_env, &mut scratch) {
                Some(ConstVal::Int(v)) if v >= 1 => v as usize,
                _ => return Vec::new(),
            };
            let elem_is_scalar = match elem.as_ref() {
                TypeExpr::Bool
                | TypeExpr::Bits(_)
                | TypeExpr::UInt(_)
                | TypeExpr::SInt(_) => true,
                TypeExpr::Named { name, .. } => elab.enums.contains_key(name),
                _ => false,
            };
            if is_signal && elem_is_scalar {
                collect_type_width_exprs(elab, elem, subst, const_env, true)
            } else {
                let elem_exprs = collect_type_width_exprs(elab, elem, subst, const_env, is_signal);
                let mut out = Vec::with_capacity(elem_exprs.len() * len);
                for _ in 0..len {
                    out.extend(elem_exprs.iter().cloned());
                }
                out
            }
        }
        TypeExpr::Named { name, args } => {
            if elab.enums.contains_key(name) {
                return vec![None];
            }
            let Some(&(bundle_fid, ref bundle_decl)) = elab.program.bundles.get(name) else {
                return vec![None];
            };
            let mut scratch = DiagnosticBag::new();
            let mut b_env = elab
                .file_envs
                .get(&bundle_fid)
                .cloned()
                .unwrap_or_else(ConstEnv::new);
            b_env.push_scope();

            let mut b_subst: HashMap<String, String> = HashMap::new();
            for (idx, bp) in bundle_decl.params.iter().enumerate() {
                if let Some(arg) = args.get(idx) {
                    if let Some(ConstVal::Int(v)) = eval_const_expr(arg, const_env, &mut scratch) {
                        b_env.define(bp.name.clone(), ConstVal::Int(v));
                    }
                    if expr_uses_any_key(arg, subst) {
                        if let Some(s) = format_verilog_param_expr(arg, subst, const_env) {
                            b_subst.insert(bp.name.clone(), s);
                        }
                    }
                } else if let Some(def) = &bp.default {
                    if let Some(ConstVal::Int(v)) = eval_const_expr(def, &b_env, &mut scratch) {
                        b_env.define(bp.name.clone(), ConstVal::Int(v));
                    }
                    if expr_uses_any_key(def, &b_subst) {
                        if let Some(s) = format_verilog_param_expr(def, &b_subst, &b_env) {
                            b_subst.insert(bp.name.clone(), s);
                        }
                    }
                }
            }

            let mut out = Vec::new();
            for f in &bundle_decl.fields {
                out.extend(collect_type_width_exprs(
                    elab, &f.ty, &b_subst, &b_env, is_signal,
                ));
            }
            out
        }
    }
}

fn is_const_expr_ir(expr: &ExprIr) -> bool {
    match &expr.kind {
        ExprIrKind::Lit { .. }
        | ExprIrKind::BoolLit(_)
        | ExprIrKind::EnumLit { .. }
        | ExprIrKind::ParamRef { .. } => true,
        ExprIrKind::Unary { expr: inner, .. }
        | ExprIrKind::Cast { expr: inner, .. }
        | ExprIrKind::Repeat { expr: inner, .. }
        | ExprIrKind::Slice { base: inner, .. } => is_const_expr_ir(inner),
        ExprIrKind::Binary { lhs, rhs, .. }
        | ExprIrKind::AddExt { lhs, rhs }
        | ExprIrKind::SubExt { lhs, rhs } => is_const_expr_ir(lhs) && is_const_expr_ir(rhs),
        ExprIrKind::Concat(items) => items.iter().all(is_const_expr_ir),
        ExprIrKind::Ternary {
            cond,
            then_expr,
            else_expr,
        } => is_const_expr_ir(cond) && is_const_expr_ir(then_expr) && is_const_expr_ir(else_expr),
        ExprIrKind::Signal(_) | ExprIrKind::Index { .. } | ExprIrKind::CdcSync(_) => false,
    }
}

fn format_sized_lit(si: SizedInt) -> String {
    let sign = if si.signed { "s" } else { "" };
    match si.base {
        IntBase::Bin => format!("{}'{sign}b{:b}", si.width, si.value),
        IntBase::Oct => format!("{}'{sign}o{:o}", si.width, si.value),
        IntBase::Dec => format!("{}'{sign}d{}", si.width, si.value),
        IntBase::Hex => format!("{}'{sign}h{:X}", si.width, si.value),
    }
}

fn binop_str(op: BinaryOp) -> &'static str {
    match op {
        BinaryOp::Mul => "*",
        BinaryOp::Add => "+",
        BinaryOp::Sub => "-",
        BinaryOp::Shl => "<<",
        BinaryOp::Shr => ">>",
        BinaryOp::Lt => "<",
        BinaryOp::LtEq => "<=",
        BinaryOp::Gt => ">",
        BinaryOp::GtEq => ">=",
        BinaryOp::Eq => "==",
        BinaryOp::NotEq => "!=",
        BinaryOp::BitAnd => "&",
        BinaryOp::BitXor => "^",
        BinaryOp::BitOr => "|",
        BinaryOp::LogAnd => "&&",
        BinaryOp::LogOr => "||",
    }
}

fn stmt_ir_span(stmt: &StmtIr) -> Span {
    match stmt {
        StmtIr::Assign { span, .. } | StmtIr::If { span, .. } | StmtIr::Match { span, .. } => {
            *span
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum LValueKey {
    Whole(String),
    ConstIndex(String, u128),
    DynamicIndex(String),
}

fn lvalue_key(lv: &LValueIr) -> LValueKey {
    match lv {
        LValueIr::Signal(s) => LValueKey::Whole(s.clone()),
        LValueIr::Index { signal, idx } => match idx.kind {
            ExprIrKind::Lit { value, .. } => LValueKey::ConstIndex(signal.clone(), value),
            _ => LValueKey::DynamicIndex(signal.clone()),
        },
    }
}

fn collect_comb_writes(
    stmts: &[StmtIr],
    in_branch: bool,
    is_comb: &impl Fn(&str) -> bool,
    sig_writes: &mut HashMap<String, usize>,
    key_writes: &mut HashMap<LValueKey, usize>,
    in_branch_set: &mut HashSet<String>,
) {
    for s in stmts {
        match s {
            StmtIr::Assign { lhs, .. } => {
                let sname = lhs.signal_name();
                if is_comb(sname) {
                    *sig_writes.entry(sname.to_string()).or_insert(0) += 1;
                    *key_writes.entry(lvalue_key(lhs)).or_insert(0) += 1;
                    if in_branch {
                        in_branch_set.insert(sname.to_string());
                    }
                }
            }
            StmtIr::If {
                then_body,
                else_body,
                ..
            } => {
                collect_comb_writes(then_body, true, is_comb, sig_writes, key_writes, in_branch_set);
                collect_comb_writes(else_body, true, is_comb, sig_writes, key_writes, in_branch_set);
            }
            StmtIr::Match { arms, .. } => {
                for arm in arms {
                    collect_comb_writes(
                        &arm.body,
                        true,
                        is_comb,
                        sig_writes,
                        key_writes,
                        in_branch_set,
                    );
                }
            }
        }
    }
}

fn project_stmts(stmts: &[StmtIr], keep: &impl Fn(&LValueIr) -> bool) -> Vec<StmtIr> {
    let mut out = Vec::new();
    for s in stmts {
        match s {
            StmtIr::Assign {
                lhs,
                rhs,
                comments,
                trailing_comment,
                span,
            } => {
                if keep(lhs) {
                    out.push(StmtIr::Assign {
                        lhs: lhs.clone(),
                        rhs: rhs.clone(),
                        comments: comments.clone(),
                        trailing_comment: trailing_comment.clone(),
                        span: *span,
                    });
                }
            }
            StmtIr::If {
                cond,
                then_body,
                else_body,
                else_comments,
                comments,
                span,
            } => {
                let t = project_stmts(then_body, keep);
                let e = project_stmts(else_body, keep);
                if !t.is_empty() || !e.is_empty() {
                    out.push(StmtIr::If {
                        cond: cond.clone(),
                        then_body: t,
                        else_body: e,
                        else_comments: else_comments.clone(),
                        comments: comments.clone(),
                        span: *span,
                    });
                }
            }
            StmtIr::Match {
                scrutinee,
                arms,
                comments,
                span,
            } => {
                let proj_arms: Vec<MatchArmIr> = arms
                    .iter()
                    .map(|arm| MatchArmIr {
                        pattern: arm.pattern.clone(),
                        body: project_stmts(&arm.body, keep),
                        comments: arm.comments.clone(),
                        span: arm.span,
                    })
                    .collect();
                if proj_arms.iter().any(|a| !a.body.is_empty()) {
                    out.push(StmtIr::Match {
                        scrutinee: scrutinee.clone(),
                        arms: proj_arms,
                        comments: comments.clone(),
                        span: *span,
                    });
                }
            }
        }
    }
    out
}

fn collect_written_signals(stmts: &[StmtIr], out: &mut Vec<String>) {
    for s in stmts {
        match s {
            StmtIr::Assign { lhs, .. } => out.push(lhs.signal_name().to_string()),
            StmtIr::If {
                then_body,
                else_body,
                ..
            } => {
                collect_written_signals(then_body, out);
                collect_written_signals(else_body, out);
            }
            StmtIr::Match { arms, .. } => {
                for arm in arms {
                    collect_written_signals(&arm.body, out);
                }
            }
        }
    }
}

fn collect_written_regs(
    stmts: &[StmtIr],
    is_reg: &impl Fn(&str) -> bool,
    seen: &mut HashSet<String>,
    out: &mut Vec<(String, Span)>,
) {
    for s in stmts {
        match s {
            StmtIr::Assign { lhs, span, .. } => {
                let name = lhs.signal_name();
                if is_reg(name) && seen.insert(name.to_string()) {
                    out.push((name.to_string(), *span));
                }
            }
            StmtIr::If {
                then_body,
                else_body,
                ..
            } => {
                collect_written_regs(then_body, is_reg, seen, out);
                collect_written_regs(else_body, is_reg, seen, out);
            }
            StmtIr::Match { arms, .. } => {
                for arm in arms {
                    collect_written_regs(&arm.body, is_reg, seen, out);
                }
            }
        }
    }
}

fn note_scalar_enum(ty: &ScalarType, seen: &mut HashSet<String>, order: &mut Vec<String>) {
    if let ScalarType::Enum { name, .. } = ty {
        if seen.insert(name.clone()) {
            order.push(name.clone());
        }
    }
}

fn collect_used_enums(module: &ModuleIr, all_enums: &HashMap<String, EnumIr>) -> Vec<EnumIr> {
    let mut order = Vec::new();
    let mut seen = HashSet::new();

    for p in &module.ports {
        if let FlatPortType::Scalar(s) = &p.ty {
            note_scalar_enum(s, &mut seen, &mut order);
        }
    }
    for sig in &module.signals {
        note_scalar_enum(&sig.ty, &mut seen, &mut order);
        if let SignalKind::Reg {
            init: Some(init_ir),
            ..
        } = &sig.kind
        {
            collect_enums_in_expr(init_ir, &mut seen, &mut order);
        }
    }
    for area in &module.areas {
        for a in &area.assigns {
            collect_enums_in_lvalue(&a.lhs, &mut seen, &mut order);
            collect_enums_in_expr(&a.rhs, &mut seen, &mut order);
        }
        for cb in &area.comb_blocks {
            collect_enums_in_stmts(&cb.stmts, &mut seen, &mut order);
        }
        for sb in &area.seq_blocks {
            for (lv, ex) in &sb.resets {
                collect_enums_in_lvalue(lv, &mut seen, &mut order);
                collect_enums_in_expr(ex, &mut seen, &mut order);
            }
            collect_enums_in_stmts(&sb.stmts, &mut seen, &mut order);
        }
    }

    for inst in &module.instances {
        for conn in &inst.connections {
            if let InstConnRhs::Expr(e) = &conn.rhs {
                collect_enums_in_expr(e, &mut seen, &mut order);
            }
        }
    }

    order
        .into_iter()
        .filter_map(|name| all_enums.get(&name).cloned())
        .collect()
}

fn collect_enums_in_lvalue(lv: &LValueIr, seen: &mut HashSet<String>, order: &mut Vec<String>) {
    if let LValueIr::Index { idx, .. } = lv {
        collect_enums_in_expr(idx, seen, order);
    }
}

fn collect_enums_in_stmts(stmts: &[StmtIr], seen: &mut HashSet<String>, order: &mut Vec<String>) {
    for s in stmts {
        match s {
            StmtIr::Assign { lhs, rhs, .. } => {
                collect_enums_in_lvalue(lhs, seen, order);
                collect_enums_in_expr(rhs, seen, order);
            }
            StmtIr::If {
                cond,
                then_body,
                else_body,
                ..
            } => {
                collect_enums_in_expr(cond, seen, order);
                collect_enums_in_stmts(then_body, seen, order);
                collect_enums_in_stmts(else_body, seen, order);
            }
            StmtIr::Match {
                scrutinee, arms, ..
            } => {
                collect_enums_in_expr(scrutinee, seen, order);
                for arm in arms {
                    if let MatchPatIr::Expr(e) = &arm.pattern {
                        collect_enums_in_expr(e, seen, order);
                    }
                    collect_enums_in_stmts(&arm.body, seen, order);
                }
            }
        }
    }
}

fn collect_enums_in_expr(expr: &ExprIr, seen: &mut HashSet<String>, order: &mut Vec<String>) {
    if let ScalarType::Enum { name, .. } = &expr.ty {
        if seen.insert(name.clone()) {
            order.push(name.clone());
        }
    }
    match &expr.kind {
        ExprIrKind::EnumLit { enum_name, .. } => {
            if seen.insert(enum_name.clone()) {
                order.push(enum_name.clone());
            }
        }
        ExprIrKind::Index { idx, .. } => collect_enums_in_expr(idx, seen, order),
        ExprIrKind::Slice { base, .. } => collect_enums_in_expr(base, seen, order),
        ExprIrKind::Concat(items) => {
            for i in items {
                collect_enums_in_expr(i, seen, order);
            }
        }
        ExprIrKind::Repeat { expr: inner, .. }
        | ExprIrKind::Unary { expr: inner, .. }
        | ExprIrKind::Cast { expr: inner, .. }
        | ExprIrKind::CdcSync(inner) => collect_enums_in_expr(inner, seen, order),
        ExprIrKind::Binary { lhs, rhs, .. }
        | ExprIrKind::AddExt { lhs, rhs }
        | ExprIrKind::SubExt { lhs, rhs } => {
            collect_enums_in_expr(lhs, seen, order);
            collect_enums_in_expr(rhs, seen, order);
        }
        ExprIrKind::Ternary {
            cond,
            then_expr,
            else_expr,
        } => {
            collect_enums_in_expr(cond, seen, order);
            collect_enums_in_expr(then_expr, seen, order);
            collect_enums_in_expr(else_expr, seen, order);
        }
        ExprIrKind::Lit { .. }
        | ExprIrKind::BoolLit(_)
        | ExprIrKind::ParamRef { .. }
        | ExprIrKind::Signal(_) => {}
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use crate::analyze::analyze_design;
    use crate::diag::{DiagnosticBag, Severity};
    use crate::elaborate::elaborate_program;
    use crate::elaborate::types::{FieldDir, FlatPortType, ScalarType};
    use crate::ir::{CastKind, DesignIr, ExprIrKind, InstConnRhs, LValueIr, SignalKind, StmtIr};
    use crate::loader::load_from_str;
    use crate::span::SourceMap;

    fn elab_ok(src: &str, extra: &HashMap<String, String>, top: Option<&str>) -> (DesignIr, DiagnosticBag) {
        let mut sm = SourceMap::new();
        let mut diags = DiagnosticBag::new();
        let prog = load_from_str("top.shdl", src, extra, &mut sm, &mut diags);
        assert!(
            !diags.has_errors(),
            "load/parse errors:\n{}",
            diags.render_all(&sm)
        );
        let design = elaborate_program(&prog, &sm, top, &mut diags);
        assert!(
            !diags.has_errors(),
            "unexpected elaboration errors:\n{}",
            diags.render_all(&sm)
        );
        (design.expect("expected Some(DesignIr)"), diags)
    }

    fn elab_err_codes(src: &str, extra: &HashMap<String, String>) -> Vec<&'static str> {
        let mut sm = SourceMap::new();
        let mut diags = DiagnosticBag::new();
        let prog = load_from_str("top.shdl", src, extra, &mut sm, &mut diags);
        assert!(
            !diags.has_errors(),
            "unexpected load/parse errors:\n{}",
            diags.render_all(&sm)
        );
        let design = elaborate_program(&prog, &sm, None, &mut diags);
        assert!(design.is_none(), "expected elaboration to fail");
        assert!(diags.has_errors(), "expected at least one error");
        diags.errors().map(|d| d.code).collect()
    }

    fn analyze_codes(src: &str) -> Vec<&'static str> {
        let (design, _) = elab_ok(src, &HashMap::new(), None);
        let mut diags = DiagnosticBag::new();
        analyze_design(&design, &mut diags);
        diags.errors().map(|d| d.code).collect()
    }

    const ACC_COUNTER_SRC: &str = r#"
        bundle Handshake<W: usize = 8> {
            valid: out Bool,
            ready: in  Bool,
            data:  out UInt<W>,
        }

        // Accumulating counter with handshake output
        module AccCounter<WIDTH: usize = 8, MAX_VAL: usize = 100>(
            clk:   in Clock,
            rst_n: in Reset(async, low),
            en:    in Bool,
            din:   in UInt<WIDTH>,
            // Output stream
            tx:    master Handshake<WIDTH>,
        ) {
            domain sys(clk, rst_n);

            acc:     UInt<WIDTH> init(0);
            valid_q: Bool init(false);

            // Accumulator control
            area acc_ctrl {
                is_max: Bool = (acc == MAX_VAL);
                if en {
                    if is_max {
                        acc = 0;
                    } else {
                        acc = (acc + din).trunc(WIDTH);
                    }
                }
            }

            // Valid flag control
            area {
                if en {
                    valid_q = true;
                } else if tx.ready {
                    valid_q = false;
                }
            }

            tx.valid = valid_q;
            tx.data  = acc;
        }
    "#;

    #[test]
    fn acc_counter_full_elaboration() {
        let (design, diags) = elab_ok(ACC_COUNTER_SRC, &HashMap::new(), None);
        assert!(diags.items().is_empty());
        assert_eq!(design.top, "AccCounter");
        assert_eq!(design.modules.len(), 1);

        let m = &design.modules[0];
        assert_eq!(m.name, "AccCounter");
        // Parameter preservation (Item 5)
        assert_eq!(m.params.len(), 2);
        assert_eq!(m.params[0].name, "WIDTH");
        assert_eq!(m.params[0].default_val, 8);
        assert_eq!(m.params[1].name, "MAX_VAL");
        assert_eq!(m.params[1].default_val, 100);
        assert_eq!(m.find_port("din").unwrap().width_expr.as_deref(), Some("WIDTH"));
        assert_eq!(m.find_port("tx_data").unwrap().width_expr.as_deref(), Some("WIDTH"));
        assert_eq!(m.find_signal("acc").unwrap().width_expr.as_deref(), Some("WIDTH"));

        // 7 flattened ports
        let port_summary: Vec<(&str, FieldDir)> =
            m.ports.iter().map(|p| (p.name.as_str(), p.dir)).collect();
        assert_eq!(
            port_summary,
            vec![
                ("clk", FieldDir::In),
                ("rst_n", FieldDir::In),
                ("en", FieldDir::In),
                ("din", FieldDir::In),
                ("tx_valid", FieldDir::Out),
                ("tx_ready", FieldDir::In),
                ("tx_data", FieldDir::Out),
            ]
        );
        // Comment attached only to first flattened bundle port
        assert_eq!(m.find_port("tx_valid").unwrap().comments, vec!["Output stream"]);
        assert!(m.find_port("tx_ready").unwrap().comments.is_empty());
        assert!(m.find_port("tx_data").unwrap().comments.is_empty());

        // 3 areas: named `acc_ctrl`, anonymous valid area, top-level assigns
        assert_eq!(m.areas.len(), 3);

        let acc_ctrl = &m.areas[0];
        assert_eq!(acc_ctrl.name.as_deref(), Some("acc_ctrl"));
        assert_eq!(acc_ctrl.local_signals, vec!["acc_ctrl_is_max"]);
        assert_eq!(acc_ctrl.assigns.len(), 1);
        assert_eq!(acc_ctrl.assigns[0].lhs, LValueIr::Signal("acc_ctrl_is_max".to_string()));
        // `acc == MAX_VAL` emits `ExprIrKind::ParamRef { name: "MAX_VAL", value: 100 }`
        assert!(matches!(
            &acc_ctrl.assigns[0].rhs.kind,
            ExprIrKind::Binary { rhs, .. }
                if matches!(&rhs.kind, ExprIrKind::ParamRef { name, value: 100 } if name == "MAX_VAL")
        ));
        assert!(acc_ctrl.comb_blocks.is_empty());
        assert_eq!(acc_ctrl.seq_blocks.len(), 1);
        assert!(acc_ctrl.seq_blocks[0].has_reset);
        assert_eq!(acc_ctrl.seq_blocks[0].resets.len(), 1);
        assert_eq!(acc_ctrl.seq_blocks[0].resets[0].0, LValueIr::Signal("acc".to_string()));

        let anon_area = &m.areas[1];
        assert_eq!(anon_area.name, None);
        assert!(anon_area.assigns.is_empty());
        assert!(anon_area.comb_blocks.is_empty());
        assert_eq!(anon_area.seq_blocks.len(), 1);
        assert!(anon_area.seq_blocks[0].has_reset);
        assert_eq!(anon_area.seq_blocks[0].resets.len(), 1);
        assert_eq!(
            anon_area.seq_blocks[0].resets[0].0,
            LValueIr::Signal("valid_q".to_string())
        );

        let top_assigns = &m.areas[2];
        assert_eq!(top_assigns.name, None);
        assert_eq!(top_assigns.assigns.len(), 2);
        assert_eq!(top_assigns.assigns[0].lhs, LValueIr::Signal("tx_valid".to_string()));
        assert_eq!(top_assigns.assigns[1].lhs, LValueIr::Signal("tx_data".to_string()));
    }

    #[test]
    fn parameter_preservation_and_concrete_overflow_check() {
        let mut extra = HashMap::new();
        extra.insert("acc.shdl".to_string(), ACC_COUNTER_SRC.to_string());

        // Single instantiation keeps single parameterized `AccCounter`
        let single_src = r#"
            import "./acc.shdl";
            module Top(
                clk:   in Clock,
                rst_n: in Reset(async, low),
                en:    in Bool,
                din:   in UInt<8>,
                tx:    master Handshake<8>,
            ) {
                mid: Handshake<8>;
                inst u0 = AccCounter<8, 100>(
                    clk = clk,
                    rst_n = rst_n,
                    en = en,
                    din = din,
                    tx <> mid,
                );
                tx <> mid;
            }
        "#;
        let (single, _) = elab_ok(single_src, &extra, None);
        let names: Vec<&str> = single.modules.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names, vec!["AccCounter", "Top"]);
        assert_eq!(single.top, "Top");
        let top_mod = &single.modules[1];
        assert_eq!(top_mod.instances.len(), 1);
        assert_eq!(top_mod.instances[0].module_name, "AccCounter");
        assert_eq!(
            top_mod.instances[0].param_args,
            vec![("WIDTH".to_string(), 8), ("MAX_VAL".to_string(), 100)]
        );
        // Verify zero redundant wires: tx bound directly to mid_valid/mid_ready/mid_data
        let conns: Vec<(&str, Option<&str>)> = top_mod.instances[0]
            .connections
            .iter()
            .map(|c| (c.port_name.as_str(), c.as_signal()))
            .collect();
        assert!(conns.contains(&("tx_valid", Some("mid_valid"))));
        assert!(conns.contains(&("tx_ready", Some("mid_ready"))));
        assert!(conns.contains(&("tx_data", Some("mid_data"))));

        // Two instantiations with different params emit ONE parameterized `AccCounter`
        let multi_src = r#"
            import "./acc.shdl";
            module Top(
                clk:   in Clock,
                rst_n: in Reset(async, low),
                en:    in Bool,
                din8:  in UInt<8>,
                din16: in UInt<16>,
                tx8:   master Handshake<8>,
                tx16:  master Handshake<16>,
            ) {
                inst u_small = AccCounter<8, 100>(
                    clk = clk,
                    rst_n = rst_n,
                    en = en,
                    din = din8,
                    tx <> tx8,
                );
                inst u_big = AccCounter<16, 255>(
                    clk = clk,
                    rst_n = rst_n,
                    en = en,
                    din = din16,
                    tx <> tx16,
                );
            }
        "#;
        let (multi, _) = elab_ok(multi_src, &extra, None);
        let names: Vec<&str> = multi.modules.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names, vec!["AccCounter", "Top"]);
        let top_multi = &multi.modules[1];
        assert_eq!(top_multi.instances[0].module_name, "AccCounter");
        assert_eq!(
            top_multi.instances[0].param_args,
            vec![("WIDTH".to_string(), 8), ("MAX_VAL".to_string(), 100)]
        );
        assert_eq!(top_multi.instances[1].module_name, "AccCounter");
        assert_eq!(
            top_multi.instances[1].param_args,
            vec![("WIDTH".to_string(), 16), ("MAX_VAL".to_string(), 255)]
        );

        // Strict compile-time overflow check still catches `AccCounter<8, 300>` (E103)!
        let overflow_src = r#"
            import "./acc.shdl";
            module Top(
                clk:   in Clock,
                rst_n: in Reset(async, low),
                en:    in Bool,
                din8:  in UInt<8>,
                tx8:   master Handshake<8>,
            ) {
                inst u_bad = AccCounter<8, 300>(
                    clk = clk,
                    rst_n = rst_n,
                    en = en,
                    din = din8,
                    tx <> tx8,
                );
            }
        "#;
        assert_eq!(elab_err_codes(overflow_src, &extra), vec!["E103"]);
    }

    #[test]
    fn json_for_gen_if_sint_negative_coeffs_and_width_methods() {
        let mut extra = HashMap::new();
        extra.insert(
            "fir.json".to_string(),
            r#"{"enable_sat": true, "coeffs": [3, -12, 7]}"#.to_string(),
        );

        let src = r#"
            import "./fir.json" as cfg;

            const TAPS: usize = cfg.coeffs.len();

            module FirUnit(
                clk:  in Clock,
                rst:  in Reset(sync, high),
                din:  in Vec<SInt<8>, TAPS>,
                dout: out SInt<16>,
                sum_ext: out SInt<18>,
            ) {
                domain sys(clk, rst);

                prods: Vec<SInt<16>, TAPS>;

                for i in 0..TAPS {
                    area tap {
                        coeff: SInt<8> = cfg.coeffs[i];
                        prod: SInt<16> = din[i] * coeff;
                        prods[i] = prod;
                    }
                }

                gen if cfg.enable_sat {
                    s01: SInt<17> = prods[0] + prods[1];
                    s2_ext: SInt<17> = prods[2].resize(17);
                    sum_ext = s01 + s2_ext;
                    dout = sum_ext.trunc(16);
                } else {
                    sum_ext = 0;
                    dout = 0;
                }
            }
        "#;

        let (design, _) = elab_ok(src, &extra, None);
        let m = &design.modules[0];

        // 3 unrolled named areas: tap_0, tap_1, tap_2 + top-level assigns area
        let tap_names: Vec<Option<&str>> = m.areas.iter().map(|a| a.name.as_deref()).collect();
        assert_eq!(
            tap_names,
            vec![Some("tap_0"), Some("tap_1"), Some("tap_2"), None]
        );
        assert_eq!(m.areas[0].comments, vec!["[i = 0]"]);
        assert_eq!(m.areas[1].comments, vec!["[i = 1]"]);
        assert_eq!(m.areas[2].comments, vec!["[i = 2]"]);

        // tap_1 has negative coeff -12 represented as Unary(Neg, Lit(12, 8, signed: true))
        let tap1_coeff = &m.areas[1].assigns[0];
        assert_eq!(tap1_coeff.lhs, LValueIr::Signal("tap_1_coeff".to_string()));
        assert_eq!(tap1_coeff.rhs.ty, ScalarType::SInt(8));
        assert!(matches!(
            &tap1_coeff.rhs.kind,
            ExprIrKind::Unary {
                op: crate::ast::UnaryOp::Neg,
                expr
            } if matches!(expr.kind, ExprIrKind::Lit { value: 12, width: 8, signed: true, .. })
        ));

        // Verify `+` -> AddExt, `.resize(17)` on SInt<16> -> Sext, `.trunc(16)` -> Trunc
        let top_a = &m.areas[3];
        assert!(top_a.assigns.iter().any(|a| {
            a.lhs == LValueIr::Signal("s01".to_string())
                && matches!(a.rhs.kind, ExprIrKind::AddExt { .. })
                && a.rhs.ty == ScalarType::SInt(17)
        }));
        assert!(top_a.assigns.iter().any(|a| {
            a.lhs == LValueIr::Signal("s2_ext".to_string())
                && matches!(
                    a.rhs.kind,
                    ExprIrKind::Cast {
                        kind: CastKind::Sext { from: 16, to: 17 },
                        ..
                    }
                )
        }));
        assert!(top_a.assigns.iter().any(|a| {
            a.lhs == LValueIr::Signal("dout".to_string())
                && matches!(
                    a.rhs.kind,
                    ExprIrKind::Cast {
                        kind: CastKind::Trunc { to: 16 },
                        ..
                    }
                )
        }));
    }

    #[test]
    fn reg_next_next_when_and_mixed_reset_warning_w601() {
        let src = r#"
            module PipeMix(
                clk:   in Clock,
                rst_n: in Reset(async, low),
                en:    in Bool,
                din:   in UInt<8>,
                dout:  out UInt<9>,
            ) {
                domain sys(clk, rst_n);

                // Stage 1 pipeline reg
                d1: UInt<8> next(din);
                // Stage 2 gated reg
                d2: UInt<8> next_when(en, d1) init(0);

                with_rst: UInt<8> init(0);
                no_rst:   UInt<8> asReg();

                area mixed {
                    if en {
                        with_rst = d2;
                        no_rst   = d1;
                    }
                }

                dout = with_rst + no_rst;
            }
        "#;

        let (design, diags) = elab_ok(src, &HashMap::new(), None);

        // Expect W601 warning (not error)
        assert_eq!(diags.items().len(), 1);
        assert_eq!(diags.items()[0].code, "W601");
        assert_eq!(diags.items()[0].severity, Severity::Warning);

        let m = &design.modules[0];

        // Find d1 and d2 seq blocks
        let seq_blocks: Vec<_> = m
            .areas
            .iter()
            .flat_map(|a| a.seq_blocks.iter())
            .collect();
        assert_eq!(seq_blocks.len(), 4);

        // d1: next(din) without reset
        assert!(!seq_blocks[0].has_reset);
        assert!(seq_blocks[0].resets.is_empty());
        assert_eq!(seq_blocks[0].comments, vec!["Stage 1 pipeline reg"]);
        assert!(matches!(seq_blocks[0].stmts[0], StmtIr::Assign { .. }));

        // d2: next_when(en, d1) with reset
        assert!(seq_blocks[1].has_reset);
        assert_eq!(seq_blocks[1].resets.len(), 1);
        assert_eq!(seq_blocks[1].resets[0].0, LValueIr::Signal("d2".to_string()));
        assert!(matches!(seq_blocks[1].stmts[0], StmtIr::If { .. }));

        // mixed area split into 2 SeqBlockIrs: one with reset (`with_rst`), one without (`no_rst`)
        let mixed = m.areas.iter().find(|a| a.name.as_deref() == Some("mixed")).unwrap();
        assert_eq!(mixed.seq_blocks.len(), 2);
        assert!(mixed.seq_blocks[0].has_reset);
        assert_eq!(mixed.seq_blocks[0].resets.len(), 1);
        assert_eq!(
            mixed.seq_blocks[0].resets[0].0,
            LValueIr::Signal("with_rst".to_string())
        );
        assert!(!mixed.seq_blocks[1].has_reset);
        assert!(mixed.seq_blocks[1].resets.is_empty());
    }

    #[test]
    fn enum_localparam_collection_and_match_comb_projection() {
        let src = r#"
            enum FsmState {
                Idle,
                Run = 2,
                Done,
            }

            enum UnusedEnum {
                Zero = 0,
            }

            module Fsm(
                clk:   in Clock,
                rst_n: in Reset(async, low),
                go:    in Bool,
                busy:  out Bool,
            ) {
                domain sys(clk, rst_n);
                state: FsmState init(FsmState::Idle);

                area fsm_ctrl {
                    busy = false;
                    match state {
                        FsmState::Idle => {
                            if go {
                                state = FsmState::Run;
                            }
                        }
                        FsmState::Run => {
                            busy = true;
                            state = FsmState::Done;
                        }
                        _ => {
                            state = FsmState::Idle;
                        }
                    }
                }
            }
        "#;

        let (design, _) = elab_ok(src, &HashMap::new(), None);
        let m = &design.modules[0];

        // Only referenced enum `FsmState` is collected, with auto-width 2 (max_val = 3 -> 2 bits)
        assert_eq!(m.enums.len(), 1);
        assert_eq!(m.enums[0].name, "FsmState");
        assert_eq!(m.enums[0].width, 2);
        assert_eq!(
            m.enums[0].variants,
            vec![
                ("Idle".to_string(), 0),
                ("Run".to_string(), 2),
                ("Done".to_string(), 3),
            ]
        );

        // `busy` is written in a CombBlockIr, so port `busy` gets `is_comb_reg = true`
        assert!(m.find_port("busy").unwrap().is_comb_reg);
        assert_eq!(m.areas[0].comb_blocks.len(), 1);
        assert_eq!(m.areas[0].seq_blocks.len(), 1);
    }

    #[test]
    fn post_inst_port_access_direct_binding_and_dynamic_flat_vec_select_and_cdc_sync() {
        let src = r#"
            module Child(
                a: in  UInt<8>,
                b: out UInt<8>,
            ) {
                b = a;
            }

            module Top(
                clk_a: in Clock,
                clk_b: in Clock,
                sel:   in UInt<2>,
                vals:  in Vec<UInt<8>, 3>,
                dout:  out UInt<8>,
            ) {
                domain dom_a(clk_a);
                domain dom_b(clk_b);

                inst u_c = Child();

                on dom_a {
                    r_a: UInt<8> asReg();
                    area {
                        r_a = vals[sel];
                    }
                }

                on dom_b {
                    r_b: UInt<8> asReg();
                    area {
                        r_b = cdc_sync(r_a);
                    }
                }

                u_c.a = r_b;
                dout  = u_c.b;
            }
        "#;

        let (design, _) = elab_ok(src, &HashMap::new(), None);
        assert_eq!(design.modules.len(), 2);
        let top = &design.modules[1];
        assert_eq!(top.find_port("vals_0").unwrap().ty, FlatPortType::Scalar(ScalarType::UInt(8)));
        assert_eq!(top.find_port("vals_2").unwrap().ty, FlatPortType::Scalar(ScalarType::UInt(8)));
        // Item 3: post-inst `u_c.a = r_b;` binds directly to `.a(r_b)` with ZERO intermediate `u_c_a` wire!
        assert!(top.find_signal("u_c_a").is_none());
        assert!(top.find_signal("u_c_b").is_some());
        assert_eq!(top.instances[0].connections.len(), 2);
        assert_eq!(top.instances[0].connections[0].as_signal(), Some("r_b"));
        assert_eq!(top.instances[0].connections[1].as_signal(), Some("u_c_b"));
    }

    #[test]
    fn error_e101_type_mismatches() {
        let codes = elab_err_codes(
            r#"
            module Bad(a: in UInt<8>, b: in SInt<8>, c: in Bits<8>, y: out UInt<9>) {
                x: Bits<8> = c + c;
                y = a + b;
            }
            "#,
            &HashMap::new(),
        );
        assert!(codes.iter().filter(|&&c| c == "E101").count() >= 2, "got {codes:?}");
    }

    #[test]
    fn error_e102_width_mismatch_and_zero_width() {
        let codes = elab_err_codes(
            r#"
            module Bad(a: in UInt<8>, b: in UInt<16>, y: out UInt<8>) {
                z: Bits<0>;
                y = a + b;
            }
            "#,
            &HashMap::new(),
        );
        assert!(codes.iter().filter(|&&c| c == "E102").count() >= 2, "got {codes:?}");
    }

    #[test]
    fn error_e103_literal_overflows() {
        let codes = elab_err_codes(
            r#"
            module Bad(clk: in Clock, rst: in Reset(async, low)) {
                domain sys(clk, rst);
                x: UInt<4> init(16);
                s: SInt<4> init(8);
            }
            "#,
            &HashMap::new(),
        );
        assert_eq!(codes, vec!["E103", "E103"]);
    }

    #[test]
    fn error_e104_ambiguous_unsized_literal() {
        let codes = elab_err_codes(
            r#"
            module Bad(a: in Bits<4>, y: out Bits<8>) {
                y = {0, a};
            }
            "#,
            &HashMap::new(),
        );
        assert_eq!(codes, vec!["E104"]);
    }

    #[test]
    fn error_e105_slice_out_of_bounds() {
        let codes = elab_err_codes(
            r#"
            module Bad(a: in UInt<8>, y: out Bits<9>) {
                y = a[8:0];
            }
            "#,
            &HashMap::new(),
        );
        assert_eq!(codes, vec!["E105"]);
    }

    #[test]
    fn error_e106_removed_methods_zext_sext_add_ext_sub_ext() {
        let codes = elab_err_codes(
            r#"
            module Bad(a: in UInt<8>, b: in SInt<8>, y1: out UInt<16>, y2: out SInt<16>, y3: out UInt<9>, y4: out UInt<9>) {
                y1 = a.zext(16);
                y2 = b.sext(16);
                y3 = a.add_ext(a);
                y4 = a.sub_ext(a);
            }
            "#,
            &HashMap::new(),
        );
        assert_eq!(codes, vec!["E106", "E106", "E106", "E106"]);
    }

    #[test]
    fn error_e602_multi_domain_reg_outside_on_and_e603_init_without_reset() {
        let codes_e602 = elab_err_codes(
            r#"
            module Bad(clk_a: in Clock, clk_b: in Clock) {
                domain a(clk_a);
                domain b(clk_b);
                x: Bool asReg();
            }
            "#,
            &HashMap::new(),
        );
        assert_eq!(codes_e602, vec!["E602"]);

        let codes_e603 = elab_err_codes(
            r#"
            module Bad(clk: in Clock) {
                domain free_run(clk);
                x: UInt<8> init(0);
            }
            "#,
            &HashMap::new(),
        );
        assert_eq!(codes_e603, vec!["E603"]);
    }

    #[test]
    fn error_e100_recursive_module_and_bundle_cycles() {
        let mod_cycle = elab_err_codes(
            r#"
            module A() {
                inst u = B();
            }
            module B() {
                inst u = A();
            }
            "#,
            &HashMap::new(),
        );
        assert!(mod_cycle.contains(&"E100"), "got {mod_cycle:?}");

        let bundle_cycle = elab_err_codes(
            r#"
            bundle LoopA {
                b: master LoopB,
            }
            bundle LoopB {
                a: master LoopA,
            }
            module Top(p: master LoopA) {}
            "#,
            &HashMap::new(),
        );
        assert!(bundle_cycle.contains(&"E100"), "got {bundle_cycle:?}");
    }

    #[test]
    fn native_2d_array_reset_expansion_and_casts_and_inclusive_for() {
        let src = r#"
            module MemAndCasts(
                clk:   in Clock,
                rst_n: in Reset(async, low),
                we:    in Bool,
                waddr: in UInt<2>,
                wdata: in UInt<8>,
                raddr: in UInt<2>,
                rdata: out UInt<8>,
                s_out: out SInt<8>,
                b_out: out Bits<8>,
                flag:  out Bool,
            ) {
                domain sys(clk, rst_n);
                mem: Vec<UInt<8>, 4> init(0);

                area mem_wr {
                    if we {
                        mem[waddr] = wdata;
                    }
                }

                for i in 0..=1 {
                    area {
                        k: UInt<8> = i;
                    }
                }

                rdata = mem[raddr];
                s_out = rdata.as_sint();
                b_out = s_out.as_bits();
                flag  = b_out[0:0].as_bool();
            }
        "#;

        let (design, _) = elab_ok(src, &HashMap::new(), None);
        let m = &design.modules[0];

        // 1D scalar Vec reg expands into 4 indexed resets in SeqBlockIr
        let mem_wr = m.areas.iter().find(|a| a.name.as_deref() == Some("mem_wr")).unwrap();
        assert_eq!(mem_wr.seq_blocks[0].resets.len(), 4);
        assert!(matches!(
            &mem_wr.seq_blocks[0].resets[3].0,
            LValueIr::Index { signal, .. } if signal == "mem"
        ));

        // Inclusive for 0..=1 unrolled 2 anonymous areas with `[i = 0]` / `[i = 1]` and unique signals `k_0` / `k_1`
        let anon_for_comments: Vec<&[String]> = m
            .areas
            .iter()
            .filter(|a| a.name.is_none() && !a.comments.is_empty())
            .map(|a| a.comments.as_slice())
            .collect();
        assert_eq!(
            anon_for_comments,
            vec![&["[i = 0]".to_string()][..], &["[i = 1]".to_string()][..]]
        );
        assert!(m.find_signal("k_0").is_some());
        assert!(m.find_signal("k_1").is_some());

        // SignedWrap and UnsignedWrap emitted when crossing signedness
        let top_assigns = m.areas.last().unwrap();
        assert!(top_assigns.assigns.iter().any(|a| {
            a.lhs == LValueIr::Signal("s_out".to_string())
                && matches!(
                    a.rhs.kind,
                    ExprIrKind::Cast {
                        kind: CastKind::SignedWrap,
                        ..
                    }
                )
        }));
        assert!(top_assigns.assigns.iter().any(|a| {
            a.lhs == LValueIr::Signal("b_out".to_string())
                && matches!(
                    a.rhs.kind,
                    ExprIrKind::Cast {
                        kind: CastKind::UnsignedWrap,
                        ..
                    }
                )
        }));
    }

    #[test]
    fn errors_enum_bundle_direction_shift_and_mixed_domain() {
        // E103 negative enum & overflow + E108 duplicate variant
        let enum_errs = elab_err_codes(
            r#"
            enum BadEnum : UInt<2> {
                A = -1,
                B = 4,
                B = 1,
            }
            module Top() {}
            "#,
            &HashMap::new(),
        );
        assert!(enum_errs.contains(&"E103"), "got {enum_errs:?}");
        assert!(enum_errs.contains(&"E108"), "got {enum_errs:?}");

        // E107 conflicting bundle directions (master <> master)
        let conn_errs = elab_err_codes(
            r#"
            bundle Hs { valid: out Bool, ready: in Bool }
            module Top(a: master Hs, b: master Hs) {
                a <> b;
            }
            "#,
            &HashMap::new(),
        );
        assert_eq!(conn_errs, vec!["E107"]);

        // E601 invalid port direction & write to input port
        let dir_errs = elab_err_codes(
            r#"
            bundle Hs { valid: out Bool }
            module Top(a: in Bool, b: out Hs) {
                a = true;
            }
            "#,
            &HashMap::new(),
        );
        assert!(dir_errs.iter().filter(|&&c| c == "E601").count() >= 2, "got {dir_errs:?}");

        // E102 shift >= width, E106 as_bool on width > 1, E103 signed literal overflow
        let op_errs = elab_err_codes(
            r#"
            module Top(a: in UInt<8>, y: out UInt<8>, f: out Bool, s: out SInt<8>) {
                y = a << 8;
                f = a.as_bool();
                s = 8'sd128;
            }
            "#,
            &HashMap::new(),
        );
        assert_eq!(op_errs, vec!["E102", "E106", "E103"]);

        // E604 writing dom_a reg inside `on dom_b`
        let dom_errs = elab_err_codes(
            r#"
            module Top(clk_a: in Clock, clk_b: in Clock) {
                domain a(clk_a);
                domain b(clk_b);
                on a { ra: Bool asReg(); }
                on b {
                    area {
                        ra = true;
                    }
                }
            }
            "#,
            &HashMap::new(),
        );
        assert_eq!(dom_errs, vec!["E604"]);
    }

    #[test]
    fn fix1_parameterized_recursive_specialization_uses_monotonic_ids() {
        let src = r#"
            module Chain<N: usize = 2>(
                din:  in  UInt<8>,
                dout: out UInt<8>,
            ) {
                gen if N > 1 {
                    inst u_next = Chain<N - 1>(
                        din  = din,
                        dout = dout,
                    );
                } else {
                    dout = din;
                }
            }
        "#;

        let (design, diags) = elab_ok(src, &HashMap::new(), None);
        assert!(diags.items().is_empty());
        assert_eq!(design.top, "Chain_N_2");
        let names: Vec<&str> = design.modules.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names, vec!["Chain_N_1", "Chain_N_2"]);
        assert!(design.modules[0].params.is_empty());
        assert!(design.modules[1].params.is_empty());
        assert_eq!(design.modules[1].instances.len(), 1);
        assert_eq!(design.modules[1].instances[0].module_name, "Chain_N_1");
        assert!(design.modules[1].instances[0].param_args.is_empty());
    }

    #[test]
    fn fix2_unsigned_sized_literal_uint_typing_for_mixed_width_mul_and_e102() {
        let ok_src = r#"
            module MulTest(
                din:  in  UInt<8>,
                prod: out UInt<12>,
            ) {
                prod = din * 4'd3;
            }
        "#;
        let (design, diags) = elab_ok(ok_src, &HashMap::new(), None);
        assert!(diags.items().is_empty());
        let assign = &design.modules[0].areas[0].assigns[0];
        assert_eq!(assign.rhs.ty, ScalarType::UInt(12));

        let err_codes = elab_err_codes(
            r#"
            module WidthMismatch() {
                y: UInt<16> = 8'd5;
            }
            "#,
            &HashMap::new(),
        );
        assert_eq!(err_codes, vec!["E102"]);
    }

    #[test]
    fn fix3_top_level_statement_isolation_across_domains_and_assigns() {
        let dom_src = r#"
            module DualDom(
                clk_a: in Clock,
                rst_a: in Reset(async, low),
                clk_b: in Clock,
                a:     in Bool,
                b:     in Bool,
            ) {
                domain dom_a(clk_a, rst_a);
                domain dom_b(clk_b);

                on dom_a {
                    ra_rst: Bool init(false);
                    ra_raw: Bool asReg();
                    ra_rst = a;
                    ra_raw = a;
                }
                on dom_b {
                    rb: Bool asReg();
                    rb = b;
                }
            }
        "#;
        let (design, diags) = elab_ok(dom_src, &HashMap::new(), None);
        // Zero errors (no false E604) and zero warnings (no spurious W601)
        assert!(diags.items().is_empty(), "unexpected diags: {:?}", diags.items());
        let seqs: Vec<_> = design.modules[0]
            .areas
            .iter()
            .flat_map(|a| a.seq_blocks.iter())
            .collect();
        assert_eq!(seqs.len(), 3);
        assert_eq!(seqs[0].domain, "dom_a");
        assert!(seqs[0].has_reset);
        assert_eq!(seqs[1].domain, "dom_a");
        assert!(!seqs[1].has_reset);
        assert_eq!(seqs[2].domain, "dom_b");
        assert!(!seqs[2].has_reset);

        // Independent top-level assigns stay as separate AssignIrs (not merged into CombBlockIr)
        let multi_assign_src = r#"
            module MultiAssign(a: in UInt<8>, b: in UInt<8>, y: out UInt<8>) {
                x: UInt<8> = a;
                x = b;
                y = a;
                y = b;
            }
        "#;
        let (design2, _) = elab_ok(multi_assign_src, &HashMap::new(), None);
        let m2 = &design2.modules[0];
        let all_comb: Vec<_> = m2.areas.iter().flat_map(|a| a.comb_blocks.iter()).collect();
        assert!(all_comb.is_empty(), "top-level assigns must not merge into CombBlockIr");
        let all_assigns: Vec<&str> = m2
            .areas
            .iter()
            .flat_map(|a| a.assigns.iter())
            .map(|a| a.lhs.signal_name())
            .collect();
        assert_eq!(all_assigns, vec!["x", "x", "y", "y"]);
        assert_eq!(analyze_codes(multi_assign_src), vec!["E201", "E201"]);
    }

    #[test]
    fn fix4_duplicate_inline_inst_bindings_and_connect_out_to_reg() {
        // Duplicate complex inline `=` binding emits E201
        let dup_complex = elab_err_codes(
            r#"
            module Sub(din: in UInt<9>, dout: out UInt<9>) {
                dout = din;
            }
            module Top(a: in UInt<8>, b: in UInt<8>) {
                arr: Vec<UInt<9>, 2>;
                inst u = Sub(
                    din  = a + b,
                    din  = a + 1,
                    dout = arr[0],
                    dout = arr[1],
                );
            }
            "#,
            &HashMap::new(),
        );
        assert_eq!(dup_complex, vec!["E201", "E201"]);

        // Duplicate inline `<>` binding and post-inst write to inline-bound bundle port emit E201
        let dup_connect = elab_err_codes(
            r#"
            bundle Hs { valid: out Bool, ready: in Bool }
            module Sub(tx: master Hs) {
                tx.valid = tx.ready;
            }
            module Top(r: in Bool) {
                b1: Hs;
                b2: Hs;
                inst u1 = Sub(tx <> b1, tx <> b2);
                inst u2 = Sub(tx <> b1);
                u2.tx.ready = r;
            }
            "#,
            &HashMap::new(),
        );
        assert!(
            dup_connect.iter().filter(|&&c| c == "E201").count() >= 3,
            "expected E201 for duplicate inline <> fields and post-inst write, got {dup_connect:?}"
        );

        // `<>` binding submodule Out port to a `reg` emits E601
        let out_to_reg = elab_err_codes(
            r#"
            bundle Hs { valid: out Bool, ready: in Bool }
            module Sub(tx: master Hs) {
                tx.valid = tx.ready;
            }
            module Top(clk: in Clock) {
                domain sys(clk);
                r_bus: Hs asReg();
                inst u = Sub(tx <> r_bus);
            }
            "#,
            &HashMap::new(),
        );
        assert_eq!(out_to_reg, vec!["E601"]);
    }

    #[test]
    fn fix5_unknown_port_diagnostic_uses_raw_module_name() {
        let src = r#"
            bundle Hs { valid: out Bool, ready: in Bool }
            module MySub(a: in Bool) {}
            module Top(x: in Bool) {
                b: Hs;
                inst u1 = MySub(no_such = x);
                inst u2 = MySub(no_such_bus <> b);
            }
        "#;
        let mut sm = SourceMap::new();
        let mut diags = DiagnosticBag::new();
        let prog = load_from_str("top.shdl", src, &HashMap::new(), &mut sm, &mut diags);
        assert!(!diags.has_errors());
        let res = elaborate_program(&prog, &sm, None, &mut diags);
        assert!(res.is_none());
        let rendered = diags.render_all(&sm);
        assert!(rendered.contains("submodule `MySub` has no port `no_such`"), "got:\n{rendered}");
        assert!(
            rendered.contains("submodule `MySub` has no port `no_such_bus`"),
            "got:\n{rendered}"
        );
        assert!(!rendered.contains("__spec_"), "leaked internal temp name:\n{rendered}");
    }

    #[test]
    fn cq1_for_loop_signal_suffixes_top_anon_and_named_area() {
        let src = r#"
            module ForSuffixes(clk: in Clock, din: in UInt<8>, dout: out UInt<8>) {
                domain sys(clk);

                for i in 0..2 {
                    w: UInt<9> = din + i;
                }

                for i in 0..=1 {
                    area {
                        k: UInt<9> = din + i;
                    }
                }

                area foo {
                    for i in 0..2 {
                        t: UInt<9> = din + i;
                    }
                }

                dout = din;
            }
        "#;

        let (design, diags) = elab_ok(src, &HashMap::new(), None);
        assert!(diags.items().is_empty());
        let sig_names: Vec<&str> = design.modules[0]
            .signals
            .iter()
            .map(|s| s.name.as_str())
            .collect();
        assert_eq!(
            sig_names,
            vec!["w_0", "w_1", "k_0", "k_1", "foo_t_0", "foo_t_1"]
        );
    }

    #[test]
    fn cq2_connect_reg_sink_validates_clock_domain() {
        // Connecting to a reg bundle outside `on` in multi-domain module -> E602
        let e602 = elab_err_codes(
            r#"
            bundle DataBus { d: out UInt<8> }
            module Top(clk_a: in Clock, clk_b: in Clock, src_bus: slave DataBus) {
                domain a(clk_a);
                domain b(clk_b);
                on a { dst: DataBus asReg(); }
                dst <> src_bus;
            }
            "#,
            &HashMap::new(),
        );
        assert_eq!(e602, vec!["E602"]);

        // Connecting to dom_a reg bundle inside `on b` -> E604
        let e604 = elab_err_codes(
            r#"
            bundle DataBus { d: out UInt<8> }
            module Top(clk_a: in Clock, clk_b: in Clock, src_bus: slave DataBus) {
                domain a(clk_a);
                domain b(clk_b);
                on a { dst: DataBus asReg(); }
                on b {
                    area {
                        dst <> src_bus;
                    }
                }
            }
            "#,
            &HashMap::new(),
        );
        assert_eq!(e604, vec!["E604"]);
    }

    #[test]
    fn cq3_non_terminating_specialization_hits_depth_guard_e100() {
        let codes = elab_err_codes(
            r#"
            module Inf<N: usize = 0>() {
                inst u = Inf<N + 1>();
            }
            "#,
            &HashMap::new(),
        );
        assert!(codes.contains(&"E100"), "got {codes:?}");
    }

    #[test]
    fn cq4_area_work_preserves_wire_init_and_stmt_dataflow_order() {
        let src = r#"
            module OrderCheck(en1: in Bool, en2: in Bool, dout: out UInt<8>) {
                area chain {
                    y: UInt<8> = 0;
                    if en1 {
                        y = 1;
                    }
                    z: UInt<8> = y;
                    if en2 {
                        z = 2;
                    }
                    dout = z;
                }
            }
        "#;

        let (design, _) = elab_ok(src, &HashMap::new(), None);
        let chain = &design.modules[0].areas[0];
        assert_eq!(chain.comb_blocks.len(), 1);
        let stmts = &chain.comb_blocks[0].stmts;
        assert_eq!(stmts.len(), 4);
        assert!(matches!(&stmts[0], StmtIr::Assign { lhs: LValueIr::Signal(s), .. } if s == "chain_y"));
        assert!(matches!(&stmts[1], StmtIr::If { .. }));
        assert!(matches!(&stmts[2], StmtIr::Assign { lhs: LValueIr::Signal(s), .. } if s == "chain_z"));
        assert!(matches!(&stmts[3], StmtIr::If { .. }));
    }

    #[test]
    fn cq5_inline_inst_peer_port_duplicate_binding_emits_e201() {
        let scalar_peer = elab_err_codes(
            r#"
            module SubA(din: in UInt<8>) {}
            module SubB(dout: out UInt<8>) { dout = 0; }
            module Top(a: in UInt<8>) {
                inst u1 = SubA(din = a);
                inst u2 = SubB(dout = u1.din);
            }
            "#,
            &HashMap::new(),
        );
        assert_eq!(scalar_peer, vec!["E201"]);

        let bundle_peer = elab_err_codes(
            r#"
            bundle Hs { valid: out Bool, ready: in Bool }
            module Src(tx: master Hs) { tx.valid = tx.ready; }
            module Dst(rx: slave Hs) { rx.ready = rx.valid; }
            module Top() {
                w: Hs;
                inst u_dst = Dst(rx <> w);
                inst u_src = Src(tx <> u_dst.rx);
            }
            "#,
            &HashMap::new(),
        );
        assert!(bundle_peer.contains(&"E201"), "got {bundle_peer:?}");
    }

    #[test]
    fn cq6_and_minor8_clock_reset_in_bundle_connect_and_sized_shift_index() {
        // Unconditional direct bundle <> with Clock/Reset succeeds
        let ok_src = r#"
            bundle SysIf {
                clk:   in Clock,
                rst_n: in Reset(async, low),
                data:  out UInt<8>,
            }
            module Leaf(bus: master SysIf, sel: in UInt<2>, arr: in Vec<UInt<8>, 4>) {
                domain sys(bus_clk, bus_rst_n);
                shifted: UInt<8> = arr[2'd1] << 3'd2;
                bus.data = shifted;
            }
            module Top(bus: master SysIf, sel: in UInt<2>, arr: in Vec<UInt<8>, 4>) {
                inst u = Leaf(bus <> bus, sel = sel, arr = arr);
            }
        "#;
        let (design, diags) = elab_ok(ok_src, &HashMap::new(), None);
        assert!(diags.items().is_empty());
        let conns: Vec<(&str, Option<&str>)> = design.modules[1].instances[0]
            .connections
            .iter()
            .map(|c| (c.port_name.as_str(), c.as_signal()))
            .collect();
        assert!(conns.contains(&("bus_clk", Some("bus_clk"))));
        assert!(conns.contains(&("bus_rst_n", Some("bus_rst_n"))));

        // Mismatched ResetKind in bundle <> emits E107
        let mismatch = elab_err_codes(
            r#"
            bundle SysA { clk: in Clock, rst: in Reset(async, low) }
            bundle SysB { clk: in Clock, rst: in Reset(sync, high) }
            module Leaf(bus: master SysA) {}
            module Top(bus: master SysB) {
                inst u = Leaf(bus <> bus);
            }
            "#,
            &HashMap::new(),
        );
        assert_eq!(mismatch, vec!["E107"]);

        // Conditional bundle <> containing Clock/Reset emits E101 instead of silent drop
        let cond_clk = elab_err_codes(
            r#"
            bundle SysIf { clk: in Clock, data: out UInt<8> }
            module Leaf(bus: master SysIf) { bus.data = 0; }
            module Top(en: in Bool, bus: master SysIf) {
                inst u = Leaf();
                area {
                    if en {
                        u.bus <> bus;
                    }
                }
            }
            "#,
            &HashMap::new(),
        );
        assert!(cond_clk.contains(&"E101"), "got {cond_clk:?}");
    }

    // =========================================================================
    // Stage 2 Feature Tests (Items 2, 3, 4, 5, 6, 8, 9, 10, 11, 12, 13)
    // =========================================================================

    #[test]
    fn stage2_add_sub_width_extension_and_resize_trunc_round_sat() {
        let src = r#"
            module ArithMethods(
                a: in UInt<8>,
                b: in UInt<8>,
                sa: in SInt<8>,
                sb: in SInt<8>,
                add_u: out UInt<9>,
                sub_s: out SInt<9>,
                zext_u: out UInt<12>,
                sext_s: out SInt<12>,
                res_low: out UInt<4>,
                trunc_u: out UInt<4>,
                rnd_u: out UInt<6>,
                sat_s: out SInt<6>,
            ) {
                add_u = a + b;
                sub_s = sa - sb;
                zext_u = a.resize(12);
                sext_s = sa.resize(12);
                res_low = a.resize(4);
                trunc_u = a.trunc(4);
                rnd_u = a.round(6);
                sat_s = sa.sat(6);
            }
        "#;
        let (design, diags) = elab_ok(src, &HashMap::new(), None);
        assert!(diags.items().is_empty());
        let assigns = &design.modules[0].areas[0].assigns;
        assert!(matches!(assigns[0].rhs.kind, ExprIrKind::AddExt { .. }));
        assert_eq!(assigns[0].rhs.ty, ScalarType::UInt(9));
        assert!(matches!(assigns[1].rhs.kind, ExprIrKind::SubExt { .. }));
        assert_eq!(assigns[1].rhs.ty, ScalarType::SInt(9));
        assert!(matches!(
            assigns[2].rhs.kind,
            ExprIrKind::Cast { kind: CastKind::Zext { from: 8, to: 12 }, .. }
        ));
        assert!(matches!(
            assigns[3].rhs.kind,
            ExprIrKind::Cast { kind: CastKind::Sext { from: 8, to: 12 }, .. }
        ));
        assert!(matches!(
            assigns[4].rhs.kind,
            ExprIrKind::Cast { kind: CastKind::ResizeLow { from: 8, to: 4 }, .. }
        ));
        assert!(matches!(
            assigns[5].rhs.kind,
            ExprIrKind::Cast { kind: CastKind::Trunc { to: 4 }, .. }
        ));
        assert!(matches!(
            assigns[6].rhs.kind,
            ExprIrKind::Cast { kind: CastKind::Round { from: 8, to: 6 }, .. }
        ));
        assert!(matches!(
            assigns[7].rhs.kind,
            ExprIrKind::Cast { kind: CastKind::Sat { from: 8, to: 6 }, .. }
        ));

        // Assigning `a + b` (UInt<9>) directly to UInt<8> must fail with E102
        let overflow_w = elab_err_codes(
            r#"
            module BadAdd(a: in UInt<8>, b: in UInt<8>, y: out UInt<8>) {
                y = a + b;
            }
            "#,
            &HashMap::new(),
        );
        assert_eq!(overflow_w, vec!["E102"]);
    }

    #[test]
    fn stage2_type_inferred_wires_and_as_reg_and_area_exports() {
        let src = r#"
            module InferAndArea(
                clk: in Clock,
                a: in UInt<8>,
                b: in UInt<8>,
                dout: out UInt<9>,
                fwd_out: out UInt<9>,
            ) {
                domain sys(clk);

                // Forward reference to explicit signal inside named area
                fwd_out = stage_b.sum_b;

                // Top-level inferred wire and inferred reg
                top_sum = a + b; // inferred wire comment
                pipe_q = top_sum.asReg(); // inferred reg comment

                area stage_a {
                    local_sum = pipe_q + 1;
                }

                area stage_b {
                    sum_b: UInt<9> = stage_a.local_sum.trunc(9);
                }

                dout = stage_a.local_sum.trunc(9);
            }
        "#;
        let (design, diags) = elab_ok(src, &HashMap::new(), None);
        assert!(diags.items().is_empty());
        let m = &design.modules[0];

        let top_sum = m.find_signal("top_sum").unwrap();
        assert_eq!(top_sum.ty, ScalarType::UInt(9));
        assert!(matches!(top_sum.kind, SignalKind::Wire));
        assert_eq!(top_sum.trailing_comment.as_deref(), Some("inferred wire comment"));

        let pipe_q = m.find_signal("pipe_q").unwrap();
        assert_eq!(pipe_q.ty, ScalarType::UInt(9));
        assert!(matches!(pipe_q.kind, SignalKind::Reg { ref domain, init: None } if domain == "sys"));
        assert_eq!(pipe_q.trailing_comment.as_deref(), Some("inferred reg comment"));

        let local_sum = m.find_signal("stage_a_local_sum").unwrap();
        assert_eq!(local_sum.ty, ScalarType::UInt(10));
        assert_eq!(local_sum.area.as_deref(), Some("stage_a"));

        // Must pass static analysis cleanly (zero undriven / multi-driver errors)
        assert!(analyze_codes(src).is_empty());

        // Ambiguous unsized literal in inferred wire emits E104
        assert_eq!(
            elab_err_codes("module M() { x = 0; }", &HashMap::new()),
            vec!["E104"]
        );
    }

    #[test]
    fn stage2_direct_inst_expr_binding_and_comments_and_analysis() {
        let src = r#"
            module Pass(
                din: in UInt<9>,
                dout: out UInt<9>,
            ) {
                dout = din;
            }

            module Top(
                a: in UInt<8>, // input a
                b: in UInt<8>,
                y1: out UInt<9>,
                y2: out UInt<9>,
            ) {
                inst u1 = Pass(
                    // inline expr binding
                    din = a + b, // sum input
                    dout = y1,
                    // trailing body note
                ); // inst comment

                inst u2 = Pass(dout = y2);
                u2.din = a + 1; // post-inst expr binding
            }
        "#;
        let (design, diags) = elab_ok(src, &HashMap::new(), None);
        assert!(diags.items().is_empty());
        let top = &design.modules[1];

        // Port trailing comment
        assert_eq!(top.find_port("a").unwrap().trailing_comment.as_deref(), Some("input a"));

        // ZERO intermediate wires `u1_din` or `u2_din`!
        assert!(top.find_signal("u1_din").is_none());
        assert!(top.find_signal("u2_din").is_none());

        let u1 = &top.instances[0];
        assert_eq!(u1.trailing_body_comments, vec!["trailing body note"]);
        assert_eq!(u1.trailing_comment.as_deref(), Some("inst comment"));
        assert!(matches!(u1.connections[0].rhs, InstConnRhs::Expr(_)));
        assert_eq!(u1.connections[0].comments, vec!["inline expr binding"]);
        assert_eq!(u1.connections[0].trailing_comment.as_deref(), Some("sum input"));

        let u2 = &top.instances[1];
        assert!(matches!(u2.connections[0].rhs, InstConnRhs::Expr(_)));
        assert_eq!(u2.connections[0].trailing_comment.as_deref(), Some("post-inst expr binding"));

        assert!(analyze_codes(src).is_empty());

        // Combinational loop through direct `InstConnRhs::Expr` is caught by `comb_loop` (E401)!
        let loop_src = r#"
            module Pass(din: in UInt<8>, dout: out UInt<8>) { dout = din; }
            module Top(y: out UInt<8>) {
                inst u = Pass(din = (y + 1).trunc(8), dout = y);
            }
        "#;
        assert_eq!(analyze_codes(loop_src), vec!["E401"]);

        // CDC through direct `InstConnRhs::Expr` is caught by `cdc` (E501)!
        let cdc_src = r#"
            module Pass(din: in UInt<8>, dout: out UInt<8>) { dout = din; }
            module Top(clk_a: in Clock, clk_b: in Clock, d: in UInt<8>, q: out UInt<8>) {
                domain a(clk_a);
                domain b(clk_b);
                on a { ra: UInt<8> next(d); }
                mid: UInt<8>;
                inst u = Pass(din = (ra + 1).trunc(8), dout = mid);
                on b {
                    rb: UInt<8> next(mid);
                }
                q = rb;
            }
        "#;
        assert_eq!(analyze_codes(cdc_src), vec!["E501"]);
    }

    #[test]
    fn stage2_set_when_clear_when_and_top_level_2b_grouping() {
        let src = r#"
            module Top2B(
                clk: in Clock,
                rst_n: in Reset(async, low),
                en: in Bool,
                clr: in Bool,
                go: in Bool,
                y: out UInt<8>,
                q1: out Bool,
                q2: out Bool,
                q3: out UInt<4>,
            ) {
                domain sys(clk, rst_n);
                v1: Bool init(false);
                v2: Bool init(false);
                mask: UInt<4> init(0);

                // Consecutive top-level if blocks on same reg -> ONE SeqBlockIr (no E201)
                if en {
                    v1 = true;
                }
                if clr {
                    v1 = false;
                }

                // Standalone & chained setWhen / clearWhen -> ONE SeqBlockIr per reg
                v2.setWhen(en);
                v2.clearWhen(clr);

                mask.setWhen(go).clearWhen(clr);

                // Top-level default + override -> ONE CombBlockIr (no E201, no E302)
                y = 0;
                if en {
                    y = 1;
                }

                q1 = v1;
                q2 = v2;
                q3 = mask;
            }
        "#;
        let (design, diags) = elab_ok(src, &HashMap::new(), None);
        assert!(diags.items().is_empty());
        assert!(analyze_codes(src).is_empty());

        let m = &design.modules[0];
        let seq_blocks: Vec<_> = m.areas.iter().flat_map(|a| a.seq_blocks.iter()).collect();
        // 3 separate SeqBlockIrs: one for `v1`, one for `v2`, one for `mask`
        assert_eq!(seq_blocks.len(), 3);
        assert_eq!(seq_blocks[0].stmts.len(), 2);
        assert_eq!(seq_blocks[1].stmts.len(), 2);
        assert_eq!(seq_blocks[2].stmts.len(), 2);

        let comb_blocks: Vec<_> = m.areas.iter().flat_map(|a| a.comb_blocks.iter()).collect();
        // 1 CombBlockIr for `y`
        assert_eq!(comb_blocks.len(), 1);
        assert_eq!(comb_blocks[0].stmts.len(), 2);
        assert!(m.find_port("y").unwrap().is_comb_reg);

        // `setWhen` on SInt is rejected with E106
        let bad_set = elab_err_codes(
            r#"
            module Bad(clk: in Clock, en: in Bool) {
                domain sys(clk);
                s: SInt<8> asReg();
                s.setWhen(en);
            }
            "#,
            &HashMap::new(),
        );
        assert_eq!(bad_set, vec!["E106"]);

        // Parameter name collision & keyword check in `analyze::names` (E605 / E606)
        let kw_param = r#"
            module Bad<wire: usize = 8>(a: in UInt<wire>, y: out UInt<wire>) {
                y = a;
            }
        "#;
        assert_eq!(analyze_codes(kw_param), vec!["E605"]);

        let dup_param = r#"
            module Bad<W: usize = 8>(W: in UInt<W>, y: out UInt<W>) {
                y = W;
            }
        "#;
        assert_eq!(analyze_codes(dup_param), vec!["E606"]);
    }

    #[test]
    fn stage2_edge_cases_demote_post_inst_area_bundle_and_e201_conflicts() {
        // 1. Post-inst default + conditional override demotes cleanly to wire + CombBlockIr
        let demote_src = r#"
            module Sub(a: in UInt<8>, b: out UInt<8>) { b = a; }
            module Top(en: in Bool, y: out UInt<8>) {
                inst u = Sub(b = y);
                u.a = 0;
                if en {
                    u.a = 1;
                }
            }
        "#;
        let (design, diags) = elab_ok(demote_src, &HashMap::new(), None);
        assert!(diags.items().is_empty());
        assert!(analyze_codes(demote_src).is_empty());
        let top = &design.modules[1];
        assert!(top.find_signal("u_a").is_some());
        assert!(top.find_signal("u_a").unwrap().is_comb_reg);
        assert_eq!(top.areas.iter().flat_map(|a| &a.comb_blocks).count(), 1);

        // 2. Unrolled area export `tap_0.prod` + bundle export `blk.hs.valid`
        let area_exp_src = r#"
            bundle Hs { valid: out Bool, ready: in Bool }
            module Top(en: in Bool, rdy: in Bool, out_v: out Bool, out_p: out UInt<8>) {
                for i in 0..2 {
                    area tap {
                        prod: UInt<8> = i;
                    }
                }
                area blk {
                    hs: Hs;
                    hs.valid = en;
                    hs.ready = rdy;
                }
                out_v = blk.hs.valid;
                out_p = tap_1.prod;
            }
        "#;
        assert!(analyze_codes(area_exp_src).is_empty());

        // 3. Single non-default instantiation of parameterizable module keeps canonical defaults
        let non_def_src = r#"
            module Scaled<W: usize = 8, LIMIT: usize = 50>(
                din: in UInt<W>,
                hit: out Bool,
            ) {
                hit = (din == LIMIT);
            }
            module Top(x: in UInt<16>, hit: out Bool) {
                inst u = Scaled<16, 500>(din = x, hit = hit);
            }
        "#;
        let (nd_design, _) = elab_ok(non_def_src, &HashMap::new(), None);
        assert_eq!(nd_design.modules[0].name, "Scaled");
        assert_eq!(nd_design.modules[0].params[0].default_val, 8);
        assert_eq!(nd_design.modules[0].params[1].default_val, 50);
        assert_eq!(
            nd_design.modules[1].instances[0].param_args,
            vec![("W".to_string(), 16), ("LIMIT".to_string(), 500)]
        );

        // 4. Cross-area, area-vs-top, and next-vs-assign still emit E201
        let conflicts = r#"
            module Bad(clk: in Clock, a: in UInt<8>, b: in UInt<8>, x: out UInt<8>, y: out UInt<8>, z: out UInt<8>) {
                domain sys(clk);
                area a1 { x = a; }
                area a2 { x = b; }
                area a3 { y = a; }
                y = b;
                r: UInt<8> next(a);
                r = b;
                z = r;
            }
        "#;
        assert_eq!(analyze_codes(conflicts), vec!["E201", "E201", "E201"]);
    }
}

