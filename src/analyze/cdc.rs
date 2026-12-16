use std::collections::{BTreeSet, HashMap, HashSet};

use crate::analyze::comb_loop::{compute_comb_summaries, CombSummary};
use crate::diag::{Diagnostic, DiagnosticBag};
use crate::elaborate::types::FieldDir;
use crate::ir::{
    DesignIr, ExprIr, ExprIrKind, InstConnRhs, LValueIr, MatchPatIr, ModuleIr, SignalKind, StmtIr,
};
use crate::span::Span;

/// Checks multi-clock-domain modules for unsynchronized clock domain crossings (`E501`).
pub fn check_cdc(design: &DesignIr, diags: &mut DiagnosticBag) {
    let needs_cdc = design.modules.iter().any(|m| m.domains.len() >= 2);
    if !needs_cdc {
        return;
    }

    let summaries = compute_comb_summaries(design);
    for module in &design.modules {
        if module.domains.len() >= 2 {
            check_module_cdc(module, &summaries, diags);
        }
    }
}

fn check_module_cdc(
    module: &ModuleIr,
    summaries: &HashMap<String, CombSummary>,
    diags: &mut DiagnosticBag,
) {
    let mut reg_signals: HashSet<&str> = HashSet::new();
    let mut domain_tags: HashMap<String, BTreeSet<String>> = HashMap::new();

    // 1. Seed every register with its own clock domain.
    for sig in &module.signals {
        if let SignalKind::Reg { domain, .. } = &sig.kind {
            reg_signals.insert(sig.name.as_str());
            domain_tags
                .entry(sig.name.clone())
                .or_default()
                .insert(domain.clone());
        }
    }

    // 2. Build combinational propagation edges (stopping at `ExprIrKind::CdcSync`).
    let mut prop_edges: Vec<(String, Vec<String>)> = Vec::new();
    for area in &module.areas {
        for assign in &area.assigns {
            let dst = assign.lhs.signal_name();
            if reg_signals.contains(dst) {
                continue;
            }
            let mut srcs = Vec::new();
            collect_lvalue_index_signals_no_sync(&assign.lhs, &mut srcs);
            collect_expr_signals_no_sync(&assign.rhs, &mut srcs);
            if !srcs.is_empty() {
                prop_edges.push((dst.to_string(), srcs));
            }
        }

        for comb in &area.comb_blocks {
            let mut ctrl_stack: Vec<Vec<String>> = Vec::new();
            collect_comb_prop_edges(&comb.stmts, &reg_signals, &mut ctrl_stack, &mut prop_edges);
        }
    }

    // Also propagate domain tags across purely combinational paths through submodule instances.
    for inst in &module.instances {
        let Some(child_summary) = summaries.get(&inst.module_name) else {
            continue;
        };
        let mut in_conns: HashMap<&str, Vec<String>> = HashMap::new();
        let mut out_conns: HashMap<&str, &str> = HashMap::new();
        for conn in &inst.connections {
            match conn.dir {
                FieldDir::In => {
                    let mut srcs = Vec::new();
                    match &conn.rhs {
                        InstConnRhs::Signal(s) => srcs.push(s.clone()),
                        InstConnRhs::Expr(e) => collect_expr_signals_no_sync(e, &mut srcs),
                    }
                    in_conns.insert(conn.port_name.as_str(), srcs);
                }
                FieldDir::Out => {
                    if let Some(sig) = conn.as_signal() {
                        out_conns.insert(conn.port_name.as_str(), sig);
                    }
                }
            }
        }

        for (child_in, child_outs) in child_summary {
            let Some(srcs) = in_conns.get(child_in.as_str()) else {
                continue;
            };
            if srcs.is_empty() {
                continue;
            }
            for child_out in child_outs {
                let Some(&dst_sig) = out_conns.get(child_out.as_str()) else {
                    continue;
                };
                if !reg_signals.contains(dst_sig) {
                    prop_edges.push((dst_sig.to_string(), srcs.clone()));
                }
            }
        }
    }

    // 3. Fixed-point propagation of domain tags through combinational logic.
    let mut changed = true;
    while changed {
        changed = false;
        for (dst, srcs) in &prop_edges {
            let mut to_add: Vec<String> = Vec::new();
            for src in srcs {
                if let Some(tags) = domain_tags.get(src) {
                    let cur = domain_tags.get(dst);
                    for dom in tags {
                        if !cur.is_some_and(|set| set.contains(dom)) {
                            to_add.push(dom.clone());
                        }
                    }
                }
            }
            if !to_add.is_empty() {
                let entry = domain_tags.entry(dst.clone()).or_default();
                for dom in to_add {
                    if entry.insert(dom) {
                        changed = true;
                    }
                }
            }
        }
    }

    // 4. Inspect every `SeqBlockIr` for unsynchronized reads from foreign clock domains.
    let mut reported: HashSet<(Span, String, String, String)> = HashSet::new();
    for area in &module.areas {
        for seq in &area.seq_blocks {
            check_seq_stmts_cdc(
                &seq.stmts,
                &seq.domain,
                &domain_tags,
                &module.name,
                &mut reported,
                diags,
            );
        }
    }
}

