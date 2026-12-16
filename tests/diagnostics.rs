use std::collections::HashMap;

use simhdl::analyze::analyze_design;
use simhdl::diag::DiagnosticBag;
use simhdl::elaborate::elaborate_program;
use simhdl::loader::load_from_str;
use simhdl::span::SourceMap;

struct PipelineOutput {
    sm: SourceMap,
    diags: DiagnosticBag,
}

impl PipelineOutput {
    fn codes(&self) -> Vec<&'static str> {
        self.diags.items().iter().map(|d| d.code).collect()
    }

    fn rendered(&self) -> String {
        self.diags.render_all(&self.sm)
    }

    fn has_errors(&self) -> bool {
        self.diags.has_errors()
    }
}

/// Runs the full load -> elaborate -> analyze pipeline on an in-memory `.shdl` source.
fn run_pipeline(name: &str, src: &str) -> PipelineOutput {
    let mut sm = SourceMap::new();
    let mut diags = DiagnosticBag::new();
    let program = load_from_str(name, src, &HashMap::new(), &mut sm, &mut diags);
    if !diags.has_errors() {
        if let Some(design) = elaborate_program(&program, &sm, None, &mut diags) {
            analyze_design(&design, &mut diags);
        }
    }
    PipelineOutput { sm, diags }
}

// =============================================================================
// E1xx: Type, width, literal overflow, slice, removed methods, and area access
// =============================================================================

#[test]
fn e101_type_mismatch_reports_exact_code_and_line() {
    let src = "\
module Top(
    a: in UInt<8>,
    b: in SInt<8>,
    y: out UInt<9>,
) {
    y = a + b;
}
";
    let out = run_pipeline("e101.shdl", src);
    assert!(out.has_errors());
    assert_eq!(out.codes(), vec!["E101"]);
    let text = out.rendered();
    assert!(text.contains("error[E101]"), "got:\n{text}");
    assert!(text.contains("e101.shdl:6:"), "got:\n{text}");
}

#[test]
fn e102_width_mismatch_reports_exact_code_and_line() {
    let src = "\
module Top(
    a: in UInt<8>,
    b: in UInt<16>,
    y: out UInt<17>,
) {
    y = a + b;
}
";
    let out = run_pipeline("e102.shdl", src);
    assert!(out.has_errors());
    assert_eq!(out.codes(), vec!["E102"]);
    let text = out.rendered();
    assert!(text.contains("error[E102]"), "got:\n{text}");
    assert!(text.contains("e102.shdl:6:"), "got:\n{text}");
}

#[test]
fn e102_add_sub_w_plus_1_requires_explicit_narrowing() {
    // `+` and `-` return W+1 bits; assigning to a W-bit output without
    // `.trunc(W)` / `.resize(W)` / `.sat(W)` / `.round(W)` must emit E102.
    let bad_src = "\
module Top(
    a: in UInt<8>,
    b: in UInt<8>,
    y: out UInt<8>,
    z: out UInt<8>,
) {
    y = a + b;
    z = a - b;
}
";
    let bad = run_pipeline("e102_add_w1.shdl", bad_src);
    assert!(bad.has_errors());
    assert_eq!(bad.codes(), vec!["E102", "E102"]);
    let text = bad.rendered();
    assert!(text.contains("e102_add_w1.shdl:7:"), "got:\n{text}");
    assert!(text.contains("e102_add_w1.shdl:8:"), "got:\n{text}");

    // Explicitly narrowing via `.trunc` / `.resize` / `.sat` / `.round` passes cleanly.
    let ok_src = "\
module Top(
    a:  in  UInt<8>,
    b:  in  UInt<8>,
    y1: out UInt<8>,
    y2: out UInt<8>,
    y3: out UInt<8>,
    y4: out UInt<8>,
) {
    y1 = (a + b).trunc(8);
    y2 = (a + b).resize(8);
    y3 = (a + b).sat(8);
    y4 = (a + b).round(8);
}
";
    let ok = run_pipeline("ok_add_narrow.shdl", ok_src);
    assert!(!ok.has_errors(), "unexpected errors:\n{}", ok.rendered());
}

