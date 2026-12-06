//! Optimizing bytecode code generator lowering a checked ORBIT AST into a `.orbc` image.

use crate::ast::*;
use crate::bytecode::{Op, ProgramImage};
use crate::checker::{CheckError, MemoryReport, RegSlot};
use std::collections::HashMap;

const MAX_BYTECODE_LEN: usize = 960;

struct LoopCtx {
    continue_target: Option<usize>,
    continue_patches: Vec<usize>,
    break_patches: Vec<usize>,
}

struct PendingCall {
    fn_name: String,
    target_patch: usize,
    frame_patch: usize,
}

struct Emitter<'a> {
    report: &'a MemoryReport,
    code: Vec<u8>,
    locals: HashMap<String, u8>,
    loops: Vec<LoopCtx>,
    fn_calls: Vec<PendingCall>,
    scope_frame_patches: Vec<usize>,
    temp_counter: usize,
}

fn gcd_u64(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        let t = a % b;
        a = b;
        b = t;
    }
    a
}

fn mod_pow(base: i64, exp: i64, modulus: i64) -> i64 {
    if modulus <= 0 || exp < 0 {
        return 0;
    }
    let m = modulus as u128;
    let mut b = ((base as i128).rem_euclid(m as i128)) as u128;
    let mut e = exp as u64;
    let mut res = 1u128 % m;
    while e > 0 {
        if (e & 1) != 0 {
            res = (res * b) % m;
        }
        b = (b * b) % m;
        e >>= 1;
    }
    res as i64
}

fn is_pow2(v: i64) -> Option<i64> {
    if v > 1 && (v as u64).is_power_of_two() {
        Some((v as u64).trailing_zeros() as i64)
    } else {
        None
    }
}

