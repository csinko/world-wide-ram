//! Bytecode code generator lowering a checked ORBIT AST into a `.orbc` image.

use crate::ast::*;
use crate::bytecode::{Op, ProgramImage};
use crate::checker::{CheckError, MemoryReport, RegSlot};
use std::collections::HashMap;

const MAX_BYTECODE_LEN: usize = 960;

struct LoopCtx {
    continue_target: usize,
    break_patches: Vec<usize>,
}

struct Emitter<'a> {
    report: &'a MemoryReport,
    code: Vec<u8>,
    locals: HashMap<String, u8>,
    loops: Vec<LoopCtx>,
}

fn fold_expr(expr: &Expr) -> Expr {
    match expr {
        Expr::Bool(b) => Expr::Int(i64::from(*b)),
        Expr::Neg(e) => match fold_expr(e) {
            Expr::Int(v) => Expr::Int(v.wrapping_neg()),
            other => Expr::Neg(Box::new(other)),
        },
        Expr::Not(e) => match fold_expr(e) {
            Expr::Int(v) => Expr::Int(i64::from(v == 0)),
            other => Expr::Not(Box::new(other)),
        },
        Expr::PktGet(e) => Expr::PktGet(Box::new(fold_expr(e))),
        Expr::RegIndex { field, idx } => Expr::RegIndex {
            field: field.clone(),
            idx: Box::new(fold_expr(idx)),
        },
        Expr::Call(name, args) => {
            let folded: Vec<Expr> = args.iter().map(fold_expr).collect();
            match (name.as_str(), folded.as_slice()) {
                ("abs", [Expr::Int(a)]) => Expr::Int(a.wrapping_abs()),
                ("min", [Expr::Int(a), Expr::Int(b)]) => Expr::Int((*a).min(*b)),
                ("max", [Expr::Int(a), Expr::Int(b)]) => Expr::Int((*a).max(*b)),
                _ => Expr::Call(name.clone(), folded),
            }
        }
        Expr::Bin(op, a, b) => {
            let fa = fold_expr(a);
            let fb = fold_expr(b);
            match (op, &fa, &fb) {
                // Short-circuit constant folding
                (BinOp::And, Expr::Int(0), _) => return Expr::Int(0),
                (BinOp::Or, Expr::Int(v), _) if *v != 0 => return Expr::Int(1),
                (_, Expr::Int(x), Expr::Int(y)) => {
                    let v = match op {
                        BinOp::Add => x.wrapping_add(*y),
                        BinOp::Sub => x.wrapping_sub(*y),
                        BinOp::Mul => x.wrapping_mul(*y),
                        BinOp::Div => {
                            if *y == 0 {
                                0
                            } else {
                                x.wrapping_div(*y)
                            }
                        }
                        BinOp::Mod => {
                            if *y == 0 {
                                0
                            } else {
                                x.wrapping_rem(*y)
                            }
                        }
                        BinOp::Eq => i64::from(x == y),
                        BinOp::Ne => i64::from(x != y),
                        BinOp::Lt => i64::from(x < y),
                        BinOp::Le => i64::from(x <= y),
                        BinOp::Gt => i64::from(x > y),
                        BinOp::Ge => i64::from(x >= y),
                        BinOp::And => i64::from(*x != 0 && *y != 0),
                        BinOp::Or => i64::from(*x != 0 || *y != 0),
                        BinOp::BitAnd => x & y,
                        BinOp::BitOr => x | y,
                        BinOp::BitXor => x ^ y,
                        BinOp::Shl => x.wrapping_shl((*y as u32) & 63),
                        BinOp::Shr => x.wrapping_shr((*y as u32) & 63),
                        BinOp::UShr => (*x as u64).wrapping_shr((*y as u32) & 63) as i64,
                    };
                    return Expr::Int(v);
                }
                _ => Expr::Bin(*op, Box::new(fa), Box::new(fb)),
            }
        }
        other => other.clone(),
    }
}

impl<'a> Emitter<'a> {
    fn new(report: &'a MemoryReport) -> Self {
        Self {
            report,
            code: Vec::new(),
            locals: HashMap::new(),
            loops: Vec::new(),
        }
    }

    fn emit_op(&mut self, op: Op) {
        self.code.push(op as u8);
    }