fn collect_comb_prop_edges(
    stmts: &[StmtIr],
    reg_signals: &HashSet<&str>,
    ctrl_stack: &mut Vec<Vec<String>>,
    edges: &mut Vec<(String, Vec<String>)>,
) {
    for stmt in stmts {
        match stmt {
            StmtIr::Assign { lhs, rhs, .. } => {
                let dst = lhs.signal_name();
                if reg_signals.contains(dst) {
                    continue;
                }
                let mut srcs = Vec::new();
                collect_lvalue_index_signals_no_sync(lhs, &mut srcs);
                collect_expr_signals_no_sync(rhs, &mut srcs);
                for frame in ctrl_stack.iter() {
                    srcs.extend(frame.iter().cloned());
                }
                if !srcs.is_empty() {
                    edges.push((dst.to_string(), srcs));
                }
            }
            StmtIr::If {
                cond,
                then_body,
                else_body,
                ..
            } => {
                let mut cond_reads = Vec::new();
                collect_expr_signals_no_sync(cond, &mut cond_reads);
                ctrl_stack.push(cond_reads);
                collect_comb_prop_edges(then_body, reg_signals, ctrl_stack, edges);
                collect_comb_prop_edges(else_body, reg_signals, ctrl_stack, edges);
                ctrl_stack.pop();
            }
            StmtIr::Match {
                scrutinee, arms, ..
            } => {
                let mut scrut_reads = Vec::new();
                collect_expr_signals_no_sync(scrutinee, &mut scrut_reads);
                ctrl_stack.push(scrut_reads);
                for arm in arms {
                    let mut pat_reads = Vec::new();
                    if let MatchPatIr::Expr(e) = &arm.pattern {
                        collect_expr_signals_no_sync(e, &mut pat_reads);
                    }
                    ctrl_stack.push(pat_reads);
                    collect_comb_prop_edges(&arm.body, reg_signals, ctrl_stack, edges);
                    ctrl_stack.pop();
                }
                ctrl_stack.pop();
            }
        }
    }
}

fn collect_lvalue_index_signals_no_sync(lv: &LValueIr, out: &mut Vec<String>) {
    if let LValueIr::Index { idx, .. } = lv {
        collect_expr_signals_no_sync(idx, out);
    }
}

/// Collects signals read by `expr`, stopping at `ExprIrKind::CdcSync(_)`.
fn collect_expr_signals_no_sync(expr: &ExprIr, out: &mut Vec<String>) {
    match &expr.kind {
        ExprIrKind::CdcSync(_) => {}
        ExprIrKind::Lit { .. }
        | ExprIrKind::BoolLit(_)
        | ExprIrKind::EnumLit { .. }
        | ExprIrKind::ParamRef { .. } => {}
        ExprIrKind::Signal(name) => out.push(name.clone()),
        ExprIrKind::Index { signal, idx, .. } => {
            out.push(signal.clone());
            collect_expr_signals_no_sync(idx, out);
        }
        ExprIrKind::Slice { base, .. } => collect_expr_signals_no_sync(base, out),
        ExprIrKind::Concat(items) => {
            for item in items {
                collect_expr_signals_no_sync(item, out);
            }
        }
        ExprIrKind::Repeat { expr: inner, .. }
        | ExprIrKind::Unary { expr: inner, .. }
        | ExprIrKind::Cast { expr: inner, .. } => collect_expr_signals_no_sync(inner, out),
        ExprIrKind::Binary { lhs, rhs, .. }
        | ExprIrKind::AddExt { lhs, rhs }
        | ExprIrKind::SubExt { lhs, rhs } => {
            collect_expr_signals_no_sync(lhs, out);
            collect_expr_signals_no_sync(rhs, out);
        }
        ExprIrKind::Ternary {
            cond,
            then_expr,
            else_expr,
        } => {
            collect_expr_signals_no_sync(cond, out);
            collect_expr_signals_no_sync(then_expr, out);
            collect_expr_signals_no_sync(else_expr, out);
        }
    }
}

