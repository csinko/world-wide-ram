//! Abstract syntax tree for ORBIT programs.

use orbit_proto::MemoryTier;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScalarType {
    U8,
    U16,
    U32,
    I32,
    U64,
    I64,
}

impl ScalarType {
    pub fn byte_size(self) -> usize {
        match self {
            Self::U8 => 1,
            Self::U16 => 2,
            Self::U32 | Self::I32 => 4,
            Self::U64 | Self::I64 => 8,
        }
    }

    pub fn is_signed(self) -> bool {
        matches!(self, Self::I32 | Self::I64)
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::U8 => "u8",
            Self::U16 => "u16",
            Self::U32 => "u32",
            Self::I32 => "i32",
            Self::U64 => "u64",
            Self::I64 => "i64",
        }
    }
}

#[derive(Debug, Clone)]
pub enum DeclKind {
    Reg {
        ty: ScalarType,
        len: usize,
        is_array: bool,
        init: i64,
    },
    Ring {
        elem_ty: ScalarType,
        len: usize,
    },
    /// Parsed solely so the checker can emit a clear `E009` diagnostic.
    ForbiddenLocal {
        name: String,
    },
}

#[derive(Debug, Clone)]
pub struct Decl {
    pub tier: Option<MemoryTier>,
    pub name: String,
    pub kind: DeclKind,
    pub line: usize,
}

#[derive(Debug, Clone)]
pub struct ConstDecl {
    pub name: String,
    pub expr: Expr,
    pub line: usize,
}

#[derive(Debug, Clone)]
pub struct FnDecl {
    pub name: String,
    pub params: Vec<String>,
    pub body: Vec<Stmt>,
    pub line: usize,
}

#[derive(Debug, Clone)]
pub struct PassDecl {
    pub name: String,
    pub when_expr: Expr,
    pub body: Vec<Stmt>,
    pub line: usize,
}

#[derive(Debug, Clone)]
pub struct Program {
    pub consts: Vec<ConstDecl>,
    pub decls: Vec<Decl>,
    pub fns: Vec<FnDecl>,
    pub passes: Vec<PassDecl>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    And,
    Or,
    BitAnd,
    BitOr,
    BitXor,
    Shl,
    Shr,
    UShr,
}

#[derive(Debug, Clone)]
pub enum Expr {
    Int(i64),
    Bool(bool),
    Local(String),
    RegField(String),
    RegIndex { field: String, idx: Box<Expr> },
    PktLen,
    PktIdx,
    PktIsLast,
    PktTotal,
    PktGet(Box<Expr>),
    ScratchLen,
    ScratchGet(Box<Expr>),
    Neg(Box<Expr>),
    Not(Box<Expr>),
    Call(String, Vec<Expr>),
    Bin(BinOp, Box<Expr>, Box<Expr>),
}

#[derive(Debug, Clone)]
pub enum Stmt {
    Let {
        name: String,
        expr: Expr,
        line: usize,
    },
    AssignLocal {
        name: String,
        expr: Expr,
        line: usize,
    },
    AssignReg {
        field: String,
        expr: Expr,
        line: usize,
    },
    AssignRegIndex {
        field: String,
        idx: Expr,
        expr: Expr,
        line: usize,
    },
    AssignPkt {
        idx: Expr,
        val: Expr,
        line: usize,
    },
    AssignScratch {
        idx: Expr,
        val: Expr,
        line: usize,
    },
    If {
        cond: Expr,
        then_body: Vec<Stmt>,
        else_body: Vec<Stmt>,
    },
    While {
        cond: Expr,
        body: Vec<Stmt>,
    },
    For {
        var: String,
        start: Expr,
        end: Expr,
        body: Vec<Stmt>,
        line: usize,
    },
    Break {
        line: usize,
    },
    Continue {
        line: usize,
    },
    Return {
        expr: Expr,
        line: usize,
    },
    CallStmt {
        name: String,
        args: Vec<Expr>,
        line: usize,
    },
    CommitStar {
        day: Expr,
        val: Expr,
    },
    SortChunk,
    SwapPkt {
        a: Expr,
        b: Expr,
    },
}
