//! Compile-time physical memory checker and statelessness (`kill -9`) verifier.

use crate::ast::*;
use orbit_proto::MemoryTier;
use std::collections::HashMap;
use std::fmt;

#[derive(Debug, Clone)]
pub struct CheckError {
    pub code: &'static str,
    pub line: usize,
    pub message: String,
}

impl CheckError {
    pub fn new(code: &'static str, line: usize, message: impl Into<String>) -> Self {
        Self {
            code,
            line,
            message: message.into(),
        }
    }
}

impl fmt::Display for CheckError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "error[{}] (line {}): {}",
            self.code, self.line, self.message
        )
    }
}

/// Packing descriptor for one `@reg` field (scalar or fixed array) inside the 16-byte register header.
#[derive(Debug, Clone)]
pub struct RegSlot {
    pub name: String,
    pub ty: ScalarType,
    pub offset: u8,
    pub size: u8,
    pub len: u8,
    pub is_array: bool,
    pub init: i64,
    pub signed: bool,
}

impl RegSlot {
    pub fn total_bytes(&self) -> usize {
        self.size as usize * self.len as usize
    }
}

#[derive(Debug, Clone)]
pub struct RingAlloc {
    pub name: String,
    pub tier: MemoryTier,
    pub elem_ty: ScalarType,
    pub elem_bytes: usize,
    pub len: usize,
    pub total_bytes: usize,
    pub packets: usize,
}

#[derive(Debug, Clone)]
pub struct MemoryReport {
    pub reg_bytes: usize,
    pub regional_bytes: usize,
    pub ocean_bytes: usize,
    pub reg_slots: Vec<RegSlot>,
    pub reg_map: HashMap<String, usize>,
    pub rings: Vec<RingAlloc>,
    pub consts: HashMap<String, i64>,
}

impl MemoryReport {
    /// Element type of the primary declared ring (defaults to `i64` if no ring is declared).
    pub fn primary_elem_type(&self) -> ScalarType {
        self.rings
            .first()
            .map(|r| r.elem_ty)
            .unwrap_or(ScalarType::I64)
    }
}

pub fn expr_builtin_arity(name: &str) -> Option<usize> {
    match name {
        "abs" | "popcnt" | "ctz" | "clz" | "parse_int" | "int_end" | "sbit_get" | "pack_bits"
        | "isqrt" => Some(1),
        "min" | "max" | "bget" | "sum" | "hash" | "gcd" | "lcm" | "modinv" | "bitrev"
        | "min_range" | "max_range" | "heap_pop" | "dsu_find" | "sbit_count" => Some(2),
        "bsearch" | "find" | "count" | "modpow" | "clamp" | "sbsearch" | "sflood" | "heap_push"
        | "dsu_union" | "parse_all" | "mulmod" => Some(3),
        "sbfs" | "snbr4" | "snbr8" | "sgrid_step" | "find_seq" => Some(4),
        _ => None,
    }
}

pub fn stmt_builtin_arity(name: &str) -> Option<usize> {
    match name {
        "sort_range" | "ssort" | "sbit_set" | "dsu_init" => Some(2),
        "bset" | "reg_load" | "reg_store" | "fill" | "copy" | "sfill" => Some(3),
        _ => None,
    }
}

