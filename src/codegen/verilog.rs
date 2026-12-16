use std::collections::{BTreeMap, HashSet};
use std::fmt::Write;

use crate::ast::{BinaryOp, UnaryOp};
use crate::elaborate::types::FieldDir;
use crate::ir::{
    enum_localparam_name, AreaIr, CastKind, ClockDomainIr, EnumIr, ExprIr, ExprIrKind, InstIr,
    LValueIr, MatchPatIr, ModuleIr, PortIr, SeqBlockIr, SignalIr, SignalKind, StmtIr,
};
use crate::lexer::IntBase;

/// Emits a single elaborated `ModuleIr` as clean, column-aligned,
/// comment-preserving IEEE 1364-2001 Verilog.
pub fn emit_module(module: &ModuleIr) -> String {
    let mut emitter = VerilogEmitter::new(module);
    emitter.emit()
}

struct VerilogEmitter<'a> {
    module: &'a ModuleIr,
    /// Identifiers already claimed by the module namespace (ports, signals,
    /// instances, enum localparams, module name, and emitted helpers).
    reserved_names: HashSet<String>,
    /// Deduplicated `(base_w, hi, lo) -> fn_name` pure slice helper functions
    /// emitted on demand for non-signal compound `Slice` / `Trunc` expressions.
    slice_helpers: BTreeMap<(usize, usize, usize), String>,
}

impl<'a> VerilogEmitter<'a> {
    fn new(module: &'a ModuleIr) -> Self {
        let mut reserved_names = HashSet::new();
        reserved_names.insert(module.name.clone());
        for p in &module.ports {
            reserved_names.insert(p.name.clone());
        }
        for s in &module.signals {
            reserved_names.insert(s.name.clone());
        }
        for inst in &module.instances {
            reserved_names.insert(inst.name.clone());
        }
        for e in &module.enums {
            for (v, _) in &e.variants {
                reserved_names.insert(enum_localparam_name(&e.name, v));
            }
        }
        Self {
            module,
            reserved_names,
            slice_helpers: BTreeMap::new(),
        }
    }

    fn emit(&mut self) -> String {
        let mut out = String::new();

        emit_header(&mut out, self.module);
        emit_module_decl(&mut out, self.module);
        emit_enums(&mut out, &self.module.enums);

        let area_local_set: HashSet<&str> = self
            .module
            .areas
            .iter()
            .flat_map(|a| a.local_signals.iter().map(String::as_str))
            .collect();

        let top_signals: Vec<&SignalIr> = self
            .module
            .signals
            .iter()
            .filter(|s| !area_local_set.contains(s.name.as_str()))
            .collect();

        if !top_signals.is_empty() {
            out.push('\n');
            emit_signal_decls(&mut out, &top_signals);
        }

        // Render logic areas and submodule instantiations first so we know which
        // on-demand slice helper functions (if any) are actually referenced.
        let mut body = String::new();
        for area in &self.module.areas {
            self.emit_area(&mut body, area);
        }
        for inst in &self.module.instances {
            emit_instance(&mut body, inst);
        }

        emit_slice_helpers(&mut out, &self.slice_helpers);
        out.push_str(&body);
        out.push_str("\nendmodule\n");
        out
    }

    fn signal_scalar_width(&self, name: &str) -> Option<usize> {
        if let Some(p) = self.module.find_port(name) {
            return Some(p.ty.width());
        }
        if let Some(s) = self.module.find_signal(name) {
            return Some(s.ty.width());
        }
        None
    }

    fn signal_is_signed(&self, name: &str) -> bool {
        if let Some(p) = self.module.find_port(name) {
            return p.ty.is_signed();
        }
        if let Some(s) = self.module.find_signal(name) {
            return s.ty.is_signed();
        }
        false
    }

    fn get_or_register_slice_helper(&mut self, base_w: usize, hi: usize, lo: usize) -> String {
        if let Some(existing) = self.slice_helpers.get(&(base_w, hi, lo)) {
            return existing.clone();
        }
        let base_name = format!("bits_{base_w}_{hi}_{lo}");
        let name = if !self.reserved_names.contains(&base_name) {
            base_name
        } else {
            let candidate = format!("{base_name}_fn");
            if !self.reserved_names.contains(&candidate) {
                candidate
            } else {
                let mut suffix = 2usize;
                loop {
                    let c = format!("{base_name}_fn{suffix}");
                    if !self.reserved_names.contains(&c) {
                        break c;
                    }
                    suffix += 1;
                }
            }
        };
        self.reserved_names.insert(name.clone());
        self.slice_helpers.insert((base_w, hi, lo), name.clone());
        name
    }

    fn emit_area(&mut self, out: &mut String, area: &AreaIr) {
        let local_sigs: Vec<&SignalIr> = area
            .local_signals
            .iter()
            .filter_map(|name| self.module.find_signal(name))
            .collect();

        if area.name.is_none()
            && area.comments.is_empty()
            && local_sigs.is_empty()
            && area.assigns.is_empty()
            && area.comb_blocks.is_empty()
            && area.seq_blocks.is_empty()
        {
            return;
        }

        out.push('\n');

        if let Some(name) = &area.name {
            out.push_str("    // --------------------------------------------------------\n");
            if let Some(first) = area.comments.first() {
                let first_trimmed = first.trim_end();
                if first_trimmed.is_empty() {
                    let _ = writeln!(out, "    // Area: {name}");
                } else {
                    let _ = writeln!(out, "    // Area: {name} — {first_trimmed}");
                }
                out.push_str("    // --------------------------------------------------------\n");
                if area.comments.len() > 1 {
                    emit_comments(out, &area.comments[1..], 4);
                }
            } else {
                let _ = writeln!(out, "    // Area: {name}");
                out.push_str("    // --------------------------------------------------------\n");
            }
        } else {
            emit_comments(out, &area.comments, 4);
        }

        let mut emitted_section = false;

        if !local_sigs.is_empty() {
            emit_signal_decls(out, &local_sigs);
            emitted_section = true;
        }

        if !area.assigns.is_empty() {
            if emitted_section {
                out.push('\n');
            }
            for assign in &area.assigns {
                emit_comments(out, &assign.comments, 4);
                let lhs = self.format_lvalue(&assign.lhs);
                let rhs = self.format_expr(&assign.rhs, false);
                let _ = writeln!(out, "    assign {lhs} = {rhs};");
            }
            emitted_section = true;
        }

        for cb in &area.comb_blocks {
            if emitted_section {
                out.push('\n');
            }
            emit_comments(out, &cb.comments, 4);
            out.push_str("    always @(*) begin\n");
            self.emit_stmts(out, &cb.stmts, 8, false);
            out.push_str("    end\n");
            emitted_section = true;
        }

        for sb in &area.seq_blocks {
            if emitted_section {
                out.push('\n');
            }
            self.emit_seq_block(out, sb);
            emitted_section = true;
        }
    }

    fn emit_seq_block(&mut self, out: &mut String, sb: &SeqBlockIr) {
        emit_comments(out, &sb.comments, 4);

        let domain: Option<&ClockDomainIr> = self.module.find_domain(&sb.domain);
        let clk = domain.map(|d| d.clk.as_str()).unwrap_or(&sb.domain);
        let rst_info = if sb.has_reset {
            domain.and_then(|d| d.rst.as_ref())
        } else {
            None
        };

        match rst_info {
            None => {
                let _ = writeln!(out, "    always @(posedge {clk}) begin");
                self.emit_stmts(out, &sb.stmts, 8, true);
                out.push_str("    end\n");
            }
            Some((rst, rk)) => {
                let sens = match (rk.sync, rk.active_high) {
                    (false, false) => format!("posedge {clk} or negedge {rst}"),
                    (false, true) => format!("posedge {clk} or posedge {rst}"),
                    (true, _) => format!("posedge {clk}"),
                };
                let rst_cond = if rk.active_high {
                    rst.clone()
                } else {
                    format!("!{rst}")
                };

                let _ = writeln!(out, "    always @({sens}) begin");
                let _ = writeln!(out, "        if ({rst_cond}) begin");
                for (lhs, init_expr) in &sb.resets {
                    let lhs_s = self.format_lvalue(lhs);
                    let init_s = self.format_expr(init_expr, false);
                    let _ = writeln!(out, "            {lhs_s} <= {init_s};");
                }
                if sb.stmts.is_empty() {
                    out.push_str("        end\n");
                } else {
                    out.push_str("        end else begin\n");
                    self.emit_stmts(out, &sb.stmts, 12, true);
                    out.push_str("        end\n");
                }
                out.push_str("    end\n");
            }
        }
    }

