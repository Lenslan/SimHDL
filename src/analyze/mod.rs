pub mod cdc;
pub mod comb_loop;
pub mod drivers;
pub mod names;

use crate::diag::DiagnosticBag;
use crate::ir::DesignIr;
use crate::span::Span;

/// Orders two spans deterministically in source order `(first, second)`.
pub(crate) fn order_spans(a: Span, b: Span) -> (Span, Span) {
    if (a.file.0, a.start, a.end) <= (b.file.0, b.start, b.end) {
        (a, b)
    } else {
        (b, a)
    }
}

/// Runs all static checks over an elaborated `DesignIr`:
/// - `drivers`: multi-driver (`E201`), input port write (`E601`), undriven (`E301`), latch (`E302`)
/// - `comb_loop`: intra-module and cross-submodule combinational loops (`E401`)
/// - `cdc`: multi-clock-domain crossing violations (`E501`)
/// - `names`: Verilog-2001 reserved words (`E605`) and flattened identifier collisions (`E606`)
pub fn analyze_design(design: &DesignIr, diags: &mut DiagnosticBag) {
    drivers::check_drivers(design, diags);
    comb_loop::check_comb_loops(design, diags);
    cdc::check_cdc(design, diags);
    names::check_names(design, diags);
}
