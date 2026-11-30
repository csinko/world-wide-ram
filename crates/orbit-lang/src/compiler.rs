//! Bytecode code generator lowering a checked ORBIT AST into a `.orbc` image.

use crate::ast::*;
use crate::bytecode::{Op, ProgramImage};
use crate::checker::{CheckError, MemoryReport, RegSlot};
use std::collections::HashMap;

const MAX_BYTECODE_LEN: usize = 960;

struct Emitter<'a> {
    report: &'a MemoryReport,
    code: Vec<u8>,
    locals: HashMap<String, u8>,
}

impl<'a> Emitter<'a> {
    fn new(report: &'a MemoryReport) -> Self {
        Self {
            report,
            code: Vec::new(),
            locals: HashMap::new(),
        }
    }

    fn emit_op(&mut self, op: Op) {
        self.code.push(op as u8);
    }

    fn emit_u16_placeholder(&mut self) -> usize {
        let pos = self.code.len();
        self.code.extend_from_slice(&[0, 0]);
        pos
    }

    fn patch_u16(&mut self, pos: usize, target: usize) {
        let bytes = (target as u16).to_be_bytes();
        self.code[pos] = bytes[0];
        self.code[pos + 1] = bytes[1];
    }

    fn reg_slot(&self, name: &str) -> &RegSlot {
        let idx = self.report.reg_map[name];
        &self.report.reg_slots[idx]
    }

    fn local_slot(&mut self, name: &str) -> u8 {
        if let Some(&slot) = self.locals.get(name) {
            slot
        } else {
            let slot = self.locals.len() as u8;
            self.locals.insert(name.to_string(), slot);
            slot
        }
    }

    fn compile_expr(&mut self, expr: &Expr) {
        match expr {
            Expr::Int(v) => {
                self.emit_op(Op::PushI64);
                self.code.extend_from_slice(&v.to_be_bytes());
            }
            Expr::Bool(b) => {
                self.emit_op(Op::PushI64);
                let val: i64 = if *b { 1 } else { 0 };
                self.code.extend_from_slice(&val.to_be_bytes());
            }
            Expr::Local(name) => {
                let slot = self.local_slot(name);
                self.emit_op(Op::LoadLocal);
                self.code.push(slot);
            }
            Expr::RegField(name) => {
                let slot = self.reg_slot(name);
                let (off, sz, signed) = (slot.offset, slot.size, u8::from(slot.signed));
                self.emit_op(Op::LoadReg);
                self.code.extend_from_slice(&[off, sz, signed]);
            }
            Expr::PktLen => self.emit_op(Op::PktLen),
            Expr::PktIdx => self.emit_op(Op::PktIdx),
            Expr::PktIsLast => self.emit_op(Op::PktIsLast),
            Expr::PktGet(idx) => {
                self.compile_expr(idx);
                self.emit_op(Op::PktGet);
            }
            Expr::Neg(e) => {
                self.compile_expr(e);
                self.emit_op(Op::Neg);
            }
            Expr::Not(e) => {
                self.compile_expr(e);
                self.emit_op(Op::Not);
            }
            Expr::Call(name, args) => {
                for arg in args {
                    self.compile_expr(arg);
                }
                match name.as_str() {
                    "abs" => self.emit_op(Op::Abs),
                    "min" => self.emit_op(Op::Min),
                    "max" => self.emit_op(Op::Max),
                    _ => unreachable!("checked in checker::check_expr"),
                }
            }
            Expr::Bin(op, a, b) => {
                self.compile_expr(a);
                self.compile_expr(b);
                let byte_op = match op {
                    BinOp::Add => Op::Add,
                    BinOp::Sub => Op::Sub,
                    BinOp::Mul => Op::Mul,
                    BinOp::Div => Op::Div,
                    BinOp::Mod => Op::Mod,
                    BinOp::Eq => Op::Eq,
                    BinOp::Ne => Op::Ne,
                    BinOp::Lt => Op::Lt,
                    BinOp::Le => Op::Le,
                    BinOp::Gt => Op::Gt,
                    BinOp::Ge => Op::Ge,
                    BinOp::And => Op::And,
                    BinOp::Or => Op::Or,
                    BinOp::BitAnd => Op::BitAnd,
                    BinOp::BitOr => Op::BitOr,
                    BinOp::BitXor => Op::BitXor,
                    BinOp::Shl => Op::Shl,
                    BinOp::Shr => Op::Shr,
                };
                self.emit_op(byte_op);
            }
        }
    }

