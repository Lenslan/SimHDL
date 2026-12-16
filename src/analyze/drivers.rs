use std::collections::{BTreeMap, HashMap, HashSet};

use crate::analyze::order_spans;
use crate::diag::{Diagnostic, DiagnosticBag};
use crate::elaborate::types::{FieldDir, FlatPortType, ScalarType};
use crate::ir::{
    CombBlockIr, DesignIr, ExprIrKind, LValueIr, MatchArmIr, MatchPatIr, ModuleIr, SignalKind,
    StmtIr,
};
use crate::span::Span;

/// Checks multi-driver (`E201`), input port write (`E601`), undriven (`E301`),
/// and combinational latch (`E302`) diagnostics across all modules in `design`.
pub fn check_drivers(design: &DesignIr, diags: &mut DiagnosticBag) {
    let module_map: HashMap<&str, &ModuleIr> = design
        .modules
        .iter()
        .map(|m| (m.name.as_str(), m))
        .collect();

    for module in &design.modules {
        check_module_drivers(module, &module_map, diags);
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum DriverKey {
    Whole(String),
    ConstIndex(String, u128),
}

impl DriverKey {
    fn signal_name(&self) -> &str {
        match self {
            DriverKey::Whole(s) | DriverKey::ConstIndex(s, _) => s,
        }
    }

    fn display_name(&self) -> String {
        match self {
            DriverKey::Whole(s) => s.clone(),
            DriverKey::ConstIndex(s, idx) => format!("{s}[{idx}]"),
        }
    }
}

#[derive(Default)]
struct SignalDrivers {
    whole: Option<Span>,
    elems: BTreeMap<u128, Span>,
}

impl SignalDrivers {
    fn is_fully_driven(&self, total_elems: Option<usize>) -> bool {
        if self.whole.is_some() {
            return true;
        }
        if self.elems.is_empty() {
            return false;
        }
        match total_elems {
            Some(n) if n > 0 && self.elems.len() >= n => {
                (0..n as u128).all(|i| self.elems.contains_key(&i))
            }
            _ => false,
        }
    }

    fn is_partially_driven(&self) -> bool {
        self.whole.is_none() && !self.elems.is_empty()
    }

    fn first_elem_span(&self) -> Option<Span> {
        self.elems.values().next().copied()
    }
}

fn lvalue_to_driver_key(lv: &LValueIr) -> DriverKey {
    match lv {
        LValueIr::Signal(name) => DriverKey::Whole(name.clone()),
        LValueIr::Index { signal, idx } => match &idx.kind {
            ExprIrKind::Lit { value, .. } => DriverKey::ConstIndex(signal.clone(), *value),
            _ => DriverKey::Whole(signal.clone()),
        },
    }
}

fn register_driver(
    key: DriverKey,
    span: Span,
    input_ports: &HashSet<&str>,
    drivers: &mut HashMap<String, SignalDrivers>,
    module_name: &str,
    diags: &mut DiagnosticBag,
) {
    let sig_name = key.signal_name();
    if input_ports.contains(sig_name) {
        diags.push(
            Diagnostic::error(
                "E601",
                format!("cannot drive input port `{sig_name}` in module `{module_name}`"),
                span,
            )
            .with_primary_label("input port is read-only"),
        );
        return;
    }

    let entry = drivers.entry(sig_name.to_string()).or_default();
    match &key {
        DriverKey::Whole(_) => {
            if let Some(prev) = entry.whole.or_else(|| entry.first_elem_span()) {
                let (first, second) = order_spans(prev, span);
                diags.push(
                    Diagnostic::error(
                        "E201",
                        format!(
                            "multiple drivers for signal `{}` in module `{module_name}`",
                            key.display_name()
                        ),
                        second,
                    )
                    .with_primary_label("second driver here")
                    .with_secondary_label(first, "first driver here"),
                );
            }
            if entry.whole.is_none() {
                entry.whole = Some(span);
            }
        }
        DriverKey::ConstIndex(_, idx) => {
            if let Some(prev) = entry.whole.or_else(|| entry.elems.get(idx).copied()) {
                let (first, second) = order_spans(prev, span);
                diags.push(
                    Diagnostic::error(
                        "E201",
                        format!(
                            "multiple drivers for signal `{}` in module `{module_name}`",
                            key.display_name()
                        ),
                        second,
                    )
                    .with_primary_label("second driver here")
                    .with_secondary_label(first, "first driver here"),
                );
            } else {
                entry.elems.insert(*idx, span);
            }
        }
    }
}

/// Collects collapsed unique driver keys written by a single `CombBlockIr` or `SeqBlockIr`.
/// Multiple writes to the same signal inside one block collapse into a single driver entry.
fn collect_block_writes(stmts: &[StmtIr]) -> Vec<(DriverKey, Span)> {
    let mut order: Vec<String> = Vec::new();
    let mut whole_span: HashMap<String, Span> = HashMap::new();
    let mut elem_spans: HashMap<String, Vec<(u128, Span)>> = HashMap::new();

    collect_stmts_writes(stmts, &mut order, &mut whole_span, &mut elem_spans);

    let mut out = Vec::new();
    for sig in order {
        if let Some(&span) = whole_span.get(&sig) {
            out.push((DriverKey::Whole(sig), span));
        } else if let Some(elems) = elem_spans.remove(&sig) {
            let mut seen = HashSet::new();
            for (idx, span) in elems {
                if seen.insert(idx) {
                    out.push((DriverKey::ConstIndex(sig.clone(), idx), span));
                }
            }
        }
    }
    out
}

fn collect_stmts_writes(
    stmts: &[StmtIr],
    order: &mut Vec<String>,
    whole_span: &mut HashMap<String, Span>,
    elem_spans: &mut HashMap<String, Vec<(u128, Span)>>,
) {
    for stmt in stmts {
        match stmt {
            StmtIr::Assign { lhs, span, .. } => {
                let key = lvalue_to_driver_key(lhs);
                let sig = key.signal_name().to_string();
                if !whole_span.contains_key(&sig) && !elem_spans.contains_key(&sig) {
                    order.push(sig.clone());
                }
                match key {
                    DriverKey::Whole(_) => {
                        whole_span.entry(sig).or_insert(*span);
                    }
                    DriverKey::ConstIndex(_, idx) => {
                        elem_spans.entry(sig).or_default().push((idx, *span));
                    }
                }
            }
            StmtIr::If {
                then_body,
                else_body,
                ..
            } => {
                collect_stmts_writes(then_body, order, whole_span, elem_spans);
                collect_stmts_writes(else_body, order, whole_span, elem_spans);
            }
            StmtIr::Match { arms, .. } => {
                for arm in arms {
                    collect_stmts_writes(&arm.body, order, whole_span, elem_spans);
                }
            }
        }
    }
}

fn check_module_drivers(
    module: &ModuleIr,
    module_map: &HashMap<&str, &ModuleIr>,
    diags: &mut DiagnosticBag,
) {
    let input_ports: HashSet<&str> = module
        .ports
        .iter()
        .filter(|p| p.dir == FieldDir::In)
        .map(|p| p.name.as_str())
        .collect();

    let mut drivers: HashMap<String, SignalDrivers> = HashMap::new();

    // 1. Register drivers from all areas (`AssignIr`, `CombBlockIr`, `SeqBlockIr`)
    //    and run path-sensitive latch detection (`E302`) on every `CombBlockIr`.
    for area in &module.areas {
        for assign in &area.assigns {
            let key = lvalue_to_driver_key(&assign.lhs);
            register_driver(
                key,
                assign.span,
                &input_ports,
                &mut drivers,
                &module.name,
                diags,
            );
        }

        for comb in &area.comb_blocks {
            for (key, span) in collect_block_writes(&comb.stmts) {
                register_driver(key, span, &input_ports, &mut drivers, &module.name, diags);
            }
            check_comb_block_latches(module, comb, diags);
        }

        for seq in &area.seq_blocks {
            for (key, span) in collect_block_writes(&seq.stmts) {
                register_driver(key, span, &input_ports, &mut drivers, &module.name, diags);
            }
        }
    }

    // 2. Register drivers from submodule `Out` port connections and verify submodule `In` ports.
    for inst in &module.instances {
        let mut connected_in_ports: HashSet<&str> = HashSet::new();
        for conn in &inst.connections {
            match conn.dir {
                FieldDir::Out => {
                    if let Some(sig) = conn.as_signal() {
                        register_driver(
                            DriverKey::Whole(sig.to_string()),
                            conn.span,
                            &input_ports,
                            &mut drivers,
                            &module.name,
                            diags,
                        );
                    }
                }
                FieldDir::In => {
                    connected_in_ports.insert(conn.port_name.as_str());
                }
            }
        }

        if let Some(child_mod) = module_map.get(inst.module_name.as_str()) {
            for child_port in &child_mod.ports {
                if child_port.dir == FieldDir::In
                    && !connected_in_ports.contains(child_port.name.as_str())
                {
                    diags.push(
                        Diagnostic::error(
                            "E301",
                            format!(
                                "undriven input port `{}` on instance `{}` of module `{}`",
                                child_port.name, inst.name, inst.module_name
                            ),
                            inst.span,
                        )
                        .with_primary_label(format!(
                            "submodule input port `{}` is not connected",
                            child_port.name
                        )),
                    );
                }
            }
        }
    }

    // 3. Check undriven module `Out` ports (`E301`).
    for port in &module.ports {
        if port.dir != FieldDir::Out {
            continue;
        }
        let bit_width = match &port.ty {
            FlatPortType::Scalar(s) => Some(s.width()),
            FlatPortType::Clock | FlatPortType::Reset(_) => Some(1),
        };
        let drv = drivers.get(&port.name);
        let is_driven = drv.is_some_and(|d| d.is_fully_driven(bit_width));
        if !is_driven {
            let partially = drv.is_some_and(SignalDrivers::is_partially_driven);
            let label = if partially {
                "output port is only partially driven"
            } else {
                "output port is never driven"
            };
            diags.push(
                Diagnostic::error(
                    "E301",
                    format!(
                        "undriven output port `{}` in module `{}`",
                        port.name, module.name
                    ),
                    port.span,
                )
                .with_primary_label(label),
            );
        }
    }

    // 4. Check undriven internal `Wire` signals (`E301`).
    for sig in &module.signals {
        if !matches!(sig.kind, SignalKind::Wire) {
            continue;
        }
        let total_elems = sig.array_len.or_else(|| Some(sig.ty.width()));
        let drv = drivers.get(&sig.name);
        let is_driven = drv.is_some_and(|d| d.is_fully_driven(total_elems));
        if !is_driven {
            let partially = drv.is_some_and(SignalDrivers::is_partially_driven);
            let label = if partially {
                "wire is only partially driven"
            } else {
                "wire has no driver"
            };
            diags.push(
                Diagnostic::error(
                    "E301",
                    format!("undriven wire `{}` in module `{}`", sig.name, module.name),
                    sig.span,
                )
                .with_primary_label(label),
            );
        }
    }
}

// =============================================================================
// Path-sensitive definite-assignment analysis for Latch detection (`E302`)
// =============================================================================

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum DefKey {
    Signal(String),
    ConstIndex(String, u128),
}

impl DefKey {
    fn display_name(&self) -> String {
        match self {
            DefKey::Signal(s) => s.clone(),
            DefKey::ConstIndex(s, idx) => format!("{s}[{idx}]"),
        }
    }
}

#[derive(Default, Clone)]
struct DefSet {
    wholes: HashSet<String>,
    elems: HashMap<String, HashSet<u128>>,
}

impl DefSet {
    fn insert_signal(&mut self, name: String) {
        self.elems.remove(&name);
        self.wholes.insert(name);
    }

    fn insert_elem(&mut self, name: String, idx: u128, module: &ModuleIr) {
        if self.wholes.contains(&name) {
            return;
        }
        let set = self.elems.entry(name.clone()).or_default();
        set.insert(idx);
        if let Some(total) = target_index_count(module, &name) {
            if total > 0 && set.len() >= total && (0..total as u128).all(|i| set.contains(&i)) {
                self.elems.remove(&name);
                self.wholes.insert(name);
            }
        }
    }

    fn covers_signal(&self, name: &str) -> bool {
        self.wholes.contains(name)
    }

    fn covers_elem(&self, name: &str, idx: u128) -> bool {
        self.wholes.contains(name)
            || self.elems.get(name).is_some_and(|set| set.contains(&idx))
    }

    fn covers(&self, key: &DefKey) -> bool {
        match key {
            DefKey::Signal(s) => self.covers_signal(s),
            DefKey::ConstIndex(s, idx) => self.covers_elem(s, *idx),
        }
    }

    fn union_with(&mut self, other: DefSet, module: &ModuleIr) {
        for s in other.wholes {
            self.insert_signal(s);
        }
        for (s, idxs) in other.elems {
            if self.wholes.contains(&s) {
                continue;
            }
            for idx in idxs {
                self.insert_elem(s.clone(), idx, module);
            }
        }
    }

    fn intersect(a: &DefSet, b: &DefSet) -> DefSet {
        let mut out = DefSet::default();
        for s in &a.wholes {
            if b.wholes.contains(s) {
                out.wholes.insert(s.clone());
            } else if let Some(b_elems) = b.elems.get(s) {
                out.elems.insert(s.clone(), b_elems.clone());
            }
        }
        for (s, a_elems) in &a.elems {
            if b.wholes.contains(s) {
                out.elems.insert(s.clone(), a_elems.clone());
            } else if let Some(b_elems) = b.elems.get(s) {
                let common: HashSet<u128> = a_elems.intersection(b_elems).copied().collect();
                if !common.is_empty() {
                    out.elems.insert(s.clone(), common);
                }
            }
        }
        out
    }
}

fn target_index_count(module: &ModuleIr, name: &str) -> Option<usize> {
    if let Some(sig) = module.find_signal(name) {
        return sig.array_len.or_else(|| Some(sig.ty.width()));
    }
    if let Some(port) = module.find_port(name) {
        return Some(port.ty.width());
    }
    None
}

fn check_comb_block_latches(module: &ModuleIr, comb: &CombBlockIr, diags: &mut DiagnosticBag) {
    let mut written_order: Vec<(DefKey, Span)> = Vec::new();
    let mut written_seen: HashSet<DefKey> = HashSet::new();
    collect_comb_targets(&comb.stmts, &mut written_seen, &mut written_order);

    let def_assigned = definitely_assigned_stmts(&comb.stmts, module);

    for (key, write_span) in written_order {
        if !def_assigned.covers(&key) {
            let mut diag = Diagnostic::error(
                "E302",
                format!(
                    "incomplete combinational assignment to `{}` in module `{}` (inferred latch)",
                    key.display_name(),
                    module.name
                ),
                write_span,
            )
            .with_primary_label("not assigned on all combinational control-flow paths");
            if comb.span != write_span {
                diag = diag.with_secondary_label(comb.span, "in this combinational block");
            }
            diag = diag.with_note(
                "add a default assignment before branching, an `else` branch, or a `_` wildcard arm",
            );
            diags.push(diag);
        }
    }
}

fn collect_comb_targets(
    stmts: &[StmtIr],
    seen: &mut HashSet<DefKey>,
    order: &mut Vec<(DefKey, Span)>,
) {
    for stmt in stmts {
        match stmt {
            StmtIr::Assign { lhs, span, .. } => {
                let key = match lhs {
                    LValueIr::Signal(name) => DefKey::Signal(name.clone()),
                    LValueIr::Index { signal, idx } => match &idx.kind {
                        ExprIrKind::Lit { value, .. } => DefKey::ConstIndex(signal.clone(), *value),
                        _ => DefKey::Signal(signal.clone()),
                    },
                };
                if seen.insert(key.clone()) {
                    order.push((key, *span));
                }
            }
            StmtIr::If {
                then_body,
                else_body,
                ..
            } => {
                collect_comb_targets(then_body, seen, order);
                collect_comb_targets(else_body, seen, order);
            }
            StmtIr::Match { arms, .. } => {
                for arm in arms {
                    collect_comb_targets(&arm.body, seen, order);
                }
            }
        }
    }
}

fn definitely_assigned_stmts(stmts: &[StmtIr], module: &ModuleIr) -> DefSet {
    let mut assigned = DefSet::default();
    for stmt in stmts {
        let stmt_def = definitely_assigned_stmt(stmt, module);
        assigned.union_with(stmt_def, module);
    }
    assigned
}

fn definitely_assigned_stmt(stmt: &StmtIr, module: &ModuleIr) -> DefSet {
    match stmt {
        StmtIr::Assign { lhs, .. } => {
            let mut set = DefSet::default();
            match lhs {
                LValueIr::Signal(name) => set.insert_signal(name.clone()),
                LValueIr::Index { signal, idx } => {
                    if let ExprIrKind::Lit { value, .. } = &idx.kind {
                        set.insert_elem(signal.clone(), *value, module);
                    }
                    // Dynamic index writes only one runtime element and do not definitely assign the whole array.
                }
            }
            set
        }
        StmtIr::If {
            then_body,
            else_body,
            ..
        } => {
            if else_body.is_empty() {
                return DefSet::default();
            }
            let then_def = definitely_assigned_stmts(then_body, module);
            let else_def = definitely_assigned_stmts(else_body, module);
            DefSet::intersect(&then_def, &else_def)
        }
        StmtIr::Match {
            scrutinee, arms, ..
        } => {
            if arms.is_empty() || !is_match_exhaustive(&scrutinee.ty, arms, module) {
                return DefSet::default();
            }
            let mut iter = arms.iter();
            let first = definitely_assigned_stmts(&iter.next().unwrap().body, module);
            iter.fold(first, |acc, arm| {
                let arm_def = definitely_assigned_stmts(&arm.body, module);
                DefSet::intersect(&acc, &arm_def)
            })
        }
    }
}

fn is_match_exhaustive(scrutinee_ty: &ScalarType, arms: &[MatchArmIr], module: &ModuleIr) -> bool {
    if arms
        .iter()
        .any(|arm| matches!(arm.pattern, MatchPatIr::Wildcard))
    {
        return true;
    }

    match scrutinee_ty {
        ScalarType::Bool => {
            let mut has_true = false;
            let mut has_false = false;
            for arm in arms {
                if let MatchPatIr::Expr(e) = &arm.pattern {
                    if let ExprIrKind::BoolLit(b) = e.kind {
                        if b {
                            has_true = true;
                        } else {
                            has_false = true;
                        }
                    }
                }
            }
            has_true && has_false
        }
        ScalarType::Enum { name, .. } => {
            let Some(enum_ir) = module.find_enum(name) else {
                return false;
            };
            let covered: HashSet<&str> = arms
                .iter()
                .filter_map(|arm| match &arm.pattern {
                    MatchPatIr::Expr(e) => match &e.kind {
                        ExprIrKind::EnumLit {
                            enum_name, variant, ..
                        } if enum_name == name => Some(variant.as_str()),
                        _ => None,
                    },
                    MatchPatIr::Wildcard => None,
                })
                .collect();
            !enum_ir.variants.is_empty()
                && enum_ir
                    .variants
                    .iter()
                    .all(|(variant, _)| covered.contains(variant.as_str()))
        }
        ScalarType::UInt(w) | ScalarType::Bits(w) if *w <= 8 => {
            let total = 1u128 << *w;
            let covered: HashSet<u128> = arms
                .iter()
                .filter_map(|arm| match &arm.pattern {
                    MatchPatIr::Expr(e) => match e.kind {
                        ExprIrKind::Lit { value, .. } => Some(value),
                        _ => None,
                    },
                    MatchPatIr::Wildcard => None,
                })
                .collect();
            (0..total).all(|v| covered.contains(&v))
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::{AreaIr, AssignIr, ExprIr, PortIr};
    use crate::span::FileId;

    #[test]
    fn direct_ir_input_port_write_emits_e601() {
        let span = Span::new(FileId(0), 0, 5);
        let module = ModuleIr {
            name: "M".to_string(),
            source_file: "m.shdl".to_string(),
            params: vec![],
            param_summary: vec![],
            comments: vec![],
            span,
            enums: vec![],
            domains: vec![],
            ports: vec![PortIr {
                name: "din".to_string(),
                dir: FieldDir::In,
                ty: FlatPortType::Scalar(ScalarType::Bool),
                width_expr: None,
                is_comb_reg: false,
                comments: vec![],
                trailing_comment: None,
                span,
            }],
            signals: vec![],
            areas: vec![AreaIr {
                name: None,
                comments: vec![],
                local_signals: vec![],
                assigns: vec![AssignIr {
                    lhs: LValueIr::Signal("din".to_string()),
                    rhs: ExprIr::new(ExprIrKind::BoolLit(true), ScalarType::Bool, span),
                    comments: vec![],
                    trailing_comment: None,
                    span,
                }],
                comb_blocks: vec![],
                seq_blocks: vec![],
                span,
            }],
            instances: vec![],
        };
        let design = DesignIr {
            top: "M".to_string(),
            modules: vec![module],
        };
        let mut diags = DiagnosticBag::new();
        check_drivers(&design, &mut diags);
        assert_eq!(diags.items().len(), 1);
        assert_eq!(diags.items()[0].code, "E601");
    }
}