fn eval_const_expr(expr: &Expr, consts: &HashMap<String, i64>) -> Option<i64> {
    match expr {
        Expr::Int(v) => Some(*v),
        Expr::Bool(b) => Some(i64::from(*b)),
        Expr::ScratchLen => Some(1024),
        Expr::Local(name) => consts.get(name).copied(),
        Expr::Neg(e) => Some(eval_const_expr(e, consts)?.wrapping_neg()),
        Expr::Not(e) => Some(i64::from(eval_const_expr(e, consts)? == 0)),
        Expr::Call(name, args) => {
            let vals: Option<Vec<i64>> = args.iter().map(|a| eval_const_expr(a, consts)).collect();
            let vals = vals?;
            match (name.as_str(), vals.as_slice()) {
                ("abs", [a]) => Some(a.wrapping_abs()),
                ("min", [a, b]) => Some((*a).min(*b)),
                ("max", [a, b]) => Some((*a).max(*b)),
                ("popcnt", [a]) => Some((*a as u64).count_ones() as i64),
                ("ctz", [a]) => Some((*a as u64).trailing_zeros() as i64),
                ("clz", [a]) => Some((*a as u64).leading_zeros() as i64),
                ("clamp", [x, lo, hi]) => Some(if lo <= hi { (*x).clamp(*lo, *hi) } else { *x }),
                _ => None,
            }
        }
        Expr::Bin(op, a, b) => {
            let x = eval_const_expr(a, consts)?;
            let y = eval_const_expr(b, consts)?;
            Some(match op {
                BinOp::Add => x.wrapping_add(y),
                BinOp::Sub => x.wrapping_sub(y),
                BinOp::Mul => x.wrapping_mul(y),
                BinOp::Div => {
                    if y == 0 {
                        0
                    } else {
                        x.wrapping_div(y)
                    }
                }
                BinOp::Mod => {
                    if y == 0 {
                        0
                    } else {
                        x.wrapping_rem(y)
                    }
                }
                BinOp::Eq => i64::from(x == y),
                BinOp::Ne => i64::from(x != y),
                BinOp::Lt => i64::from(x < y),
                BinOp::Le => i64::from(x <= y),
                BinOp::Gt => i64::from(x > y),
                BinOp::Ge => i64::from(x >= y),
                BinOp::And => i64::from(x != 0 && y != 0),
                BinOp::Or => i64::from(x != 0 || y != 0),
                BinOp::BitAnd => x & y,
                BinOp::BitOr => x | y,
                BinOp::BitXor => x ^ y,
                BinOp::Shl => x.wrapping_shl((y as u32) & 63),
                BinOp::Shr => x.wrapping_shr((y as u32) & 63),
                BinOp::UShr => (x as u64).wrapping_shr((y as u32) & 63) as i64,
            })
        }
        _ => None,
    }
}

struct CheckCtx<'a> {
    reg_slots: &'a [RegSlot],
    reg_map: &'a HashMap<String, usize>,
    consts: &'a HashMap<String, i64>,
    fn_arities: &'a HashMap<String, usize>,
}