    fn emit_int(&mut self, v: i64) {
        if v == 0 {
            self.emit_op(Op::PushZero);
        } else if v == 1 {
            self.emit_op(Op::PushOne);
        } else if (i8::MIN as i64..=i8::MAX as i64).contains(&v) {
            self.emit_op(Op::PushI8);
            self.code.push(v as i8 as u8);
        } else if (i16::MIN as i64..=i16::MAX as i64).contains(&v) {
            self.emit_op(Op::PushI16);
            self.code.extend_from_slice(&(v as i16).to_be_bytes());
        } else if (i32::MIN as i64..=i32::MAX as i64).contains(&v) {
            self.emit_op(Op::PushI32);
            self.code.extend_from_slice(&(v as i32).to_be_bytes());
        } else {
            self.emit_op(Op::PushI64);
            self.code.extend_from_slice(&v.to_be_bytes());
        }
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

    /// Emit code that jumps to any patch added to `false_patches` if `expr` evaluates to false (0),
    /// short-circuiting `&&` and `||` directly into branches without materializing intermediate booleans.
    fn compile_jump_if_false(&mut self, expr: &Expr, false_patches: &mut Vec<usize>) {
        match expr {
            Expr::Bin(BinOp::And, a, b) => {
                self.compile_jump_if_false(a, false_patches);
                self.compile_jump_if_false(b, false_patches);
            }
            Expr::Bin(BinOp::Or, a, b) => {
                let mut try_b = Vec::new();
                self.compile_jump_if_false(a, &mut try_b);
                self.emit_op(Op::Jmp);
                let true_patch = self.emit_u16_placeholder();
                let b_start = self.code.len();
                for p in try_b {
                    self.patch_u16(p, b_start);
                }
                self.compile_jump_if_false(b, false_patches);
                let after = self.code.len();
                self.patch_u16(true_patch, after);
            }
            _ => {
                self.compile_folded_expr(expr);
                self.emit_op(Op::JmpIfFalse);
                false_patches.push(self.emit_u16_placeholder());
            }
        }
    }

    fn compile_expr(&mut self, expr: &Expr) {
        let folded = fold_expr(expr);
        self.compile_folded_expr(&folded);
    }

    fn compile_folded_expr(&mut self, expr: &Expr) {
        match expr {
            Expr::Int(v) => self.emit_int(*v),
            Expr::Bool(b) => self.emit_int(i64::from(*b)),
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
            Expr::RegIndex { field, idx } => {
                let slot = self.reg_slot(field);
                let (base_off, elem_sz, len, signed) =
                    (slot.offset, slot.size, slot.len, u8::from(slot.signed));
                if let Expr::Int(k) = idx.as_ref() {
                    if *k >= 0 && (*k as usize) < len as usize {
                        let off = base_off + (*k as u8) * elem_sz;
                        self.emit_op(Op::LoadReg);
                        self.code.extend_from_slice(&[off, elem_sz, signed]);
                        return;
                    }
                }
                self.compile_folded_expr(idx);
                self.emit_op(Op::LoadRegIdx);
                self.code
                    .extend_from_slice(&[base_off, elem_sz, len, signed]);
            }
            Expr::PktLen => self.emit_op(Op::PktLen),
            Expr::PktIdx => self.emit_op(Op::PktIdx),
            Expr::PktIsLast => self.emit_op(Op::PktIsLast),
            Expr::PktTotal => self.emit_op(Op::PktTotal),
            Expr::PktGet(idx) => {
                self.compile_folded_expr(idx);
                self.emit_op(Op::PktGet);
            }
            Expr::Neg(e) => {
                self.compile_folded_expr(e);
                self.emit_op(Op::Neg);
            }
            Expr::Not(e) => {
                self.compile_folded_expr(e);
                self.emit_op(Op::Not);
            }
            Expr::Call(name, args) => {
                for arg in args {
                    self.compile_folded_expr(arg);
                }
                match name.as_str() {
                    "abs" => self.emit_op(Op::Abs),
                    "min" => self.emit_op(Op::Min),
                    "max" => self.emit_op(Op::Max),
                    _ => unreachable!("checked in checker::check_expr"),
                }
            }
            Expr::Bin(BinOp::And, a, b) => {
                let mut false_patches = Vec::new();
                self.compile_jump_if_false(a, &mut false_patches);
                self.compile_jump_if_false(b, &mut false_patches);
                self.emit_op(Op::PushOne);
                self.emit_op(Op::Jmp);
                let end_patch = self.emit_u16_placeholder();
                let false_pos = self.code.len();
                for p in false_patches {
                    self.patch_u16(p, false_pos);
                }
                self.emit_op(Op::PushZero);
                let end_pos = self.code.len();
                self.patch_u16(end_patch, end_pos);
            }
            Expr::Bin(BinOp::Or, a, b) => {
                let mut try_b = Vec::new();
                self.compile_jump_if_false(a, &mut try_b);
                self.emit_op(Op::PushOne);
                self.emit_op(Op::Jmp);
                let end_patch1 = self.emit_u16_placeholder();
                let b_start = self.code.len();
                for p in try_b {
                    self.patch_u16(p, b_start);
                }
                let mut false_patches = Vec::new();
                self.compile_jump_if_false(b, &mut false_patches);
                self.emit_op(Op::PushOne);
                self.emit_op(Op::Jmp);
                let end_patch2 = self.emit_u16_placeholder();
                let false_pos = self.code.len();
                for p in false_patches {
                    self.patch_u16(p, false_pos);
                }
                self.emit_op(Op::PushZero);
                let end_pos = self.code.len();
                self.patch_u16(end_patch1, end_pos);
                self.patch_u16(end_patch2, end_pos);
            }
            Expr::Bin(op, a, b) => {
                self.compile_folded_expr(a);
                self.compile_folded_expr(b);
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
                    BinOp::UShr => Op::UShr,
                };
                self.emit_op(byte_op);
            }
        }
    }

