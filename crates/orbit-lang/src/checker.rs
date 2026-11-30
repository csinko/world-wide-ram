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
        write!(f, "error[{}] (line {}): {}", self.code, self.line, self.message)
    }
}

#[derive(Debug, Clone)]
pub struct AirSlot {
    pub name: String,
    pub offset: u8,
    pub size: u8,
    pub init: i64,
    pub signed: bool,
}

#[derive(Debug, Clone)]
pub struct RingAlloc {
    pub name: String,
    pub tier: MemoryTier,
    pub elem_bytes: usize,
    pub len: usize,
    pub total_bytes: usize,
    pub packets: usize,
}

#[derive(Debug, Clone)]
pub struct MemoryReport {
    pub air_bytes: usize,
    pub regional_bytes: usize,
    pub ocean_bytes: usize,
    pub air_slots: Vec<AirSlot>,
    pub air_map: HashMap<String, usize>,
    pub rings: Vec<RingAlloc>,
}

pub fn check(program: &Program) -> Result<MemoryReport, Vec<CheckError>> {
    let mut errors = Vec::new();
    let mut air_bytes = 0usize;
    let mut regional_bytes = 0usize;
    let mut ocean_bytes = 0usize;
    let mut air_slots = Vec::new();
    let mut air_map = HashMap::new();
    let mut rings = Vec::new();

    for decl in &program.decls {
        match &decl.kind {
            DeclKind::ForbiddenLocal { name } => {
                errors.push(CheckError::new(
                    "E009",
                    decl.line,
                    format!(
                        "local RAM is forbidden! Variable '{name}' would die on `kill -9`. Annotate with @air, @regional, or @ocean."
                    ),
                ));
            }
            DeclKind::Reg { ty, init } => {
                let tier = decl.tier.unwrap();
                let sz = ty.byte_size();
                if tier != MemoryTier::Air {
                    errors.push(CheckError::new(
                        "E040",
                        decl.line,
                        format!(
                            "scalar 'reg {}' should live in @air (found {}); use 'ring' for {} arrays",
                            decl.name,
                            tier.name(),
                            tier.name()
                        ),
                    ));
                    continue;
                }
                if air_map.contains_key(&decl.name) {
                    errors.push(CheckError::new(
                        "E041",
                        decl.line,
                        format!("duplicate @air register '{}'", decl.name),
                    ));
                    continue;
                }
                let next_total = air_bytes + sz;
                if next_total > MemoryTier::Air.max_bytes() {
                    errors.push(CheckError::new(
                        "E042",
                        decl.line,
                        format!(
                            "@air overflow — {} bytes requested, but room acoustics only hold {} bytes at ~35ms RTT. Move '{}' to @regional or @ocean.",
                            next_total,
                            MemoryTier::Air.max_bytes(),
                            decl.name
                        ),
                    ));
                    continue;
                }
                let idx = air_slots.len();
                let signed = matches!(ty, ScalarType::I32 | ScalarType::I64);
                air_slots.push(AirSlot {
                    name: decl.name.clone(),
                    offset: air_bytes as u8,
                    size: sz as u8,
                    init: *init,
                    signed,
                });
                air_map.insert(decl.name.clone(), idx);
                air_bytes = next_total;
            }
            DeclKind::Ring { elem_ty, len } => {
                let tier = decl.tier.unwrap();
                let elem_bytes = elem_ty.byte_size();
                let total = elem_bytes * len;
                let packets = total.div_ceil(1008); // ~1008 usable bytes per packet
                match tier {
                    MemoryTier::Air => {
                        errors.push(CheckError::new(
                            "E043",
                            decl.line,
                            format!(
                                "cannot allocate ring '{}' ({} bytes) in @air — sound waves in your room only hold {} bytes! Use @regional or @ocean.",
                                decl.name,
                                total,
                                MemoryTier::Air.max_bytes()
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
                                    "@regional overflow — {} bytes exceeds 25ms regional BDP limit ({} bytes). Move '{}' to @ocean.",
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
                                    "@ocean overflow — {} bytes exceeds transoceanic BDP limit ({} bytes).",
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
                    elem_bytes,
                    len: *len,
                    total_bytes: total,
                    packets,
                });
            }
        }
    }

    // Verify every pass references only valid @air registers and pass-scoped locals
    for pass in &program.passes {
        let mut locals = HashMap::new();
        check_expr(&pass.when_expr, &air_map, &locals, pass.line, &mut errors);
        check_stmts(&pass.body, &air_map, &mut locals, &mut errors);
    }

    if errors.is_empty() {
        Ok(MemoryReport {
            air_bytes,
            regional_bytes,
            ocean_bytes,
            air_slots,
            air_map,
            rings,
        })
    } else {
        Err(errors)
    }
}

fn check_stmts(
    stmts: &[Stmt],
    air_map: &HashMap<String, usize>,
    locals: &mut HashMap<String, ()>,
    errors: &mut Vec<CheckError>,
) {
    for stmt in stmts {
        match stmt {
            Stmt::Let { name, expr, line } => {
                check_expr(expr, air_map, locals, *line, errors);
                locals.insert(name.clone(), ());
            }
            Stmt::AssignLocal { name, expr, line } => {
                check_expr(expr, air_map, locals, *line, errors);
                if !locals.contains_key(name) {
                    errors.push(CheckError::new(
                        "E050",
                        *line,
                        format!(
                            "undefined pass-local variable '{name}' (if it should persist across packets, declare it as '@air reg {name}: ...')"
                        ),
                    ));
                }
            }
            Stmt::AssignAir { field, expr, line } => {
                check_expr(expr, air_map, locals, *line, errors);
                if !air_map.contains_key(field) {
                    errors.push(CheckError::new(
                        "E051",
                        *line,
                        format!("unknown @air register '@air.{field}'"),
                    ));
                }
            }
            Stmt::AssignPkt { idx, val, line } => {
                check_expr(idx, air_map, locals, *line, errors);
                check_expr(val, air_map, locals, *line, errors);
            }
            Stmt::If {
                cond,
                then_body,
                else_body,
            } => {
                check_expr(cond, air_map, locals, 0, errors);
                check_stmts(then_body, air_map, locals, errors);
                check_stmts(else_body, air_map, locals, errors);
            }
            Stmt::While { cond, body } => {
                check_expr(cond, air_map, locals, 0, errors);
                check_stmts(body, air_map, locals, errors);
            }
            Stmt::CommitStar { day, val } => {
                check_expr(day, air_map, locals, 0, errors);
                check_expr(val, air_map, locals, 0, errors);
            }
            Stmt::SortChunk => {}
            Stmt::SwapPkt { a, b } => {
                check_expr(a, air_map, locals, 0, errors);
                check_expr(b, air_map, locals, 0, errors);
            }
        }
    }
}

fn check_expr(
    expr: &Expr,
    air_map: &HashMap<String, usize>,
    locals: &HashMap<String, ()>,
    line: usize,
    errors: &mut Vec<CheckError>,
) {
    match expr {
        Expr::Int(_) | Expr::Bool(_) | Expr::PktLen | Expr::PktIdx | Expr::PktIsLast => {}
        Expr::Local(name) => {
            if !locals.contains_key(name) {
                errors.push(CheckError::new(
                    "E052",
                    line,
                    format!("undefined local '{name}' — remember: state cannot persist outside @air/@regional/@ocean"),
                ));
            }
        }
        Expr::AirField(field) => {
            if !air_map.contains_key(field) {
                errors.push(CheckError::new(
                    "E051",
                    line,
                    format!("unknown @air register '@air.{field}'"),
                ));
            }
        }
        Expr::PktGet(e) | Expr::Neg(e) | Expr::Not(e) => {
            check_expr(e, air_map, locals, line, errors);
        }
        Expr::Bin(_, a, b) => {
            check_expr(a, air_map, locals, line, errors);
            check_expr(b, air_map, locals, line, errors);
        }
        Expr::Call(name, args) => {
            if !matches!(name.as_str(), "abs" | "min" | "max") {
                errors.push(CheckError::new(
                    "E053",
                    line,
                    format!("unknown built-in function '{name}' (valid: abs, min, max)"),
                ));
            }
            for a in args {
                check_expr(a, air_map, locals, line, errors);
            }
        }
    }
}