pub fn check(program: &Program) -> Result<MemoryReport, Vec<CheckError>> {
    let mut errors = Vec::new();
    let mut reg_bytes = 0usize;
    let mut regional_bytes = 0usize;
    let mut ocean_bytes = 0usize;
    let mut reg_slots = Vec::new();
    let mut reg_map = HashMap::new();
    let mut rings = Vec::new();
    let mut consts = HashMap::new();

    for c in &program.consts {
        if consts.contains_key(&c.name) {
            errors.push(CheckError::new(
                "E041",
                c.line,
                format!("duplicate const '{}'", c.name),
            ));
            continue;
        }
        match eval_const_expr(&c.expr, &consts) {
            Some(v) => {
                consts.insert(c.name.clone(), v);
            }
            None => {
                errors.push(CheckError::new(
                    "E046",
                    c.line,
                    format!(
                        "const '{}' must be a compile-time constant expression",
                        c.name
                    ),
                ));
            }
        }
    }

    for decl in &program.decls {
        match &decl.kind {
            DeclKind::ForbiddenLocal { name } => {
                errors.push(CheckError::new(
                    "E009",
                    decl.line,
                    format!(
                        "local RAM is forbidden: variable '{name}' would die on `kill -9`. Annotate with @reg, @regional, or @ocean."
                    ),
                ));
            }
            DeclKind::Reg {
                ty,
                len,
                is_array,
                init,
            } => {
                let tier = decl.tier.unwrap();
                let elem_sz = ty.byte_size();
                let total_sz = elem_sz.saturating_mul(*len);
                if tier != MemoryTier::Reg {
                    errors.push(CheckError::new(
                        "E040",
                        decl.line,
                        format!(
                            "'reg {}' belongs in @reg (found {}); use 'ring' for {} arrays",
                            decl.name,
                            tier.name(),
                            tier.name()
                        ),
                    ));
                    continue;
                }
                if reg_map.contains_key(&decl.name) {
                    errors.push(CheckError::new(
                        "E041",
                        decl.line,
                        format!("duplicate @reg register '{}'", decl.name),
                    ));
                    continue;
                }
                let next_total = reg_bytes.saturating_add(total_sz);
                if next_total > MemoryTier::Reg.max_bytes() {
                    errors.push(CheckError::new(
                        "E042",
                        decl.line,
                        format!(
                            "@reg overflow: {} bytes requested, but the L1 register header holds max {} bytes. Move '{}' to @regional or @ocean.",
                            next_total,
                            MemoryTier::Reg.max_bytes(),
                            decl.name
                        ),
                    ));
                    continue;
                }
                let idx = reg_slots.len();
                reg_slots.push(RegSlot {
                    name: decl.name.clone(),
                    ty: *ty,
                    offset: reg_bytes as u8,
                    size: elem_sz as u8,
                    len: *len as u8,
                    is_array: *is_array,
                    init: *init,
                    signed: ty.is_signed(),
                });
                reg_map.insert(decl.name.clone(), idx);
                reg_bytes = next_total;
            }
            DeclKind::Ring { elem_ty, len } => {
                let tier = decl.tier.unwrap();
                let elem_bytes = elem_ty.byte_size();
                let total = elem_bytes * len;
                let packets = total.div_ceil(1008);
                match tier {
                    MemoryTier::Reg => {
                        errors.push(CheckError::new(
                            "E043",
                            decl.line,
                            format!(
                                "cannot allocate ring '{}' ({} bytes) in @reg (max {} bytes); use @regional or @ocean",
                                decl.name,
                                total,
                                MemoryTier::Reg.max_bytes()
                            ),
                        ));
                    }
                    MemoryTier::Regional => {
                        regional_bytes += total;
                        if regional_bytes > MemoryTier::Regional.max_bytes() {
                            errors.push(CheckError::new(
                                "E044",
                                decl.line,
                                format!(
                                    "@regional overflow: {} bytes exceeds 25ms regional BDP limit ({} bytes). Move '{}' to @ocean.",
                                    regional_bytes,
                                    MemoryTier::Regional.max_bytes(),
                                    decl.name
                                ),
                            ));
                        }
                    }
                    MemoryTier::Ocean => {
                        ocean_bytes += total;
                        if ocean_bytes > MemoryTier::Ocean.max_bytes() {
                            errors.push(CheckError::new(
                                "E045",
                                decl.line,
                                format!(
                                    "@ocean overflow: {} bytes exceeds transoceanic BDP limit ({} bytes).",
                                    ocean_bytes,
                                    MemoryTier::Ocean.max_bytes()
                                ),
                            ));
                        }
                    }
                }
                rings.push(RingAlloc {
                    name: decl.name.clone(),
                    tier,
                    elem_ty: *elem_ty,
                    elem_bytes,
                    len: *len,
                    total_bytes: total,
                    packets,
                });
            }
        }
    }

    let mut fn_arities = HashMap::new();
    for f in &program.fns {
        if expr_builtin_arity(&f.name).is_some() || stmt_builtin_arity(&f.name).is_some() {
            errors.push(CheckError::new(
                "E047",
                f.line,
                format!("function '{}' shadows built-in", f.name),
            ));
            continue;
        }
        if fn_arities.contains_key(&f.name) {
            errors.push(CheckError::new(
                "E047",
                f.line,
                format!("duplicate function '{}'", f.name),
            ));
            continue;
        }
        fn_arities.insert(f.name.clone(), f.params.len());
    }

    let ctx = CheckCtx {
        reg_slots: &reg_slots,
        reg_map: &reg_map,
        consts: &consts,
        fn_arities: &fn_arities,
    };

    for f in &program.fns {
        let mut locals = HashMap::new();
        for p in &f.params {
            locals.insert(p.clone(), ());
        }
        check_stmts(&f.body, &ctx, &mut locals, 0, true, &mut errors);
    }

    for pass in &program.passes {
        let mut locals = HashMap::new();
        check_expr(&pass.when_expr, &ctx, &locals, pass.line, &mut errors);
        check_stmts(&pass.body, &ctx, &mut locals, 0, false, &mut errors);
    }

    if errors.is_empty() {
        Ok(MemoryReport {
            reg_bytes,
            regional_bytes,
            ocean_bytes,
            reg_slots,
            reg_map,
            rings,
            consts,
        })
    } else {
        Err(errors)
    }
}

