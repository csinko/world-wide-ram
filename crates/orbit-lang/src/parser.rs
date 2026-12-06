//! Recursive-descent parser for ORBIT programs.

use crate::ast::*;
use crate::checker::CheckError;
use crate::lexer::{Token, TokenKind};
use orbit_proto::MemoryTier;

struct Parser<'a> {
    toks: &'a [Token],
    pos: usize,
}

impl<'a> Parser<'a> {
    fn new(toks: &'a [Token]) -> Self {
        Self { toks, pos: 0 }
    }

    fn peek(&self) -> &Token {
        &self.toks[self.pos.min(self.toks.len() - 1)]
    }

    fn bump(&mut self) -> &Token {
        let idx = self.pos.min(self.toks.len() - 1);
        if self.pos < self.toks.len() - 1 {
            self.pos += 1;
        }
        &self.toks[idx]
    }

    fn line(&self) -> usize {
        self.peek().line
    }

    fn expect(&mut self, expected: &TokenKind) -> Result<(), CheckError> {
        if &self.peek().kind == expected {
            self.bump();
            Ok(())
        } else {
            Err(CheckError::new(
                "E010",
                self.line(),
                format!("expected {:?}, found {:?}", expected, self.peek().kind),
            ))
        }
    }

    fn expect_ident(&mut self) -> Result<String, CheckError> {
        match self.peek().kind.clone() {
            TokenKind::Ident(s) => {
                self.bump();
                Ok(s)
            }
            other => Err(CheckError::new(
                "E011",
                self.line(),
                format!("expected identifier, found {:?}", other),
            )),
        }
    }

    fn parse_scalar_type(&mut self) -> Result<ScalarType, CheckError> {
        let name = self.expect_ident()?;
        match name.as_str() {
            "u8" => Ok(ScalarType::U8),
            "u16" => Ok(ScalarType::U16),
            "u32" => Ok(ScalarType::U32),
            "i32" => Ok(ScalarType::I32),
            "u64" => Ok(ScalarType::U64),
            "i64" => Ok(ScalarType::I64),
            other => Err(CheckError::new(
                "E012",
                self.line(),
                format!("unknown scalar type '{other}' (expected u8/u16/u32/i32/u64/i64)"),
            )),
        }
    }

    fn parse_program(&mut self) -> Result<Program, CheckError> {
        let mut consts = Vec::new();
        let mut decls = Vec::new();
        let mut fns = Vec::new();
        let mut passes = Vec::new();

        while self.peek().kind != TokenKind::Eof {
            match self.peek().kind {
                TokenKind::KwConst => consts.push(self.parse_const()?),
                TokenKind::KwFn => fns.push(self.parse_fn()?),
                TokenKind::AtReg | TokenKind::AtRegional | TokenKind::AtOcean => {
                    decls.push(self.parse_tiered_decl()?);
                }
                TokenKind::KwVar | TokenKind::KwLet => {
                    let line = self.line();
                    self.bump();
                    let name = self.expect_ident()?;
                    while !matches!(
                        self.peek().kind,
                        TokenKind::Semi
                            | TokenKind::Eof
                            | TokenKind::AtReg
                            | TokenKind::AtRegional
                            | TokenKind::AtOcean
                            | TokenKind::KwConst
                            | TokenKind::KwFn
                            | TokenKind::KwPass
                    ) {
                        self.bump();
                    }
                    if self.peek().kind == TokenKind::Semi {
                        self.bump();
                    }
                    decls.push(Decl {
                        tier: None,
                        name: name.clone(),
                        kind: DeclKind::ForbiddenLocal { name },
                        line,
                    });
                }
                TokenKind::KwPass => passes.push(self.parse_pass()?),
                _ => {
                    return Err(CheckError::new(
                        "E013",
                        self.line(),
                        format!("unexpected top-level token {:?}", self.peek().kind),
                    ));
                }
            }
        }

        Ok(Program {
            consts,
            decls,
            fns,
            passes,
        })
    }

    fn parse_const(&mut self) -> Result<ConstDecl, CheckError> {
        let line = self.line();
        self.expect(&TokenKind::KwConst)?;
        let name = self.expect_ident()?;
        self.expect(&TokenKind::Eq)?;
        let expr = self.parse_expr()?;
        if self.peek().kind == TokenKind::Semi {
            self.bump();
        }
        Ok(ConstDecl { name, expr, line })
    }