    fn emit_stmts(&mut self, out: &mut String, stmts: &[StmtIr], indent: usize, is_seq: bool) {
        for stmt in stmts {
            self.emit_stmt(out, stmt, indent, is_seq);
        }
    }

    fn emit_stmt(&mut self, out: &mut String, stmt: &StmtIr, indent: usize, is_seq: bool) {
        let pad = " ".repeat(indent);
        let assign_op = if is_seq { "<=" } else { "=" };

        match stmt {
            StmtIr::Assign {
                lhs, rhs, comments, ..
            } => {
                emit_comments(out, comments, indent);
                let lhs_s = self.format_lvalue(lhs);
                let rhs_s = self.format_expr(rhs, false);
                let _ = writeln!(out, "{pad}{lhs_s} {assign_op} {rhs_s};");
            }
            StmtIr::If {
                cond,
                then_body,
                else_body,
                else_comments,
                comments,
                ..
            } => {
                emit_comments(out, comments, indent);
                let cond_s = self.format_expr(cond, true);
                let _ = writeln!(out, "{pad}if ({cond_s}) begin");
                self.emit_stmts(out, then_body, indent + 4, is_seq);
                self.emit_else_chain(out, else_body, else_comments, indent, is_seq);
            }
            StmtIr::Match {
                scrutinee,
                arms,
                comments,
                ..
            } => {
                emit_comments(out, comments, indent);
                let scrut_s = self.format_expr(scrutinee, true);
                let _ = writeln!(out, "{pad}case ({scrut_s})");
                let arm_pad = " ".repeat(indent + 4);
                for arm in arms {
                    emit_comments(out, &arm.comments, indent + 4);
                    let pat = match &arm.pattern {
                        MatchPatIr::Wildcard => "default".to_string(),
                        MatchPatIr::Expr(e) => self.format_expr(e, true),
                    };
                    if let [StmtIr::Assign {
                        lhs, rhs, comments, ..
                    }] = arm.body.as_slice()
                    {
                        if comments.is_empty() {
                            let lhs_s = self.format_lvalue(lhs);
                            let rhs_s = self.format_expr(rhs, false);
                            let _ = writeln!(out, "{arm_pad}{pat}: {lhs_s} {assign_op} {rhs_s};");
                            continue;
                        }
                    }
                    let _ = writeln!(out, "{arm_pad}{pat}: begin");
                    self.emit_stmts(out, &arm.body, indent + 8, is_seq);
                    let _ = writeln!(out, "{arm_pad}end");
                }
                let _ = writeln!(out, "{pad}endcase");
            }
        }
    }

