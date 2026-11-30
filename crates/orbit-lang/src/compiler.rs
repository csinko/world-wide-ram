use crate::ast::*;
use crate::bytecode::{Op, ProgramImage};
use crate::checker::{AirSlot, CheckError, MemoryReport};
use std::collections::HashMap;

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
        let b = (target as u16).to_be_bytes();
        self.code[pos] = b[0];
        self.code[pos + 1] = b[1];
    }

    fn air_slot(&self, name: &str) -> &AirSlot {
        let idx = self.report.air_map[name];
        &self.report.air_slots[idx]
    }

    fn local_slot(&mut self, name: &str) -> u8 {
        if let Some(&s) = self.locals.get(name) {
            s
        } else {
            let s = self.locals.len() as u8;
            self.locals.insert(name.to_string(), s);
            s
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
                self.code.extend_from_slice(&(if *b { 1i64 } else { 0i64 }).to_be_bytes());
            }
            Expr::Local(name) => {
                let s = self.local_slot(name);
                self.emit_op(Op::LoadLocal);
                self.code.push(s);
            }
            Expr::AirField(name) => {
                let slot = self.air_slot(name);
                let (off, sz, signed) = (slot.offset, slot.size, if slot.signed { 1 } else { 0 });
                self.emit_op(Op::LoadAir);
                self.code.push(off);
                self.code.push(sz);
                self.code.push(signed);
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
                for a in args {
                    self.compile_expr(a);
                }
                match name.as_str() {
                    "abs" => self.emit_op(Op::Abs),
                    "min" => self.emit_op(Op::Min),
                    "max" => self.emit_op(Op::Max),
                    _ => unreachable!(),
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
                };
                self.emit_op(byte_op);
            }
        }
    }

    fn compile_stmt(&mut self, stmt: &Stmt) {
        match stmt {
            Stmt::Let { name, expr, .. } | Stmt::AssignLocal { name, expr, .. } => {
                self.compile_expr(expr);
                let s = self.local_slot(name);
                self.emit_op(Op::StoreLocal);
                self.code.push(s);
            }
            Stmt::AssignAir { field, expr, .. } => {
                self.compile_expr(expr);
                let slot = self.air_slot(field);
                let (off, sz) = (slot.offset, slot.size);
                self.emit_op(Op::StoreAir);
                self.code.push(off);
                self.code.push(sz);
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
                let back = (loop_start as u16).to_be_bytes();
                self.code.extend_from_slice(&back);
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
    let mut init_air = [0u8; 16];
    for slot in &report.air_slots {
        let off = slot.offset as usize;
        let v = slot.init;
        match slot.size {
            1 => init_air[off] = v as u8,
            2 => init_air[off..off + 2].copy_from_slice(&(v as u16).to_be_bytes()),
            4 => init_air[off..off + 4].copy_from_slice(&(v as u32).to_be_bytes()),
            8 => init_air[off..off + 8].copy_from_slice(&v.to_be_bytes()),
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
        // Only one matching pass runs per packet arrival; halt after match
        em.emit_op(Op::Halt);
        let next_pass = em.code.len();
        em.patch_u16(skip_patch, next_pass);
    }
    em.emit_op(Op::Halt);

    if em.code.len() > 960 {
        return Err(CheckError::new(
            "E090",
            0,
            format!(
                "compiled bytecode ({} bytes) exceeds single-packet orbital limit (960 bytes)",
                em.code.len()
            ),
        ));
    }

    Ok(ProgramImage {
        init_air,
        code: em.code,
    })
}

#[cfg(test)]
mod tests {
    use crate::compile_source;

    #[test]
    fn rejects_local_ram_and_air_overflow() {
        let bad_local = r#"
            var secret_local = 42;
            pass NOOP when true { }
        "#;
        let errs = compile_source(bad_local).unwrap_err();
        assert_eq!(errs[0].code, "E009");

        let bad_air = r#"
            @air reg a: i64 = 0
            @air reg b: i64 = 0
            @air reg c: u8 = 0
            pass NOOP when true { }
        "#;
        let errs = compile_source(bad_air).unwrap_err();
        assert_eq!(errs[0].code, "E042");
    }

    #[test]
    fn compiles_valid_day0_program() {
        let src = r#"
            @air reg phase: u8 = 0
            @air reg answer: i64 = 0
            @ocean ring nums: [i64; 128]

            pass SUM when @air.phase == 0 {
                let i = 0;
                while i < pkt.len {
                    @air.answer = @air.answer + pkt[i];
                    i = i + 1;
                }
                if pkt.is_last {
                    @air.phase = 1;
                    commit_star(1, @air.answer);
                }
            }
        "#;
        let (img, rep) = compile_source(src).unwrap();
        assert_eq!(rep.air_bytes, 9);
        assert_eq!(rep.ocean_bytes, 1024);
        assert!(img.to_bytes().len() < 300);
    }
}