    fn parse_fn(&mut self) -> Result<FnDecl, CheckError> {
        let line = self.line();
        self.expect(&TokenKind::KwFn)?;
        let name = self.expect_ident()?;
        self.expect(&TokenKind::LParen)?;
        let mut params = Vec::new();
        if self.peek().kind != TokenKind::RParen {
            loop {
                params.push(self.expect_ident()?);
                if self.peek().kind == TokenKind::Comma {
                    self.bump();
                } else {
                    break;
                }
            }
        }
        self.expect(&TokenKind::RParen)?;
        let body = self.parse_block()?;
        Ok(FnDecl {
            name,
            params,
            body,
            line,
        })
    }

    fn parse_tiered_decl(&mut self) -> Result<Decl, CheckError> {
        let line = self.line();
        let tier = match self.bump().kind {
            TokenKind::AtReg => MemoryTier::Reg,
            TokenKind::AtRegional => MemoryTier::Regional,
            TokenKind::AtOcean => MemoryTier::Ocean,
            _ => unreachable!(),
        };

        match self.peek().kind {
            TokenKind::KwReg => {
                self.bump();
                let name = self.expect_ident()?;
                self.expect(&TokenKind::Colon)?;
                let (ty, len, is_array) = if self.peek().kind == TokenKind::LBracket {
                    self.bump();
                    let elem_ty = self.parse_scalar_type()?;
                    self.expect(&TokenKind::Semi)?;
                    let arr_len = match self.bump().kind {
                        TokenKind::Int(v) if v > 0 => v as usize,
                        ref other => {
                            return Err(CheckError::new(
                                "E015",
                                line,
                                format!(
                                    "expected positive register array length, found {:?}",
                                    other
                                ),
                            ));
                        }
                    };
                    self.expect(&TokenKind::RBracket)?;
                    (elem_ty, arr_len, true)
                } else {
                    (self.parse_scalar_type()?, 1, false)
                };
                let init = if self.peek().kind == TokenKind::Eq {
                    self.bump();
                    let neg = self.peek().kind == TokenKind::Minus;
                    if neg {
                        self.bump();
                    }
                    match self.bump().kind {
                        TokenKind::Int(v) => {
                            if neg {
                                -v
                            } else {
                                v
                            }
                        }
                        ref other => {
                            return Err(CheckError::new(
                                "E014",
                                line,
                                format!("expected integer initializer, found {:?}", other),
                            ));
                        }
                    }
                } else {
                    0
                };
                if self.peek().kind == TokenKind::Semi {
                    self.bump();
                }
                Ok(Decl {
                    tier: Some(tier),
                    name,
                    kind: DeclKind::Reg {
                        ty,
                        len,
                        is_array,
                        init,
                    },
                    line,
                })
            }
            TokenKind::KwRing => {
                self.bump();
                let name = self.expect_ident()?;
                self.expect(&TokenKind::Colon)?;
                self.expect(&TokenKind::LBracket)?;
                let elem_ty = self.parse_scalar_type()?;
                self.expect(&TokenKind::Semi)?;
                let len = match self.bump().kind {
                    TokenKind::Int(v) if v > 0 => v as usize,
                    ref other => {
                        return Err(CheckError::new(
                            "E015",
                            line,
                            format!("expected positive ring length, found {:?}", other),
                        ));
                    }
                };
                self.expect(&TokenKind::RBracket)?;
                if self.peek().kind == TokenKind::Semi {
                    self.bump();
                }
                Ok(Decl {
                    tier: Some(tier),
                    name,
                    kind: DeclKind::Ring { elem_ty, len },
                    line,
                })
            }
            ref other => Err(CheckError::new(
                "E016",
                line,
                format!(
                    "expected 'reg' or 'ring' after tier annotation, found {:?}",
                    other
                ),
            )),
        }
    }

    fn parse_pass(&mut self) -> Result<PassDecl, CheckError> {
        let line = self.line();
        self.expect(&TokenKind::KwPass)?;
        let name = self.expect_ident()?;
        let when_expr = if self.peek().kind == TokenKind::KwWhen {
            self.bump();
            self.parse_expr()?
        } else {
            Expr::Bool(true)
        };
        let body = self.parse_block()?;
        Ok(PassDecl {
            name,
            when_expr,
            body,
            line,
        })
    }

