use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

use crate::diag::{Diagnostic, DiagnosticBag};
use crate::elaborate::types::FieldDir;
use crate::ir::{
    DesignIr, ExprIr, ExprIrKind, InstConnRhs, LValueIr, MatchPatIr, ModuleIr, SignalKind, StmtIr,
};
use crate::span::Span;

/// Combinational reachability summary for a module: `in_port -> { reachable out_ports }`.
pub(crate) type CombSummary = BTreeMap<String, BTreeSet<String>>;

/// Granular node in a module's combinational dependency graph.
/// Constant-indexed array/bit accesses are tracked distinctly (`Elem`) so acyclic
/// ripple chains such as `stage[i] = stage[i - 1] + 1` do not trigger false loops.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum CombNode {
    Whole(String),
    Elem(String, u128),
}

impl CombNode {
    fn signal_name(&self) -> &str {
        match self {
            CombNode::Whole(s) | CombNode::Elem(s, _) => s,
        }
    }

    fn display(&self) -> String {
        match self {
            CombNode::Whole(s) => s.clone(),
            CombNode::Elem(s, idx) => format!("{s}[{idx}]"),
        }
    }

    fn sort_key(&self) -> (&str, Option<u128>) {
        match self {
            CombNode::Whole(s) => (s.as_str(), None),
            CombNode::Elem(s, idx) => (s.as_str(), Some(*idx)),
        }
    }
}

impl Ord for CombNode {
    fn cmp(&self, other: &Self) -> Ordering {
        self.sort_key().cmp(&other.sort_key())
    }
}