    fn emit_else_chain<'b>(
        &mut self,
        out: &mut String,
        mut cur_else: &'b [StmtIr],
        mut cur_else_comments: &'b [String],
        indent: usize,
        is_seq: bool,
    ) {
        let pad = " ".repeat(indent);
        loop {
            if cur_else.is_empty() {
                let _ = writeln!(out, "{pad}end");
                return;
            }

            if cur_else.len() == 1 {
                if let StmtIr::If {
                    cond,
                    then_body,
                    else_body,
                    else_comments,
                    comments,
                    ..
                } = &cur_else[0]
                {
                    let cond_s = self.format_expr(cond, true);
                    if cur_else_comments.is_empty() && comments.is_empty() {
                        let _ = writeln!(out, "{pad}end else if ({cond_s}) begin");
                    } else {
                        let _ = writeln!(out, "{pad}end");
                        emit_comments(out, cur_else_comments, indent);
                        emit_comments(out, comments, indent);
                        let _ = writeln!(out, "{pad}else if ({cond_s}) begin");
                    }
                    self.emit_stmts(out, then_body, indent + 4, is_seq);
                    cur_else = else_body;
                    cur_else_comments = else_comments;
                    continue;
                }
            }

            if cur_else_comments.is_empty() {
                let _ = writeln!(out, "{pad}end else begin");
            } else {
                let _ = writeln!(out, "{pad}end");
                emit_comments(out, cur_else_comments, indent);
                let _ = writeln!(out, "{pad}else begin");
            }
            self.emit_stmts(out, cur_else, indent + 4, is_seq);
            let _ = writeln!(out, "{pad}end");
            return;
        }
    }

    fn format_lvalue(&mut self, lv: &LValueIr) -> String {
        match lv {
            LValueIr::Signal(name) => name.clone(),
            LValueIr::Index { signal, idx } => {
                format!("{signal}[{}]", self.format_index_expr(idx))
            }
        }
    }

    fn format_index_expr(&mut self, expr: &ExprIr) -> String {
        let inner = unwrap_cdc(expr);
        if let ExprIrKind::Lit {
            value,
            signed: false,
            ..
        } = inner.kind
        {
            return value.to_string();
        }
        self.format_expr(expr, true)
    }

    fn format_expr(&mut self, expr: &ExprIr, self_determined: bool) -> String {
        self.format_expr_prec(expr, self_determined).0
    }

    fn format_as_signed(&mut self, expr: &ExprIr) -> String {
        let inner = unwrap_cdc(expr);
        if matches!(
            inner.kind,
            ExprIrKind::Cast {
                kind: CastKind::SignedWrap,
                ..
            }
        ) {
            self.format_expr(inner, true)
        } else {
            format!("$signed({})", self.format_expr(expr, true))
        }
    }

    fn format_zero_ext_operand(&mut self, expr: &ExprIr, target_w: usize) -> String {
        let from = expr.ty.width();
        let diff = target_w.saturating_sub(from);
        let inner = self.format_expr(expr, true);
        if diff == 0 {
            inner
        } else if diff == 1 {
            format!("{{1'b0, {inner}}}")
        } else {
            format!("{{{{{diff}{{1'b0}}}}, {inner}}}")
        }
    }

    fn format_sign_ext_operand(&mut self, expr: &ExprIr, target_w: usize) -> String {
        let from = expr.ty.width();
        let diff = target_w.saturating_sub(from);
        if diff == 0 {
            return self.format_expr(expr, true);
        }

        let inner = unwrap_cdc(expr);
        if let ExprIrKind::Signal(sig) = &inner.kind {
            let sign_bit = if from <= 1 {
                sig.clone()
            } else {
                format!("{sig}[{}]", from - 1)
            };
            if diff == 1 {
                format!("$signed({{{sign_bit}, {sig}}})")
            } else {
                format!("$signed({{{{{diff}{{{sign_bit}}}}}, {sig}}})")
            }
        } else {
            format!("({} + {target_w}'sd0)", self.format_as_signed(expr))
        }
    }

    fn format_direct_slice_target(&mut self, expr: &ExprIr) -> Option<String> {
        match &unwrap_cdc(expr).kind {
            ExprIrKind::Signal(sig) => Some(sig.clone()),
            ExprIrKind::Index {
                signal,
                idx,
                is_array: true,
            } => Some(format!("{signal}[{}]", self.format_index_expr(idx))),
            _ => None,
        }
    }

    /// Returns `(formatted_text, precedence_level)` with Verilog-2001 precedence:
    /// 1 = Ternary, 2..11 = Binary, 12 = Unary, 13 = Atom.
    fn format_expr_prec(&mut self, expr: &ExprIr, self_determined: bool) -> (String, u8) {
        match &expr.kind {
            ExprIrKind::Lit {
                value,
                width,
                signed,
                base,
            } => (format_lit(*value, *width, *signed, *base), 13),

            ExprIrKind::BoolLit(b) => (if *b { "1'b1" } else { "1'b0" }.to_string(), 13),

            ExprIrKind::EnumLit { enum_name, variant } => {
                (enum_localparam_name(enum_name, variant), 13)
            }

            ExprIrKind::Signal(name) => (name.clone(), 13),

            ExprIrKind::Index {
                signal,
                idx,
                is_array,
            } => {
                if !*is_array && self.signal_scalar_width(signal) == Some(1) {
                    let s = if self.signal_is_signed(signal) {
                        format!("$unsigned({signal})")
                    } else {
                        signal.clone()
                    };
                    (s, 13)
                } else {
                    (format!("{signal}[{}]", self.format_index_expr(idx)), 13)
                }
            }

            ExprIrKind::Slice { base, hi, lo } => {
                if let Some(target) = self.format_direct_slice_target(base) {
                    let s = if hi == lo {
                        if base.ty.width() <= 1 {
                            if base.ty.is_signed() {
                                format!("$unsigned({target})")
                            } else {
                                target
                            }
                        } else {
                            format!("{target}[{hi}]")
                        }
                    } else {
                        format!("{target}[{hi}:{lo}]")
                    };
                    return (s, 13);
                }

                let base_w = base.ty.width();
                if *lo == 0 && hi + 1 == base_w {
                    if base.ty.is_signed() {
                        return (format!("$unsigned({})", self.format_expr(base, true)), 13);
                    }
                    return self.format_expr_prec(base, self_determined);
                }

                let fn_name = self.get_or_register_slice_helper(base_w, *hi, *lo);
                let arg = self.format_expr(base, true);
                (format!("{fn_name}({arg})"), 13)
            }

            ExprIrKind::Concat(items) => {
                let parts: Vec<String> = items
                    .iter()
                    .map(|item| self.format_expr(item, true))
                    .collect();
                (format!("{{{}}}", parts.join(", ")), 13)
            }

            ExprIrKind::Repeat { count, expr: inner } => {
                let inner_s = self.format_expr(inner, true);
                (format!("{{{count}{{{inner_s}}}}}"), 13)
            }

            ExprIrKind::Unary { op, expr: inner } => {
                if *op == UnaryOp::Neg {
                    if let ExprIrKind::Lit {
                        value,
                        width,
                        signed: true,
                        base,
                    } = unwrap_cdc(inner).kind
                    {
                        if (1..=128).contains(&width) && value == (1u128 << (width - 1)) {
                            let s = if width == 1 {
                                "1'sb1".to_string()
                            } else {
                                let hex_digits = width.div_ceil(4);
                                format!("{width}'sh{value:0>hex_digits$X}")
                            };
                            return (s, 13);
                        }
                        return (format!("-{}", format_lit(value, width, true, base)), 12);
                    }
                }

                let op_str = match op {
                    UnaryOp::LogNot => "!",
                    UnaryOp::BitNot => "~",
                    UnaryOp::Neg => "-",
                };
                let child_sd = match op {
                    UnaryOp::LogNot => true,
                    UnaryOp::BitNot | UnaryOp::Neg => self_determined,
                };
                let (inner_s, inner_p) = self.format_expr_prec(inner, child_sd);
                if inner_p <= 12 {
                    (format!("{op_str}({inner_s})"), 12)
                } else {
                    (format!("{op_str}{inner_s}"), 12)
                }
            }

            ExprIrKind::Binary { op, lhs, rhs } => {
                if *op == BinaryOp::Mul {
                    let res_w = lhs.ty.width() + rhs.ty.width();
                    let l = self.format_mul_operand(lhs, res_w, self_determined, false);
                    let r = self.format_mul_operand(rhs, res_w, self_determined, true);
                    return (format!("{l} * {r}"), 11);
                }

                let prec = binary_prec(*op);
                let op_str = match op {
                    BinaryOp::Mul => "*",
                    BinaryOp::Add => "+",
                    BinaryOp::Sub => "-",
                    BinaryOp::Shl => "<<",
                    BinaryOp::Shr => {
                        if lhs.ty.is_signed() {
                            ">>>"
                        } else {
                            ">>"
                        }
                    }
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
                };

                let (lhs_sd, rhs_sd) = match op {
                    BinaryOp::Add
                    | BinaryOp::Sub
                    | BinaryOp::Mul
                    | BinaryOp::BitAnd
                    | BinaryOp::BitXor
                    | BinaryOp::BitOr => (self_determined, self_determined),
                    BinaryOp::Shl | BinaryOp::Shr => (self_determined, true),
                    BinaryOp::Lt
                    | BinaryOp::LtEq
                    | BinaryOp::Gt
                    | BinaryOp::GtEq
                    | BinaryOp::Eq
                    | BinaryOp::NotEq
                    | BinaryOp::LogAnd
                    | BinaryOp::LogOr => (true, true),
                };

                let (lhs_s, lhs_p) = self.format_expr_prec(lhs, lhs_sd);
                let lhs_out = if lhs_p < prec {
                    format!("({lhs_s})")
                } else {
                    lhs_s
                };

                let (rhs_s, rhs_p) = self.format_expr_prec(rhs, rhs_sd);
                let rhs_starts_with_minus =
                    matches!(op, BinaryOp::Add | BinaryOp::Sub) && rhs_s.starts_with('-');
                let rhs_out = if rhs_p <= prec || rhs_starts_with_minus {
                    format!("({rhs_s})")
                } else {
                    rhs_s
                };

                (format!("{lhs_out} {op_str} {rhs_out}"), prec)
            }

            ExprIrKind::AddExt { lhs, rhs } => self.format_add_sub_ext("+", lhs, rhs),
            ExprIrKind::SubExt { lhs, rhs } => self.format_add_sub_ext("-", lhs, rhs),

            ExprIrKind::Ternary {
                cond,
                then_expr,
                else_expr,
            } => {
                let (c_s, c_p) = self.format_expr_prec(cond, true);
                let c_out = if c_p <= 1 { format!("({c_s})") } else { c_s };

                let (t_s, t_p) = self.format_expr_prec(then_expr, self_determined);
                let t_out = if t_p <= 1 { format!("({t_s})") } else { t_s };

                let (e_s, e_p) = self.format_expr_prec(else_expr, self_determined);
                let e_out = if e_p < 1 { format!("({e_s})") } else { e_s };

                (format!("{c_out} ? {t_out} : {e_out}"), 1)
            }

            ExprIrKind::Cast { expr: inner, kind } => match kind {
                CastKind::SignedWrap => (format!("$signed({})", self.format_expr(inner, true)), 13),
                CastKind::UnsignedWrap => {
                    (format!("$unsigned({})", self.format_expr(inner, true)), 13)
                }
                CastKind::Zext { from, to } => {
                    if to <= from {
                        self.format_expr_prec(inner, self_determined)
                    } else {
                        (self.format_zero_ext_operand(inner, *to), 13)
                    }
                }
                CastKind::Sext { from, to } => {
                    if to <= from {
                        self.format_expr_prec(inner, self_determined)
                    } else {
                        (self.format_sign_ext_operand(inner, *to), 13)
                    }
                }
                CastKind::Trunc { to } => {
                    let from = inner.ty.width();
                    if *to == 0 || *to >= from {
                        return self.format_expr_prec(inner, self_determined);
                    }
                    if let Some(target) = self.format_direct_slice_target(inner) {
                        let sliced = if *to == 1 {
                            format!("{target}[0]")
                        } else {
                            format!("{target}[{}:0]", to - 1)
                        };
                        if expr.ty.is_signed() {
                            (format!("$signed({sliced})"), 13)
                        } else {
                            (sliced, 13)
                        }
                    } else {
                        let hi = to - 1;
                        let lo = 0;
                        let fn_name = self.get_or_register_slice_helper(from, hi, lo);
                        let arg = self.format_expr(inner, true);
                        let call = format!("{fn_name}({arg})");
                        if expr.ty.is_signed() {
                            (format!("$signed({call})"), 13)
                        } else {
                            (call, 13)
                        }
                    }
                }
            },

            ExprIrKind::CdcSync(inner) => self.format_expr_prec(inner, self_determined),
        }
    }

    fn format_mul_operand(
        &mut self,
        operand: &ExprIr,
        res_w: usize,
        self_determined: bool,
        is_rhs: bool,
    ) -> String {
        if self_determined || !is_context_width_invariant(operand) {
            if operand.ty.is_signed() {
                self.format_sign_ext_operand(operand, res_w)
            } else {
                self.format_zero_ext_operand(operand, res_w)
            }
        } else {
            let (s, p) = self.format_expr_prec(operand, false);
            if (!is_rhs && p < 11) || (is_rhs && p <= 11) {
                format!("({s})")
            } else {
                s
            }
        }
    }

    fn format_add_sub_ext(&mut self, op_str: &str, lhs: &ExprIr, rhs: &ExprIr) -> (String, u8) {
        let w = lhs.ty.width();
        if lhs.ty.is_signed() {
            let target_w = w + 1;
            let l = self.format_sign_ext_operand(lhs, target_w);
            let r = self.format_sign_ext_operand(rhs, target_w);
            (format!("{l} {op_str} {r}"), 10)
        } else {
            let l = self.format_expr(lhs, true);
            let r = self.format_expr(rhs, true);
            (format!("{{1'b0, {l}}} {op_str} {{1'b0, {r}}}"), 10)
        }
    }
}