#[test]
fn e103_literal_overflow_reports_exact_code_and_line() {
    let src = "\
module Top(
    clk: in Clock,
    rst_n: in Reset(async, low),
    y: out UInt<4>,
) {
    domain sys(clk, rst_n);
    cnt: UInt<4> init(16);
    y = cnt;
}
";
    let out = run_pipeline("e103.shdl", src);
    assert!(out.has_errors());
    assert_eq!(out.codes(), vec!["E103"]);
    let text = out.rendered();
    assert!(text.contains("error[E103]"), "got:\n{text}");
    assert!(text.contains("e103.shdl:7:"), "got:\n{text}");
}

#[test]
fn e105_slice_out_of_bounds_reports_exact_code_and_line() {
    let src = "\
module Top(
    a: in UInt<8>,
    y: out Bits<9>,
) {
    y = a[8:0];
}
";
    let out = run_pipeline("e105.shdl", src);
    assert!(out.has_errors());
    assert_eq!(out.codes(), vec!["E105"]);
    let text = out.rendered();
    assert!(text.contains("error[E105]"), "got:\n{text}");
    assert!(text.contains("e105.shdl:5:"), "got:\n{text}");
}

#[test]
fn e106_removed_methods_zext_sext_add_ext_sub_ext_report_error() {
    let src = "\
module Top(
    u:  in  UInt<8>,
    s:  in  SInt<8>,
    y1: out UInt<16>,
    y2: out SInt<16>,
    y3: out UInt<9>,
    y4: out UInt<9>,
) {
    y1 = u.zext(16);
    y2 = s.sext(16);
    y3 = u.add_ext(u);
    y4 = u.sub_ext(u);
}
";
    let out = run_pipeline("e106_removed.shdl", src);
    assert!(out.has_errors());
    assert_eq!(out.codes(), vec!["E106", "E106", "E106", "E106"]);
    let text = out.rendered();
    assert!(text.contains("e106_removed.shdl:9:"), "got:\n{text}");
    assert!(text.contains("e106_removed.shdl:10:"), "got:\n{text}");
    assert!(text.contains("e106_removed.shdl:11:"), "got:\n{text}");
    assert!(text.contains("e106_removed.shdl:12:"), "got:\n{text}");
}

#[test]
fn area_external_field_access_passes_and_unknown_field_reports_error() {
    let ok_src = "\
module Top(
    clk:   in  Clock,
    rst_n: in  Reset(async, low),
    en:    in  Bool,
    din:   in  UInt<8>,
    flag:  out Bool,
    q:     out UInt<8>,
) {
    domain sys(clk, rst_n);
    acc: UInt<8> init(0);

    area acc_ctrl {
        is_max = (acc == 100);
        if en {
            if is_max {
                acc = 0;
            } else {
                acc = (acc + din).trunc(8);
            }
        }
    }

    flag = acc_ctrl.is_max;
    q    = acc;
}
";
    let ok = run_pipeline("ok_area_access.shdl", ok_src);
    assert!(!ok.has_errors(), "unexpected errors:\n{}", ok.rendered());

    let bad_src = "\
module Top(
    a: in  UInt<8>,
    y: out Bool,
) {
    area acc_ctrl {
        is_max = (a == 100);
    }
    y = acc_ctrl.nope;
}
";
    let bad = run_pipeline("bad_area_access.shdl", bad_src);
    assert!(bad.has_errors());
    assert_eq!(bad.codes(), vec!["E101"]);
    let text = bad.rendered();
    assert!(text.contains("area `acc_ctrl` has no signal `nope`"), "got:\n{text}");
    assert!(text.contains("bad_area_access.shdl:8:"), "got:\n{text}");
}

// =============================================================================
// E201: Multi-driver checks (dual spans + 2B top-level sequential override)
// =============================================================================

