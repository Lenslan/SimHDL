use std::collections::HashMap;

use crate::analyze::order_spans;
use crate::diag::{Diagnostic, DiagnosticBag};
use crate::ir::{enum_localparam_name, DesignIr, ModuleIr};
use crate::span::Span;

/// Complete sorted IEEE 1364-2001 (Verilog-2001) reserved keyword list (Annex B, 123 keywords).
const VERILOG_2001_KEYWORDS: &[&str] = &[
    "always",
    "and",
    "assign",
    "automatic",
    "begin",
    "buf",
    "bufif0",
    "bufif1",
    "case",
    "casex",
    "casez",
    "cell",
    "cmos",
    "config",
    "deassign",
    "default",
    "defparam",
    "design",
    "disable",
    "edge",
    "else",
    "end",
    "endcase",
    "endconfig",
    "endfunction",
    "endgenerate",
    "endmodule",
    "endprimitive",
    "endspecify",
    "endtable",
    "endtask",
    "event",
    "for",
    "force",
    "forever",
    "fork",
    "function",
    "generate",
    "genvar",
    "highz0",
    "highz1",
    "if",
    "ifnone",
    "incdir",
    "include",
    "initial",
    "inout",
    "input",
    "instance",
    "integer",
    "join",
    "large",
    "liblist",
    "library",
    "localparam",
    "macromodule",
    "medium",
    "module",
    "nand",
    "negedge",
    "nmos",
    "nor",
    "noshowcancelled",
    "not",
    "notif0",
    "notif1",
    "or",
    "output",
    "parameter",
    "pmos",
    "posedge",
    "primitive",
    "pull0",
    "pull1",
    "pulldown",
    "pullup",
    "pulsestyle_ondetect",
    "pulsestyle_onevent",
    "rcmos",
    "real",
    "realtime",
    "reg",
    "release",
    "repeat",
    "rnmos",
    "rpmos",
    "rtran",
    "rtranif0",
    "rtranif1",
    "scalared",
    "showcancelled",
    "signed",
    "small",
    "specify",
    "specparam",
    "strong0",
    "strong1",
    "supply0",
    "supply1",
    "table",
    "task",
    "time",
    "tran",
    "tranif0",
    "tranif1",
    "tri",
    "tri0",
    "tri1",
    "triand",
    "trior",
    "trireg",
    "unsigned",
    "use",
    "vectored",
    "wait",
    "wand",
    "weak0",
    "weak1",
    "while",
    "wire",
    "wor",
    "xnor",
    "xor",
];

/// Returns `true` if `ident` is an IEEE 1364-2001 Verilog reserved keyword.
pub fn is_verilog_keyword(ident: &str) -> bool {
    VERILOG_2001_KEYWORDS.binary_search(&ident).is_ok()
}

/// Checks Verilog-2001 reserved keywords (`E605`) and duplicate flattened identifiers (`E606`)
/// across all modules in `design`.
pub fn check_names(design: &DesignIr, diags: &mut DiagnosticBag) {
    let mut seen_modules: HashMap<&str, Span> = HashMap::new();

    for module in &design.modules {
        if is_verilog_keyword(&module.name) {
            diags.push(
                Diagnostic::error(
                    "E605",
                    format!(
                        "module name `{}` is a Verilog-2001 reserved keyword",
                        module.name
                    ),
                    module.span,
                )
                .with_primary_label("reserved Verilog-2001 keyword"),
            );
        }

        if let Some(&prev_span) = seen_modules.get(module.name.as_str()) {
            let (first, second) = order_spans(prev_span, module.span);
            diags.push(
                Diagnostic::error(
                    "E606",
                    format!("duplicate Verilog module name `{}`", module.name),
                    second,
                )
                .with_primary_label("duplicate module name here")
                .with_secondary_label(first, "first declared here"),
            );
        } else {
            seen_modules.insert(module.name.as_str(), module.span);
        }

        check_module_names(module, diags);
    }
}

fn check_module_names(module: &ModuleIr, diags: &mut DiagnosticBag) {
    let mut namespace: HashMap<String, (&'static str, Span)> = HashMap::new();

    // 0. Module parameters
    for param in &module.params {
        check_ident(
            &param.name,
            "parameter",
            param.span,
            &module.name,
            &mut namespace,
            diags,
        );
    }

    // 1. Module ports
    for port in &module.ports {
        check_ident(
            &port.name,
            "port",
            port.span,
            &module.name,
            &mut namespace,
            diags,
        );
    }

    // 2. Internal signals (wires and regs)
    for sig in &module.signals {
        check_ident(
            &sig.name,
            "signal",
            sig.span,
            &module.name,
            &mut namespace,
            diags,
        );
    }

    // 3. Enum localparam names
    for en in &module.enums {
        for (variant, _) in &en.variants {
            let lp_name = enum_localparam_name(&en.name, variant);
            check_ident(
                &lp_name,
                "enum localparam",
                en.span,
                &module.name,
                &mut namespace,
                diags,
            );
        }
    }

    // 4. Submodule instance names
    for inst in &module.instances {
        check_ident(
            &inst.name,
            "instance",
            inst.span,
            &module.name,
            &mut namespace,
            diags,
        );
    }
}

fn check_ident(
    name: &str,
    kind: &'static str,
    span: Span,
    module_name: &str,
    namespace: &mut HashMap<String, (&'static str, Span)>,
    diags: &mut DiagnosticBag,
) {
    if is_verilog_keyword(name) {
        diags.push(
            Diagnostic::error(
                "E605",
                format!(
                    "{kind} name `{name}` in module `{module_name}` is a Verilog-2001 reserved keyword"
                ),
                span,
            )
            .with_primary_label("reserved Verilog-2001 keyword"),
        );
    }

    if let Some(&(prev_kind, prev_span)) = namespace.get(name) {
        let (first, second) = order_spans(prev_span, span);
        let (first_kind, second_kind) = if first == prev_span {
            (prev_kind, kind)
        } else {
            (kind, prev_kind)
        };
        diags.push(
            Diagnostic::error(
                "E606",
                format!(
                    "duplicate flattened identifier `{name}` in module `{module_name}`"
                ),
                second,
            )
            .with_primary_label(format!("duplicate {second_kind} `{name}` here"))
            .with_secondary_label(first, format!("first declared as {first_kind} here")),
        );
    } else {
        namespace.insert(name.to_string(), (kind, span));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verilog_keyword_table_is_strictly_sorted_and_complete() {
        for pair in VERILOG_2001_KEYWORDS.windows(2) {
            assert!(
                pair[0] < pair[1],
                "keyword table out of order: {:?} >= {:?}",
                pair[0],
                pair[1]
            );
        }
        assert_eq!(VERILOG_2001_KEYWORDS.len(), 123);
        assert!(is_verilog_keyword("always"));
        assert!(is_verilog_keyword("assign"));
        assert!(is_verilog_keyword("output"));
        assert!(is_verilog_keyword("localparam"));
        assert!(is_verilog_keyword("posedge"));
        assert!(is_verilog_keyword("signed"));
        assert!(is_verilog_keyword("pulsestyle_ondetect"));
        assert!(is_verilog_keyword("xor"));
        assert!(!is_verilog_keyword("OUTPUT"));
        assert!(!is_verilog_keyword("acc_ctrl"));
    }
}