    fn parse_block(&mut self) -> Result<Vec<Stmt>, CheckError> {
        self.expect(&TokenKind::LBrace)?;
        let mut stmts = Vec::new();
        while self.peek().kind != TokenKind::RBrace && self.peek().kind != TokenKind::Eof {
            stmts.push(self.parse_stmt()?);
        }
        self.expect(&TokenKind::RBrace)?;
        Ok(stmts)
    }

    fn parse_assign_op(&mut self) -> Result<Option<BinOp>, CheckError> {
        let op = match self.peek().kind {
            TokenKind::Eq => None,
            TokenKind::PlusEq => Some(BinOp::Add),
            TokenKind::MinusEq => Some(BinOp::Sub),
            TokenKind::StarEq => Some(BinOp::Mul),
            TokenKind::SlashEq => Some(BinOp::Div),
            TokenKind::PercentEq => Some(BinOp::Mod),
            TokenKind::AmpEq => Some(BinOp::BitAnd),
            TokenKind::PipeEq => Some(BinOp::BitOr),
            TokenKind::CaretEq => Some(BinOp::BitXor),
            TokenKind::ShlEq => Some(BinOp::Shl),
            TokenKind::ShrEq => Some(BinOp::Shr),
            TokenKind::UShrEq => Some(BinOp::UShr),
            ref other => {
                return Err(CheckError::new(
                    "E010",
                    self.line(),
                    format!("expected assignment operator, found {:?}", other),
                ));
            }
        };
        self.bump();
        Ok(op)
    }

    fn parse_call_args(&mut self) -> Result<Vec<Expr>, CheckError> {
        self.expect(&TokenKind::LParen)?;
        let mut args = Vec::new();
        if self.peek().kind != TokenKind::RParen {
            loop {
                args.push(self.parse_expr()?);
                if self.peek().kind == TokenKind::Comma {
                    self.bump();
                } else {
                    break;
                }
            }
        }
        self.expect(&TokenKind::RParen)?;
        Ok(args)
    }