impl PartialOrd for CombNode {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Adjacency list of directed combinational edges `src -> (dst -> Span)`.
type CombGraph = BTreeMap<CombNode, BTreeMap<CombNode, Span>>;

struct WriteRecord {
    dst: CombNode,
    reads: Vec<CombNode>,
    span: Span,
}

/// Detects intra-module and cross-submodule combinational cycles (`E401`)
/// across all modules in `design`.
pub fn check_comb_loops(design: &DesignIr, diags: &mut DiagnosticBag) {
    let module_map: HashMap<&str, &ModuleIr> = design
        .modules
        .iter()
        .map(|m| (m.name.as_str(), m))
        .collect();

    let mut summaries: HashMap<String, CombSummary> = HashMap::new();
    let mut visiting: HashSet<String> = HashSet::new();
    for module in &design.modules {
        ensure_summary(&module.name, &module_map, &mut summaries, &mut visiting);
    }

    for module in &design.modules {
        let graph = build_module_comb_graph(module, &summaries);
        report_cycles(module, &graph, diags);
    }
}

/// Computes input-to-output combinational reachability summaries for every module in `design`.
pub(crate) fn compute_comb_summaries(design: &DesignIr) -> HashMap<String, CombSummary> {
    let module_map: HashMap<&str, &ModuleIr> = design
        .modules
        .iter()
        .map(|m| (m.name.as_str(), m))
        .collect();
    let mut summaries: HashMap<String, CombSummary> = HashMap::new();
    let mut visiting: HashSet<String> = HashSet::new();
    for module in &design.modules {
        ensure_summary(&module.name, &module_map, &mut summaries, &mut visiting);
    }
    summaries
}

fn ensure_summary(
    mod_name: &str,
    module_map: &HashMap<&str, &ModuleIr>,
    summaries: &mut HashMap<String, CombSummary>,
    visiting: &mut HashSet<String>,
) {
    if summaries.contains_key(mod_name) || visiting.contains(mod_name) {
        return;
    }
    let Some(module) = module_map.get(mod_name).copied() else {
        return;
    };

    visiting.insert(mod_name.to_string());
    for inst in &module.instances {
        ensure_summary(&inst.module_name, module_map, summaries, visiting);
    }

    let graph = build_module_comb_graph(module, summaries);
    let out_ports: HashSet<&str> = module
        .ports
        .iter()
        .filter(|p| p.dir == FieldDir::Out)
        .map(|p| p.name.as_str())
        .collect();

    let mut summary: CombSummary = BTreeMap::new();
    for port in &module.ports {
        if port.dir != FieldDir::In {
            continue;
        }
        let reachable = reachable_out_ports(&CombNode::Whole(port.name.clone()), &graph, &out_ports);
        if !reachable.is_empty() {
            summary.insert(port.name.clone(), reachable);
        }
    }

    visiting.remove(mod_name);
    summaries.insert(mod_name.to_string(), summary);
}

fn reachable_out_ports(
    start: &CombNode,
    graph: &CombGraph,
    out_ports: &HashSet<&str>,
) -> BTreeSet<String> {
    let mut visited: HashSet<&CombNode> = HashSet::new();
    let mut queue: VecDeque<&CombNode> = VecDeque::new();
    let mut reached: BTreeSet<String> = BTreeSet::new();

    visited.insert(start);
    queue.push_back(start);

    while let Some(curr) = queue.pop_front() {
        if let Some(neighbors) = graph.get(curr) {
            for next in neighbors.keys() {
                if out_ports.contains(next.signal_name()) {
                    reached.insert(next.signal_name().to_string());
                }
                if visited.insert(next) {
                    queue.push_back(next);
                }
            }
        }
    }
    reached
}

fn add_edge(graph: &mut CombGraph, src: CombNode, dst: CombNode, span: Span) {
    graph.entry(src).or_default().entry(dst).or_insert(span);
}

fn lvalue_to_comb_node(lv: &LValueIr) -> CombNode {
    match lv {
        LValueIr::Signal(name) => CombNode::Whole(name.clone()),
        LValueIr::Index { signal, idx } => match &idx.kind {
            ExprIrKind::Lit { value, .. } => CombNode::Elem(signal.clone(), *value),
            _ => CombNode::Whole(signal.clone()),
        },
    }
}

/// Two-phase combinational graph construction:
/// 1. Collect all `(dst_node, read_nodes, span)` write records from `AssignIr`, `CombBlockIr`,
///    and child `InstIr` summaries (excluding `Reg` signals).
/// 2. Wire `src -> dst` edges by matching each read against actual written nodes and module
///    input ports (`Whole(s)` matches `Whole(s)` and all written `Elem(s, k)`; `Elem(s, k)`
///    matches `Elem(s, k)` and written/input `Whole(s)`), preventing artificial 2-cycles.
fn build_module_comb_graph(
    module: &ModuleIr,
    summaries: &HashMap<String, CombSummary>,
) -> CombGraph {
    let reg_signals: HashSet<&str> = module
        .signals
        .iter()
        .filter(|s| matches!(s.kind, SignalKind::Reg { .. }))
        .map(|s| s.name.as_str())
        .collect();

    let in_ports: HashSet<&str> = module
        .ports
        .iter()
        .filter(|p| p.dir == FieldDir::In)
        .map(|p| p.name.as_str())
        .collect();

    // Phase 1: Collect write records.
    let mut records: Vec<WriteRecord> = Vec::new();
    for area in &module.areas {
        for assign in &area.assigns {
            let dst = lvalue_to_comb_node(&assign.lhs);
            if reg_signals.contains(dst.signal_name()) {
                continue;
            }
            let mut reads = Vec::new();
            collect_lvalue_index_reads(&assign.lhs, &mut reads);
            collect_expr_reads(&assign.rhs, &mut reads);
            reads.retain(|r| !reg_signals.contains(r.signal_name()));
            if !reads.is_empty() {
                records.push(WriteRecord {
                    dst,
                    reads,
                    span: assign.span,
                });
            }
        }

        for comb in &area.comb_blocks {
            let mut ctrl_stack: Vec<Vec<CombNode>> = Vec::new();
            collect_comb_stmts_records(&comb.stmts, &reg_signals, &mut ctrl_stack, &mut records);
        }
    }

    for inst in &module.instances {
        let Some(child_summary) = summaries.get(&inst.module_name) else {
            continue;
        };
        let mut in_conns: HashMap<&str, Vec<CombNode>> = HashMap::new();
        let mut out_conns: HashMap<&str, (&str, Span)> = HashMap::new();
        for conn in &inst.connections {
            match conn.dir {
                FieldDir::In => {
                    let mut reads = Vec::new();
                    match &conn.rhs {
                        InstConnRhs::Signal(s) => reads.push(CombNode::Whole(s.clone())),
                        InstConnRhs::Expr(e) => collect_expr_reads(e, &mut reads),
                    }
                    reads.retain(|r| !reg_signals.contains(r.signal_name()));
                    in_conns.insert(conn.port_name.as_str(), reads);
                }
                FieldDir::Out => {
                    if let Some(sig) = conn.as_signal() {
                        out_conns.insert(conn.port_name.as_str(), (sig, conn.span));
                    }
                }
            }
        }

        for (child_in, child_outs) in child_summary {
            let Some(src_reads) = in_conns.get(child_in.as_str()) else {
                continue;
            };
            if src_reads.is_empty() {
                continue;
            }
            for child_out in child_outs {
                let Some(&(dst_sig, out_span)) = out_conns.get(child_out.as_str()) else {
                    continue;
                };
                if reg_signals.contains(dst_sig) {
                    continue;
                }
                records.push(WriteRecord {
                    dst: CombNode::Whole(dst_sig.to_string()),
                    reads: src_reads.clone(),
                    span: out_span,
                });
            }
        }
    }

    // Index all written targets before resolving read edges.
    let mut written_wholes: HashSet<String> = HashSet::new();
    let mut written_elems: HashMap<String, BTreeSet<u128>> = HashMap::new();
    for rec in &records {
        match &rec.dst {
            CombNode::Whole(s) => {
                written_wholes.insert(s.clone());
            }
            CombNode::Elem(s, idx) => {
                written_elems.entry(s.clone()).or_default().insert(*idx);
            }
        }
    }

    // Phase 2: Wire resolved read -> write edges.
    let mut graph: CombGraph = BTreeMap::new();
    for rec in records {
        for read in rec.reads {
            match read {
                CombNode::Whole(sig) => {
                    if written_wholes.contains(&sig) || in_ports.contains(sig.as_str()) {
                        add_edge(&mut graph, CombNode::Whole(sig.clone()), rec.dst.clone(), rec.span);
                    }
                    if let Some(indices) = written_elems.get(&sig) {
                        for &idx in indices {
                            add_edge(
                                &mut graph,
                                CombNode::Elem(sig.clone(), idx),
                                rec.dst.clone(),
                                rec.span,
                            );
                        }
                    }
                }
                CombNode::Elem(sig, idx) => {
                    if written_elems
                        .get(&sig)
                        .is_some_and(|set| set.contains(&idx))
                    {
                        add_edge(
                            &mut graph,
                            CombNode::Elem(sig.clone(), idx),
                            rec.dst.clone(),
                            rec.span,
                        );
                    }
                    if written_wholes.contains(&sig) || in_ports.contains(sig.as_str()) {
                        add_edge(&mut graph, CombNode::Whole(sig), rec.dst.clone(), rec.span);
                    }
                }
            }
        }
    }

    graph
}

fn collect_comb_stmts_records(
    stmts: &[StmtIr],
    reg_signals: &HashSet<&str>,
    ctrl_stack: &mut Vec<Vec<CombNode>>,
    records: &mut Vec<WriteRecord>,
) {
    for stmt in stmts {
        match stmt {
            StmtIr::Assign { lhs, rhs, span, .. } => {
                let dst = lvalue_to_comb_node(lhs);
                if reg_signals.contains(dst.signal_name()) {
                    continue;
                }
                let mut reads = Vec::new();
                collect_lvalue_index_reads(lhs, &mut reads);
                collect_expr_reads(rhs, &mut reads);
                for frame in ctrl_stack.iter() {
                    reads.extend(frame.iter().cloned());
                }
                reads.retain(|r| !reg_signals.contains(r.signal_name()));
                if !reads.is_empty() {
                    records.push(WriteRecord {
                        dst,
                        reads,
                        span: *span,
                    });
                }
            }
            StmtIr::If {
                cond,
                then_body,
                else_body,
                ..
            } => {
                let mut cond_reads = Vec::new();
                collect_expr_reads(cond, &mut cond_reads);
                ctrl_stack.push(cond_reads);
                collect_comb_stmts_records(then_body, reg_signals, ctrl_stack, records);
                collect_comb_stmts_records(else_body, reg_signals, ctrl_stack, records);
                ctrl_stack.pop();
            }
            StmtIr::Match {
                scrutinee, arms, ..
            } => {
                let mut scrut_reads = Vec::new();
                collect_expr_reads(scrutinee, &mut scrut_reads);
                ctrl_stack.push(scrut_reads);
                for arm in arms {
                    let mut pat_reads = Vec::new();
                    if let MatchPatIr::Expr(e) = &arm.pattern {
                        collect_expr_reads(e, &mut pat_reads);
                    }
                    ctrl_stack.push(pat_reads);
                    collect_comb_stmts_records(&arm.body, reg_signals, ctrl_stack, records);
                    ctrl_stack.pop();
                }
                ctrl_stack.pop();
            }
        }
    }
}

fn collect_lvalue_index_reads(lv: &LValueIr, out: &mut Vec<CombNode>) {
    if let LValueIr::Index { idx, .. } = lv {
        collect_expr_reads(idx, out);
    }
}

fn collect_expr_reads(expr: &ExprIr, out: &mut Vec<CombNode>) {
    match &expr.kind {
        ExprIrKind::Lit { .. }
        | ExprIrKind::BoolLit(_)
        | ExprIrKind::EnumLit { .. }
        | ExprIrKind::ParamRef { .. } => {}
        ExprIrKind::Signal(name) => out.push(CombNode::Whole(name.clone())),
        ExprIrKind::Index { signal, idx, .. } => match &idx.kind {
            ExprIrKind::Lit { value, .. } => out.push(CombNode::Elem(signal.clone(), *value)),
            _ => {
                out.push(CombNode::Whole(signal.clone()));
                collect_expr_reads(idx, out);
            }
        },
        ExprIrKind::Slice { base, .. } => collect_expr_reads(base, out),
        ExprIrKind::Concat(items) => {
            for item in items {
                collect_expr_reads(item, out);
            }
        }
        ExprIrKind::Repeat { expr: inner, .. }
        | ExprIrKind::Unary { expr: inner, .. }
        | ExprIrKind::Cast { expr: inner, .. }
        | ExprIrKind::CdcSync(inner) => collect_expr_reads(inner, out),
        ExprIrKind::Binary { lhs, rhs, .. }
        | ExprIrKind::AddExt { lhs, rhs }
        | ExprIrKind::SubExt { lhs, rhs } => {
            collect_expr_reads(lhs, out);
            collect_expr_reads(rhs, out);
        }
        ExprIrKind::Ternary {
            cond,
            then_expr,
            else_expr,
        } => {
            collect_expr_reads(cond, out);
            collect_expr_reads(then_expr, out);
            collect_expr_reads(else_expr, out);
        }
    }
}

// =============================================================================
// Tarjan SCC + Canonical Shortest Cycle Extraction
// =============================================================================

struct TarjanState<'a> {
    adj: &'a [Vec<(usize, Span)>],
    next_index: usize,
    indices: Vec<Option<usize>>,
    lowlinks: Vec<usize>,
    on_stack: Vec<bool>,
    stack: Vec<usize>,
    sccs: Vec<Vec<usize>>,
}

