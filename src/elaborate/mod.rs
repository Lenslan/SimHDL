pub mod eval;
pub mod lower;
pub mod types;

use std::collections::{HashMap, HashSet};

use crate::ast::{EnumDecl, ParamDecl, TopItem};
use crate::diag::{Diagnostic, DiagnosticBag};
use crate::elaborate::eval::{eval_const_expr, ConstEnv, ConstVal};
use crate::elaborate::lower::{lower_module, ResolvedPort};
use crate::ir::{DesignIr, EnumIr, ModuleIr};
use crate::loader::LoadedProgram;
use crate::span::{FileId, SourceMap, Span};

const MAX_SPECIALIZATION_DEPTH: usize = 128;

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

        self.active_stack.push(key.clone());
        let (ir, resolved_ports) =
            lower_module(self, mod_fid, mod_decl, &temp_name, param_summary, mod_env);
        self.active_stack.pop();

        let cached = CachedModule {
            temp_name: temp_name.clone(),
            ports: resolved_ports,
        };
        self.cache.insert(key, cached.clone());
        self.specialized.push(SpecializedModule {
            raw_name: raw_name.to_string(),
            temp_name,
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

    fn finish(self, top_temp_name: &str) -> DesignIr {
        let mut counts: HashMap<String, usize> = HashMap::new();
        for spec in &self.specialized {
            *counts.entry(spec.raw_name.clone()).or_insert(0) += 1;
        }

        let mut rename_map: HashMap<String, String> = HashMap::with_capacity(self.specialized.len());
        for spec in &self.specialized {
            let final_name = if counts[&spec.raw_name] <= 1 {
                spec.raw_name.clone()
            } else {
                format_specialized_name(&spec.raw_name, &spec.ir.param_summary)
            };
            rename_map.insert(spec.temp_name.clone(), final_name);
        }

        let modules = self
            .specialized
            .into_iter()
            .map(|mut spec| {
                if let Some(final_name) = rename_map.get(&spec.temp_name) {
                    spec.ir.name = final_name.clone();
                }
                for inst in &mut spec.ir.instances {
                    if let Some(final_mod) = rename_map.get(&inst.module_name) {
                        inst.module_name = final_mod.clone();
                    }
                }
                spec.ir
            })
            .collect();

        let top = rename_map
            .get(top_temp_name)
            .cloned()
            .unwrap_or_else(|| top_temp_name.to_string());

        DesignIr { top, modules }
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
