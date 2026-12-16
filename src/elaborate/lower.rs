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
use crate::elaborate::{format_const_suffix, Elaborator};
use crate::ir::{
    AreaIr, AssignIr, CastKind, ClockDomainIr, CombBlockIr, EnumIr, ExprIr, ExprIrKind, InstIr,
    InstPortConn, LValueIr, MatchArmIr, MatchPatIr, ModuleIr, PortIr, SeqBlockIr, SignalIr,
    SignalKind, StmtIr,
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
    },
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
    bound_signal: Option<String>,
    inline_bound: bool,
    span: Span,
}

struct InstanceRecord {
    name: String,
    raw_module_name: String,
    module_name: String,
    ports: Vec<ResolvedPort>,
    flat_ports: HashMap<String, InstFlatPort>,
    port_order: Vec<String>,
    comments: Vec<String>,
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
        span: Span,
    },
    RegNext {
        verilog_name: String,
        ty: ResolvedType,
        domain: String,
        init_ir: Option<ExprIr>,
        next: &'ast RegNext,
        comments: &'ast [String],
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
) -> (ModuleIr, Vec<ResolvedPort>) {
    let source_file = elab
        .sm
        .try_get(mod_fid)
        .map(|f| f.path.display().to_string())
        .unwrap_or_default();

    let mut lowerer = ModuleLowerer {
        elab,
        const_env,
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
        instances: Vec::new(),
        areas: Vec::new(),
        top_assigns: Vec::new(),
        top_span: None,
    };

    lowerer.lower_ports(&decl.ports);
    lowerer.collect_domains(&decl.items);

    if lowerer.domains.len() == 1 {
        lowerer.current_domain = Some(lowerer.domains[0].name.clone());
    }

    let deferred = lowerer.register_top_items(&decl.items);
    lowerer.lower_deferred_top_items(deferred);
    lowerer.flush_top_assigns();

    let instances = lowerer.finalize_instances();
    let resolved_ports = lowerer.resolved_ports.clone();

    let mut module_ir = ModuleIr {
        name: temp_name.to_string(),
        source_file,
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

    (module_ir, resolved_ports)
}

struct ModuleLowerer<'a, 'b> {
    elab: &'b mut Elaborator<'a>,
    const_env: ConstEnv,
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
    instances: Vec<InstanceRecord>,
    areas: Vec<AreaIr>,
    top_assigns: Vec<AssignIr>,
    top_span: Option<Span>,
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

    fn lower_ports(&mut self, port_decls: &[crate::ast::PortDecl]) {
        for p in port_decls {
            let Some(ty) = self.resolve_ty(&p.ty, p.ty_span) else {
                continue;
            };
            validate_port_dir_and_type(self.elab.diags, &p.name, p.dir, &ty, p.span);

            let flat = flatten_port(&p.name, p.dir, &ty);
            for (idx, fp) in flat.into_iter().enumerate() {
                let port_idx = self.ports.len();
                self.port_index.insert(fp.name.clone(), port_idx);
                self.ports.push(PortIr {
                    name: fp.name,
                    dir: fp.dir,
                    ty: fp.ty,
                    is_comb_reg: false,
                    comments: if idx == 0 {
                        p.comments.clone()
                    } else {
                        Vec::new()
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
        comments: &[String],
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
                array_len: fs.array_len,
                is_comb_reg: false,
                area: area_name.clone(),
                comments: if idx == 0 {
                    comments.to_vec()
                } else {
                    Vec::new()
                },
                span,
            });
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
                ModuleItem::Wire {
                    name,
                    ty,
                    ty_span,
                    init_expr,
                    comments,
                    span,
                } => {
                    if let Some(rty) = self.resolve_ty(ty, *ty_span) {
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
                        let verilog_name = self.append_loop_suffix(name, 0);
                        self.register_signal_ir(
                            name,
                            &verilog_name,
                            &rty,
                            SignalKind::Wire,
                            None,
                            comments,
                            *span,
                        );
                        if let Some(init) = init_expr {
                            out.push(DeferredItem::WireInit {
                                verilog_name,
                                ty: rty,
                                init_expr: init,
                                comments,
                                span: *span,
                            });
                        }
                    }
                }
                ModuleItem::Reg {
                    name,
                    ty,
                    ty_span,
                    next,
                    init,
                    comments,
                    span,
                } => {
                    let verilog_name = self.append_loop_suffix(name, 0);
                    if let Some(def) = self.register_reg_decl(
                        name,
                        &verilog_name,
                        ty,
                        *ty_span,
                        next,
                        init,
                        None,
                        comments,
                        *span,
                    ) {
                        out.push(def);
                    }
                }
                ModuleItem::Inst {
                    name,
                    module,
                    type_args,
                    bindings,
                    comments,
                    span,
                } => {
                    if let Some(inst_idx) =
                        self.register_inst(name, module, type_args, comments, *span)
                    {
                        out.push(DeferredItem::InstBindings { inst_idx, bindings });
                    }
                }
                ModuleItem::Area {
                    name,
                    items: area_items,
                    comments,
                    span,
                } => {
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

        self.register_signal_ir(
            source_name,
            verilog_prefix,
            &rty,
            SignalKind::Reg {
                domain: dom_name.clone(),
                init: init_ir.clone(),
            },
            area_name,
            comments,
            span,
        );

        next.as_ref().map(|n| DeferredItem::RegNext {
            verilog_name: verilog_prefix.to_string(),
            ty: rty,
            domain: dom_name,
            init_ir,
            next: n,
            comments,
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

    fn register_inst(
        &mut self,
        source_name: &str,
        module: &str,
        type_args: &[Expr],
        comments: &[String],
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
                        bound_signal: None,
                        inline_bound: false,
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
            comments: comments.to_vec(),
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
                    span,
                } => {
                    if let Some(assign) =
                        self.lower_wire_init_assign(&verilog_name, &ty, init_expr, comments, span)
                    {
                        self.push_top_assign(assign);
                    }
                }
                DeferredItem::RegNext {
                    verilog_name,
                    ty,
                    domain,
                    init_ir,
                    next,
                    comments,
                    span,
                } => {
                    if let Some(seq) = self.lower_reg_next_block(
                        &verilog_name,
                        &ty,
                        domain,
                        init_ir,
                        next,
                        comments,
                        span,
                    ) {
                        self.flush_top_assigns();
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
                    self.flush_top_assigns();
                    let prev = self.current_domain.clone();
                    self.current_domain = domain;
                    self.lower_deferred_top_items(inner);
                    self.flush_top_assigns();
                    self.current_domain = prev;
                }
                DeferredItem::Area {
                    name,
                    items: area_items,
                    comments,
                    span,
                } => {
                    self.flush_top_assigns();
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
                    self.lower_stmt(stmt, true, &mut stmts);
                    for s in stmts {
                        self.emit_top_stmt(s);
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
                ModuleItem::Wire {
                    name,
                    ty,
                    ty_span,
                    init_expr,
                    comments,
                    span,
                } => {
                    if let Some(rty) = self.resolve_ty(ty, *ty_span) {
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
                        let base_name = match area_name {
                            Some(a) => format!("{a}_{name}"),
                            None => name.clone(),
                        };
                        let verilog_name = self.append_loop_suffix(&base_name, area_loop_depth);
                        let flat_names = self.register_signal_ir(
                            name,
                            &verilog_name,
                            &rty,
                            SignalKind::Wire,
                            area_name.map(ToString::to_string),
                            comments,
                            *span,
                        );
                        work.local_signals.extend(flat_names);
                        if let Some(init) = init_expr {
                            out.push(DeferredItem::WireInit {
                                verilog_name,
                                ty: rty,
                                init_expr: init,
                                comments,
                                span: *span,
                            });
                        }
                    }
                }
                ModuleItem::Reg {
                    name,
                    ty,
                    ty_span,
                    next,
                    init,
                    comments,
                    span,
                } => {
                    let base_name = match area_name {
                        Some(a) => format!("{a}_{name}"),
                        None => name.clone(),
                    };
                    let verilog_name = self.append_loop_suffix(&base_name, area_loop_depth);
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
                        *span,
                    ) {
                        out.push(def);
                    }
                    for sig in &self.signals[before_len..] {
                        work.local_signals.push(sig.name.clone());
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
                    span,
                } => {
                    if let Some(assign) =
                        self.lower_wire_init_assign(&verilog_name, &ty, init_expr, comments, span)
                    {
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
                    span,
                } => {
                    if let Some(seq) = self.lower_reg_next_block(
                        &verilog_name,
                        &ty,
                        domain,
                        init_ir,
                        next,
                        comments,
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
                    self.lower_stmt(stmt, true, &mut lowered);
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

    fn lower_wire_init_assign(
        &mut self,
        verilog_name: &str,
        ty: &ResolvedType,
        init_expr: &Expr,
        comments: &[String],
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

    fn push_top_assign(&mut self, assign: AssignIr) {
        self.top_span = Some(match self.top_span {
            Some(prev) => prev.merge(assign.span),
            None => assign.span,
        });
        self.top_assigns.push(assign);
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

    fn emit_top_stmt(&mut self, stmt: StmtIr) {
        match stmt {
            StmtIr::Assign {
                lhs,
                rhs,
                comments,
                span,
            } if self.is_simple_top_comb_assign(&lhs) => {
                self.push_top_assign(AssignIr {
                    lhs,
                    rhs,
                    comments,
                    span,
                });
            }
            other => {
                self.flush_top_assigns();
                let span = stmt_ir_span(&other);
                let work = AreaWork {
                    entries: vec![AreaEntry::Stmt(other)],
                    ..AreaWork::default()
                };
                let area_ir = self.project_area(None, Vec::new(), work, span);
                if !area_ir.assigns.is_empty()
                    || !area_ir.comb_blocks.is_empty()
                    || !area_ir.seq_blocks.is_empty()
                {
                    self.areas.push(area_ir);
                }
            }
        }
    }

    fn flush_top_assigns(&mut self) {
        if self.top_assigns.is_empty() {
            return;
        }
        let assigns = std::mem::take(&mut self.top_assigns);
        let span = self.top_span.take().unwrap_or_default();
        self.areas.push(AreaIr {
            name: None,
            comments: Vec::new(),
            local_signals: Vec::new(),
            assigns,
            comb_blocks: Vec::new(),
            seq_blocks: Vec::new(),
            span,
        });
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
                PortBinding::Assign { port, expr, span } => {
                    self.lower_inst_assign_binding(inst_idx, port, expr, *span);
                }
                PortBinding::Connect { port, target, span } => {
                    self.lower_inst_connect_binding(inst_idx, port, target, *span);
                }
            }
        }
    }

    fn lower_inst_assign_binding(
        &mut self,
        inst_idx: usize,
        port_name: &str,
        expr: &Expr,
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
                    self.bind_inst_flat_port_direct(inst_idx, port_name, name, true, span);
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
                                format!(
                                    "reset kind mismatch for port `{port_name}`"
                                ),
                                expr.span,
                            )
                            .with_primary_label("incompatible `Reset` polarity/sync mode"),
                        );
                    } else {
                        self.bind_inst_flat_port_direct(inst_idx, port_name, name, true, span);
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
                    // Direct signal/port optimization: zero extra wires!
                    if let PathOutcome::Resolved(ValueRef::Scalar {
                        name,
                        ty,
                        kind,
                    }) = self.resolve_value_path(expr)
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
                            self.bind_inst_flat_port_direct(
                                inst_idx,
                                port_name,
                                actual_sig,
                                true,
                                span,
                            );
                        }
                        return;
                    }

                    // Complex expression: create clean wire `<inst>_<port>` and emit AssignIr.
                    if let Some(rhs) = self.lower_expr(expr, Some(child_scalar)) {
                        if self.check_scalar_type_match(
                            child_scalar,
                            &rhs.ty,
                            expr.span,
                            "port binding",
                        ) {
                            if !self.check_not_inline_bound(inst_idx, port_name, span) {
                                return;
                            }
                            let wire_name = self.ensure_inst_port_wire(inst_idx, port_name, span);
                            if let Some(fp) = self.instances[inst_idx].flat_ports.get_mut(port_name)
                            {
                                fp.inline_bound = true;
                                fp.span = span;
                            }
                            self.push_top_assign(AssignIr {
                                lhs: LValueIr::Signal(wire_name),
                                rhs,
                                comments: Vec::new(),
                                span,
                            });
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
                            self.bind_inst_flat_port_direct(
                                inst_idx,
                                port_name,
                                target_sig,
                                true,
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
                                fp.span = span;
                            }
                            self.push_top_assign(AssignIr {
                                lhs: lv,
                                rhs: ExprIr::new(
                                    ExprIrKind::Signal(wire_name),
                                    child_scalar.clone(),
                                    span,
                                ),
                                comments: Vec::new(),
                                span,
                            });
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
                            &[],
                            span,
                            &mut stmts,
                        );
                        for s in stmts {
                            self.emit_top_stmt(s);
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

    fn lower_inst_connect_binding(
        &mut self,
        inst_idx: usize,
        port_name: &str,
        target: &Expr,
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
                self.lower_connect_refs(&lhs_ref, &rhs_ref, true, true, &[], span, &mut stmts);
                for s in stmts {
                    self.emit_top_stmt(s);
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
            if fp.bound_signal.is_some() && fp.inline_bound {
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

    fn bind_inst_flat_port_direct(
        &mut self,
        inst_idx: usize,
        flat_port: &str,
        signal: String,
        inline: bool,
        span: Span,
    ) {
        if !self.check_not_inline_bound(inst_idx, flat_port, span) {
            return;
        }
        if let Some(fp) = self.instances[inst_idx].flat_ports.get_mut(flat_port) {
            fp.bound_signal = Some(signal);
            fp.inline_bound = inline;
            fp.span = span;
        }
    }

    fn ensure_inst_port_wire(&mut self, inst_idx: usize, flat_port: &str, span: Span) -> String {
        if let Some(existing) = self.instances[inst_idx]
            .flat_ports
            .get(flat_port)
            .and_then(|fp| fp.bound_signal.clone())
        {
            return existing;
        }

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
                    array_len: None,
                    is_comb_reg: false,
                    area: None,
                    comments: Vec::new(),
                    span,
                });
            }
        }

        if let Some(fp) = self.instances[inst_idx].flat_ports.get_mut(flat_port) {
            fp.bound_signal = Some(wire_name.clone());
            fp.span = span;
        }
        wire_name
    }

    fn lower_connect_stmt(
        &mut self,
        lhs: &Expr,
        rhs: &Expr,
        is_unconditional: bool,
        comments: &[String],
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
                        .is_some_and(|fp| fp.bound_signal.is_none())
                    {
                        self.bind_inst_flat_port_direct(
                            *inst_idx,
                            flat_port,
                            target_sig.clone(),
                            is_inline_inst_binding,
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
                        .is_some_and(|fp| fp.bound_signal.is_none())
                    {
                        self.bind_inst_flat_port_direct(
                            *inst_idx,
                            flat_port,
                            target_sig.clone(),
                            false,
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
                        .and_then(|fp| fp.bound_signal.clone());
                    let b2 = self.instances[*i2]
                        .flat_ports
                        .get(p2)
                        .and_then(|fp| fp.bound_signal.clone());
                    if b1.is_none() && b2.is_none() {
                        let shared = self.ensure_inst_port_wire(*i1, p1, span);
                        if is_inline_inst_binding {
                            if let Some(fp) = self.instances[*i1].flat_ports.get_mut(p1) {
                                fp.inline_bound = true;
                                fp.span = span;
                            }
                        }
                        self.bind_inst_flat_port_direct(*i2, p2, shared, false, span);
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

            // Determine driver (source) vs driven (sink) in module-local terms:
            // Fixed-dir leaves have `dir == Out` => sink (must be driven), `dir == In` => source (drives).
            // Internal wire leaves: if paired with a fixed-dir leaf, follow the fixed-dir leaf;
            // if both are internal wires, `lhs` acts as master (`Out` fields drive `rhs`, `In` fields are driven by `rhs`).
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

            // Critical #2: validate clock domain when `<>` drives a register sink.
            if let LeafEndpoint::Signal(sig) | LeafEndpoint::ArrayElem { signal: sig, .. } =
                &sink_ep
            {
                if let Some((domain, _, _)) = self.reg_info(sig) {
                    if !self.validate_reg_domain(sig, &domain, span) {
                        continue;
                    }
                }
            }

            // Important #5: check peer `InstPort` sink for duplicate inline binding.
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
            out_stmts.push(StmtIr::Assign {
                lhs: sink_lv,
                rhs: src_expr,
                comments: stmt_comments,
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
                        if let Some(sig) = &fp.bound_signal {
                            connections.push(InstPortConn {
                                port_name: pname.clone(),
                                dir: fp.dir,
                                signal: sig.clone(),
                                span: fp.span,
                            });
                        }
                    }
                }
                InstIr {
                    name: inst.name.clone(),
                    module_name: inst.module_name.clone(),
                    connections,
                    comments: inst.comments.clone(),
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
            ConstVal::Int(v) => self.lower_unsized_i128(v, expected, expr.span),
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
                let (l, r) = self.lower_peer_pair(lhs, rhs, expected)?;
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
            "zext" => {
                if args.len() != 1 {
                    self.emit_method_arg_err(method, 1, args.len(), span);
                    return None;
                }
                let is_uint = match base_ir.ty {
                    ScalarType::Bits(_) => false,
                    ScalarType::UInt(_) => true,
                    _ => {
                        self.elab.diags.push(
                            Diagnostic::error(
                                "E106",
                                format!(
                                    "`.zext()` requires `Bits` or `UInt` operand, found `{}`",
                                    base_ir.ty
                                ),
                                span,
                            )
                            .with_primary_label("use `.sext()` for `SInt`"),
                        );
                        return None;
                    }
                };
                let target = self.eval_method_width_arg(&args[0], "zext")?;
                if target < w {
                    self.elab.diags.push(
                        Diagnostic::error(
                            "E106",
                            format!(
                                "`.zext({target})` target width must be >= source width {w}"
                            ),
                            span,
                        )
                        .with_primary_label("cannot narrow with `.zext()`"),
                    );
                    return None;
                }
                let res_ty = if is_uint {
                    ScalarType::UInt(target)
                } else {
                    ScalarType::Bits(target)
                };
                if target == w {
                    Some(base_ir)
                } else {
                    Some(ExprIr::new(
                        ExprIrKind::Cast {
                            expr: Box::new(base_ir),
                            kind: CastKind::Zext {
                                from: w,
                                to: target,
                            },
                        },
                        res_ty,
                        span,
                    ))
                }
            }
            "sext" => {
                if args.len() != 1 {
                    self.emit_method_arg_err(method, 1, args.len(), span);
                    return None;
                }
                if !matches!(base_ir.ty, ScalarType::SInt(_)) {
                    self.elab.diags.push(
                        Diagnostic::error(
                            "E106",
                            format!("`.sext()` requires `SInt` operand, found `{}`", base_ir.ty),
                            span,
                        )
                        .with_primary_label("use `.zext()` for `Bits`/`UInt`"),
                    );
                    return None;
                }
                let target = self.eval_method_width_arg(&args[0], "sext")?;
                if target < w {
                    self.elab.diags.push(
                        Diagnostic::error(
                            "E106",
                            format!(
                                "`.sext({target})` target width must be >= source width {w}"
                            ),
                            span,
                        )
                        .with_primary_label("cannot narrow with `.sext()`"),
                    );
                    return None;
                }
                if target == w {
                    Some(base_ir)
                } else {
                    Some(ExprIr::new(
                        ExprIrKind::Cast {
                            expr: Box::new(base_ir),
                            kind: CastKind::Sext {
                                from: w,
                                to: target,
                            },
                        },
                        ScalarType::SInt(target),
                        span,
                    ))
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
                            kind: CastKind::Trunc { to: target },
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
            "add_ext" | "sub_ext" => {
                if args.len() != 1 {
                    self.emit_method_arg_err(method, 1, args.len(), span);
                    return None;
                }
                if !base_ir.ty.is_arithmetic() {
                    self.elab.diags.push(
                        Diagnostic::error(
                            "E106",
                            format!(
                                "`.{method}()` requires `UInt` or `SInt`, found `{}`",
                                base_ir.ty
                            ),
                            span,
                        )
                        .with_primary_label("expected `UInt` or `SInt`"),
                    );
                    return None;
                }
                let rhs_ir = self.lower_expr(&args[0], Some(&base_ir.ty))?;
                if !self.check_scalar_type_match(
                    &base_ir.ty,
                    &rhs_ir.ty,
                    span,
                    &format!("`.{method}()`"),
                ) {
                    return None;
                }
                let Some(ext_w) = w.checked_add(1) else {
                    self.elab.diags.push(
                        Diagnostic::error(
                            "E102",
                            format!("`.{method}()` result width overflows maximum width"),
                            span,
                        )
                        .with_primary_label("width overflow"),
                    );
                    return None;
                };
                let res_ty = rewidth_scalar(&base_ir.ty, ext_w);
                let kind = if method == "add_ext" {
                    ExprIrKind::AddExt {
                        lhs: Box::new(base_ir),
                        rhs: Box::new(rhs_ir),
                    }
                } else {
                    ExprIrKind::SubExt {
                        lhs: Box::new(base_ir),
                        rhs: Box::new(rhs_ir),
                    }
                };
                Some(ExprIr::new(kind, res_ty, span))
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
                    } => self.ensure_inst_port_wire(inst_idx, &flat_port, span),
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
                    if self.instances[*inst_idx]
                        .flat_ports
                        .get(flat_port)
                        .is_some_and(|fp| fp.inline_bound)
                    {
                        let prev = self.instances[*inst_idx].flat_ports[flat_port].span;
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

    fn lower_stmts(
        &mut self,
        stmts: &[Stmt],
        is_unconditional: bool,
        out: &mut Vec<StmtIr>,
    ) {
        for s in stmts {
            self.lower_stmt(s, is_unconditional, out);
        }
    }

    fn lower_stmt(&mut self, stmt: &Stmt, is_unconditional: bool, out: &mut Vec<StmtIr>) {
        match stmt {
            Stmt::Assign {
                lhs,
                rhs,
                comments,
                span,
            } => {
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
                        span: *span,
                    });
                }
            }
            Stmt::Connect {
                lhs,
                rhs,
                comments,
                span,
            } => {
                self.lower_connect_stmt(lhs, rhs, is_unconditional, comments, *span, out);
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
                self.lower_stmts(then_body, false, &mut then_ir);
                let mut else_ir = Vec::new();
                self.lower_stmts(else_body, false, &mut else_ir);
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
                    if let Some(a) = self.lower_match_arm(arm, &scrut_ir.ty) {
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
                while i < end_excl {
                    self.push_loop_var(var, i);
                    self.lower_stmts(body, is_unconditional, out);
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
                    self.lower_stmts(branch, is_unconditional, out);
                }
            }
        }
    }

    fn lower_match_arm(
        &mut self,
        arm: &MatchArm,
        scrut_ty: &ScalarType,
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
        self.lower_stmts(&arm.body, false, &mut body_ir);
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
                            span: s_span,
                        } = stmt
                        {
                            assigns.push(AssignIr {
                                lhs,
                                rhs,
                                comments: s_comments,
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
        ResolvedType::Clock => ValueRef::ClockOrReset {
            name: prefix,
            ty: FlatPortType::Clock,
        },
        ResolvedType::Reset(rk_val) => ValueRef::ClockOrReset {
            name: prefix,
            ty: FlatPortType::Reset(rk_val),
        },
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

fn is_const_expr_ir(expr: &ExprIr) -> bool {
    match &expr.kind {
        ExprIrKind::Lit { .. } | ExprIrKind::BoolLit(_) | ExprIrKind::EnumLit { .. } => true,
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
                span,
            } => {
                if keep(lhs) {
                    out.push(StmtIr::Assign {
                        lhs: lhs.clone(),
                        rhs: rhs.clone(),
                        comments: comments.clone(),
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
        ExprIrKind::Lit { .. } | ExprIrKind::BoolLit(_) | ExprIrKind::Signal(_) => {}
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use crate::diag::{DiagnosticBag, Severity};
    use crate::elaborate::elaborate_program;
    use crate::elaborate::types::{FieldDir, FlatPortType, ScalarType};
    use crate::ir::{CastKind, DesignIr, ExprIrKind, LValueIr, StmtIr};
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

            reg acc:     UInt<WIDTH> init(0);
            reg valid_q: Bool init(false);

            // Accumulator control
            area acc_ctrl {
                wire is_max: Bool = (acc == MAX_VAL);
                if en {
                    if is_max {
                        acc = 0;
                    } else {
                        acc = acc + din;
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
    fn multi_and_single_specialization_naming_and_dependency_order() {
        let mut extra = HashMap::new();
        extra.insert("acc.shdl".to_string(), ACC_COUNTER_SRC.to_string());

        // Single specialization keeps exact name `AccCounter`
        let single_src = r#"
            import "./acc.shdl";
            module Top(
                clk:   in Clock,
                rst_n: in Reset(async, low),
                en:    in Bool,
                din:   in UInt<8>,
                tx:    master Handshake<8>,
            ) {
                wire mid: Handshake<8>;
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
        // Verify zero redundant wires: tx bound directly to mid_valid/mid_ready/mid_data
        let conns: Vec<(&str, &str)> = top_mod.instances[0]
            .connections
            .iter()
            .map(|c| (c.port_name.as_str(), c.signal.as_str()))
            .collect();
        assert!(conns.contains(&("tx_valid", "mid_valid")));
        assert!(conns.contains(&("tx_ready", "mid_ready")));
        assert!(conns.contains(&("tx_data", "mid_data")));

        // Two distinct specializations rename both and rewrite InstIr::module_name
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
        assert_eq!(
            names,
            vec![
                "AccCounter_WIDTH_8_MAX_VAL_100",
                "AccCounter_WIDTH_16_MAX_VAL_255",
                "Top",
            ]
        );
        let top_multi = &multi.modules[2];
        assert_eq!(
            top_multi.instances[0].module_name,
            "AccCounter_WIDTH_8_MAX_VAL_100"
        );
        assert_eq!(
            top_multi.instances[1].module_name,
            "AccCounter_WIDTH_16_MAX_VAL_255"
        );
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
                sum_ext: out SInt<17>,
            ) {
                domain sys(clk, rst);

                wire prods: Vec<SInt<16>, TAPS>;

                for i in 0..TAPS {
                    area tap {
                        wire coeff: SInt<8> = cfg.coeffs[i];
                        wire prod: SInt<16> = din[i] * coeff;
                        prods[i] = prod;
                    }
                }

                gen if cfg.enable_sat {
                    wire s01: SInt<17> = prods[0].add_ext(prods[1]);
                    wire s2_ext: SInt<17> = prods[2].sext(17);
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

        // Verify add_ext, sext, trunc in gen-if taken branch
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
                dout:  out UInt<8>,
            ) {
                domain sys(clk, rst_n);

                // Stage 1 pipeline reg
                reg d1: UInt<8> next(din);
                // Stage 2 gated reg
                reg d2: UInt<8> next_when(en, d1) init(0);

                reg with_rst: UInt<8> init(0);
                reg no_rst:   UInt<8>;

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
                reg state: FsmState init(FsmState::Idle);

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
    fn post_inst_port_access_and_dynamic_flat_vec_select_and_cdc_sync() {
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
                    reg r_a: UInt<8>;
                    area {
                        r_a = vals[sel];
                    }
                }

                on dom_b {
                    reg r_b: UInt<8>;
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
        assert!(top.find_signal("u_c_a").is_some());
        assert!(top.find_signal("u_c_b").is_some());
        assert_eq!(top.instances[0].connections.len(), 2);
    }

    #[test]
    fn error_e101_type_mismatches() {
        let codes = elab_err_codes(
            r#"
            module Bad(a: in UInt<8>, b: in SInt<8>, c: in Bits<8>, y: out UInt<8>) {
                wire x: Bits<8> = c + c;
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
                wire z: Bits<0>;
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
                reg x: UInt<4> init(16);
                reg s: SInt<4> init(8);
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
    fn error_e106_invalid_zext_narrowing() {
        let codes = elab_err_codes(
            r#"
            module Bad(a: in UInt<8>, y: out UInt<4>) {
                y = a.zext(4);
            }
            "#,
            &HashMap::new(),
        );
        assert_eq!(codes, vec!["E106"]);
    }

    #[test]
    fn error_e602_multi_domain_reg_outside_on_and_e603_init_without_reset() {
        let codes_e602 = elab_err_codes(
            r#"
            module Bad(clk_a: in Clock, clk_b: in Clock) {
                domain a(clk_a);
                domain b(clk_b);
                reg x: Bool;
            }
            "#,
            &HashMap::new(),
        );
        assert_eq!(codes_e602, vec!["E602"]);

        let codes_e603 = elab_err_codes(
            r#"
            module Bad(clk: in Clock) {
                domain free_run(clk);
                reg x: UInt<8> init(0);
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
                reg mem: Vec<UInt<8>, 4> init(0);

                area mem_wr {
                    if we {
                        mem[waddr] = wdata;
                    }
                }

                for i in 0..=1 {
                    area {
                        wire k: UInt<8> = i;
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
                on a { reg ra: Bool; }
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
        assert_eq!(design.modules[1].instances.len(), 1);
        assert_eq!(design.modules[1].instances[0].module_name, "Chain_N_1");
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
                wire y: UInt<16> = 8'd5;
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
                    reg ra_rst: Bool init(false);
                    reg ra_raw: Bool;
                    ra_rst = a;
                    ra_raw = a;
                }
                on dom_b {
                    reg rb: Bool;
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
                wire x: UInt<8> = a;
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
    }

    #[test]
    fn fix4_duplicate_inline_inst_bindings_and_connect_out_to_reg() {
        // Duplicate complex inline `=` binding emits E201
        let dup_complex = elab_err_codes(
            r#"
            module Sub(din: in UInt<8>, dout: out UInt<8>) {
                dout = din;
            }
            module Top(a: in UInt<8>, b: in UInt<8>) {
                wire arr: Vec<UInt<8>, 2>;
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
                wire b1: Hs;
                wire b2: Hs;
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
                reg r_bus: Hs;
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
                wire b: Hs;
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
                    wire w: UInt<8> = din + i;
                }

                for i in 0..=1 {
                    area {
                        wire k: UInt<8> = din + i;
                    }
                }

                area foo {
                    for i in 0..2 {
                        wire t: UInt<8> = din + i;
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
                on a { reg dst: DataBus; }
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
                on a { reg dst: DataBus; }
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
                    wire y: UInt<8> = 0;
                    if en1 {
                        y = 1;
                    }
                    wire z: UInt<8> = y;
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
                wire w: Hs;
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
                wire shifted: UInt<8> = arr[2'd1] << 3'd2;
                bus.data = shifted;
            }
            module Top(bus: master SysIf, sel: in UInt<2>, arr: in Vec<UInt<8>, 4>) {
                inst u = Leaf(bus <> bus, sel = sel, arr = arr);
            }
        "#;
        let (design, diags) = elab_ok(ok_src, &HashMap::new(), None);
        assert!(diags.items().is_empty());
        let conns: Vec<(&str, &str)> = design.modules[1].instances[0]
            .connections
            .iter()
            .map(|c| (c.port_name.as_str(), c.signal.as_str()))
            .collect();
        assert!(conns.contains(&("bus_clk", "bus_clk")));
        assert!(conns.contains(&("bus_rst_n", "bus_rst_n")));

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
}