    fn compile_stmt(&mut self, stmt: &Stmt) {
        match stmt {
            Stmt::Let { name, expr, .. } | Stmt::AssignLocal { name, expr, .. } => {
                self.compile_expr(expr);
                let slot = self.local_slot(name);
                self.emit_op(Op::StoreLocal);
                self.code.push(slot);
            }
            Stmt::AssignReg { field, expr, .. } => {
                self.compile_expr(expr);
                let slot = self.reg_slot(field);
                let (off, sz) = (slot.offset, slot.size);
                self.emit_op(Op::StoreReg);
                self.code.extend_from_slice(&[off, sz]);
            }
            Stmt::AssignPkt { idx, val, .. } => {
                self.compile_expr(idx);
                self.compile_expr(val);
                self.emit_op(Op::PktSet);
            }
            Stmt::If {
                cond,
                then_body,
                else_body,
            } => {
                self.compile_expr(cond);
                self.emit_op(Op::JmpIfFalse);
                let else_patch = self.emit_u16_placeholder();
                for s in then_body {
                    self.compile_stmt(s);
                }
                if else_body.is_empty() {
                    let end = self.code.len();
                    self.patch_u16(else_patch, end);
                } else {
                    self.emit_op(Op::Jmp);
                    let end_patch = self.emit_u16_placeholder();
                    let else_start = self.code.len();
                    self.patch_u16(else_patch, else_start);
                    for s in else_body {
                        self.compile_stmt(s);
                    }
                    let end = self.code.len();
                    self.patch_u16(end_patch, end);
                }
            }
            Stmt::While { cond, body } => {
                let loop_start = self.code.len();
                self.compile_expr(cond);
                self.emit_op(Op::JmpIfFalse);
                let exit_patch = self.emit_u16_placeholder();
                for s in body {
                    self.compile_stmt(s);
                }
                self.emit_op(Op::Jmp);
                self.code
                    .extend_from_slice(&(loop_start as u16).to_be_bytes());
                let end = self.code.len();
                self.patch_u16(exit_patch, end);
            }
            Stmt::CommitStar { day, val } => {
                self.compile_expr(day);
                self.compile_expr(val);
                self.emit_op(Op::CommitStar);
            }
            Stmt::SortChunk => self.emit_op(Op::SortChunk),
            Stmt::SwapPkt { a, b } => {
                self.compile_expr(a);
                self.compile_expr(b);
                self.emit_op(Op::SwapPkt);
            }
        }
    }
}

pub fn compile(program: &Program, report: &MemoryReport) -> Result<ProgramImage, CheckError> {
    let mut init_regs = [0u8; 16];
    for slot in &report.reg_slots {
        let off = slot.offset as usize;
        let v = slot.init;
        match slot.size {
            1 => init_regs[off] = v as u8,
            2 => init_regs[off..off + 2].copy_from_slice(&(v as u16).to_be_bytes()),
            4 => init_regs[off..off + 4].copy_from_slice(&(v as u32).to_be_bytes()),
            8 => init_regs[off..off + 8].copy_from_slice(&v.to_be_bytes()),
            _ => {}
        }
    }

    let mut em = Emitter::new(report);
    for pass in &program.passes {
        em.locals.clear();
        em.compile_expr(&pass.when_expr);
        em.emit_op(Op::JmpIfFalse);
        let skip_patch = em.emit_u16_placeholder();
        for stmt in &pass.body {
            em.compile_stmt(stmt);
        }
        // Only the first matching pass executes per packet arrival.
        em.emit_op(Op::Halt);
        let next_pass = em.code.len();
        em.patch_u16(skip_patch, next_pass);
    }
    em.emit_op(Op::Halt);

    if em.code.len() > MAX_BYTECODE_LEN {
        return Err(CheckError::new(
            "E090",
            0,
            format!(
                "compiled bytecode ({} bytes) exceeds single-packet limit ({} bytes)",
                em.code.len(),
                MAX_BYTECODE_LEN
            ),
        ));
    }

    Ok(ProgramImage {
        init_regs,
        code: em.code,
    })
}

#[cfg(test)]
mod tests {
    use crate::{bytecode::ProgramImage, compile_source};

    #[test]
    fn rejects_local_ram_and_reg_overflow() {
        let bad_local = "var secret_local = 42;\npass NOOP when true {}";
        assert_eq!(compile_source(bad_local).unwrap_err()[0].code, "E009");

        let bad_reg = r#"
            @reg reg a: i64 = 0
            @reg reg b: i64 = 0
            @reg reg c: u8 = 0
            pass NOOP when true {}
        "#;
        assert_eq!(compile_source(bad_reg).unwrap_err()[0].code, "E042");

        let bad_ring_in_reg = "@reg ring too_big: [i64; 4]\npass NOOP when true {}";
        assert_eq!(compile_source(bad_ring_in_reg).unwrap_err()[0].code, "E043");
    }

    #[test]
    fn compiles_and_round_trips_orbc_image() {
        let src = r#"
            @reg reg phase: u8 = 0
            @reg reg answer: i64 = 0
            @ocean ring nums: [i64; 128]

            pass SUM when @reg.phase == 0 {
                sort_chunk();
                let i = 0;
                while i < pkt.len {
                    @reg.answer = @reg.answer + abs(pkt[i]);
                    i = i + 1;
                }
                if pkt.is_last {
                    @reg.phase = 1;
                    commit_star(1, @reg.answer);
                }
            }
        "#;
        let (img, rep) = compile_source(src).unwrap();
        assert_eq!(rep.reg_bytes, 9);
        assert_eq!(rep.ocean_bytes, 1024);

        let bytes = img.to_bytes();
        assert!(bytes.len() < 300);
        assert_eq!(ProgramImage::from_bytes(&bytes).unwrap(), img);
    }
}