#[test]
fn e201_multi_driver_across_areas_renders_dual_spans() {
    let src = "\
module Top(
    a: in UInt<8>,
    b: in UInt<8>,
    y: out UInt<8>,
) {
    area drv1 {
        y = a;
    }
    area drv2 {
        y = b;
    }
}
";
    let out = run_pipeline("e201.shdl", src);
    assert!(out.has_errors());
    assert_eq!(out.codes(), vec!["E201"]);
    let diag = &out.diags.items()[0];
    assert_eq!(diag.labels.len(), 2, "expected primary + secondary label");
    assert!(diag.labels[0].primary);
    assert!(!diag.labels[1].primary);

    let text = out.rendered();
    assert!(text.contains("error[E201]"), "got:\n{text}");
    assert!(text.contains("e201.shdl:7:"), "missing first driver line:\n{text}");
    assert!(text.contains("e201.shdl:10:"), "missing second driver line:\n{text}");
}

#[test]
fn e201_multi_driver_reg_next_plus_area_and_submodule_output() {
    let src = "\
module Pass(
    din: in UInt<8>,
    dout: out UInt<8>,
) {
    dout = din;
}

module Top(
    clk: in Clock,
    rst_n: in Reset(async, low),
    din: in UInt<8>,
    y: out UInt<8>,
    z: out UInt<8>,
) {
    domain sys(clk, rst_n);
    r: UInt<8> next(din) init(0);
    area dup_reg {
        r = din;
    }
    inst u_pass = Pass(
        din = din,
        dout = y,
    );
    y = din;
    z = r;
}
";
    let out = run_pipeline("e201_sub.shdl", src);
    assert!(out.has_errors());
    assert_eq!(out.codes(), vec!["E201", "E201"]);
    let text = out.rendered();
    assert!(text.contains("e201_sub.shdl:16:"), "missing reg next span:\n{text}");
    assert!(text.contains("e201_sub.shdl:18:"), "missing area reg write span:\n{text}");
    assert!(text.contains("e201_sub.shdl:22:"), "missing inst out binding span:\n{text}");
    assert!(text.contains("e201_sub.shdl:24:"), "missing top assign span:\n{text}");
}

#[test]
fn consecutive_top_level_ifs_pass_without_e201_while_cross_area_and_sub_collision_fail() {
    // Item 13 (2B): consecutive top-level `if` statements driving the same signal
    // merge cleanly into a single always block (bottom overrides top), zero E201.
    let ok_src = "\
bundle Handshake<W: usize = 8> {
    valid: out Bool,
    ready: in  Bool,
    data:  out UInt<W>,
}

module Top(
    clk:   in     Clock,
    rst_n: in     Reset(async, low),
    en:    in     Bool,
    tx:    master Handshake<8>,
) {
    domain sys(clk, rst_n);
    valid_q: Bool init(false);

    if en {
        valid_q = true;
    }
    if tx.ready {
        valid_q = false;
    }

    tx.valid = valid_q;
    tx.data  = 0;
}
";
    let ok = run_pipeline("ok_top_ifs.shdl", ok_src);
    assert!(!ok.has_errors(), "unexpected errors:\n{}", ok.rendered());

    // Cross-area and two-submodule output collisions MUST still emit E201.
    let bad_src = "\
module Buf(
    din:  in  Bool,
    dout: out Bool,
) {
    dout = din;
}

module Top(
    clk:   in  Clock,
    rst_n: in  Reset(async, low),
    en:    in  Bool,
    clr:   in  Bool,
    a:     in  Bool,
    b:     in  Bool,
    q:     out Bool,
    y:     out Bool,
) {
    domain sys(clk, rst_n);
    valid_q: Bool init(false);

    area set_blk {
        if en {
            valid_q = true;
        }
    }
    area clr_blk {
        if clr {
            valid_q = false;
        }
    }

    inst u1 = Buf(din = a, dout = y);
    inst u2 = Buf(din = b, dout = y);
    q = valid_q;
}
";
    let bad = run_pipeline("e201_still_caught.shdl", bad_src);
    assert!(bad.has_errors());
    assert_eq!(bad.codes(), vec!["E201", "E201"]);
}