/// Returns `true` if `expr` evaluates to the exact same value in a wider
/// IEEE 1364-2001 context-determined expression (such as an operand of `*`
/// targeting `W1 + W2` bits) without context-width bleeding into wrapping ops.
fn is_context_width_invariant(expr: &ExprIr) -> bool {
    match &expr.kind {
        ExprIrKind::Lit { .. }
        | ExprIrKind::BoolLit(_)
        | ExprIrKind::EnumLit { .. }
        | ExprIrKind::Signal(_)
        | ExprIrKind::Index { .. }
        | ExprIrKind::Concat(_)
        | ExprIrKind::Repeat { .. } => true,
        ExprIrKind::Slice { base, hi, lo } => {
            let is_direct = matches!(
                unwrap_cdc(base).kind,
                ExprIrKind::Signal(_)
                    | ExprIrKind::Index {
                        is_array: true,
                        ..
                    }
            );
            if is_direct || !(*lo == 0 && hi + 1 == base.ty.width()) || base.ty.is_signed() {
                true
            } else {
                is_context_width_invariant(base)
            }
        }
        ExprIrKind::Cast { expr: inner, kind } => match kind {
            CastKind::SignedWrap | CastKind::UnsignedWrap => true,
            CastKind::Zext { from, to } | CastKind::Sext { from, to } => {
                if to > from {
                    true
                } else {
                    is_context_width_invariant(inner)
                }
            }
            CastKind::Trunc { to } => {
                if *to > 0 && *to < inner.ty.width() {
                    true
                } else {
                    is_context_width_invariant(inner)
                }
            }
        },
        ExprIrKind::CdcSync(inner) => is_context_width_invariant(inner),
        ExprIrKind::Unary { .. }
        | ExprIrKind::Binary { .. }
        | ExprIrKind::AddExt { .. }
        | ExprIrKind::SubExt { .. }
        | ExprIrKind::Ternary { .. } => false,
    }
}

fn emit_slice_helpers(out: &mut String, helpers: &BTreeMap<(usize, usize, usize), String>) {
    for (&(base_w, hi, lo), fn_name) in helpers {
        out.push('\n');
        if hi == lo {
            let _ = writeln!(out, "    function {fn_name};");
        } else {
            let _ = writeln!(out, "    function [{}:0] {fn_name};", hi.saturating_sub(lo));
        }
        if base_w > 1 {
            let _ = writeln!(out, "        input [{}:0] val;", base_w - 1);
        } else {
            out.push_str("        input val;\n");
        }
        out.push_str("        begin\n");
        if hi == lo {
            if base_w > 1 {
                let _ = writeln!(out, "            {fn_name} = val[{hi}];");
            } else {
                let _ = writeln!(out, "            {fn_name} = val;");
            }
        } else {
            let _ = writeln!(out, "            {fn_name} = val[{hi}:{lo}];");
        }
        out.push_str("        end\n");
        out.push_str("    endfunction\n");
    }
}

fn emit_header(out: &mut String, module: &ModuleIr) {
    if module.source_file.is_empty() {
        out.push_str("// Generated by SimHDL v0.1\n");
    } else {
        let _ = writeln!(
            out,
            "// Generated by SimHDL v0.1 from {}",
            module.source_file
        );
    }

    if !module.param_summary.is_empty() {
        let params: Vec<String> = module
            .param_summary
            .iter()
            .map(|(k, v)| format!("{k} = {v}"))
            .collect();
        let _ = writeln!(out, "// Parameters: {}", params.join(", "));
    }

    out.push('\n');
}

fn emit_comments(out: &mut String, comments: &[String], indent: usize) {
    let pad = " ".repeat(indent);
    for c in comments {
        let trimmed = c.trim_end();
        if trimmed.is_empty() {
            let _ = writeln!(out, "{pad}//");
        } else {
            let _ = writeln!(out, "{pad}// {trimmed}");
        }
    }
}

fn range_str(width: usize) -> String {
    if width > 1 {
        format!("[{}:0]", width - 1)
    } else {
        String::new()
    }
}

fn emit_module_decl(out: &mut String, module: &ModuleIr) {
    emit_comments(out, &module.comments, 0);

    if module.ports.is_empty() {
        let _ = writeln!(out, "module {};", module.name);
        return;
    }

    let _ = writeln!(out, "module {} (", module.name);

    let any_signed = module.ports.iter().any(|p| p.ty.is_signed());
    let max_range_len = module
        .ports
        .iter()
        .map(|p| range_str(p.ty.width()).len())
        .max()
        .unwrap_or(0);

    for (idx, port) in module.ports.iter().enumerate() {
        emit_comments(out, &port.comments, 4);
        let dir_kind = port_dir_kind(port);
        let comma = if idx + 1 < module.ports.len() { "," } else { "" };

        out.push_str("    ");
        out.push_str(dir_kind);

        if any_signed {
            out.push(' ');
            if port.ty.is_signed() {
                out.push_str("signed");
            } else {
                out.push_str("      ");
            }
        }

        if max_range_len > 0 {
            out.push(' ');
            let r = range_str(port.ty.width());
            let _ = write!(out, "{r:<max_range_len$}");
        }

        let _ = writeln!(out, " {}{}", port.name, comma);
    }

    out.push_str(");\n");
}

fn port_dir_kind(port: &PortIr) -> &'static str {
    match port.dir {
        FieldDir::In => "input  wire",
        FieldDir::Out => {
            if port.is_comb_reg {
                "output reg "
            } else {
                "output wire"
            }
        }
    }
}