impl<'a> TarjanState<'a> {
    fn strongconnect(&mut self, v: usize) {
        self.indices[v] = Some(self.next_index);
        self.lowlinks[v] = self.next_index;
        self.next_index += 1;
        self.stack.push(v);
        self.on_stack[v] = true;

        for &(w, _) in &self.adj[v] {
            if self.indices[w].is_none() {
                self.strongconnect(w);
                self.lowlinks[v] = self.lowlinks[v].min(self.lowlinks[w]);
            } else if self.on_stack[w] {
                self.lowlinks[v] = self.lowlinks[v].min(self.indices[w].unwrap());
            }
        }

        if self.lowlinks[v] == self.indices[v].unwrap() {
            let mut scc = Vec::new();
            while let Some(w) = self.stack.pop() {
                self.on_stack[w] = false;
                scc.push(w);
                if w == v {
                    break;
                }
            }
            self.sccs.push(scc);
        }
    }
}

fn report_cycles(module: &ModuleIr, graph: &CombGraph, diags: &mut DiagnosticBag) {
    if graph.is_empty() {
        return;
    }

    let nodes: Vec<CombNode> = graph.keys().cloned().collect();
    let node_ids: HashMap<&CombNode, usize> =
        nodes.iter().enumerate().map(|(i, n)| (n, i)).collect();

    let mut adj: Vec<Vec<(usize, Span)>> = vec![Vec::new(); nodes.len()];
    for (u_idx, u_node) in nodes.iter().enumerate() {
        if let Some(neighbors) = graph.get(u_node) {
            for (v_node, &span) in neighbors {
                if let Some(&v_idx) = node_ids.get(v_node) {
                    adj[u_idx].push((v_idx, span));
                }
            }
        }
    }

    let mut tarjan = TarjanState {
        adj: &adj,
        next_index: 0,
        indices: vec![None; nodes.len()],
        lowlinks: vec![0; nodes.len()],
        on_stack: vec![false; nodes.len()],
        stack: Vec::new(),
        sccs: Vec::new(),
    };

    for v in 0..nodes.len() {
        if tarjan.indices[v].is_none() {
            tarjan.strongconnect(v);
        }
    }

    let mut cyclic_sccs: Vec<(usize, Vec<usize>)> = tarjan
        .sccs
        .into_iter()
        .filter(|scc| {
            scc.len() > 1
                || (scc.len() == 1 && adj[scc[0]].iter().any(|&(dst, _)| dst == scc[0]))
        })
        .map(|scc| {
            let start = *scc.iter().min().unwrap();
            (start, scc)
        })
        .collect();

    cyclic_sccs.sort_by_key(|(start, _)| *start);

    for (start, scc) in cyclic_sccs {
        if let Some((cycle_nodes, closing_span)) = extract_shortest_cycle(start, &scc, &adj) {
            let chain: String = cycle_nodes
                .iter()
                .map(|&idx| nodes[idx].display())
                .collect::<Vec<_>>()
                .join(" -> ");
            diags.push(
                Diagnostic::error(
                    "E401",
                    format!(
                        "combinational loop detected in module `{}`: {chain}",
                        module.name
                    ),
                    closing_span,
                )
                .with_primary_label(format!("part of combinational cycle `{chain}`")),
            );
        }
    }
}