#[test]
fn single_block_default_and_override_is_allowed_without_e201() {
    let src = "\
module Top(
    clk: in Clock,
    rst_n: in Reset(async, low),
    en: in Bool,
    din: in UInt<8>,
    y: out UInt<8>,
    q: out UInt<8>,
) {
    domain sys(clk, rst_n);
    acc: UInt<8> init(0);
    arr: Vec<UInt<8>, 2>;
    arr[0] = din;
    arr[1] = acc;

    area comb_ok {
        y = arr[0];
        if en {
            y = arr[1];
        }
    }
    area seq_ok {
        acc = acc;
        if en {
            acc = din;
        }
    }
    q = acc;
}
";
    let out = run_pipeline("ok_drivers.shdl", src);
    assert!(!out.has_errors(), "unexpected errors:\n{}", out.rendered());
}

// =============================================================================
// E301 & E302: Undriven signals/ports and combinational latch checks
// =============================================================================

#[test]
fn e301_undriven_wire_output_port_and_submodule_input_port() {
    let src = "\
module Sub(
    din: in UInt<8>,
    dout: out UInt<8>,
) {
    dout = din;
}

module Top(
    y: out UInt<8>,
) {
    floating: UInt<8>;
    inst u_sub = Sub();
}
";
    let out = run_pipeline("e301.shdl", src);
    assert!(out.has_errors());
    assert_eq!(out.codes(), vec!["E301", "E301", "E301"]);
    let text = out.rendered();
    assert!(text.contains("e301.shdl:9:"), "missing undriven output port line:\n{text}");
    assert!(text.contains("e301.shdl:11:"), "missing undriven wire line:\n{text}");
    assert!(text.contains("e301.shdl:12:"), "missing undriven sub input line:\n{text}");
}

#[test]
fn e302_combinational_latch_from_if_without_else() {
    let src = "\
module Top(
    en: in Bool,
    din: in UInt<8>,
    dout: out UInt<8>,
) {
    area latch_if {
        if en {
            dout = din;
        }
    }
}
";
    let out = run_pipeline("e302_if.shdl", src);
    assert!(out.has_errors());
    assert_eq!(out.codes(), vec!["E302"]);
    let text = out.rendered();
    assert!(text.contains("error[E302]"), "got:\n{text}");
    assert!(text.contains("e302_if.shdl:8:"), "got:\n{text}");
}

#[test]
fn e302_combinational_latch_from_non_exhaustive_match_and_clean_exhaustive_pass() {
    let bad_src = "\
enum FsmState : UInt<2> {
    Idle = 0,
    Run  = 1,
    Done = 2,
}

module Top(
    st: in FsmState,
    dout: out UInt<8>,
) {
    area latch_match {
        match st {
            FsmState::Idle => { dout = 0; }
            FsmState::Run  => { dout = 1; }
        }
    }
}
";
    let bad = run_pipeline("e302_match.shdl", bad_src);
    assert!(bad.has_errors());
    assert_eq!(bad.codes(), vec!["E302"]);
    let text = bad.rendered();
    assert!(text.contains("error[E302]"), "got:\n{text}");
    assert!(text.contains("e302_match.shdl:13:"), "got:\n{text}");

    // Covering all variants without `_` must pass cleanly.
    let ok_all_variants = "\
enum FsmState : UInt<2> {
    Idle = 0,
    Run  = 1,
    Done = 2,
}

module Top(
    st: in FsmState,
    dout: out UInt<8>,
) {
    area full_match {
        match st {
            FsmState::Idle => { dout = 0; }
            FsmState::Run  => { dout = 1; }
            FsmState::Done => { dout = 2; }
        }
    }
}
";
    let ok1 = run_pipeline("ok_match_all.shdl", ok_all_variants);
    assert!(!ok1.has_errors(), "unexpected errors:\n{}", ok1.rendered());

    // Covering partial variants with `_` wildcard must also pass cleanly.
    let ok_wildcard = "\
enum FsmState : UInt<2> {
    Idle = 0,
    Run  = 1,
    Done = 2,
}