fn check_seq_stmts_cdc(
    stmts: &[StmtIr],
    dst_domain: &str,
    domain_tags: &HashMap<String, BTreeSet<String>>,
    module_name: &str,
    reported: &mut HashSet<(Span, String, String, String)>,
    diags: &mut DiagnosticBag,
) {
    for stmt in stmts {
        match stmt {
            StmtIr::Assign { lhs, rhs, .. } => {
                if let LValueIr::Index { idx, .. } = lhs {
                    check_expr_cdc(idx, dst_domain, domain_tags, module_name, reported, diags);
                }
                check_expr_cdc(rhs, dst_domain, domain_tags, module_name, reported, diags);
            }
            StmtIr::If {
                cond,
                then_body,
                else_body,
                ..
            } => {
                check_expr_cdc(cond, dst_domain, domain_tags, module_name, reported, diags);
                check_seq_stmts_cdc(
                    then_body,
                    dst_domain,
                    domain_tags,
                    module_name,
                    reported,
                    diags,
                );
                check_seq_stmts_cdc(
                    else_body,
                    dst_domain,
                    domain_tags,
                    module_name,
                    reported,
                    diags,
                );
            }
            StmtIr::Match {
                scrutinee, arms, ..
            } => {
                check_expr_cdc(
                    scrutinee,
                    dst_domain,
                    domain_tags,
                    module_name,
                    reported,
                    diags,
                );
                for arm in arms {
                    if let MatchPatIr::Expr(e) = &arm.pattern {
                        check_expr_cdc(e, dst_domain, domain_tags, module_name, reported, diags);
                    }
                    check_seq_stmts_cdc(
                        &arm.body,
                        dst_domain,
                        domain_tags,
                        module_name,
                        reported,
                        diags,
                    );
                }
            }
        }
    }
}

fn check_expr_cdc(
    expr: &ExprIr,
    dst_domain: &str,
    domain_tags: &HashMap<String, BTreeSet<String>>,
    module_name: &str,
    reported: &mut HashSet<(Span, String, String, String)>,
    diags: &mut DiagnosticBag,
) {
    match &expr.kind {
        ExprIrKind::CdcSync(_) => {}
        ExprIrKind::Lit { .. }
        | ExprIrKind::BoolLit(_)
        | ExprIrKind::EnumLit { .. }
        | ExprIrKind::ParamRef { .. } => {}
        ExprIrKind::Signal(sig_name) => {
            check_signal_cdc(
                sig_name,
                expr.span,
                dst_domain,
                domain_tags,
                module_name,
                reported,
                diags,
            );
        }
        ExprIrKind::Index { signal, idx, .. } => {
            check_signal_cdc(
                signal,
                expr.span,
                dst_domain,
                domain_tags,
                module_name,
                reported,
                diags,
            );
            check_expr_cdc(idx, dst_domain, domain_tags, module_name, reported, diags);
        }
        ExprIrKind::Slice { base, .. } => {
            check_expr_cdc(base, dst_domain, domain_tags, module_name, reported, diags);
        }
        ExprIrKind::Concat(items) => {
            for item in items {
                check_expr_cdc(item, dst_domain, domain_tags, module_name, reported, diags);
            }
        }
        ExprIrKind::Repeat { expr: inner, .. }
        | ExprIrKind::Unary { expr: inner, .. }
        | ExprIrKind::Cast { expr: inner, .. } => {
            check_expr_cdc(inner, dst_domain, domain_tags, module_name, reported, diags);
        }
        ExprIrKind::Binary { lhs, rhs, .. }
        | ExprIrKind::AddExt { lhs, rhs }
        | ExprIrKind::SubExt { lhs, rhs } => {
            check_expr_cdc(lhs, dst_domain, domain_tags, module_name, reported, diags);
            check_expr_cdc(rhs, dst_domain, domain_tags, module_name, reported, diags);
        }
        ExprIrKind::Ternary {
            cond,
            then_expr,
            else_expr,
        } => {
            check_expr_cdc(cond, dst_domain, domain_tags, module_name, reported, diags);
            check_expr_cdc(
                then_expr,
                dst_domain,
                domain_tags,
                module_name,
                reported,
                diags,
            );
            check_expr_cdc(
                else_expr,
                dst_domain,
                domain_tags,
                module_name,
                reported,
                diags,
            );
        }
    }
}

fn check_signal_cdc(
    sig_name: &str,
    span: Span,
    dst_domain: &str,
    domain_tags: &HashMap<String, BTreeSet<String>>,
    module_name: &str,
    reported: &mut HashSet<(Span, String, String, String)>,
    diags: &mut DiagnosticBag,
) {
    let Some(tags) = domain_tags.get(sig_name) else {
        return;
    };
    for src_domain in tags {
        if src_domain == dst_domain {
            continue;
        }
        let key = (
            span,
            sig_name.to_string(),
            src_domain.clone(),
            dst_domain.to_string(),
        );
        if !reported.insert(key) {
            continue;
        }
        diags.push(
            Diagnostic::error(
                "E501",
                format!(
                    "clock domain crossing violation in module `{module_name}`: signal `{sig_name}` from domain `{src_domain}` is read in domain `{dst_domain}` without `cdc_sync(...)`"
                ),
                span,
            )
            .with_primary_label(format!(
                "signal from domain `{src_domain}` sampled in domain `{dst_domain}`"
            ))
            .with_note(format!(
                "wrap the signal with `cdc_sync({sig_name})` inside an explicit synchronizer"
            )),
        );
    }
}