fn fold_expr(expr: &Expr, consts: &HashMap<String, i64>, locals: &HashMap<String, u8>) -> Expr {
    match expr {
        Expr::Bool(b) => Expr::Int(i64::from(*b)),
        Expr::ScratchLen => Expr::Int(1024),
        Expr::Local(name) => {
            if !locals.contains_key(name) {
                if let Some(&v) = consts.get(name) {
                    return Expr::Int(v);
                }
            }
            Expr::Local(name.clone())
        }
        Expr::Neg(e) => match fold_expr(e, consts, locals) {
            Expr::Int(v) => Expr::Int(v.wrapping_neg()),
            Expr::Neg(inner) => *inner,
            other => Expr::Neg(Box::new(other)),
        },
        Expr::Not(e) => match fold_expr(e, consts, locals) {
            Expr::Int(v) => Expr::Int(i64::from(v == 0)),
            other => Expr::Not(Box::new(other)),
        },
        Expr::PktGet(e) => Expr::PktGet(Box::new(fold_expr(e, consts, locals))),
        Expr::ScratchGet(e) => Expr::ScratchGet(Box::new(fold_expr(e, consts, locals))),
        Expr::RegIndex { field, idx } => Expr::RegIndex {
            field: field.clone(),
            idx: Box::new(fold_expr(idx, consts, locals)),
        },
        Expr::Call(name, args) => {
            let folded: Vec<Expr> = args.iter().map(|a| fold_expr(a, consts, locals)).collect();
            match (name.as_str(), folded.as_slice()) {
                ("abs", [Expr::Int(a)]) => Expr::Int(a.wrapping_abs()),
                ("min", [Expr::Int(a), Expr::Int(b)]) => Expr::Int((*a).min(*b)),
                ("max", [Expr::Int(a), Expr::Int(b)]) => Expr::Int((*a).max(*b)),
                ("popcnt", [Expr::Int(a)]) => Expr::Int((*a as u64).count_ones() as i64),
                ("ctz", [Expr::Int(a)]) => Expr::Int((*a as u64).trailing_zeros() as i64),
                ("clz", [Expr::Int(a)]) => Expr::Int((*a as u64).leading_zeros() as i64),
                ("gcd", [Expr::Int(a), Expr::Int(b)]) => {
                    Expr::Int(gcd_u64(a.unsigned_abs(), b.unsigned_abs()) as i64)
                }
                ("modpow", [Expr::Int(b), Expr::Int(e), Expr::Int(m)]) => {
                    Expr::Int(mod_pow(*b, *e, *m))
                }
                ("clamp", [Expr::Int(x), Expr::Int(lo), Expr::Int(hi)]) => {
                    Expr::Int(if lo <= hi { (*x).clamp(*lo, *hi) } else { *x })
                }
                _ => Expr::Call(name.clone(), folded),
            }
        }
        Expr::Bin(op, a, b) => {
            let fa = fold_expr(a, consts, locals);
            let fb = fold_expr(b, consts, locals);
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
                // Algebraic identities & strength reduction
                (BinOp::Add, x, Expr::Int(0))
                | (BinOp::Add, Expr::Int(0), x)
                | (BinOp::Sub, x, Expr::Int(0))
                | (BinOp::Mul, x, Expr::Int(1))
                | (BinOp::Mul, Expr::Int(1), x)
                | (BinOp::Div, x, Expr::Int(1))
                | (BinOp::BitOr, x, Expr::Int(0))
                | (BinOp::BitOr, Expr::Int(0), x)
                | (BinOp::BitXor, x, Expr::Int(0))
                | (BinOp::BitXor, Expr::Int(0), x)
                | (BinOp::Shl, x, Expr::Int(0))
                | (BinOp::Shr, x, Expr::Int(0))
                | (BinOp::UShr, x, Expr::Int(0)) => return x.clone(),
                (BinOp::Mul, _, Expr::Int(0))
                | (BinOp::Mul, Expr::Int(0), _)
                | (BinOp::BitAnd, _, Expr::Int(0))
                | (BinOp::BitAnd, Expr::Int(0), _) => return Expr::Int(0),
                (BinOp::Mul, x, Expr::Int(k)) if is_pow2(*k).is_some() => {
                    return Expr::Bin(
                        BinOp::Shl,
                        Box::new(x.clone()),
                        Box::new(Expr::Int(is_pow2(*k).unwrap())),
                    );
                }
                (BinOp::Mul, Expr::Int(k), x) if is_pow2(*k).is_some() => {
                    return Expr::Bin(
                        BinOp::Shl,
                        Box::new(x.clone()),
                        Box::new(Expr::Int(is_pow2(*k).unwrap())),
                    );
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
            fn_calls: Vec::new(),
            scope_frame_patches: Vec::new(),
            temp_counter: 0,
        }
    }

    fn emit_op(&mut self, op: Op) {
        self.code.push(op as u8);
    }

    fn emit_load_local(&mut self, slot: u8) {
        if slot < 8 {
            self.code.push(Op::LoadLocal0 as u8 + slot);
        } else if slot < 16 {
            self.code.push(Op::LoadLocal8 as u8 + (slot - 8));
        } else {
            self.emit_op(Op::LoadLocal);
            self.code.push(slot);
        }
    }

    fn emit_store_local(&mut self, slot: u8) {
        if slot < 8 {
            self.code.push(Op::StoreLocal0 as u8 + slot);
        } else if slot < 16 {
            self.code.push(Op::StoreLocal8 as u8 + (slot - 8));
        } else {
            self.emit_op(Op::StoreLocal);
            self.code.push(slot);
        }
    }

    fn emit_load_reg(&mut self, off: u8, sz: u8, signed: u8) {
        if off < 16 {
            if let Some(sc) = match sz {
                1 => Some(0u8),
                2 => Some(1u8),
                4 => Some(2u8),
                8 => Some(3u8),
                _ => None,
            } {
                self.emit_op(Op::LoadRegFast);
                self.code
                    .push((off & 0x0F) | (sc << 4) | ((signed & 1) << 6));
                return;
            }
        }
        self.emit_op(Op::LoadReg);
        self.code.extend_from_slice(&[off, sz, signed]);
    }

    fn emit_store_reg(&mut self, off: u8, sz: u8) {
        if off < 16 {
            if let Some(sc) = match sz {
                1 => Some(0u8),
                2 => Some(1u8),
                4 => Some(2u8),
                8 => Some(3u8),
                _ => None,
            } {
                self.emit_op(Op::StoreRegFast);
                self.code.push((off & 0x0F) | (sc << 4));
                return;
            }
        }
        self.emit_op(Op::StoreReg);
        self.code.extend_from_slice(&[off, sz]);
    }

    fn emit_jmp_back(&mut self, target: usize) {
        // JmpBack is 2 bytes: after reading op+imm, pc = pos + 2; target = (pos + 2) - back
        let after = self.code.len() + 2;
        if after >= target && after - target <= 255 {
            self.emit_op(Op::JmpBack);
            self.code.push((after - target) as u8);
        } else {
            self.emit_op(Op::Jmp);
            self.code.extend_from_slice(&(target as u16).to_be_bytes());
        }
    }

    fn emit_int(&mut self, v: i64) {
        if v == 0 {
            self.emit_op(Op::PushZero);
        } else if v == 1 {
            self.emit_op(Op::PushOne);
        } else if (2..=8).contains(&v) {
            self.code.push(Op::Push2 as u8 + (v - 2) as u8);
        } else if (i8::MIN as i64..=i8::MAX as i64).contains(&v) {
            self.emit_op(Op::PushI8);
            self.code.push(v as i8 as u8);
        } else if (0..=u16::MAX as i64).contains(&v) {
            self.emit_op(Op::PushU16);
            self.code.extend_from_slice(&(v as u16).to_be_bytes());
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

    /// Pre-allocate the 16 hottest local variables into 1-byte slots `0..15` by frequency!
    fn preassign_hot_locals(&mut self, stmts: &[Stmt], reserved: &[String]) {
        let mut counts: HashMap<String, usize> = HashMap::new();
        count_stmts_locals(stmts, &mut counts);
        for name in reserved {
            counts.remove(name);
            self.local_slot(name);
        }
        let mut ranked: Vec<(String, usize)> = counts
            .into_iter()
            .filter(|(k, _)| !self.report.consts.contains_key(k))
            .collect();
        ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        for (name, _) in ranked {
            self.local_slot(&name);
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

    fn finish_scope_frame_patches(&mut self) {
        let frame_slots = self.locals.len().max(1) as u8;
        for pos in self.scope_frame_patches.drain(..) {
            self.code[pos] = frame_slots;
        }
    }

    /// Emit code that jumps to any patch added to `false_patches` if `expr` evaluates to false (0),
    /// using fused compare-and-branch superinstructions (`JmpIfGe/Gt/Le/Lt/Ne/Eq/True`) and
    /// short-circuiting `&&` / `||` directly into branches.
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
            Expr::Bin(
                op @ (BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge | BinOp::Eq | BinOp::Ne),
                a,
                b,
            ) => {
                self.compile_folded_expr(a);
                self.compile_folded_expr(b);
                let jmp_op = match op {
                    BinOp::Lt => Op::JmpIfGe,
                    BinOp::Le => Op::JmpIfGt,
                    BinOp::Gt => Op::JmpIfLe,
                    BinOp::Ge => Op::JmpIfLt,
                    BinOp::Eq => Op::JmpIfNe,
                    BinOp::Ne => Op::JmpIfEq,
                    _ => unreachable!(),
                };
                self.emit_op(jmp_op);
                false_patches.push(self.emit_u16_placeholder());
            }
            Expr::Not(inner) => {
                self.compile_folded_expr(inner);
                self.emit_op(Op::JmpIfTrue);
                false_patches.push(self.emit_u16_placeholder());
            }
            _ => {
                self.compile_folded_expr(expr);
                self.emit_op(Op::JmpIfFalse);
                false_patches.push(self.emit_u16_placeholder());
            }
        }
    }

    fn compile_expr(&mut self, expr: &Expr) {
        let folded = fold_expr(expr, &self.report.consts, &self.locals);
        self.compile_folded_expr(&folded);
    }

    fn emit_user_call(&mut self, name: &str, argc: usize) {
        self.emit_op(Op::Call);
        let target_patch = self.emit_u16_placeholder();
        self.code.push(argc as u8);
        let frame_patch = self.code.len();
        self.code.push(0);
        self.scope_frame_patches.push(frame_patch);
        self.fn_calls.push(PendingCall {
            fn_name: name.to_string(),
            target_patch,
            frame_patch,
        });
    }

    fn compile_folded_expr(&mut self, expr: &Expr) {
        match expr {
            Expr::Int(v) => self.emit_int(*v),
            Expr::Bool(b) => self.emit_int(i64::from(*b)),
            Expr::ScratchLen => self.emit_int(1024),
            Expr::Local(name) => {
                let slot = self.local_slot(name);
                self.emit_load_local(slot);
            }
            Expr::RegField(name) => {
                let slot = self.reg_slot(name);
                let (off, sz, signed) = (slot.offset, slot.size, u8::from(slot.signed));
                self.emit_load_reg(off, sz, signed);
            }
            Expr::RegIndex { field, idx } => {
                let slot = self.reg_slot(field);
                let (base_off, elem_sz, len, signed) =
                    (slot.offset, slot.size, slot.len, u8::from(slot.signed));
                if let Expr::Int(k) = idx.as_ref() {
                    if *k >= 0 && (*k as usize) < len as usize {
                        let off = base_off + (*k as u8) * elem_sz;
                        self.emit_load_reg(off, elem_sz, signed);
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
                if let Expr::Local(name) = idx.as_ref() {
                    let slot = self.local_slot(name);
                    self.emit_op(Op::LoadPktLocal);
                    self.code.push(slot);
                } else {
                    self.compile_folded_expr(idx);
                    self.emit_op(Op::PktGet);
                }
            }
            Expr::ScratchGet(idx) => {
                if let Expr::Local(name) = idx.as_ref() {
                    let slot = self.local_slot(name);
                    self.emit_op(Op::LoadScratchLocal);
                    self.code.push(slot);
                } else {
                    self.compile_folded_expr(idx);
                    self.emit_op(Op::ScratchGet);
                }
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
                    "bget" => self.emit_op(Op::BitGet),
                    "bsearch" => self.emit_op(Op::BSearch),
                    "find" => self.emit_op(Op::Find),
                    "count" => self.emit_op(Op::Count),
                    "sum" => self.emit_op(Op::Sum),
                    "hash" => self.emit_op(Op::Hash),
                    "parse_int" => self.emit_op(Op::ParseInt),
                    "int_end" => self.emit_op(Op::IntEnd),
                    "popcnt" => self.emit_op(Op::PopCnt),
                    "ctz" => self.emit_op(Op::Ctz),
                    "clz" => self.emit_op(Op::Clz),
                    "gcd" => self.emit_op(Op::Gcd),
                    "modpow" => self.emit_op(Op::ModPow),
                    "clamp" => self.emit_op(Op::Clamp),
                    "sbsearch" => self.emit_op(Op::ScratchBSearch),
                    "sbit_get" => self.emit_op(Op::ScratchBitGet),
                    "sbfs" => self.emit_op(Op::ScratchBfs),
                    "sflood" => self.emit_op(Op::ScratchFlood),
                    "snbr4" => self.emit_op(Op::ScratchNbr4),
                    "snbr8" => self.emit_op(Op::ScratchNbr8),
                    "sgrid_step" => self.emit_op(Op::ScratchLifeStep),
                    "heap_push" => self.emit_op(Op::HeapPush),
                    "heap_pop" => self.emit_op(Op::HeapPop),
                    "dsu_find" => self.emit_op(Op::DsuFind),
                    "dsu_union" => self.emit_op(Op::DsuUnion),
                    "parse_all" => self.emit_op(Op::ParseAllInts),
                    "find_seq" => self.emit_op(Op::FindSeq),
                    "pack_bits" => self.emit_op(Op::PackBits),
                    "isqrt" => self.emit_op(Op::ISqrt),
                    "lcm" => self.emit_op(Op::Lcm),
                    "modinv" => self.emit_op(Op::ModInv),
                    "mulmod" => self.emit_op(Op::MulMod),
                    "bitrev" => self.emit_op(Op::BitRev),
                    "min_range" => self.emit_op(Op::MinRange),
                    "max_range" => self.emit_op(Op::MaxRange),
                    "sbit_count" => self.emit_op(Op::ScratchBitCount),
                    other => self.emit_user_call(other, args.len()),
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
                self.emit_store_local(slot);
            }
            Stmt::AssignLocal { name, expr, .. } => {
                let folded = fold_expr(expr, &self.report.consts, &self.locals);
                let delta: Option<i64> = match &folded {
                    Expr::Bin(BinOp::Add, a, b) => match (a.as_ref(), b.as_ref()) {
                        (Expr::Local(n), Expr::Int(k)) | (Expr::Int(k), Expr::Local(n))
                            if n == name =>
                        {
                            Some(*k)
                        }
                        _ => None,
                    },
                    Expr::Bin(BinOp::Sub, a, b) => match (a.as_ref(), b.as_ref()) {
                        (Expr::Local(n), Expr::Int(k)) if n == name => Some(k.wrapping_neg()),
                        _ => None,
                    },
                    _ => None,
                };
                let slot = self.local_slot(name);
                match delta {
                    Some(0) => {} // no-op
                    Some(1) => {
                        self.emit_op(Op::IncLocal);
                        self.code.push(slot);
                    }
                    Some(-1) => {
                        self.emit_op(Op::DecLocal);
                        self.code.push(slot);
                    }
                    Some(k) if (i8::MIN as i64..=i8::MAX as i64).contains(&k) => {
                        self.emit_op(Op::AddLocalImm);
                        self.code.push(slot);
                        self.code.push(k as i8 as u8);
                    }
                    _ => {
                        self.compile_folded_expr(&folded);
                        self.emit_store_local(slot);
                    }
                }
            }
            Stmt::AssignReg { field, expr, .. } => {
                self.compile_expr(expr);
                let slot = self.reg_slot(field);
                let (off, sz) = (slot.offset, slot.size);
                self.emit_store_reg(off, sz);
            }
            Stmt::AssignRegIndex {
                field, idx, expr, ..
            } => {
                let slot = self.reg_slot(field);
                let (base_off, elem_sz, len) = (slot.offset, slot.size, slot.len);
                let folded_idx = fold_expr(idx, &self.report.consts, &self.locals);
                if let Expr::Int(k) = folded_idx {
                    if k >= 0 && (k as usize) < len as usize {
                        self.compile_expr(expr);
                        let off = base_off + (k as u8) * elem_sz;
                        self.emit_store_reg(off, elem_sz);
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
            Stmt::AssignScratch { idx, val, .. } => {
                self.compile_expr(idx);
                self.compile_expr(val);
                self.emit_op(Op::ScratchSet);
            }
            Stmt::If {
                cond,
                then_body,
                else_body,
            } => {
                let folded = fold_expr(cond, &self.report.consts, &self.locals);
                if let Expr::Int(v) = folded {
                    let chosen = if v != 0 { then_body } else { else_body };
                    for s in chosen {
                        self.compile_stmt(s);
                    }
                    return;
                }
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
                let folded = fold_expr(cond, &self.report.consts, &self.locals);
                if matches!(folded, Expr::Int(0)) {
                    return;
                }
                let loop_start = self.code.len();
                let mut exit_patches = Vec::new();
                if !matches!(folded, Expr::Int(_)) {
                    self.compile_jump_if_false(&folded, &mut exit_patches);
                }
                self.loops.push(LoopCtx {
                    continue_target: Some(loop_start),
                    continue_patches: Vec::new(),
                    break_patches: Vec::new(),
                });
                for s in body {
                    self.compile_stmt(s);
                }
                let ctx = self.loops.pop().unwrap();
                self.emit_jmp_back(loop_start);
                let end = self.code.len();
                for p in exit_patches.into_iter().chain(ctx.break_patches) {
                    self.patch_u16(p, end);
                }
            }
            Stmt::For {
                var,
                start,
                end,
                body,
                ..
            } => {
                // Evaluate `start` into loop variable `var`
                self.compile_expr(start);
                let var_slot = self.local_slot(var);
                self.emit_store_local(var_slot);

                // Cache `end` in a hidden local if it's non-trivial so it evaluates once
                let folded_end = fold_expr(end, &self.report.consts, &self.locals);
                let end_expr = match &folded_end {
                    Expr::Int(_) | Expr::Local(_) | Expr::PktLen | Expr::PktTotal => folded_end,
                    _ => {
                        self.compile_folded_expr(&folded_end);
                        let tmp = format!("__fe_{}", self.temp_counter);
                        self.temp_counter += 1;
                        let tmp_slot = self.local_slot(&tmp);
                        self.emit_store_local(tmp_slot);
                        Expr::Local(tmp)
                    }
                };

                let loop_start = self.code.len();
                self.emit_load_local(var_slot);
                self.compile_folded_expr(&end_expr);
                self.emit_op(Op::JmpIfGe);
                let exit_patch = self.emit_u16_placeholder();

                self.loops.push(LoopCtx {
                    continue_target: None,
                    continue_patches: Vec::new(),
                    break_patches: Vec::new(),
                });
                for s in body {
                    self.compile_stmt(s);
                }
                let ctx = self.loops.pop().unwrap();
                let step_pos = self.code.len();
                for p in ctx.continue_patches {
                    self.patch_u16(p, step_pos);
                }
                self.emit_op(Op::IncLocal);
                self.code.push(var_slot);
                self.emit_jmp_back(loop_start);

                let end_pos = self.code.len();
                self.patch_u16(exit_patch, end_pos);
                for p in ctx.break_patches {
                    self.patch_u16(p, end_pos);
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
                if let Some(target) = self.loops.last().and_then(|c| c.continue_target) {
                    self.emit_jmp_back(target);
                } else if !self.loops.is_empty() {
                    self.emit_op(Op::Jmp);
                    let patch = self.emit_u16_placeholder();
                    self.loops.last_mut().unwrap().continue_patches.push(patch);
                }
            }
            Stmt::Return { expr, .. } => {
                self.compile_expr(expr);
                self.emit_op(Op::Ret);
            }
            Stmt::CallStmt { name, args, .. } => {
                for arg in args {
                    self.compile_expr(arg);
                }
                match name.as_str() {
                    "bset" => self.emit_op(Op::BitSet),
                    "reg_load" => self.emit_op(Op::RegLoad),
                    "reg_store" => self.emit_op(Op::RegStore),
                    "sort_range" => self.emit_op(Op::SortRange),
                    "fill" => self.emit_op(Op::Fill),
                    "copy" => self.emit_op(Op::Copy),
                    "sfill" => self.emit_op(Op::ScratchFill),
                    "ssort" => self.emit_op(Op::ScratchSort),
                    "sbit_set" => self.emit_op(Op::ScratchBitSet),
                    "dsu_init" => self.emit_op(Op::DsuInit),
                    other => {
                        self.emit_user_call(other, args.len());
                        self.emit_op(Op::Pop);
                    }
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

fn count_expr_locals(expr: &Expr, counts: &mut HashMap<String, usize>) {
    match expr {
        Expr::Local(n) => *counts.entry(n.clone()).or_insert(0) += 1,
        Expr::PktGet(e)
        | Expr::ScratchGet(e)
        | Expr::Neg(e)
        | Expr::Not(e)
        | Expr::RegIndex { idx: e, .. } => count_expr_locals(e, counts),
        Expr::Bin(_, a, b) => {
            count_expr_locals(a, counts);
            count_expr_locals(b, counts);
        }
        Expr::Call(_, args) => {
            for a in args {
                count_expr_locals(a, counts);
            }
        }
        _ => {}
    }
}

fn count_stmts_locals(stmts: &[Stmt], counts: &mut HashMap<String, usize>) {
    for s in stmts {
        match s {
            Stmt::Let { name, expr, .. } | Stmt::AssignLocal { name, expr, .. } => {
                *counts.entry(name.clone()).or_insert(0) += 1;
                count_expr_locals(expr, counts);
            }
            Stmt::AssignReg { expr, .. } => count_expr_locals(expr, counts),
            Stmt::AssignRegIndex { idx, expr, .. } => {
                count_expr_locals(idx, counts);
                count_expr_locals(expr, counts);
            }
            Stmt::AssignPkt { idx, val, .. } | Stmt::AssignScratch { idx, val, .. } => {
                count_expr_locals(idx, counts);
                count_expr_locals(val, counts);
            }
            Stmt::If {
                cond,
                then_body,
                else_body,
            } => {
                count_expr_locals(cond, counts);
                count_stmts_locals(then_body, counts);
                count_stmts_locals(else_body, counts);
            }
            Stmt::While { cond, body } => {
                count_expr_locals(cond, counts);
                count_stmts_locals(body, counts);
            }
            Stmt::For {
                var,
                start,
                end,
                body,
                ..
            } => {
                *counts.entry(var.clone()).or_insert(0) += 4;
                count_expr_locals(start, counts);
                count_expr_locals(end, counts);
                count_stmts_locals(body, counts);
            }
            Stmt::Return { expr, .. } => count_expr_locals(expr, counts),
            Stmt::CallStmt { args, .. } => {
                for a in args {
                    count_expr_locals(a, counts);
                }
            }
            Stmt::CommitStar { day, val } => {
                count_expr_locals(day, counts);
                count_expr_locals(val, counts);
            }
            Stmt::SwapPkt { a, b } => {
                count_expr_locals(a, counts);
                count_expr_locals(b, counts);
            }
            Stmt::Break { .. } | Stmt::Continue { .. } | Stmt::SortChunk => {}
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
        em.preassign_hot_locals(&pass.body, &[]);
        let folded_when = fold_expr(&pass.when_expr, &report.consts, &em.locals);
        let mut skip_patches = Vec::new();
        em.compile_jump_if_false(&folded_when, &mut skip_patches);
        for stmt in &pass.body {
            em.compile_stmt(stmt);
        }
        em.finish_scope_frame_patches();
        em.emit_op(Op::Halt);
        let next_pass = em.code.len();
        for p in skip_patches {
            em.patch_u16(p, next_pass);
        }
    }

    em.emit_op(Op::Halt);

    // Emit user helper functions after Halt and patch all Call targets.
    let mut fn_addrs: HashMap<String, usize> = HashMap::new();
    for f in &program.fns {
        em.locals.clear();
        em.preassign_hot_locals(&f.body, &f.params);
        let addr = em.code.len();
        fn_addrs.insert(f.name.clone(), addr);
        for stmt in &f.body {
            em.compile_stmt(stmt);
        }
        em.finish_scope_frame_patches();
        em.emit_op(Op::PushZero);
        em.emit_op(Op::Ret);
    }

    let pending: Vec<PendingCall> = em.fn_calls.drain(..).collect();
    for c in pending {
        let _ = c.frame_patch;
        if let Some(&addr) = fn_addrs.get(&c.fn_name) {
            em.patch_u16(c.target_patch, addr);
        }
    }

    if em.code.len() > MAX_BYTECODE_LEN {
        return Err(CheckError::new(
            "E060",
            0,
            format!(
                "compiled bytecode ({} B) exceeds single-stripe budget ({MAX_BYTECODE_LEN} B)",
                em.code.len()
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
    use crate::compile_source;

    #[test]
    fn rejects_local_ram_and_reg_overflow() {
        let bad_local = r#"
            var secret: u64 = 1;
            @reg reg phase: u8 = 0
            pass P when @reg.phase == 0 {
                @reg.phase = 1;
            }
        "#;
        let errs = compile_source(bad_local).unwrap_err();
        assert!(errs.iter().any(|e| e.code == "E009"));

        let bad_reg = r#"
            @reg reg a: u64 = 0
            @reg reg b: u64 = 0
            @reg reg c: u8 = 0
            pass P when @reg.a == 0 {
                @reg.c = 1;
            }
        "#;
        let errs = compile_source(bad_reg).unwrap_err();
        assert!(errs.iter().any(|e| e.code == "E042"));
    }

    #[test]
    fn compiles_and_round_trips_orbc_image() {
        let src = r#"
            @reg reg phase: u8 = 0
            @reg reg accum: i64 = 0
            @ocean ring nums: [i64; 1024]

            pass SUM when @reg.phase == 0 {
                let i = 0;
                let s = 0;
                while i < pkt.len {
                    s = s + pkt[i];
                    i = i + 1;
                }
                @reg.accum = @reg.accum + s;
                if pkt.is_last {
                    @reg.phase = 1;
                    commit_star(1, @reg.accum);
                }
            }
        "#;
        let (img, rep) = compile_source(src).unwrap();
        assert_eq!(rep.reg_bytes, 9);
        assert!(
            img.code.len() < 120,
            "compact codegen should be <120 B, got {}",
            img.code.len()
        );
        let bytes = img.to_bytes();
        let decoded = crate::ProgramImage::from_bytes(&bytes).unwrap();
        assert_eq!(decoded, img);
    }

    #[test]
    fn folds_constants_and_shrinks_day1_bytecode() {
        let src = r#"
            @reg reg phase: u8 = 0
            @reg reg sum: i64 = 0
            @ocean ring nums: [i64; 2048]
            pass P when @reg.phase == 0 {
                let mask = (1 << 8) - 1;
                let i = 0;
                while i < pkt.len {
                    let v = pkt[i] & mask;
                    if v == 0x2A || v == 0b101010 {
                        @reg.sum += v;
                    } else if v == 0 {
                        continue;
                    } else {
                        break;
                    }
                    i += 1;
                }
                if pkt.is_last && pkt.total_chunks > 0 {
                    @reg.phase = 255;
                    commit_star(1, @reg.sum);
                }
            }
        "#;
        let (img, _) = compile_source(src).unwrap();
        assert!(
            img.code.len() < 160,
            "expected compact bytecode < 160 B, got {} B",
            img.code.len()
        );
    }

    #[test]
    fn validates_break_continue_reg_arrays_and_literals() {
        let bad_break = r#"
            @reg reg phase: u8 = 0
            pass P when @reg.phase == 0 {
                break;
            }
        "#;
        assert!(compile_source(bad_break)
            .unwrap_err()
            .iter()
            .any(|e| e.code == "E054"));

        let bad_reg_idx = r#"
            @reg reg phase: u8 = 0
            pass P when @reg.phase == 0 {
                @reg.phase[0] = 1;
            }
        "#;
        assert!(compile_source(bad_reg_idx)
            .unwrap_err()
            .iter()
            .any(|e| e.code == "E056"));

        let bad_arr_scalar = r#"
            @reg reg cnt: [u8; 4] = 0
            pass P when 1 {
                @reg.cnt = 1;
            }
        "#;
        assert!(compile_source(bad_arr_scalar)
            .unwrap_err()
            .iter()
            .any(|e| e.code == "E055"));

        let good_arr = r#"
            @reg reg phase: u8 = 0
            @reg reg cnt: [u8; 12] = 0
            pass P when @reg.phase == 0 {
                let d = 3;
                @reg.cnt[d] += 1;
                @reg.cnt[0] = @reg.cnt[d];
                @reg.phase = 1;
            }
        "#;
        let (_, rep) = compile_source(good_arr).unwrap();
        assert_eq!(rep.reg_bytes, 13);
    }

    #[test]
    fn compiles_v06_const_for_fn_char_and_atomic_builtins() {
        let src = r#"
            const TREE = '#';
            const NL = '\n';
            @reg reg phase: u8 = 0
            @reg reg ans: u64 = 0
            @ocean ring g: [u8; 4096]

            fn score(a, b) {
                return gcd(a, b) + popcnt(a ^ b);
            }

            pass P when @reg.phase == 0 {
                let c = count(0, pkt.len, TREE);
                let f = find(0, pkt.len, NL);
                for i in 0..8 {
                    scratch[i] = score(c + i, f + 1);
                    sbit_set(i * 3, 1);
                }
                ssort(0, 8);
                let h = hash(0, pkt.len);
                let v = bget(0, 5);
                bset(0, 5, v);
                reg_load(8, 0, 8);
                reg_store(8, 0, 8);
                @reg.ans = scratch[7] + sbsearch(0, 8, scratch[3]) + sbit_get(6) + (h & 1);
                if pkt.is_last {
                    @reg.phase = 255;
                    commit_star(1, @reg.ans);
                }
            }
        "#;
        let (img, rep) = compile_source(src).unwrap();
        assert_eq!(rep.consts.get("TREE"), Some(&35));
        assert_eq!(rep.consts.get("NL"), Some(&10));
        assert!(
            img.code.len() < 260,
            "expected < 260 B, got {}",
            img.code.len()
        );
    }
}