module Top(
    st: in FsmState,
    dout: out UInt<8>,
) {
    area wild_match {
        match st {
            FsmState::Idle => { dout = 0; }
            _              => { dout = 1; }
        }
    }
}
";
    let ok2 = run_pipeline("ok_match_wild.shdl", ok_wildcard);
    assert!(!ok2.has_errors(), "unexpected errors:\n{}", ok2.rendered());
}

// =============================================================================
// E401: Intra-module and cross-submodule combinational loops
// =============================================================================

#[test]
fn e401_intra_module_comb_loop_reports_full_cycle_path() {
    let src = "\
module Top(
    y: out UInt<8>,
) {
    a: UInt<8>;
    b: UInt<8>;
    c: UInt<8>;
    a = c;
    b = a;
    c = b;
    y = c;
}
";
    let out = run_pipeline("e401_intra.shdl", src);
    assert!(out.has_errors());
    assert_eq!(out.codes(), vec!["E401"]);
    let text = out.rendered();
    assert!(text.contains("error[E401]"), "got:\n{text}");
    assert!(
        text.contains("a -> b -> c -> a"),
        "expected full cycle path `a -> b -> c -> a`, got:\n{text}"
    );
    assert!(text.contains("e401_intra.shdl:7:"), "got:\n{text}");
}

#[test]
fn e401_cross_submodule_comb_loop_and_registered_submodule_break() {
    let bad_src = "\
module PassComb(
    din: in UInt<8>,
    dout: out UInt<8>,
) {
    dout = din;
}

module Top(
    y: out UInt<8>,
) {
    x: UInt<8>;
    w: UInt<8>;
    inst u_pass = PassComb(
        din = w,
        dout = x,
    );
    w = x;
    y = x;
}
";
    let bad = run_pipeline("e401_sub.shdl", bad_src);
    assert!(bad.has_errors());
    assert_eq!(bad.codes(), vec!["E401"]);
    let text = bad.rendered();
    assert!(text.contains("error[E401]"), "got:\n{text}");
    assert!(
        text.contains("w -> x -> w"),
        "expected cycle chain `w -> x -> w`, got:\n{text}"
    );
    assert!(text.contains("e401_sub.shdl:17:"), "got:\n{text}");

    // Registered child breaks the combinational path -> zero errors!
    let ok_src = "\
module PassReg(
    clk: in Clock,
    rst_n: in Reset(async, low),
    din: in UInt<8>,
    dout: out UInt<8>,
) {
    domain sys(clk, rst_n);
    q: UInt<8> next(din) init(0);
    dout = q;
}

module Top(
    clk: in Clock,
    rst_n: in Reset(async, low),
    y: out UInt<8>,
) {
    x: UInt<8>;
    w: UInt<8>;
    inst u_reg = PassReg(
        clk = clk,
        rst_n = rst_n,
        din = w,
        dout = x,
    );
    w = (x + 1).trunc(8);
    y = x;
}
";
    let ok = run_pipeline("e401_reg_ok.shdl", ok_src);
    assert!(!ok.has_errors(), "unexpected errors:\n{}", ok.rendered());
}

// =============================================================================
// E501: Clock domain crossing checks (violation + clean `cdc_sync` pass)
// =============================================================================

#[test]
fn e501_cdc_violation_and_clean_cdc_sync_pass() {
    let bad_src = "\
module Top(
    clk_a: in Clock,
    rst_a: in Reset(async, low),
    clk_b: in Clock,
    rst_b: in Reset(async, low),
    din: in Bool,
    dout: out Bool,
) {
    domain dom_a(clk_a, rst_a);
    domain dom_b(clk_b, rst_b);

    on dom_a {
        src_q: Bool next(din) init(false);
    }

    src_comb = !src_q;

    on dom_b {
        dst_q: Bool next(src_comb) init(false);
    }

    dout = dst_q;
}
";
    let bad = run_pipeline("e501_bad.shdl", bad_src);
    assert!(bad.has_errors());
    assert_eq!(bad.codes(), vec!["E501"]);
    let text = bad.rendered();
    assert!(text.contains("error[E501]"), "got:\n{text}");
    assert!(text.contains("dom_a"), "got:\n{text}");
    assert!(text.contains("dom_b"), "got:\n{text}");
    assert!(text.contains("e501_bad.shdl:19:"), "got:\n{text}");

    // Using `cdc_sync(...)` explicitly must pass cleanly with zero errors.
    let ok_src = "\
module Top(
    clk_a: in Clock,
    rst_a: in Reset(async, low),
    clk_b: in Clock,
    rst_b: in Reset(async, low),
    din: in Bool,
    dout: out Bool,
) {
    domain dom_a(clk_a, rst_a);
    domain dom_b(clk_b, rst_b);

    on dom_a {
        src_q: Bool next(din) init(false);
    }

    on dom_b {
        sync_d1: Bool next(cdc_sync(src_q)) init(false);
        sync_d2: Bool next(sync_d1) init(false);
    }

    dout = sync_d2;
}
";
    let ok = run_pipeline("e501_ok.shdl", ok_src);
    assert!(!ok.has_errors(), "unexpected errors:\n{}", ok.rendered());
}