fn check_stmts(
    stmts: &[Stmt],
    ctx: &CheckCtx<'_>,
    locals: &mut HashMap<String, ()>,
    loop_depth: usize,
    in_fn: bool,
    errors: &mut Vec<CheckError>,
) {
    for stmt in stmts {
        match stmt {
            Stmt::Let { name, expr, line } => {
                check_expr(expr, ctx, locals, *line, errors);
                locals.insert(name.clone(), ());
            }
            Stmt::AssignLocal { name, expr, line } => {
                check_expr(expr, ctx, locals, *line, errors);
                if !locals.contains_key(name) {
                    errors.push(CheckError::new(
                        "E050",
                        *line,
                        format!(
                            "undefined pass-local '{name}' (declare '@reg reg {name}: ...' if it must survive across packets)"
                        ),
                    ));
                }
            }
            Stmt::AssignReg { field, expr, line } => {
                check_expr(expr, ctx, locals, *line, errors);
                match ctx.reg_map.get(field) {
                    None => {
                        errors.push(CheckError::new(
                            "E051",
                            *line,
                            format!("unknown @reg register '@reg.{field}'"),
                        ));
                    }
                    Some(&idx) if ctx.reg_slots[idx].is_array => {
                        errors.push(CheckError::new(
                            "E055",
                            *line,
                            format!("'@reg.{field}' is a register array; index it with '@reg.{field}[i]'"),
                        ));
                    }
                    _ => {}
                }
            }
            Stmt::AssignRegIndex {
                field,
                idx,
                expr,
                line,
            } => {
                check_expr(idx, ctx, locals, *line, errors);
                check_expr(expr, ctx, locals, *line, errors);
                match ctx.reg_map.get(field) {
                    None => {
                        errors.push(CheckError::new(
                            "E051",
                            *line,
                            format!("unknown @reg register '@reg.{field}'"),
                        ));
                    }
                    Some(&slot_i) if !ctx.reg_slots[slot_i].is_array => {
                        errors.push(CheckError::new(
                            "E056",
                            *line,
                            format!("'@reg.{field}' is a scalar register and cannot be indexed"),
                        ));
                    }
                    _ => {}
                }
            }
            Stmt::AssignPkt { idx, val, line } | Stmt::AssignScratch { idx, val, line } => {
                check_expr(idx, ctx, locals, *line, errors);
                check_expr(val, ctx, locals, *line, errors);
            }
            Stmt::If {
                cond,
                then_body,
                else_body,
            } => {
                check_expr(cond, ctx, locals, 0, errors);
                check_stmts(then_body, ctx, locals, loop_depth, in_fn, errors);
                check_stmts(else_body, ctx, locals, loop_depth, in_fn, errors);
            }
            Stmt::While { cond, body } => {
                check_expr(cond, ctx, locals, 0, errors);
                check_stmts(body, ctx, locals, loop_depth + 1, in_fn, errors);
            }
            Stmt::For {
                var,
                start,
                end,
                body,
                line,
            } => {
                check_expr(start, ctx, locals, *line, errors);
                check_expr(end, ctx, locals, *line, errors);
                locals.insert(var.clone(), ());
                check_stmts(body, ctx, locals, loop_depth + 1, in_fn, errors);
            }
            Stmt::Break { line } => {
                if loop_depth == 0 {
                    errors.push(CheckError::new(
                        "E054",
                        *line,
                        "'break' is only valid inside a loop",
                    ));
                }
            }
            Stmt::Continue { line } => {
                if loop_depth == 0 {
                    errors.push(CheckError::new(
                        "E054",
                        *line,
                        "'continue' is only valid inside a loop",
                    ));
                }
            }
            Stmt::Return { expr, line } => {
                if !in_fn {
                    errors.push(CheckError::new(
                        "E057",
                        *line,
                        "'return' is only valid inside a 'fn' helper",
                    ));
                }
                check_expr(expr, ctx, locals, *line, errors);
            }
            Stmt::CallStmt { name, args, line } => {
                for arg in args {
                    check_expr(arg, ctx, locals, *line, errors);
                }
                if let Some(n) = stmt_builtin_arity(name) {
                    if args.len() != n {
                        errors.push(CheckError::new(
                            "E053",
                            *line,
                            format!(
                                "built-in '{name}' expects {n} argument(s), found {}",
                                args.len()
                            ),
                        ));
                    }
                } else if let Some(&n) = ctx.fn_arities.get(name) {
                    if args.len() != n {
                        errors.push(CheckError::new(
                            "E053",
                            *line,
                            format!(
                                "function '{name}' expects {n} argument(s), found {}",
                                args.len()
                            ),
                        ));
                    }
                } else {
                    errors.push(CheckError::new(
                        "E053",
                        *line,
                        format!("unknown statement built-in or function '{name}'"),
                    ));
                }
            }
            Stmt::CommitStar { day, val } => {
                check_expr(day, ctx, locals, 0, errors);
                check_expr(val, ctx, locals, 0, errors);
            }
            Stmt::SortChunk => {}
            Stmt::SwapPkt { a, b } => {
                check_expr(a, ctx, locals, 0, errors);
                check_expr(b, ctx, locals, 0, errors);
            }
        }
    }
}