    fn parse_stmt(&mut self) -> Result<Stmt, CheckError> {
        let line = self.line();
        match self.peek().kind.clone() {
            TokenKind::KwLet => {
                self.bump();
                let name = self.expect_ident()?;
                self.expect(&TokenKind::Eq)?;
                let expr = self.parse_expr()?;
                self.expect(&TokenKind::Semi)?;
                Ok(Stmt::Let { name, expr, line })
            }
            TokenKind::AtReg => {
                self.bump();
                self.expect(&TokenKind::Dot)?;
                let field = self.expect_ident()?;
                if self.peek().kind == TokenKind::LBracket {
                    self.bump();
                    let idx = self.parse_expr()?;
                    self.expect(&TokenKind::RBracket)?;
                    let compound = self.parse_assign_op()?;
                    let rhs = self.parse_expr()?;
                    self.expect(&TokenKind::Semi)?;
                    let expr = match compound {
                        Some(op) => Expr::Bin(
                            op,
                            Box::new(Expr::RegIndex {
                                field: field.clone(),
                                idx: Box::new(idx.clone()),
                            }),
                            Box::new(rhs),
                        ),
                        None => rhs,
                    };
                    Ok(Stmt::AssignRegIndex {
                        field,
                        idx,
                        expr,
                        line,
                    })
                } else {
                    let compound = self.parse_assign_op()?;
                    let rhs = self.parse_expr()?;
                    self.expect(&TokenKind::Semi)?;
                    let expr = match compound {
                        Some(op) => {
                            Expr::Bin(op, Box::new(Expr::RegField(field.clone())), Box::new(rhs))
                        }
                        None => rhs,
                    };
                    Ok(Stmt::AssignReg { field, expr, line })
                }
            }
            TokenKind::KwIf => {
                self.bump();
                let cond = self.parse_expr()?;
                let then_body = self.parse_block()?;
                let else_body = if self.peek().kind == TokenKind::KwElse {
                    self.bump();
                    if self.peek().kind == TokenKind::KwIf {
                        vec![self.parse_stmt()?]
                    } else {
                        self.parse_block()?
                    }
                } else {
                    Vec::new()
                };
                Ok(Stmt::If {
                    cond,
                    then_body,
                    else_body,
                })
            }
            TokenKind::KwWhile => {
                self.bump();
                let cond = self.parse_expr()?;
                let body = self.parse_block()?;
                Ok(Stmt::While { cond, body })
            }
            TokenKind::KwFor => {
                self.bump();
                let var = self.expect_ident()?;
                self.expect(&TokenKind::KwIn)?;
                let start = self.parse_expr()?;
                self.expect(&TokenKind::DotDot)?;
                let end = self.parse_expr()?;
                let body = self.parse_block()?;
                Ok(Stmt::For {
                    var,
                    start,
                    end,
                    body,
                    line,
                })
            }
            TokenKind::KwReturn => {
                self.bump();
                let expr = if self.peek().kind == TokenKind::Semi {
                    Expr::Int(0)
                } else {
                    self.parse_expr()?
                };
                self.expect(&TokenKind::Semi)?;
                Ok(Stmt::Return { expr, line })
            }
            TokenKind::KwBreak => {
                self.bump();
                self.expect(&TokenKind::Semi)?;
                Ok(Stmt::Break { line })
            }
            TokenKind::KwContinue => {
                self.bump();
                self.expect(&TokenKind::Semi)?;
                Ok(Stmt::Continue { line })
            }
            TokenKind::KwCommitStar => {
                self.bump();
                self.expect(&TokenKind::LParen)?;
                let day = self.parse_expr()?;
                self.expect(&TokenKind::Comma)?;
                let val = self.parse_expr()?;
                self.expect(&TokenKind::RParen)?;
                self.expect(&TokenKind::Semi)?;
                Ok(Stmt::CommitStar { day, val })
            }
            TokenKind::KwSortChunk => {
                self.bump();
                self.expect(&TokenKind::LParen)?;
                self.expect(&TokenKind::RParen)?;
                self.expect(&TokenKind::Semi)?;
                Ok(Stmt::SortChunk)
            }
            TokenKind::KwSwapPkt => {
                self.bump();
                self.expect(&TokenKind::LParen)?;
                let a = self.parse_expr()?;
                self.expect(&TokenKind::Comma)?;
                let b = self.parse_expr()?;
                self.expect(&TokenKind::RParen)?;
                self.expect(&TokenKind::Semi)?;
                Ok(Stmt::SwapPkt { a, b })
            }
            TokenKind::Ident(name) if name == "pkt" => {
                self.bump();
                self.expect(&TokenKind::LBracket)?;
                let idx = self.parse_expr()?;
                self.expect(&TokenKind::RBracket)?;
                let compound = self.parse_assign_op()?;
                let rhs = self.parse_expr()?;
                self.expect(&TokenKind::Semi)?;
                let val = match compound {
                    Some(op) => Expr::Bin(
                        op,
                        Box::new(Expr::PktGet(Box::new(idx.clone()))),
                        Box::new(rhs),
                    ),
                    None => rhs,
                };
                Ok(Stmt::AssignPkt { idx, val, line })
            }
            TokenKind::Ident(name) if name == "scratch" => {
                self.bump();
                self.expect(&TokenKind::LBracket)?;
                let idx = self.parse_expr()?;
                self.expect(&TokenKind::RBracket)?;
                let compound = self.parse_assign_op()?;
                let rhs = self.parse_expr()?;
                self.expect(&TokenKind::Semi)?;
                let val = match compound {
                    Some(op) => Expr::Bin(
                        op,
                        Box::new(Expr::ScratchGet(Box::new(idx.clone()))),
                        Box::new(rhs),
                    ),
                    None => rhs,
                };
                Ok(Stmt::AssignScratch { idx, val, line })
            }
            TokenKind::Ident(name) => {
                self.bump();
                if self.peek().kind == TokenKind::LParen {
                    let args = self.parse_call_args()?;
                    self.expect(&TokenKind::Semi)?;
                    Ok(Stmt::CallStmt { name, args, line })
                } else {
                    let compound = self.parse_assign_op()?;
                    let rhs = self.parse_expr()?;
                    self.expect(&TokenKind::Semi)?;
                    let expr = match compound {
                        Some(op) => {
                            Expr::Bin(op, Box::new(Expr::Local(name.clone())), Box::new(rhs))
                        }
                        None => rhs,
                    };
                    Ok(Stmt::AssignLocal { name, expr, line })
                }
            }
            other => Err(CheckError::new(
                "E017",
                line,
                format!("unexpected token in statement: {:?}", other),
            )),
        }
    }

