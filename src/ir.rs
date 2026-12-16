use crate::ast::{BinaryOp, UnaryOp};
use crate::elaborate::types::{FieldDir, FlatPortType, ResetKind, ScalarType};
use crate::lexer::IntBase;
use crate::span::Span;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesignIr {
    pub top: String,
    pub modules: Vec<ModuleIr>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnumIr {
    pub name: String,
    pub width: usize,
    pub variants: Vec<(String, u128)>,
    pub comments: Vec<String>,
    pub span: Span,
}

/// Converts a CamelCase or snake_case identifier into `UPPER_SNAKE_CASE`.
fn to_upper_snake_case(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len() + 4);
    for (i, &ch) in chars.iter().enumerate() {
        if ch == '_' {
            if !out.ends_with('_') {
                out.push('_');
            }
            continue;
        }
        if ch.is_ascii_uppercase() && !out.is_empty() && !out.ends_with('_') {
            let prev = chars[i - 1];
            let next = chars.get(i + 1).copied();
            if prev.is_ascii_lowercase()
                || prev.is_ascii_digit()
                || (prev.is_ascii_uppercase() && next.is_some_and(|n| n.is_ascii_lowercase()))
            {
                out.push('_');
            }
        }
        out.push(ch.to_ascii_uppercase());
    }
    out
}