// =============================================================================
// E6xx: Direction, clock domain, reset, Verilog keywords, and flattened collisions
// =============================================================================

#[test]
fn e601_writing_to_module_input_port() {
    let src = "\
module Top(
    din: in UInt<8>,
    dout: out UInt<8>,
) {
    din = 0;
    dout = din;
}
";
    let out = run_pipeline("e601.shdl", src);
    assert!(out.has_errors());
    assert_eq!(out.codes(), vec!["E601"]);
    let text = out.rendered();
    assert!(text.contains("error[E601]"), "got:\n{text}");
    assert!(text.contains("e601.shdl:5:"), "got:\n{text}");
}

#[test]
fn e602_multi_domain_reg_outside_on_block() {
    let src = "\
module Top(
    clk_a: in Clock,
    clk_b: in Clock,
    din: in Bool,
    dout: out Bool,
) {
    domain dom_a(clk_a);
    domain dom_b(clk_b);
    orphan: Bool next(din);
    dout = din;
}
";
    let out = run_pipeline("e602.shdl", src);
    assert!(out.has_errors());
    assert_eq!(out.codes(), vec!["E602"]);
    let text = out.rendered();
    assert!(text.contains("error[E602]"), "got:\n{text}");
    assert!(text.contains("e602.shdl:9:"), "got:\n{text}");
}

#[test]
fn e603_init_in_resetless_domain() {
    let src = "\
module Top(
    clk: in Clock,
    din: in Bool,
    dout: out Bool,
) {
    domain free_run(clk);
    r: Bool next(din) init(false);
    dout = r;
}
";
    let out = run_pipeline("e603.shdl", src);
    assert!(out.has_errors());
    assert_eq!(out.codes(), vec!["E603"]);
    let text = out.rendered();
    assert!(text.contains("error[E603]"), "got:\n{text}");
    assert!(text.contains("e603.shdl:7:"), "got:\n{text}");
}

#[test]
fn e605_verilog_reserved_keywords_across_module_port_signal_and_instance() {
    let src = "\
module Sub(
    din: in Bool,
    dout: out Bool,
) {
    dout = din;
}

module always(
    input: in Bool,
    y: out Bool,
) {
    output: Bool = input;
    inst case = Sub(
        din = output,
        dout = y,
    );
}
";
    let out = run_pipeline("e605.shdl", src);
    assert!(out.has_errors());
    assert_eq!(out.codes(), vec!["E605", "E605", "E605", "E605"]);
    let text = out.rendered();
    assert!(text.contains("e605.shdl:8:"), "missing module keyword line:\n{text}");
    assert!(text.contains("e605.shdl:9:"), "missing port keyword line:\n{text}");
    assert!(text.contains("e605.shdl:12:"), "missing signal keyword line:\n{text}");
    assert!(text.contains("e605.shdl:13:"), "missing instance keyword line:\n{text}");
}

#[test]
fn e606_duplicate_flattened_identifiers_render_dual_spans() {
    let src = "\
bundle Handshake<W: usize = 8> {
    valid: out Bool,
    ready: in  Bool,
    data:  out UInt<W>,
}