    fn parse_expr(&mut self) -> Result<Expr, CheckError> {
        self.parse_or()
    }

    fn parse_or(&mut self) -> Result<Expr, CheckError> {
        let mut lhs = self.parse_and()?;
        while self.peek().kind == TokenKind::OrOr {
            self.bump();
            let rhs = self.parse_and()?;
            lhs = Expr::Bin(BinOp::Or, Box::new(lhs), Box::new(rhs));
        }
        Ok(lhs)
    }

    fn parse_and(&mut self) -> Result<Expr, CheckError> {
        let mut lhs = self.parse_bitor()?;
        while self.peek().kind == TokenKind::AndAnd {
            self.bump();
            let rhs = self.parse_bitor()?;
            lhs = Expr::Bin(BinOp::And, Box::new(lhs), Box::new(rhs));
        }
        Ok(lhs)
    }

    fn parse_bitor(&mut self) -> Result<Expr, CheckError> {
        let mut lhs = self.parse_bitxor()?;
        while self.peek().kind == TokenKind::Pipe {
            self.bump();
            let rhs = self.parse_bitxor()?;
            lhs = Expr::Bin(BinOp::BitOr, Box::new(lhs), Box::new(rhs));
        }
        Ok(lhs)
    }

    fn parse_bitxor(&mut self) -> Result<Expr, CheckError> {
        let mut lhs = self.parse_bitand()?;
        while self.peek().kind == TokenKind::Caret {
            self.bump();
            let rhs = self.parse_bitand()?;
            lhs = Expr::Bin(BinOp::BitXor, Box::new(lhs), Box::new(rhs));
        }
        Ok(lhs)
    }

    fn parse_bitand(&mut self) -> Result<Expr, CheckError> {
        let mut lhs = self.parse_cmp()?;
        while self.peek().kind == TokenKind::Amp {
            self.bump();
            let rhs = self.parse_cmp()?;
            lhs = Expr::Bin(BinOp::BitAnd, Box::new(lhs), Box::new(rhs));
        }
        Ok(lhs)
    }

    fn parse_cmp(&mut self) -> Result<Expr, CheckError> {
        let mut lhs = self.parse_shift()?;
        loop {
            let op = match self.peek().kind {
                TokenKind::EqEq => BinOp::Eq,
                TokenKind::BangEq => BinOp::Ne,
                TokenKind::Lt => BinOp::Lt,
                TokenKind::Le => BinOp::Le,
                TokenKind::Gt => BinOp::Gt,
                TokenKind::Ge => BinOp::Ge,
                _ => break,
            };
            self.bump();
            let rhs = self.parse_shift()?;
            lhs = Expr::Bin(op, Box::new(lhs), Box::new(rhs));
        }
        Ok(lhs)
    }

    fn parse_shift(&mut self) -> Result<Expr, CheckError> {
        let mut lhs = self.parse_add()?;
        loop {
            let op = match self.peek().kind {
                TokenKind::Shl => BinOp::Shl,
                TokenKind::Shr => BinOp::Shr,
                TokenKind::UShr => BinOp::UShr,
                _ => break,
            };
            self.bump();
            let rhs = self.parse_add()?;
            lhs = Expr::Bin(op, Box::new(lhs), Box::new(rhs));
        }
        Ok(lhs)
    }

    fn parse_add(&mut self) -> Result<Expr, CheckError> {
        let mut lhs = self.parse_mul()?;
        loop {
            let op = match self.peek().kind {
                TokenKind::Plus => BinOp::Add,
                TokenKind::Minus => BinOp::Sub,
                _ => break,
            };
            self.bump();
            let rhs = self.parse_mul()?;
            lhs = Expr::Bin(op, Box::new(lhs), Box::new(rhs));
        }
        Ok(lhs)
    }