fn check_expr(
    expr: &Expr,
    ctx: &CheckCtx<'_>,
    locals: &HashMap<String, ()>,
    line: usize,
    errors: &mut Vec<CheckError>,
) {
    match expr {
        Expr::Int(_)
        | Expr::Bool(_)
        | Expr::PktLen
        | Expr::PktIdx
        | Expr::PktIsLast
        | Expr::PktTotal
        | Expr::ScratchLen => {}
        Expr::Local(name) => {
            if !locals.contains_key(name) && !ctx.consts.contains_key(name) {
                errors.push(CheckError::new(
                    "E052",
                    line,
                    format!(
                        "undefined local '{name}' (state cannot persist outside @reg/@regional/@ocean)"
                    ),
                ));
            }
        }
        Expr::RegField(field) => match ctx.reg_map.get(field) {
            None => {
                errors.push(CheckError::new(
                    "E051",
                    line,
                    format!("unknown @reg register '@reg.{field}'"),
                ));
            }
            Some(&idx) if ctx.reg_slots[idx].is_array => {
                errors.push(CheckError::new(
                    "E055",
                    line,
                    format!("'@reg.{field}' is a register array; index it with '@reg.{field}[i]'"),
                ));
            }
            _ => {}
        },
        Expr::RegIndex { field, idx } => {
            check_expr(idx, ctx, locals, line, errors);
            match ctx.reg_map.get(field) {
                None => {
                    errors.push(CheckError::new(
                        "E051",
                        line,
                        format!("unknown @reg register '@reg.{field}'"),
                    ));
                }
                Some(&slot_i) if !ctx.reg_slots[slot_i].is_array => {
                    errors.push(CheckError::new(
                        "E056",
                        line,
                        format!("'@reg.{field}' is a scalar register and cannot be indexed"),
                    ));
                }
                _ => {}
            }
        }
        Expr::PktGet(e) | Expr::ScratchGet(e) | Expr::Neg(e) | Expr::Not(e) => {
            check_expr(e, ctx, locals, line, errors);
        }
        Expr::Bin(_, a, b) => {
            check_expr(a, ctx, locals, line, errors);
            check_expr(b, ctx, locals, line, errors);
        }
        Expr::Call(name, args) => {
            let expected_arity =
                expr_builtin_arity(name).or_else(|| ctx.fn_arities.get(name).copied());
            match expected_arity {
                None => {
                    errors.push(CheckError::new(
                        "E053",
                        line,
                        format!("unknown built-in or function '{name}'"),
                    ));
                }
                Some(n) if args.len() != n => {
                    errors.push(CheckError::new(
                        "E053",
                        line,
                        format!("'{name}' expects {n} argument(s), found {}", args.len()),
                    ));
                }
                _ => {}
            }
            for arg in args {
                check_expr(arg, ctx, locals, line, errors);
            }
        }
    }
}