fn emit_enums(out: &mut String, enums: &[EnumIr]) {
    for e in enums {
        out.push('\n');
        emit_comments(out, &e.comments, 4);

        let entries: Vec<(String, u128)> = e
            .variants
            .iter()
            .map(|(v, val)| (enum_localparam_name(&e.name, v), *val))
            .collect();
        let max_name_len = entries.iter().map(|(n, _)| n.len()).max().unwrap_or(0);

        for (lp_name, val) in entries {
            if e.width > 1 {
                let _ = writeln!(
                    out,
                    "    localparam [{}:0] {lp_name:<max_name_len$} = {}'d{val};",
                    e.width - 1,
                    e.width
                );
            } else {
                let _ = writeln!(out, "    localparam {lp_name:<max_name_len$} = 1'd{val};");
            }
        }
    }
}

fn is_verilog_reg(sig: &SignalIr) -> bool {
    matches!(sig.kind, SignalKind::Reg { .. }) || sig.is_comb_reg
}

fn emit_signal_decls(out: &mut String, sigs: &[&SignalIr]) {
    if sigs.is_empty() {
        return;
    }

    let any_wire = sigs.iter().any(|s| !is_verilog_reg(s));
    let any_signed = sigs.iter().any(|s| s.ty.is_signed());
    let max_range_len = sigs
        .iter()
        .map(|s| range_str(s.ty.width()).len())
        .max()
        .unwrap_or(0);

    for sig in sigs {
        emit_comments(out, &sig.comments, 4);

        let kind = if is_verilog_reg(sig) {
            if any_wire {
                "reg "
            } else {
                "reg"
            }
        } else {
            "wire"
        };

        out.push_str("    ");
        out.push_str(kind);

        if any_signed {
            out.push(' ');
            if sig.ty.is_signed() {
                out.push_str("signed");
            } else {
                out.push_str("      ");
            }
        }

        if max_range_len > 0 {
            out.push(' ');
            let r = range_str(sig.ty.width());
            let _ = write!(out, "{r:<max_range_len$}");
        }

        let _ = write!(out, " {}", sig.name);
        if let Some(len) = sig.array_len {
            let _ = write!(out, " [0:{}]", len.saturating_sub(1));
        }
        out.push_str(";\n");
    }
}

fn emit_instance(out: &mut String, inst: &InstIr) {
    out.push('\n');
    emit_comments(out, &inst.comments, 4);

    if inst.connections.is_empty() {
        let _ = writeln!(out, "    {} {} ();", inst.module_name, inst.name);
        return;
    }

    let _ = writeln!(out, "    {} {} (", inst.module_name, inst.name);
    let max_port_len = inst
        .connections
        .iter()
        .map(|c| c.port_name.len())
        .max()
        .unwrap_or(0);

    for (idx, conn) in inst.connections.iter().enumerate() {
        let comma = if idx + 1 < inst.connections.len() {
            ","
        } else {
            ""
        };
        let _ = writeln!(
            out,
            "        .{:<max_port_len$} ({}){}",
            conn.port_name, conn.signal, comma
        );
    }

    out.push_str("    );\n");
}

fn unwrap_cdc(mut expr: &ExprIr) -> &ExprIr {
    while let ExprIrKind::CdcSync(inner) = &expr.kind {
        expr = inner;
    }
    expr
}

fn format_lit(value: u128, width: usize, signed: bool, base: IntBase) -> String {
    let sign_prefix = if signed { "s" } else { "" };
    match base {
        IntBase::Dec => format!("{width}'{sign_prefix}d{value}"),
        IntBase::Hex => {
            let hex_digits = width.div_ceil(4);
            format!("{width}'{sign_prefix}h{value:0>hex_digits$X}")
        }
        IntBase::Bin => format!("{width}'{sign_prefix}b{value:0>width$b}"),
        IntBase::Oct => format!("{width}'{sign_prefix}o{value:o}"),
    }
}