    fn compile_stmt(&mut self, stmt: &Stmt) {
        match stmt {
            Stmt::Let { name, expr, .. } => {
                self.compile_expr(expr);
                let slot = self.local_slot(name);
                self.emit_op(Op::StoreLocal);
                self.code.push(slot);
            }
            Stmt::AssignLocal { name, expr, .. } => {
                let folded = fold_expr(expr);
                let is_inc_one = match &folded {
                    Expr::Bin(BinOp::Add, a, b) => matches!(
                        (a.as_ref(), b.as_ref()),
                        (Expr::Local(n), Expr::Int(1)) | (Expr::Int(1), Expr::Local(n))
                            if n == name
                    ),
                    _ => false,
                };
                let slot = self.local_slot(name);
                if is_inc_one {
                    self.emit_op(Op::IncLocal);
                    self.code.push(slot);
                } else {
                    self.compile_folded_expr(&folded);
                    self.emit_op(Op::StoreLocal);
                    self.code.push(slot);
                }
            }
            Stmt::AssignReg { field, expr, .. } => {
                self.compile_expr(expr);
                let slot = self.reg_slot(field);
                let (off, sz) = (slot.offset, slot.size);
                self.emit_op(Op::StoreReg);
                self.code.extend_from_slice(&[off, sz]);
            }
            Stmt::AssignRegIndex {
                field, idx, expr, ..
            } => {
                let slot = self.reg_slot(field);
                let (base_off, elem_sz, len) = (slot.offset, slot.size, slot.len);
                let folded_idx = fold_expr(idx);
                if let Expr::Int(k) = folded_idx {
                    if k >= 0 && (k as usize) < len as usize {
                        self.compile_expr(expr);
                        let off = base_off + (k as u8) * elem_sz;
                        self.emit_op(Op::StoreReg);
                        self.code.extend_from_slice(&[off, elem_sz]);
                        return;
                    }
                }
                self.compile_folded_expr(&folded_idx);
                self.compile_expr(expr);
                self.emit_op(Op::StoreRegIdx);
                self.code.extend_from_slice(&[base_off, elem_sz, len]);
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
                let folded = fold_expr(cond);
                let mut else_patches = Vec::new();
                self.compile_jump_if_false(&folded, &mut else_patches);
                for s in then_body {
                    self.compile_stmt(s);
                }
                if else_body.is_empty() {
                    let end = self.code.len();
                    for p in else_patches {
                        self.patch_u16(p, end);
                    }
                } else {
                    self.emit_op(Op::Jmp);
                    let end_patch = self.emit_u16_placeholder();
                    let else_start = self.code.len();
                    for p in else_patches {
                        self.patch_u16(p, else_start);
                    }
                    for s in else_body {
                        self.compile_stmt(s);
                    }
                    let end = self.code.len();
                    self.patch_u16(end_patch, end);
                }
            }
            Stmt::While { cond, body } => {
                let loop_start = self.code.len();
                let folded = fold_expr(cond);
                let mut exit_patches = Vec::new();
                self.compile_jump_if_false(&folded, &mut exit_patches);
                self.loops.push(LoopCtx {
                    continue_target: loop_start,
                    break_patches: Vec::new(),
                });
                for s in body {
                    self.compile_stmt(s);
                }
                let ctx = self.loops.pop().unwrap();
                self.emit_op(Op::Jmp);
                self.code
                    .extend_from_slice(&(loop_start as u16).to_be_bytes());
                let end = self.code.len();
                for p in exit_patches.into_iter().chain(ctx.break_patches) {
                    self.patch_u16(p, end);
                }
            }
            Stmt::Break { .. } => {
                self.emit_op(Op::Jmp);
                let patch = self.emit_u16_placeholder();
                if let Some(ctx) = self.loops.last_mut() {
                    ctx.break_patches.push(patch);
                }
            }
            Stmt::Continue { .. } => {
                if let Some(ctx) = self.loops.last() {
                    let target = ctx.continue_target;
                    self.emit_op(Op::Jmp);
                    self.code.extend_from_slice(&(target as u16).to_be_bytes());
                }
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
        let v = slot.init;
        let elem_sz = slot.size as usize;
        for k in 0..slot.len as usize {
            let off = slot.offset as usize + k * elem_sz;
            match elem_sz {
                1 => init_regs[off] = v as u8,
                2 => init_regs[off..off + 2].copy_from_slice(&(v as u16).to_be_bytes()),
                4 => init_regs[off..off + 4].copy_from_slice(&(v as u32).to_be_bytes()),
                8 => init_regs[off..off + 8].copy_from_slice(&v.to_be_bytes()),
                _ => {}
            }
        }
    }

    let mut em = Emitter::new(report);
    for pass in &program.passes {
        em.locals.clear();
        let when_folded = fold_expr(&pass.when_expr);
        match when_folded {
            Expr::Int(0) => continue,
            Expr::Int(_) => {
                for stmt in &pass.body {
                    em.compile_stmt(stmt);
                }
                em.emit_op(Op::Halt);
            }
            _ => {
                let mut skip_patches = Vec::new();
                em.compile_jump_if_false(&when_folded, &mut skip_patches);
                for stmt in &pass.body {
                    em.compile_stmt(stmt);
                }
                // Only the first matching pass executes per packet arrival.
                em.emit_op(Op::Halt);
                let next_pass = em.code.len();
                for p in skip_patches {
                    em.patch_u16(p, next_pass);
                }
            }
        }
    }
    em.emit_op(Op::Halt);

    if em.code.len() > MAX_BYTECODE_LEN {
        return Err(CheckError::new(
            "E090",
            0,
            format!(
                "compiled bytecode ({} bytes) exceeds the per-page limit ({} bytes)",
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

    #[test]
    fn validates_break_continue_reg_arrays_and_literals() {
        // break/continue outside loop -> E054
        assert_eq!(
            compile_source("pass P when true { break; }").unwrap_err()[0].code,
            "E054"
        );
        assert_eq!(
            compile_source("pass P when true { continue; }").unwrap_err()[0].code,
            "E054"
        );

        // empty/bad hex or binary literal -> E002
        assert_eq!(
            compile_source("pass P when true { let x = 0x; }").unwrap_err()[0].code,
            "E002"
        );
        assert_eq!(
            compile_source("pass P when true { let x = 0b102; }").unwrap_err()[0].code,
            "E002"
        );

        // built-in arity check -> E053
        assert_eq!(
            compile_source("pass P when true { let x = min(1); }").unwrap_err()[0].code,
            "E053"
        );

        // @reg array overflow -> E042
        let overflow = "@reg reg a: [u16; 9] = 0\npass P when true {}";
        assert_eq!(compile_source(overflow).unwrap_err()[0].code, "E042");

        // array used without index -> E055; scalar indexed -> E056
        let unindexed = r#"
            @reg reg arr: [u8; 4] = 0
            pass P when true { let x = @reg.arr; }
        "#;
        assert_eq!(compile_source(unindexed).unwrap_err()[0].code, "E055");

        let indexed_scalar = r#"
            @reg reg s: u8 = 0
            pass P when true { @reg.s[0] = 1; }
        "#;
        assert_eq!(compile_source(indexed_scalar).unwrap_err()[0].code, "E056");
    }

    #[test]
    fn folds_constants_and_shrinks_day1_bytecode() {
        let folded = r#"
            @reg reg out: i64 = 0
            pass P when true {
                @reg.out = ((1 << 16) - 1) + (0xFF & 0b1111_0000) + abs(-5);
            }
        "#;
        let (img, _) = compile_source(folded).unwrap();
        // Entire RHS folds into a single PushI32 + StoreReg + Halt (<= 12 B)!
        assert!(
            img.code.len() <= 12,
            "expected constant-folded code <= 12 B, got {} B",
            img.code.len()
        );

        let day1_p1 = include_str!("../../../puzzles/day1_p1.orb");
        let (img1, rep1) = compile_source(day1_p1).unwrap();
        assert_eq!(rep1.reg_bytes, 16);
        assert!(
            img1.code.len() < 420,
            "expected Day 1 Part 1 bytecode < 420 B, got {} B",
            img1.code.len()
        );

        let day1_p2 = include_str!("../../../puzzles/day1_p2.orb");
        let (img2, rep2) = compile_source(day1_p2).unwrap();
        assert_eq!(rep2.reg_bytes, 16);
        assert!(
            img2.code.len() < 420,
            "expected Day 1 Part 2 bytecode < 420 B, got {} B",
            img2.code.len()
        );
    }
}