module Top(
    tx: master Handshake<8>,
) {
    tx_valid: Bool = tx.ready;
    tx.valid = tx.ready;
    tx.data = 0;
}
";
    let out = run_pipeline("e606.shdl", src);
    assert!(out.has_errors());
    let e606s: Vec<_> = out
        .diags
        .items()
        .iter()
        .filter(|d| d.code == "E606")
        .collect();
    assert_eq!(e606s.len(), 1, "expected exactly 1 E606, got:\n{}", out.rendered());
    assert_eq!(e606s[0].labels.len(), 2, "expected primary + secondary label");
    assert!(e606s[0].labels[0].primary);
    assert!(!e606s[0].labels[1].primary);

    let text = out.rendered();
    assert!(text.contains("error[E606]"), "got:\n{text}");
    assert!(text.contains("tx_valid"), "got:\n{text}");
    assert!(text.contains("e606.shdl:8:"), "missing bundle port line:\n{text}");
    assert!(text.contains("e606.shdl:10:"), "missing colliding wire line:\n{text}");
}

#[test]
fn e302_if_without_else_passes_with_prior_default_assignment() {
    let src = "\
module Top(
    en: in Bool,
    din: in UInt<8>,
    dout: out UInt<8>,
) {
    area comb_default {
        dout = 0;
        if en {
            dout = din;
        }
    }
}
";
    let out = run_pipeline("ok_default_if.shdl", src);
    assert!(!out.has_errors(), "unexpected errors:\n{}", out.rendered());
}

#[test]
fn e401_control_dependent_comb_loop_is_detected() {
    let src = "\
module Top(
    y: out Bool,
) {
    a: Bool;
    area self_loop {
        if a {
            a = false;
        } else {
            a = true;
        }
    }
    y = a;
}
";
    let out = run_pipeline("e401_ctrl.shdl", src);
    assert!(out.has_errors());
    assert_eq!(out.codes(), vec!["E401"]);
    let text = out.rendered();
    assert!(text.contains("a -> a"), "got:\n{text}");
}

#[test]
fn e501_cdc_violation_in_seq_if_condition() {
    let src = "\
module Top(
    clk_a: in Clock,
    rst_a: in Reset(async, low),
    clk_b: in Clock,
    rst_b: in Reset(async, low),
    din: in Bool,
    dout: out Bool,
) {
    domain dom_a(clk_a, rst_a);
    domain dom_b(clk_b, rst_b);

    on dom_a {
        en_a: Bool next(din) init(false);
    }

    on dom_b {
        dst_q: Bool init(false);
        area capture {
            if en_a {
                dst_q = true;
            }
        }
    }

    dout = dst_q;
}
";
    let out = run_pipeline("e501_cond.shdl", src);
    assert!(out.has_errors());
    assert_eq!(out.codes(), vec!["E501"]);
    let text = out.rendered();
    assert!(text.contains("error[E501]"), "got:\n{text}");
    assert!(text.contains("e501_cond.shdl:19:"), "got:\n{text}");
}

#[test]
fn e606_area_prefix_collision_with_top_signal_renders_dual_spans() {
    let src = "\
module Top(
    din: in Bool,
    dout: out Bool,
) {
    foo_bar: Bool = din;
    area foo {
        bar: Bool = din;
        dout = bar;
    }
}
";
    let out = run_pipeline("e606_area.shdl", src);
    assert!(out.has_errors());
    let e606s: Vec<_> = out
        .diags
        .items()
        .iter()
        .filter(|d| d.code == "E606")
        .collect();
    assert_eq!(e606s.len(), 1, "expected 1 E606, got:\n{}", out.rendered());
    let text = out.rendered();
    assert!(text.contains("foo_bar"), "got:\n{text}");
    assert!(text.contains("e606_area.shdl:5:"), "got:\n{text}");
    assert!(text.contains("e606_area.shdl:7:"), "got:\n{text}");
}