fn binary_prec(op: BinaryOp) -> u8 {
    match op {
        BinaryOp::LogOr => 2,
        BinaryOp::LogAnd => 3,
        BinaryOp::BitOr => 4,
        BinaryOp::BitXor => 5,
        BinaryOp::BitAnd => 6,
        BinaryOp::Eq | BinaryOp::NotEq => 7,
        BinaryOp::Lt | BinaryOp::LtEq | BinaryOp::Gt | BinaryOp::GtEq => 8,
        BinaryOp::Shl | BinaryOp::Shr => 9,
        BinaryOp::Add | BinaryOp::Sub => 10,
        BinaryOp::Mul => 11,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analyze::analyze_design;
    use crate::diag::DiagnosticBag;
    use crate::elaborate::elaborate_program;
    use crate::loader::load_from_str;
    use crate::span::SourceMap;
    use std::collections::HashMap;

    fn compile_to_verilog(name: &str, src: &str) -> String {
        let mut sm = SourceMap::new();
        let mut diags = DiagnosticBag::new();
        let prog = load_from_str(name, src, &HashMap::new(), &mut sm, &mut diags);
        assert!(
            !diags.has_errors(),
            "load errors:\n{}",
            diags.render_all(&sm)
        );
        let design = elaborate_program(&prog, &sm, None, &mut diags)
            .unwrap_or_else(|| panic!("elaborate errors:\n{}", diags.render_all(&sm)));
        analyze_design(&design, &mut diags);
        assert!(
            !diags.has_errors(),
            "analyze errors:\n{}",
            diags.render_all(&sm)
        );
        let top = design
            .modules
            .iter()
            .find(|m| m.name == design.top)
            .expect("top module must exist");
        emit_module(top)
    }

    #[test]
    fn acc_counter_end_to_end_readability() {
        let src = r#"
// 握手接口
bundle Handshake<W: usize = 8> {
    valid: out Bool,
    ready: in  Bool,
    data:  out UInt<W>,
}

// 累加计数器模块
module AccCounter<WIDTH: usize = 8, MAX_VAL: usize = 100>(
    // 系统时钟
    clk:   in Clock,
    // 异步低有效复位
    rst_n: in Reset(async, low),
    en:    in Bool,
    din:   in UInt<WIDTH>,
    tx:    master Handshake<WIDTH>,
) {
    domain sys(clk, rst_n);

    // 累加寄存器
    reg acc:     UInt<WIDTH> init(0);
    // 输出有效标志
    reg valid_q: Bool init(false);

    // 累加器主控逻辑
    area acc_ctrl {
        wire is_max: Bool = (acc == MAX_VAL);
        // 使能时累加或清零
        if en {
            if is_max {
                acc = 0;
            } else {
                acc = acc + din;
            }
        }
    }

    // 握手有效控制
    area {
        if en {
            valid_q = true;
        } else if tx.ready {
            valid_q = false;
        }
    }

    // 顶层端口绑定
    tx.valid = valid_q;
    tx.data  = acc;
}
"#;
        let v = compile_to_verilog("acc_counter.shdl", src);

        // Header & parameters (deterministic, no timestamps)
        assert!(v.contains("// Generated by SimHDL v0.1 from acc_counter.shdl\n"));
        assert!(v.contains("// Parameters: WIDTH = 8, MAX_VAL = 100\n"));

        // Preserved Chinese comments
        assert!(v.contains("// 累加计数器模块\nmodule AccCounter ("));
        assert!(v.contains("    // 系统时钟\n    input  wire       clk,"));
        assert!(v.contains("    // 异步低有效复位\n    input  wire       rst_n,"));
        assert!(v.contains("    // 累加寄存器\n    reg [7:0] acc;"));
        assert!(v.contains("    // 输出有效标志\n    reg       valid_q;"));
        assert!(v.contains("    // Area: acc_ctrl — 累加器主控逻辑\n"));
        assert!(v.contains("    // 握手有效控制\n"));
        assert!(v.contains("            // 使能时累加或清零\n"));

        // Column-aligned port list
        assert!(v.contains(
            "    input  wire       en,\n    input  wire [7:0] din,\n    output wire       tx_valid,\n    input  wire       tx_ready,\n    output wire [7:0] tx_data\n);"
        ));

        // Exactly two separate always blocks
        assert_eq!(v.matches("always @(").count(), 2);

        // Area acc_ctrl local wire & assign & reset only for `acc`
        assert!(v.contains("    wire acc_ctrl_is_max;\n"));
        assert!(v.contains("    assign acc_ctrl_is_max = acc == 8'd100;\n"));

        // Split the two always blocks and verify isolated resets
        let blocks: Vec<&str> = v.split("always @(").skip(1).collect();
        assert_eq!(blocks.len(), 2);
        assert!(blocks[0].contains("acc <= 8'd0;"));
        assert!(!blocks[0].contains("valid_q <= 1'b0;"));
        assert!(blocks[1].contains("valid_q <= 1'b0;"));
        assert!(!blocks[1].contains("acc <= 8'd0;"));
        assert!(blocks[1].contains("end else if (tx_ready) begin"));

        // Top-level continuous assigns
        assert!(v.contains("    assign tx_valid = valid_q;\n"));
        assert!(v.contains("    assign tx_data = acc;\n"));

        // Zero `_zz_` identifiers and no unnecessary helper functions
        assert!(!v.contains("_zz_"));
        assert!(!v.contains("function "));
        assert!(v.ends_with("\nendmodule\n"));
    }

    #[test]
    fn all_four_reset_templates_and_no_reset() {
        let cases = [
            (
                "async, low",
                "rst_n",
                "always @(posedge clk or negedge rst_n) begin",
                "if (!rst_n) begin",
            ),
            (
                "async, high",
                "rst",
                "always @(posedge clk or posedge rst) begin",
                "if (rst) begin",
            ),
            (
                "sync, low",
                "rst_n",
                "always @(posedge clk) begin",
                "if (!rst_n) begin",
            ),
            (
                "sync, high",
                "rst",
                "always @(posedge clk) begin",
                "if (rst) begin",
            ),
        ];

        for (rst_spec, rst_name, expected_sens, expected_if) in cases {
            let src = format!(
                r#"
module RstTest(
    clk:   in Clock,
    {rst_name}: in Reset({rst_spec}),
    din:   in UInt<8>,
    q_rst: out UInt<8>,
    q_raw: out UInt<8>,
) {{
    domain sys(clk, {rst_name});
    reg r_rst: UInt<8> next(din) init(0);
    reg r_raw: UInt<8> next(din);
    q_rst = r_rst;
    q_raw = r_raw;
}}
"#
            );
            let v = compile_to_verilog("rst.shdl", &src);
            assert!(
                v.contains(expected_sens),
                "case `{rst_spec}` missing `{expected_sens}` in:\n{v}"
            );
            assert!(
                v.contains(expected_if),
                "case `{rst_spec}` missing `{expected_if}` in:\n{v}"
            );
            // Also verify the resetless register produces a plain `always @(posedge clk) begin` without `if`
            assert!(
                v.contains("    always @(posedge clk) begin\n        r_raw <= din;\n    end\n"),
                "case `{rst_spec}` missing clean no-reset always block in:\n{v}"
            );
        }

        // Also test a domain declared with no reset port at all
        let no_rst_src = r#"
module FreeRun(
    clk: in Clock,
    d:   in UInt<4>,
    q:   out UInt<4>,
) {
    domain free(clk);
    reg r: UInt<4> next(d);
    q = r;
}
"#;
        let v_free = compile_to_verilog("free.shdl", no_rst_src);
        assert!(v_free.contains("    always @(posedge clk) begin\n        r <= d;\n    end\n"));
        assert!(!v_free.contains("if ("));
    }

    #[test]
    fn signed_arithmetic_sext_add_ext_shr_and_negative_lit() {
        let src = r#"
module SignedUnit(
    a:     in  SInt<8>,
    b:     in  SInt<8>,
    raw:   in  Bits<8>,
    sum9:  out SInt<9>,
    sum9c: out SInt<9>,
    ext16: out SInt<16>,
    ext_c: out SInt<16>,
    asr:   out SInt<8>,
    neg_c: out SInt<8>,
    min_c: out SInt<8>,
    min4:  out SInt<4>,
    min1:  out SInt<1>,
    from_b: out SInt<8>,
    tr4:   out SInt<4>,
) {
    sum9   = a.add_ext(b);
    sum9c  = (a + b).add_ext(b);
    ext16  = a.sext(16);
    ext_c  = (a + b).sext(16);
    asr    = a >> 2;
    neg_c  = a + (-8'sd5);
    min_c  = -8'sd128;
    min4   = -4'sd8;
    min1   = -1;
    from_b = raw.as_sint();
    tr4    = a.trunc(4);
}
"#;
        let v = compile_to_verilog("signed.shdl", src);

        // Signed port declarations & column alignment
        assert!(v.contains("input  wire signed [7:0]  a,"));
        assert!(v.contains("input  wire        [7:0]  raw,"));
        assert!(v.contains("output wire signed [15:0] ext16,"));

        // Signal `.add_ext` uses $signed({a[7], a}) + $signed({b[7], b})
        assert!(v.contains("assign sum9 = $signed({a[7], a}) + $signed({b[7], b});"));
        // Complex expression `.add_ext` uses legal Verilog-2001 context-width sign extension
        assert!(v.contains("assign sum9c = ($signed(a + b) + 9'sd0) + $signed({b[7], b});"));

        // Signal `.sext(16)` uses replication of sign bit
        assert!(v.contains("assign ext16 = $signed({{8{a[7]}}, a});"));
        // Complex expression `.sext(16)` avoids illegal `(a + b)[7]`
        assert!(v.contains("assign ext_c = ($signed(a + b) + 16'sd0);"));

        // Arithmetic right shift on SInt emits `>>>`
        assert!(v.contains("assign asr = a >>> 2'd2;"));

        // Negative signed literals: `-8'sd5` stays `-8'sd5`, while SInt<W>::MIN emits two's-complement hex/bin
        assert!(v.contains("assign neg_c = a + (-8'sd5);"));
        assert!(v.contains("assign min_c = 8'sh80;"));
        assert!(v.contains("assign min4 = 4'sh8;"));
        assert!(v.contains("assign min1 = 1'sb1;"));

        // Explicit `.as_sint()` emits `$signed(raw)`
        assert!(v.contains("assign from_b = $signed(raw);"));

        // Signed `.trunc(4)` on bare signal wraps part-select in `$signed(...)`
        assert!(v.contains("assign tr4 = $signed(a[3:0]);"));
    }

    #[test]
    fn compound_slice_and_trunc_emit_deduped_verilog_functions() {
        let src = r#"
module SliceHelpers(
    a:      in  UInt<8>,
    b:      in  UInt<8>,
    sa:     in  SInt<8>,
    sb:     in  SInt<8>,
    sl1:    out Bits<4>,
    sl2:    out Bits<4>,
    bit0:   out Bool,
    tr_u:   out UInt<4>,
    tr_s:   out SInt<4>,
    cat_sl: out Bits<8>,
) {
    sl1    = (a + b)[5:2];
    sl2    = (a - b)[5:2];
    bit0   = (a + b)[0];
    tr_u   = (a + b).trunc(4);
    tr_s   = (sa + sb).trunc(4);
    cat_sl = {(a + b)[5:2], (a + b).trunc(4)};
}
"#;
        let v = compile_to_verilog("slice_helpers.shdl", src);

        // Deduplicated function definitions: (8, 5, 2), (8, 3, 0), (8, 0, 0)
        assert_eq!(v.matches("function [3:0] bits_8_5_2;").count(), 1);
        assert_eq!(v.matches("function [3:0] bits_8_3_0;").count(), 1);
        assert_eq!(v.matches("function bits_8_0_0;").count(), 1);
        assert!(v.contains(
            "    function [3:0] bits_8_5_2;\n        input [7:0] val;\n        begin\n            bits_8_5_2 = val[5:2];\n        end\n    endfunction\n"
        ));
        assert!(v.contains(
            "    function bits_8_0_0;\n        input [7:0] val;\n        begin\n            bits_8_0_0 = val[0];\n        end\n    endfunction\n"
        ));

        // Call sites preserve exact width and signedness
        assert!(v.contains("assign sl1 = bits_8_5_2(a + b);"));
        assert!(v.contains("assign sl2 = bits_8_5_2(a - b);"));
        assert!(v.contains("assign bit0 = bits_8_0_0(a + b);"));
        assert!(v.contains("assign tr_u = bits_8_3_0(a + b);"));
        assert!(v.contains("assign tr_s = $signed(bits_8_3_0(sa + sb));"));
        assert!(v.contains("assign cat_sl = {bits_8_5_2(a + b), bits_8_3_0(a + b)};"));

        // Ensure functions appear before their call sites
        let fn_pos = v.find("function [3:0] bits_8_5_2;").unwrap();
        let call_pos = v.find("assign sl1 = bits_8_5_2").unwrap();
        assert!(fn_pos < call_pos);
    }

    #[test]
    fn scalar_one_bit_index_omits_illegal_subscript() {
        let src = r#"
module ScalarBitIdx(
    x: in  Bits<1>,
    y: out Bool,
) {
    wire w: Bits<1> = x;
    y = x[0] && w[0];
}
"#;
        let v = compile_to_verilog("bit1.shdl", src);
        assert!(v.contains("assign y = x && w;"));
        assert!(!v.contains("x[0]"));
        assert!(!v.contains("w[0]"));
    }

    #[test]
    fn mul_widens_only_in_self_determined_contexts() {
        let src = r#"
module MulWidth(
    a:     in  UInt<8>,
    b:     in  UInt<8>,
    c:     in  Bits<4>,
    sa:    in  SInt<8>,
    sb:    in  SInt<8>,
    prod:  out UInt<16>,
    cat_p: out Bits<20>,
    zxt_p: out UInt<20>,
    sxt_p: out SInt<20>,
    eq_p:  out Bool,
) {
    prod  = a * b;
    cat_p = {a * b, c};
    zxt_p = (a * b).zext(20);
    sxt_p = (sa * sb).sext(20);
    eq_p  = (a * b) == (b * a);
}
"#;
        let v = compile_to_verilog("mul.shdl", src);

        // Top-level assignment to 16-bit target keeps clean `a * b`
        assert!(v.contains("assign prod = a * b;"));

        // Self-determined contexts widen operands to W1 + W2 = 16 bits
        assert!(v.contains("assign cat_p = {{{8{1'b0}}, a} * {{8{1'b0}}, b}, c};"));
        assert!(v.contains("assign zxt_p = {{4{1'b0}}, {{8{1'b0}}, a} * {{8{1'b0}}, b}};"));
        assert!(v.contains(
            "assign sxt_p = ($signed($signed({{8{sa[7]}}, sa}) * $signed({{8{sb[7]}}, sb})) + 20'sd0);"
        ));
        assert!(v.contains(
            "assign eq_p = {{8{1'b0}}, a} * {{8{1'b0}}, b} == {{8{1'b0}}, b} * {{8{1'b0}}, a};"
        ));
    }

    #[test]
    fn literal_bases_zext_unsigned_add_sub_ext_precedence_and_no_trailing_spaces() {
        let src = r#"
module ExprShowcase(
    u:    in  UInt<8>,
    v:    in  UInt<8>,
    s:    in  SInt<8>,
    en:   in  Bool,
    o_hx: out Bits<8>,
    o_bn: out Bits<4>,
    o_oc: out Bits<8>,
    o_z1: out UInt<9>,
    o_z4: out UInt<12>,
    o_ae: out UInt<9>,
    o_se: out UInt<9>,
    o_ls: out UInt<8>,
    o_un: out UInt<8>,
    o_pr: out UInt<8>,
    o_tr: out UInt<4>,
    o_cc: out Bits<12>,
    o_rp: out Bits<4>,
    o_tn: out UInt<8>,
) {
    o_hx = 8'hFF;
    o_bn = 4'b1010;
    o_oc = 8'o77;
    o_z1 = u.zext(9);
    o_z4 = u.zext(12);
    o_ae = u.add_ext(v);
    o_se = u.sub_ext(v);
    o_ls = u >> 2;
    o_un = s.as_uint();
    o_pr = (u + v) - (u - v);
    o_tr = (u + v).trunc(4);
    o_cc = {4'b0101, u};
    o_rp = {4{en}};
    o_tn = en ? u : v;
}
"#;
        let v = compile_to_verilog("exprs.shdl", src);

        assert!(v.contains("assign o_hx = 8'hFF;"));
        assert!(v.contains("assign o_bn = 4'b1010;"));
        assert!(v.contains("assign o_oc = 8'o77;"));
        assert!(v.contains("assign o_z1 = {1'b0, u};"));
        assert!(v.contains("assign o_z4 = {{4{1'b0}}, u};"));
        assert!(v.contains("assign o_ae = {1'b0, u} + {1'b0, v};"));
        assert!(v.contains("assign o_se = {1'b0, u} - {1'b0, v};"));
        assert!(v.contains("assign o_ls = u >> 2'd2;"));
        assert!(v.contains("assign o_un = $unsigned(s);"));
        assert!(v.contains("assign o_pr = u + v - (u - v);"));
        assert!(v.contains("assign o_tr = bits_8_3_0(u + v);"));
        assert!(v.contains("assign o_cc = {4'b0101, u};"));
        assert!(v.contains("assign o_rp = {4{en}};"));
        assert!(v.contains("assign o_tn = en ? u : v;"));

        // Verify zero trailing spaces on every single line
        for (i, line) in v.lines().enumerate() {
            assert!(
                !line.ends_with(' '),
                "line {} has trailing space: {:?}",
                i + 1,
                line
            );
        }
    }

    #[test]
    fn enum_localparam_and_case_statement() {
        let src = r#"
// 状态机状态
enum State : UInt<2> {
    Idle = 0,
    Run  = 1,
    Done = 2,
}

module FsmCtrl(
    clk:   in  Clock,
    rst_n: in  Reset(async, low),
    start: in  Bool,
    busy:  out Bool,
) {
    domain sys(clk, rst_n);
    reg state: State init(State::Idle);

    area fsm {
        // 状态跳转
        match state {
            State::Idle => {
                if start {
                    state = State::Run;
                }
            }
            State::Run => {
                state = State::Done;
            }
            _ => {
                state = State::Idle;
            }
        }
    }

    area out_dec {
        busy = false;
        match state {
            State::Run => {
                busy = true;
            }
            _ => {
                busy = false;
            }
        }
    }
}
"#;
        let v = compile_to_verilog("fsm.shdl", src);

        // Enum comments and aligned localparams
        assert!(v.contains("    // 状态机状态\n"));
        assert!(v.contains("    localparam [1:0] STATE_IDLE = 2'd0;\n"));
        assert!(v.contains("    localparam [1:0] STATE_RUN  = 2'd1;\n"));
        assert!(v.contains("    localparam [1:0] STATE_DONE = 2'd2;\n"));

        // Output port driven in CombBlockIr is declared `output reg `
        assert!(v.contains("    output reg  busy\n"));

        // Reset uses symbolic enum name, never raw numbers
        assert!(v.contains("state <= STATE_IDLE;"));

        // Case statement uses symbolic names + default
        assert!(v.contains("case (state)"));
        assert!(v.contains("STATE_IDLE: begin"));
        assert!(v.contains("STATE_RUN: state <= STATE_DONE;"));
        assert!(v.contains("default: state <= STATE_IDLE;"));
        assert!(v.contains("endcase"));

        // Comb block uses blocking `=`
        assert!(v.contains("    always @(*) begin\n        busy = 1'b0;\n"));
    }

    #[test]
    fn native_2d_array_and_reset_expansion() {
        let src = r#"
module RegFile(
    clk:   in  Clock,
    rst_n: in  Reset(async, low),
    we:    in  Bool,
    waddr: in  UInt<2>,
    wdata: in  UInt<8>,
    raddr: in  UInt<2>,
    rdata: out UInt<8>,
) {
    domain sys(clk, rst_n);
    reg mem: Vec<UInt<8>, 4> init(0);

    area write_port {
        if we {
            mem[waddr] = wdata;
        }
    }

    rdata = mem[raddr];
}
"#;
        let v = compile_to_verilog("reg_file.shdl", src);

        assert!(v.contains("    reg [7:0] mem [0:3];\n"));
        assert!(v.contains("            mem[0] <= 8'd0;\n"));
        assert!(v.contains("            mem[1] <= 8'd0;\n"));
        assert!(v.contains("            mem[2] <= 8'd0;\n"));
        assert!(v.contains("            mem[3] <= 8'd0;\n"));
        assert!(v.contains(
            "            if (we) begin\n                mem[waddr] <= wdata;\n            end\n"
        ));
        assert!(v.contains("    assign rdata = mem[raddr];\n"));
    }

    #[test]
    fn submodule_instantiation_alignment_and_zero_port_module() {
        let src = r#"
module Leaf(
    clk: in Clock,
    d:   in UInt<8>,
    q:   out UInt<8>,
) {
    domain sys(clk);
    reg r: UInt<8> next(d);
    q = r;
}

module Top(
    clk: in Clock,
    din: in UInt<8>,
    dout: out UInt<8>,
) {
    // 叶子子模块实例
    inst u_leaf = Leaf(
        clk = clk,
        d   = din,
        q   = dout,
    );
}
"#;
        let v = compile_to_verilog("hier.shdl", src);
        assert!(v.contains("    // 叶子子模块实例\n    Leaf u_leaf (\n"));
        assert!(v.contains("        .clk (clk),\n"));
        assert!(v.contains("        .d   (din),\n"));
        assert!(v.contains("        .q   (dout)\n    );\n"));

        // Zero-port module
        let empty_src = "module Empty() {}\n";
        let v_empty = compile_to_verilog("empty.shdl", empty_src);
        assert!(v_empty.contains("module Empty;\n"));
        assert!(v_empty.ends_with("\nendmodule\n"));
    }

    #[test]
    fn mul_operand_width_isolation_prevents_context_bleeding() {
        let src = r#"
module MulIsolation(
    a:     in  UInt<8>,
    b:     in  UInt<8>,
    c:     in  UInt<8>,
    sa:    in  SInt<8>,
    sb:    in  SInt<8>,
    sc:    in  SInt<8>,
    bare:  out UInt<16>,
    add_m: out UInt<16>,
    not_m: out UInt<16>,
    shl_m: out UInt<16>,
    s_add: out SInt<16>,
) {
    bare  = a * b;
    add_m = (a + b) * c;
    not_m = (~a) * b;
    shl_m = (a << 1) * b;
    s_add = (sa + sb) * sc;
}
"#;
        let v = compile_to_verilog("mul_iso.shdl", src);
        assert!(v.contains("assign bare = a * b;"));
        assert!(v.contains("assign add_m = {{8{1'b0}}, a + b} * c;"));
        assert!(v.contains("assign not_m = {{8{1'b0}}, ~a} * b;"));
        assert!(v.contains("assign shl_m = {{8{1'b0}}, a << 1'd1} * b;"));
        assert!(v.contains("assign s_add = ($signed(sa + sb) + 16'sd0) * sc;"));
    }

    #[test]
    fn sint1_index_and_slice_wrap_in_unsigned() {
        let src = r#"
module SintOneBit(
    s1:   in  SInt<1>,
    idx0: out Bool,
    sl0:  out Bits<1>,
) {
    idx0 = s1[0];
    sl0  = s1[0:0];
}
"#;
        let v = compile_to_verilog("sint1.shdl", src);
        assert!(v.contains("assign idx0 = $unsigned(s1);"));
        assert!(v.contains("assign sl0 = $unsigned(s1);"));
        assert!(!v.contains("s1[0]"));
    }

    #[test]
    fn slice_helper_name_avoids_module_namespace_collisions() {
        let src = r#"
module HelperCollision(
    a:           in  UInt<8>,
    b:           in  UInt<8>,
    bits_8_3_0:  in  UInt<4>,
    out_val:     out UInt<4>,
) {
    wire bits_8_3_0_fn: UInt<4> = bits_8_3_0;
    out_val = (a + b).trunc(4) + bits_8_3_0_fn;
}
"#;
        let v = compile_to_verilog("collision.shdl", src);
        assert!(v.contains("    function [3:0] bits_8_3_0_fn2;\n"));
        assert!(v.contains("assign out_val = bits_8_3_0_fn2(a + b) + bits_8_3_0_fn;"));
    }

    #[test]
    fn width_128_uint_and_sint_min_literals() {
        let src = r#"
module Wide128(
    u_out: out UInt<128>,
    s_min: out SInt<128>,
) {
    u_out = 128'hFFFF_FFFF_FFFF_FFFF_FFFF_FFFF_FFFF_FFFF;
    s_min = -128'sd170141183460469231731687303715884105728;
}
"#;
        let v = compile_to_verilog("wide128.shdl", src);
        assert!(v.contains("output wire        [127:0] u_out,"));
        assert!(v.contains("output wire signed [127:0] s_min"));
        assert!(v.contains("assign u_out = 128'hFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFF;"));
        assert!(v.contains("assign s_min = 128'sh80000000000000000000000000000000;"));
    }

    #[test]
    fn empty_areas_trailing_comment_whitespace_and_commented_else_chains() {
        let src = concat!(
            "// Module comment with trailing spaces   \n",
            "module MiscEdge(\n",
            "    c1:  in  Bool,\n",
            "    c2:  in  Bool,\n",
            "    res: out UInt<4>,\n",
            ") {\n",
            "    // Named empty area comment   \t\n",
            "    area empty_named {}\n",
            "    area {}\n",
            "    // Commented else/else-if chain   \n",
            "    area branch_test {\n",
            "        if c1 {\n",
            "            res = 1;\n",
            "        }\n",
            "        // second branch   \n",
            "        else if c2 {\n",
            "            res = 2;\n",
            "        }\n",
            "        // fallback branch   \n",
            "        else {\n",
            "            res = 0;\n",
            "        }\n",
            "    }\n",
            "}\n",
        );
        let v = compile_to_verilog("misc_edge.shdl", src);

        assert!(v.contains("// Module comment with trailing spaces\nmodule MiscEdge ("));
        assert!(v.contains("    // Area: empty_named — Named empty area comment\n"));
        assert!(v.contains("    // Area: branch_test — Commented else/else-if chain\n"));
        assert!(v.contains("        end\n        // second branch\n        else if (c2) begin\n"));
        assert!(v.contains("        end\n        // fallback branch\n        else begin\n"));

        for (i, line) in v.lines().enumerate() {
            assert!(
                !line.ends_with(' ') && !line.ends_with('\t'),
                "line {} has trailing whitespace: {:?}",
                i + 1,
                line
            );
        }
    }
}