fn extract_shortest_cycle(
    start: usize,
    scc: &[usize],
    adj: &[Vec<(usize, Span)>],
) -> Option<(Vec<usize>, Span)> {
    // Check direct self-loop first.
    if let Some(&(_, span)) = adj[start].iter().find(|&&(dst, _)| dst == start) {
        return Some((vec![start, start], span));
    }

    let in_scc: HashSet<usize> = scc.iter().copied().collect();
    let mut parent: HashMap<usize, usize> = HashMap::new();
    let mut queue: VecDeque<usize> = VecDeque::new();

    for &(nb, _) in &adj[start] {
        if in_scc.contains(&nb) && nb != start && !parent.contains_key(&nb) {
            parent.insert(nb, start);
            queue.push_back(nb);
        }
    }

    while let Some(curr) = queue.pop_front() {
        for &(nb, span) in &adj[curr] {
            if nb == start {
                let mut path = vec![start];
                let mut rev = Vec::new();
                let mut node = curr;
                while node != start {
                    rev.push(node);
                    node = parent[&node];
                }
                rev.reverse();
                path.extend(rev);
                path.push(start);
                return Some((path, span));
            }
            if in_scc.contains(&nb) && !parent.contains_key(&nb) {
                parent.insert(nb, curr);
                queue.push_back(nb);
            }
        }
    }
    None
}