#[test]
fn e401_acyclic_vec_ripple_chain_passes_cleanly() {
    let src = "\
module Top(
    din: in UInt<8>,
    dout: out UInt<8>,
) {
    stage: Vec<UInt<8>, 4>;
    stage[0] = din;
    for i in 1..4 {
        stage[i] = (stage[i - 1] + 1).trunc(8);
    }
    dout = stage[3];
}
";
    let out = run_pipeline("ok_vec_ripple.shdl", src);
    assert!(!out.has_errors(), "unexpected errors:\n{}", out.rendered());
}

#[test]
fn e401_vec_element_level_cycle_is_detected() {
    let src = "\
module Top(
    dout: out UInt<8>,
) {
    stage: Vec<UInt<8>, 2>;
    stage[0] = stage[1];
    stage[1] = stage[0];
    dout = stage[0];
}
";
    let out = run_pipeline("e401_vec_cycle.shdl", src);
    assert!(out.has_errors());
    assert_eq!(out.codes(), vec!["E401"]);
    let text = out.rendered();
    assert!(text.contains("error[E401]"), "got:\n{text}");
    assert!(
        text.contains("stage[0] -> stage[1] -> stage[0]"),
        "expected element-level cycle chain, got:\n{text}"
    );
    assert!(text.contains("e401_vec_cycle.shdl:5:"), "got:\n{text}");
}

#[test]
fn e501_cdc_violation_through_combinational_submodule() {
    let src = "\
module CombBuf(
    din: in Bool,
    dout: out Bool,
) {
    dout = !din;
}

module Top(
    clk_a: in Clock,
    rst_a: in Reset(async, low),
    clk_b: in Clock,
    rst_b: in Reset(async, low),
    din: in Bool,
    dout: out Bool,
) {
    domain dom_a(clk_a, rst_a);
    domain dom_b(clk_b, rst_b);

    on dom_a {
        src_q: Bool next(din) init(false);
    }

    mid: Bool;
    inst u_buf = CombBuf(
        din = src_q,
        dout = mid,
    );

    on dom_b {
        dst_q: Bool next(mid) init(false);
    }

    dout = dst_q;
}
";
    let out = run_pipeline("e501_sub.shdl", src);
    assert!(out.has_errors());
    assert_eq!(out.codes(), vec!["E501"]);
    let text = out.rendered();
    assert!(text.contains("error[E501]"), "got:\n{text}");
    assert!(text.contains("dom_a"), "got:\n{text}");
    assert!(text.contains("dom_b"), "got:\n{text}");
    assert!(text.contains("e501_sub.shdl:30:"), "got:\n{text}");
}

#[test]
fn e606_enum_localparam_collides_with_user_wire() {
    let src = "\
enum State : UInt<1> {
    Idle = 0,
    Run  = 1,
}

module Top(
    st: in State,
    dout: out Bool,
) {
    STATE_IDLE: Bool = (st == State::Idle);
    dout = STATE_IDLE;
}
";
    let out = run_pipeline("e606_enum.shdl", src);
    assert!(out.has_errors());
    assert_eq!(out.codes(), vec!["E606"]);
    let diag = &out.diags.items()[0];
    assert_eq!(diag.labels.len(), 2, "expected primary + secondary label");
    let text = out.rendered();
    assert!(text.contains("error[E606]"), "got:\n{text}");
    assert!(text.contains("STATE_IDLE"), "got:\n{text}");
    assert!(text.contains("e606_enum.shdl:1:"), "missing enum span:\n{text}");
    assert!(text.contains("e606_enum.shdl:10:"), "missing wire span:\n{text}");
}

#[test]
fn e301_partially_driven_vec_wire() {
    let src = "\
module Top(
    din: in UInt<8>,
    dout: out UInt<8>,
) {
    arr: Vec<UInt<8>, 2>;
    arr[0] = din;
    dout = arr[0];
}
";
    let out = run_pipeline("e301_partial.shdl", src);
    assert!(out.has_errors());
    assert_eq!(out.codes(), vec!["E301"]);
    let text = out.rendered();
    assert!(text.contains("error[E301]"), "got:\n{text}");
    assert!(text.contains("wire is only partially driven"), "got:\n{text}");
    assert!(text.contains("e301_partial.shdl:5:"), "got:\n{text}");
}