/// Generates the Verilog `localparam` name for an enum variant, e.g.
/// `("FsmState", "WaitAck")` -> `"FSM_STATE_WAIT_ACK"`.
pub fn enum_localparam_name(enum_name: &str, variant: &str) -> String {
    let lhs = to_upper_snake_case(enum_name);
    let rhs = to_upper_snake_case(variant);
    format!(
        "{}_{}",
        lhs.trim_end_matches('_'),
        rhs.trim_start_matches('_')
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParamIr {
    pub name: String,
    pub default_val: i128,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClockDomainIr {
    pub name: String,
    pub clk: String,
    pub rst: Option<(String, ResetKind)>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortIr {
    pub name: String,
    pub dir: FieldDir,
    pub ty: FlatPortType,
    pub width_expr: Option<String>,
    pub is_comb_reg: bool,
    pub comments: Vec<String>,
    pub trailing_comment: Option<String>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignalKind {
    Wire,
    Reg {
        domain: String,
        init: Option<ExprIr>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignalIr {
    pub name: String,
    pub kind: SignalKind,
    pub ty: ScalarType,
    pub width_expr: Option<String>,
    pub array_len: Option<usize>,
    pub array_len_expr: Option<String>,
    pub is_comb_reg: bool,
    pub area: Option<String>,
    pub comments: Vec<String>,
    pub trailing_comment: Option<String>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LValueIr {
    Signal(String),
    Index {
        signal: String,
        idx: Box<ExprIr>,
    },
}

impl LValueIr {
    pub fn signal_name(&self) -> &str {
        match self {
            LValueIr::Signal(name) | LValueIr::Index { signal: name, .. } => name,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CastKind {
    SignedWrap,
    UnsignedWrap,
    Zext { from: usize, to: usize },      // generated internally by .resize(N) on UInt/Bits when N > W
    Sext { from: usize, to: usize },      // generated internally by .resize(N) on SInt when N > W
    ResizeLow { from: usize, to: usize }, // .resize(N) when N < W: drop LSBs, keep high N bits x[W-1 : W-N]
    Trunc { to: usize },                  // .trunc(N): drop MSBs, keep low N bits x[N-1 : 0]
    Round { from: usize, to: usize },     // .round(N): drop low W-N bits with half-up rounding (+ x[W-N-1])
    Sat { from: usize, to: usize },       // .sat(N): drop high W-N bits with saturation clamping
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExprIr {
    pub kind: ExprIrKind,
    pub ty: ScalarType,
    pub span: Span,
}

impl ExprIr {
    pub fn new(kind: ExprIrKind, ty: ScalarType, span: Span) -> Self {
        Self { kind, ty, span }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExprIrKind {
    Lit {
        value: u128,
        width: usize,
        signed: bool,
        base: IntBase,
    },
    BoolLit(bool),
    EnumLit {
        enum_name: String,
        variant: String,
    },
    ParamRef {
        name: String,
        value: i128,
    },
    Signal(String),
    Index {
        signal: String,
        idx: Box<ExprIr>,
        is_array: bool,
    },
    Slice {
        base: Box<ExprIr>,
        hi: usize,
        lo: usize,
    },
    Concat(Vec<ExprIr>),
    Repeat {
        count: usize,
        expr: Box<ExprIr>,
    },
    Unary {
        op: UnaryOp,
        expr: Box<ExprIr>,
    },
    Binary {
        op: BinaryOp,
        lhs: Box<ExprIr>,
        rhs: Box<ExprIr>,
    },
    AddExt {
        lhs: Box<ExprIr>,
        rhs: Box<ExprIr>,
    },
    SubExt {
        lhs: Box<ExprIr>,
        rhs: Box<ExprIr>,
    },
    Ternary {
        cond: Box<ExprIr>,
        then_expr: Box<ExprIr>,
        else_expr: Box<ExprIr>,
    },
    Cast {
        expr: Box<ExprIr>,
        kind: CastKind,
    },
    CdcSync(Box<ExprIr>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MatchPatIr {
    Wildcard,
    Expr(ExprIr),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchArmIr {
    pub pattern: MatchPatIr,
    pub body: Vec<StmtIr>,
    pub comments: Vec<String>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StmtIr {
    Assign {
        lhs: LValueIr,
        rhs: ExprIr,
        comments: Vec<String>,
        trailing_comment: Option<String>,
        span: Span,
    },
    If {
        cond: ExprIr,
        then_body: Vec<StmtIr>,
        else_body: Vec<StmtIr>,
        else_comments: Vec<String>,
        comments: Vec<String>,
        span: Span,
    },
    Match {
        scrutinee: ExprIr,
        arms: Vec<MatchArmIr>,
        comments: Vec<String>,
        span: Span,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssignIr {
    pub lhs: LValueIr,
    pub rhs: ExprIr,
    pub comments: Vec<String>,
    pub trailing_comment: Option<String>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CombBlockIr {
    pub stmts: Vec<StmtIr>,
    pub comments: Vec<String>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeqBlockIr {
    pub domain: String,
    pub has_reset: bool,
    pub resets: Vec<(LValueIr, ExprIr)>,
    pub stmts: Vec<StmtIr>,
    pub comments: Vec<String>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AreaIr {
    pub name: Option<String>,
    pub comments: Vec<String>,
    pub local_signals: Vec<String>,
    pub assigns: Vec<AssignIr>,
    pub comb_blocks: Vec<CombBlockIr>,
    pub seq_blocks: Vec<SeqBlockIr>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstConnRhs {
    Signal(String),
    Expr(ExprIr),
}

impl InstConnRhs {
    pub fn as_signal(&self) -> Option<&str> {
        match self {
            InstConnRhs::Signal(s) => Some(s.as_str()),
            InstConnRhs::Expr(_) => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstPortConn {
    pub port_name: String,
    pub dir: FieldDir,
    pub rhs: InstConnRhs,
    pub comments: Vec<String>,
    pub trailing_comment: Option<String>,
    pub span: Span,
}

impl InstPortConn {
    pub fn as_signal(&self) -> Option<&str> {
        self.rhs.as_signal()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstIr {
    pub name: String,
    pub module_name: String,
    pub param_args: Vec<(String, i128)>,
    pub connections: Vec<InstPortConn>,
    pub trailing_body_comments: Vec<String>,
    pub comments: Vec<String>,
    pub trailing_comment: Option<String>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleIr {
    pub name: String,
    pub source_file: String,
    pub params: Vec<ParamIr>,
    pub param_summary: Vec<(String, i128)>,
    pub comments: Vec<String>,
    pub span: Span,
    pub enums: Vec<EnumIr>,
    pub domains: Vec<ClockDomainIr>,
    pub ports: Vec<PortIr>,
    pub signals: Vec<SignalIr>,
    pub areas: Vec<AreaIr>,
    pub instances: Vec<InstIr>,
}

impl ModuleIr {
    pub fn find_port(&self, name: &str) -> Option<&PortIr> {
        self.ports.iter().find(|p| p.name == name)
    }

    pub fn find_signal(&self, name: &str) -> Option<&SignalIr> {
        self.signals.iter().find(|s| s.name == name)
    }

    pub fn find_domain(&self, name: &str) -> Option<&ClockDomainIr> {
        self.domains.iter().find(|d| d.name == name)
    }

    pub fn find_enum(&self, name: &str) -> Option<&EnumIr> {
        self.enums.iter().find(|e| e.name == name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::span::FileId;

    #[test]
    fn enum_localparam_name_formatting() {
        assert_eq!(enum_localparam_name("State", "Idle"), "STATE_IDLE");
        assert_eq!(
            enum_localparam_name("FsmState", "WaitAck"),
            "FSM_STATE_WAIT_ACK"
        );
        assert_eq!(enum_localparam_name("State", "S0"), "STATE_S0");
        assert_eq!(
            enum_localparam_name("AXIState", "ReadData"),
            "AXI_STATE_READ_DATA"
        );
        assert_eq!(
            enum_localparam_name("FSM_STATE", "WAIT_ACK"),
            "FSM_STATE_WAIT_ACK"
        );
        assert_eq!(
            enum_localparam_name("fsm_state", "wait_ack"),
            "FSM_STATE_WAIT_ACK"
        );
        assert_eq!(
            enum_localparam_name("Axi4Bus", "State2Idle"),
            "AXI4_BUS_STATE2_IDLE"
        );
        // Join-boundary underscores are trimmed before joining
        assert_eq!(enum_localparam_name("State_", "Idle"), "STATE_IDLE");
        assert_eq!(enum_localparam_name("State", "_Idle"), "STATE_IDLE");
        assert_eq!(enum_localparam_name("State_", "_Idle"), "STATE_IDLE");
    }

    #[test]
    fn lvalue_signal_name_and_module_lookups() {
        let span = Span::new(FileId(0), 0, 1);

        let lv_sig = LValueIr::Signal("acc".to_string());
        assert_eq!(lv_sig.signal_name(), "acc");

        let idx_expr = ExprIr::new(
            ExprIrKind::Lit {
                value: 2,
                width: 4,
                signed: false,
                base: IntBase::Dec,
            },
            ScalarType::UInt(4),
            span,
        );
        let lv_idx = LValueIr::Index {
            signal: "mem".to_string(),
            idx: Box::new(idx_expr),
        };
        assert_eq!(lv_idx.signal_name(), "mem");

        let module = ModuleIr {
            name: "Counter".to_string(),
            source_file: "counter.shdl".to_string(),
            params: vec![ParamIr {
                name: "WIDTH".to_string(),
                default_val: 8,
                span,
            }],
            param_summary: vec![("WIDTH".to_string(), 8)],
            comments: vec![],
            span,
            enums: vec![EnumIr {
                name: "FsmState".to_string(),
                width: 2,
                variants: vec![("Idle".to_string(), 0), ("Run".to_string(), 1)],
                comments: vec![],
                span,
            }],
            domains: vec![ClockDomainIr {
                name: "sys".to_string(),
                clk: "clk".to_string(),
                rst: Some((
                    "rst_n".to_string(),
                    ResetKind {
                        sync: false,
                        active_high: false,
                    },
                )),
                span,
            }],
            ports: vec![PortIr {
                name: "clk".to_string(),
                dir: FieldDir::In,
                ty: FlatPortType::Clock,
                width_expr: None,
                is_comb_reg: false,
                comments: vec![],
                trailing_comment: None,
                span,
            }],
            signals: vec![SignalIr {
                name: "acc".to_string(),
                kind: SignalKind::Reg {
                    domain: "sys".to_string(),
                    init: None,
                },
                ty: ScalarType::UInt(8),
                width_expr: Some("WIDTH".to_string()),
                array_len: None,
                array_len_expr: None,
                is_comb_reg: false,
                area: None,
                comments: vec![],
                trailing_comment: None,
                span,
            }],
            areas: vec![],
            instances: vec![],
        };

        assert_eq!(module.find_port("clk").map(|p| p.dir), Some(FieldDir::In));
        assert!(module.find_port("missing").is_none());

        assert_eq!(
            module.find_signal("acc").map(|s| &s.ty),
            Some(&ScalarType::UInt(8))
        );
        assert!(module.find_signal("missing").is_none());

        assert_eq!(
            module.find_domain("sys").map(|d| d.clk.as_str()),
            Some("clk")
        );
        assert!(module.find_domain("other").is_none());

        assert_eq!(module.find_enum("FsmState").map(|e| e.width), Some(2));
        assert!(module.find_enum("Unknown").is_none());
    }
}
