use crate::lexer::SizedInt;
use crate::span::Span;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileAst {
    pub imports: Vec<ImportDecl>,
    pub items: Vec<TopItem>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportDecl {
    pub path: String,
    pub alias: Option<String>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TopItem {
    Const(ConstDecl),
    Enum(EnumDecl),
    Bundle(BundleDecl),
    Module(ModuleDecl),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConstDecl {
    pub name: String,
    pub value: Expr,
    pub comments: Vec<String>,
    pub trailing_comment: Option<String>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnumDecl {
    pub name: String,
    pub width: Option<Expr>,
    pub variants: Vec<EnumVariant>,
    pub comments: Vec<String>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnumVariant {
    pub name: String,
    pub value: Option<Expr>,
    pub comments: Vec<String>,
    pub trailing_comment: Option<String>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParamDecl {
    pub name: String,
    pub default: Option<Expr>,
    pub span: Span,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PortDir {
    In,
    Out,
    Master,
    Slave,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BundleFieldDecl {
    pub name: String,
    pub dir: PortDir,
    pub ty: TypeExpr,
    pub ty_span: Span,
    pub comments: Vec<String>,
    pub trailing_comment: Option<String>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BundleDecl {
    pub name: String,
    pub params: Vec<ParamDecl>,
    pub fields: Vec<BundleFieldDecl>,
    pub comments: Vec<String>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortDecl {
    pub name: String,
    pub dir: PortDir,
    pub ty: TypeExpr,
    pub ty_span: Span,
    pub comments: Vec<String>,
    pub trailing_comment: Option<String>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleDecl {
    pub name: String,
    pub params: Vec<ParamDecl>,
    pub ports: Vec<PortDecl>,
    pub items: Vec<ModuleItem>,
    pub comments: Vec<String>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TypeExpr {
    Bool,
    Bits(Box<Expr>),
    UInt(Box<Expr>),
    SInt(Box<Expr>),
    Clock,
    Reset { sync: bool, active_high: bool },
    Vec(Box<TypeExpr>, Box<Expr>),
    Named { name: String, args: Vec<Expr> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegNext {
    Next(Expr),
    NextWhen { cond: Expr, val: Expr },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PortBinding {
    Assign {
        port: String,
        expr: Expr,
        comments: Vec<String>,
        trailing_comment: Option<String>,
        span: Span,
    },
    Connect {
        port: String,
        target: Expr,
        comments: Vec<String>,
        trailing_comment: Option<String>,
        span: Span,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::large_enum_variant)]
pub enum ModuleItem {
    Domain {
        name: String,
        clk: String,
        rst: Option<String>,
        comments: Vec<String>,
        trailing_comment: Option<String>,
        span: Span,
    },
    OnDomain {
        domain: String,
        items: Vec<ModuleItem>,
        comments: Vec<String>,
        span: Span,
    },
    Const(ConstDecl),
    Signal {
        name: String,
        ty: TypeExpr,
        ty_span: Span,
        init_expr: Option<Expr>,
        as_reg: bool,
        next: Option<RegNext>,
        init: Option<Expr>,
        comments: Vec<String>,
        trailing_comment: Option<String>,
        span: Span,
    },
    Inst {
        name: String,
        module: String,
        type_args: Vec<Expr>,
        bindings: Vec<PortBinding>,
        trailing_body_comments: Vec<String>,
        comments: Vec<String>,
        trailing_comment: Option<String>,
        span: Span,
    },
    Area {
        name: Option<String>,
        items: Vec<ModuleItem>,
        comments: Vec<String>,
        span: Span,
    },
    For {
        var: String,
        start: Expr,
        end: Expr,
        inclusive: bool,
        body: Vec<ModuleItem>,
        comments: Vec<String>,
        span: Span,
    },
    GenIf {
        cond: Expr,
        then_items: Vec<ModuleItem>,
        else_items: Vec<ModuleItem>,
        else_comments: Vec<String>,
        comments: Vec<String>,
        span: Span,
    },
    Stmt(Stmt),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pattern {
    Wildcard,
    Expr(Expr),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchArm {
    pub pattern: Pattern,
    pub body: Vec<Stmt>,
    pub comments: Vec<String>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stmt {
    Assign {
        lhs: Expr,
        rhs: Expr,
        comments: Vec<String>,
        trailing_comment: Option<String>,
        span: Span,
    },
    Connect {
        lhs: Expr,
        rhs: Expr,
        comments: Vec<String>,
        trailing_comment: Option<String>,
        span: Span,
    },
    MethodAction {
        expr: Expr,
        comments: Vec<String>,
        trailing_comment: Option<String>,
        span: Span,
    },
    If {
        cond: Expr,
        then_body: Vec<Stmt>,
        else_body: Vec<Stmt>,
        else_comments: Vec<String>,
        comments: Vec<String>,
        span: Span,
    },
    Match {
        scrutinee: Expr,
        arms: Vec<MatchArm>,
        comments: Vec<String>,
        span: Span,
    },
    For {
        var: String,
        start: Expr,
        end: Expr,
        inclusive: bool,
        body: Vec<Stmt>,
        comments: Vec<String>,
        span: Span,
    },
    GenIf {
        cond: Expr,
        then_body: Vec<Stmt>,
        else_body: Vec<Stmt>,
        else_comments: Vec<String>,
        comments: Vec<String>,
        span: Span,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnaryOp {
    LogNot,
    BitNot,
    Neg,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinaryOp {
    Mul,
    Add,
    Sub,
    Shl,
    Shr,
    Lt,
    LtEq,
    Gt,
    GtEq,
    Eq,
    NotEq,
    BitAnd,
    BitXor,
    BitOr,
    LogAnd,
    LogOr,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Expr {
    pub kind: ExprKind,
    pub span: Span,
}

impl Expr {
    pub fn new(kind: ExprKind, span: Span) -> Self {
        Self { kind, span }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExprKind {
    Int(u128),
    SizedInt(SizedInt),
    Bool(bool),
    Ident(String),
    EnumVariant {
        enum_name: String,
        variant: String,
    },
    Call {
        func: String,
        args: Vec<Expr>,
    },
    Field {
        base: Box<Expr>,
        field: String,
    },
    Index {
        base: Box<Expr>,
        idx: Box<Expr>,
    },
    Slice {
        base: Box<Expr>,
        hi: Box<Expr>,
        lo: Box<Expr>,
    },
    MethodCall {
        base: Box<Expr>,
        method: String,
        args: Vec<Expr>,
    },
    Concat(Vec<Expr>),
    Repeat {
        count: Box<Expr>,
        expr: Box<Expr>,
    },
    Unary {
        op: UnaryOp,
        expr: Box<Expr>,
    },
    Binary {
        op: BinaryOp,
        lhs: Box<Expr>,
        rhs: Box<Expr>,
    },
    Ternary {
        cond: Box<Expr>,
        then_expr: Box<Expr>,
        else_expr: Box<Expr>,
    },
}
