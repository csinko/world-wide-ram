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

pub fn check(program: &Program) -> Result<MemoryReport, Vec<CheckError>> {
    let mut errors = Vec::new();
    let mut reg_bytes = 0usize;
    let mut regional_bytes = 0usize;
    let mut ocean_bytes = 0usize;
    let mut reg_slots = Vec::new();
    let mut reg_map = HashMap::new();
    let mut rings = Vec::new();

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

    for pass in &program.passes {
        let mut locals = HashMap::new();
        check_expr(
            &pass.when_expr,
            &reg_slots,
            &reg_map,
            &locals,
            pass.line,
            &mut errors,
        );
        check_stmts(
            &pass.body,
            &reg_slots,
            &reg_map,
            &mut locals,
            0,
            &mut errors,
        );
    }

    if errors.is_empty() {
        Ok(MemoryReport {
            reg_bytes,
            regional_bytes,
            ocean_bytes,
            reg_slots,
            reg_map,
            rings,
        })
    } else {
        Err(errors)
    }
}

fn check_stmts(
    stmts: &[Stmt],
    reg_slots: &[RegSlot],
    reg_map: &HashMap<String, usize>,
    locals: &mut HashMap<String, ()>,
    loop_depth: usize,
    errors: &mut Vec<CheckError>,
) {
    for stmt in stmts {
        match stmt {
            Stmt::Let { name, expr, line } => {
                check_expr(expr, reg_slots, reg_map, locals, *line, errors);
                locals.insert(name.clone(), ());
            }
            Stmt::AssignLocal { name, expr, line } => {
                check_expr(expr, reg_slots, reg_map, locals, *line, errors);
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
                check_expr(expr, reg_slots, reg_map, locals, *line, errors);
                match reg_map.get(field) {
                    None => {
                        errors.push(CheckError::new(
                            "E051",
                            *line,
                            format!("unknown @reg register '@reg.{field}'"),
                        ));
                    }
                    Some(&idx) if reg_slots[idx].is_array => {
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
                check_expr(idx, reg_slots, reg_map, locals, *line, errors);
                check_expr(expr, reg_slots, reg_map, locals, *line, errors);
                match reg_map.get(field) {
                    None => {
                        errors.push(CheckError::new(
                            "E051",
                            *line,
                            format!("unknown @reg register '@reg.{field}'"),
                        ));
                    }
                    Some(&slot_i) if !reg_slots[slot_i].is_array => {
                        errors.push(CheckError::new(
                            "E056",
                            *line,
                            format!("'@reg.{field}' is a scalar register and cannot be indexed"),
                        ));
                    }
                    _ => {}
                }
            }
            Stmt::AssignPkt { idx, val, line } => {
                check_expr(idx, reg_slots, reg_map, locals, *line, errors);
                check_expr(val, reg_slots, reg_map, locals, *line, errors);
            }
            Stmt::If {
                cond,
                then_body,
                else_body,
            } => {
                check_expr(cond, reg_slots, reg_map, locals, 0, errors);
                check_stmts(then_body, reg_slots, reg_map, locals, loop_depth, errors);
                check_stmts(else_body, reg_slots, reg_map, locals, loop_depth, errors);
            }
            Stmt::While { cond, body } => {
                check_expr(cond, reg_slots, reg_map, locals, 0, errors);
                check_stmts(body, reg_slots, reg_map, locals, loop_depth + 1, errors);
            }
            Stmt::Break { line } => {
                if loop_depth == 0 {
                    errors.push(CheckError::new(
                        "E054",
                        *line,
                        "'break' is only valid inside a 'while' loop",
                    ));
                }
            }
            Stmt::Continue { line } => {
                if loop_depth == 0 {
                    errors.push(CheckError::new(
                        "E054",
                        *line,
                        "'continue' is only valid inside a 'while' loop",
                    ));
                }
            }
            Stmt::CommitStar { day, val } => {
                check_expr(day, reg_slots, reg_map, locals, 0, errors);
                check_expr(val, reg_slots, reg_map, locals, 0, errors);
            }
            Stmt::SortChunk => {}
            Stmt::SwapPkt { a, b } => {
                check_expr(a, reg_slots, reg_map, locals, 0, errors);
                check_expr(b, reg_slots, reg_map, locals, 0, errors);
            }
        }
    }
}

fn check_expr(
    expr: &Expr,
    reg_slots: &[RegSlot],
    reg_map: &HashMap<String, usize>,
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
        | Expr::PktTotal => {}
        Expr::Local(name) => {
            if !locals.contains_key(name) {
                errors.push(CheckError::new(
                    "E052",
                    line,
                    format!(
                        "undefined local '{name}' (state cannot persist outside @reg/@regional/@ocean)"
                    ),
                ));
            }
        }
        Expr::RegField(field) => match reg_map.get(field) {
            None => {
                errors.push(CheckError::new(
                    "E051",
                    line,
                    format!("unknown @reg register '@reg.{field}'"),
                ));
            }
            Some(&idx) if reg_slots[idx].is_array => {
                errors.push(CheckError::new(
                    "E055",
                    line,
                    format!("'@reg.{field}' is a register array; index it with '@reg.{field}[i]'"),
                ));
            }
            _ => {}
        },
        Expr::RegIndex { field, idx } => {
            check_expr(idx, reg_slots, reg_map, locals, line, errors);
            match reg_map.get(field) {
                None => {
                    errors.push(CheckError::new(
                        "E051",
                        line,
                        format!("unknown @reg register '@reg.{field}'"),
                    ));
                }
                Some(&slot_i) if !reg_slots[slot_i].is_array => {
                    errors.push(CheckError::new(
                        "E056",
                        line,
                        format!("'@reg.{field}' is a scalar register and cannot be indexed"),
                    ));
                }
                _ => {}
            }
        }
        Expr::PktGet(e) | Expr::Neg(e) | Expr::Not(e) => {
            check_expr(e, reg_slots, reg_map, locals, line, errors);
        }
        Expr::Bin(_, a, b) => {
            check_expr(a, reg_slots, reg_map, locals, line, errors);
            check_expr(b, reg_slots, reg_map, locals, line, errors);
        }
        Expr::Call(name, args) => {
            let expected_arity = match name.as_str() {
                "abs" => Some(1),
                "min" | "max" => Some(2),
                _ => None,
            };
            match expected_arity {
                None => {
                    errors.push(CheckError::new(
                        "E053",
                        line,
                        format!("unknown built-in '{name}' (valid: abs, min, max)"),
                    ));
                }
                Some(n) if args.len() != n => {
                    errors.push(CheckError::new(
                        "E053",
                        line,
                        format!(
                            "built-in '{name}' expects {n} argument(s), found {}",
                            args.len()
                        ),
                    ));
                }
                _ => {}
            }
            for arg in args {
                check_expr(arg, reg_slots, reg_map, locals, line, errors);
            }
        }
    }
}