    fn parse_mul(&mut self) -> Result<Expr, CheckError> {
        let mut lhs = self.parse_unary()?;
        loop {
            let op = match self.peek().kind {
                TokenKind::Star => BinOp::Mul,
                TokenKind::Slash => BinOp::Div,
                TokenKind::Percent => BinOp::Mod,
                _ => break,
            };
            self.bump();
            let rhs = self.parse_unary()?;
            lhs = Expr::Bin(op, Box::new(lhs), Box::new(rhs));
        }
        Ok(lhs)
    }

    fn parse_unary(&mut self) -> Result<Expr, CheckError> {
        match self.peek().kind {
            TokenKind::Minus => {
                self.bump();
                Ok(Expr::Neg(Box::new(self.parse_unary()?)))
            }
            TokenKind::Bang => {
                self.bump();
                Ok(Expr::Not(Box::new(self.parse_unary()?)))
            }
            _ => self.parse_primary(),
        }
    }

    fn parse_primary(&mut self) -> Result<Expr, CheckError> {
        let line = self.line();
        match self.peek().kind.clone() {
            TokenKind::Int(v) => {
                self.bump();
                Ok(Expr::Int(v))
            }
            TokenKind::KwTrue => {
                self.bump();
                Ok(Expr::Bool(true))
            }
            TokenKind::KwFalse => {
                self.bump();
                Ok(Expr::Bool(false))
            }
            TokenKind::LParen => {
                self.bump();
                let e = self.parse_expr()?;
                self.expect(&TokenKind::RParen)?;
                Ok(e)
            }
            TokenKind::AtReg => {
                self.bump();
                self.expect(&TokenKind::Dot)?;
                let field = self.expect_ident()?;
                if self.peek().kind == TokenKind::LBracket {
                    self.bump();
                    let idx = self.parse_expr()?;
                    self.expect(&TokenKind::RBracket)?;
                    Ok(Expr::RegIndex {
                        field,
                        idx: Box::new(idx),
                    })
                } else {
                    Ok(Expr::RegField(field))
                }
            }
            TokenKind::Ident(name) if name == "pkt" => {
                self.bump();
                if self.peek().kind == TokenKind::Dot {
                    self.bump();
                    let prop = self.expect_ident()?;
                    match prop.as_str() {
                        "len" => Ok(Expr::PktLen),
                        "idx" => Ok(Expr::PktIdx),
                        "is_last" => Ok(Expr::PktIsLast),
                        "total_chunks" => Ok(Expr::PktTotal),
                        other => Err(CheckError::new(
                            "E018",
                            line,
                            format!(
                                "unknown packet property 'pkt.{other}' (valid: len, idx, is_last, total_chunks)"
                            ),
                        )),
                    }
                } else if self.peek().kind == TokenKind::LBracket {
                    self.bump();
                    let idx = self.parse_expr()?;
                    self.expect(&TokenKind::RBracket)?;
                    Ok(Expr::PktGet(Box::new(idx)))
                } else {
                    Err(CheckError::new(
                        "E019",
                        line,
                        "expected 'pkt.<prop>' or 'pkt[idx]'",
                    ))
                }
            }
            TokenKind::Ident(name) if name == "scratch" => {
                self.bump();
                if self.peek().kind == TokenKind::Dot {
                    self.bump();
                    let prop = self.expect_ident()?;
                    if prop == "len" {
                        Ok(Expr::ScratchLen)
                    } else {
                        Err(CheckError::new(
                            "E018",
                            line,
                            format!("unknown scratch property 'scratch.{prop}' (valid: len)"),
                        ))
                    }
                } else if self.peek().kind == TokenKind::LBracket {
                    self.bump();
                    let idx = self.parse_expr()?;
                    self.expect(&TokenKind::RBracket)?;
                    Ok(Expr::ScratchGet(Box::new(idx)))
                } else {
                    Err(CheckError::new(
                        "E019",
                        line,
                        "expected 'scratch.len' or 'scratch[idx]'",
                    ))
                }
            }
            TokenKind::Ident(name) => {
                self.bump();
                if self.peek().kind == TokenKind::LParen {
                    let args = self.parse_call_args()?;
                    Ok(Expr::Call(name, args))
                } else {
                    Ok(Expr::Local(name))
                }
            }
            other => Err(CheckError::new(
                "E020",
                line,
                format!("unexpected token in expression: {:?}", other),
            )),
        }
    }
}

pub fn parse(toks: &[Token]) -> Result<Program, CheckError> {
    Parser::new(toks).parse_program()
}
