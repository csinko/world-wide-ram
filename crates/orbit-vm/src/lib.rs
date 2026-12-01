//! Stateless stack-machine executor for ORBIT `.orbc` bytecode.
//!
//! `execute_chunk` allocates zero heap memory (`Vec`/`Box` are never used)
//! and operates solely on a fixed stack frame, a single stripe's elements,
//! and the 16-byte `@reg` register header carried inside the stripe.

use orbit_lang::ast::ScalarType;
use orbit_lang::Op;

pub const MAX_ELEMS: usize = 2048;
pub const MAX_STACK: usize = 64;
pub const MAX_LOCALS: usize = 32;
pub const MAX_STEPS: usize = 100_000;

/// Wire encoding of payload elements inside a Workspace Stripe, stored in bits 2..4 of `flags`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ElemEncoding {
    /// 8-byte signed/unsigned integer (default, wire code 0 for backward compatibility).
    I64 = 0,
    /// 1-byte unsigned integer (ASCII grids & byte streams).
    U8 = 1,
    /// 2-byte big-endian unsigned integer.
    U16 = 2,
    /// 4-byte big-endian signed integer.
    I32 = 3,
    /// 4-byte big-endian unsigned integer.
    U32 = 4,
}

impl ElemEncoding {
    pub fn from_scalar(ty: ScalarType) -> Self {
        match ty {
            ScalarType::U8 => Self::U8,
            ScalarType::U16 => Self::U16,
            ScalarType::I32 => Self::I32,
            ScalarType::U32 => Self::U32,
            ScalarType::I64 | ScalarType::U64 => Self::I64,
        }
    }

    pub fn from_flags(flags: u16) -> Option<Self> {
        match (flags >> 2) & 0x7 {
            0 => Some(Self::I64),
            1 => Some(Self::U8),
            2 => Some(Self::U16),
            3 => Some(Self::I32),
            4 => Some(Self::U32),
            _ => None,
        }
    }

    pub fn byte_size(self) -> usize {
        match self {
            Self::U8 => 1,
            Self::U16 => 2,
            Self::I32 | Self::U32 => 4,
            Self::I64 => 8,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::I64 => "i64",
            Self::U8 => "u8",
            Self::U16 => "u16",
            Self::I32 => "i32",
            Self::U32 => "u32",
        }
    }

    /// Truncate/sign-extend a VM `i64` to match this element's wire width.
    pub fn normalize(self, val: i64) -> i64 {
        match self {
            Self::U8 => (val as u8) as i64,
            Self::U16 => (val as u16) as i64,
            Self::I32 => (val as i32) as i64,
            Self::U32 => (val as u32) as i64,
            Self::I64 => val,
        }
    }

    pub fn read_at(self, data: &[u8], idx: usize) -> i64 {
        let off = idx * self.byte_size();
        match self {
            Self::U8 => data[off] as i64,
            Self::U16 => u16::from_be_bytes([data[off], data[off + 1]]) as i64,
            Self::I32 => i32::from_be_bytes(data[off..off + 4].try_into().unwrap()) as i64,
            Self::U32 => u32::from_be_bytes(data[off..off + 4].try_into().unwrap()) as i64,
            Self::I64 => i64::from_be_bytes(data[off..off + 8].try_into().unwrap()),
        }
    }

    pub fn write_at(self, data: &mut [u8], idx: usize, val: i64) {
        let off = idx * self.byte_size();
        match self {
            Self::U8 => data[off] = val as u8,
            Self::U16 => data[off..off + 2].copy_from_slice(&(val as u16).to_be_bytes()),
            Self::I32 => data[off..off + 4].copy_from_slice(&(val as i32).to_be_bytes()),
            Self::U32 => data[off..off + 4].copy_from_slice(&(val as u32).to_be_bytes()),
            Self::I64 => data[off..off + 8].copy_from_slice(&val.to_be_bytes()),
        }
    }
}

/// Maximum number of elements of encoding `enc` that fit in one 2,048-byte workspace stripe.
pub fn max_elems_per_stripe(code_len: usize, enc: ElemEncoding) -> usize {
    let avail = 2048usize.saturating_sub(WORKSPACE_HDR_LEN + code_len);
    (avail / enc.byte_size()).clamp(1, MAX_ELEMS)
}

/// Wire layout inside a reconstructed 2,048-byte Workspace Stripe:
///
/// ```text
///  0..2    chunk_idx        (u16 BE)
///  2..4    total_chunks     (u16 BE)
///  4..6    elem_count       (u16 BE)
///  6..8    code_len         (u16 BE)
///  8..10   flags            (u16 BE: bit0 = active, bit1 = star_pending, bits2..4 = ElemEncoding)
///  10      pending_star_day (u8)
///  11..19  pending_star_val (i64 BE)
///  19..35  @reg registers   (16 bytes inline: this chunk's output from its last pass)
///  35..39  sweep            (u32 BE: how many times this chunk has executed)
///  39..43  prog             (u32 BE: random id of this injected program instance)
///  43..    compiled .orbc bytecode (code_len bytes)
///  ..end   elem_count x packed payload elements (1/2/4/8 bytes each per ElemEncoding)
/// ```
///
/// `sweep` makes the register chain exactly-once across SIGKILLs: execution step
/// `t = sweep * total_chunks + chunk_idx` may only run with the registers produced by step `t - 1`
/// (see [`WorkspaceTag`]). The ALU never guesses an input from a stale header.
pub const WORKSPACE_HDR_LEN: usize = 43;

/// Position of one workspace chunk in the program's register chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkspaceTag {
    pub chunk_idx: u16,
    pub total_chunks: u16,
    pub sweep: u32,
    pub prog: u32,
}

impl WorkspaceTag {
    pub fn read(stripe_buf: &[u8]) -> Option<Self> {
        if stripe_buf.len() < WORKSPACE_HDR_LEN {
            return None;
        }
        Some(Self {
            chunk_idx: u16::from_be_bytes([stripe_buf[0], stripe_buf[1]]),
            total_chunks: u16::from_be_bytes([stripe_buf[2], stripe_buf[3]]),
            sweep: u32::from_be_bytes(stripe_buf[35..39].try_into().unwrap()),
            prog: u32::from_be_bytes(stripe_buf[39..43].try_into().unwrap()),
        })
    }

    /// Global step index of this chunk's next execution.
    pub fn due_step(&self) -> u64 {
        self.sweep as u64 * self.total_chunks.max(1) as u64 + self.chunk_idx as u64
    }

    /// The step that the registers in this chunk's header feed (`None` if it never ran: the header
    /// then still holds the program's initial registers).
    pub fn header_feeds(&self) -> Option<u64> {
        (self.sweep > 0).then(|| self.due_step() - self.total_chunks.max(1) as u64 + 1)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExecOutcome {
    pub steps: usize,
    pub committed_star: Option<(u8, i64)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkspaceStep {
    pub chunk_idx: u16,
    pub total_chunks: u16,
    pub regs: [u8; 16],
    pub outcome: ExecOutcome,
}

/// Execute compiled `.orbc` bytecode against one `i64` packet chunk and its 16-byte `@reg` header.
pub fn execute_chunk(
    code: &[u8],
    regs: &mut [u8; 16],
    elems: &mut [i64],
    pkt_idx: usize,
    total_chunks: usize,
) -> ExecOutcome {
    execute_chunk_typed(code, regs, elems, pkt_idx, total_chunks, ElemEncoding::I64)
}

/// Execute compiled `.orbc` bytecode against one typed packet chunk and its 16-byte `@reg` header.
pub fn execute_chunk_typed(
    code: &[u8],
    regs: &mut [u8; 16],
    elems: &mut [i64],
    pkt_idx: usize,
    total_chunks: usize,
    enc: ElemEncoding,
) -> ExecOutcome {
    let total_chunks = total_chunks.max(1);
    let is_last = (pkt_idx + 1) >= total_chunks;
    let mut stack = [0i64; MAX_STACK];
    let mut sp: usize = 0;
    let mut locals = [0i64; MAX_LOCALS];
    let mut pc: usize = 0;
    let mut steps: usize = 0;
    let mut committed_star: Option<(u8, i64)> = None;

    macro_rules! push {
        ($v:expr) => {{
            if sp < MAX_STACK {
                stack[sp] = $v;
                sp += 1;
            }
        }};
    }
    macro_rules! pop {
        () => {{
            if sp > 0 {
                sp -= 1;
                stack[sp]
            } else {
                0
            }
        }};
    }

    while pc < code.len() && steps < MAX_STEPS {
        steps += 1;
        let op = code[pc];
        pc += 1;

        match op {
            x if x == Op::PushI64 as u8 => {
                if pc + 8 > code.len() {
                    break;
                }
                let val = i64::from_be_bytes(code[pc..pc + 8].try_into().unwrap());
                pc += 8;
                push!(val);
            }
            x if x == Op::LoadLocal as u8 => {
                if pc >= code.len() {
                    break;
                }
                let slot = (code[pc] as usize).min(MAX_LOCALS - 1);
                pc += 1;
                push!(locals[slot]);
            }
            x if x == Op::StoreLocal as u8 => {
                if pc >= code.len() {
                    break;
                }
                let slot = (code[pc] as usize).min(MAX_LOCALS - 1);
                pc += 1;
                locals[slot] = pop!();
            }
            x if x == Op::LoadReg as u8 => {
                if pc + 3 > code.len() {
                    break;
                }
                let (off, sz, signed) =
                    (code[pc] as usize, code[pc + 1] as usize, code[pc + 2] != 0);
                pc += 3;
                push!(read_reg(regs, off, sz, signed));
            }
            x if x == Op::StoreReg as u8 => {
                if pc + 2 > code.len() {
                    break;
                }
                let (off, sz) = (code[pc] as usize, code[pc + 1] as usize);
                pc += 2;
                let val = pop!();
                write_reg(regs, off, sz, val);
            }
            x if x == Op::PktLen as u8 => push!(elems.len() as i64),
            x if x == Op::PktIdx as u8 => push!(pkt_idx as i64),
            x if x == Op::PktIsLast as u8 => push!(i64::from(is_last)),
            x if x == Op::PktGet as u8 => {
                let idx = pop!();
                let val = if idx >= 0 && (idx as usize) < elems.len() {
                    elems[idx as usize]
                } else {
                    0
                };
                push!(val);
            }
            x if x == Op::PktSet as u8 => {
                let val = pop!();
                let idx = pop!();
                if idx >= 0 && (idx as usize) < elems.len() {
                    elems[idx as usize] = enc.normalize(val);
                }
            }
            x if x == Op::Add as u8 => {
                let (b, a) = (pop!(), pop!());
                push!(a.wrapping_add(b));
            }
            x if x == Op::Sub as u8 => {
                let (b, a) = (pop!(), pop!());
                push!(a.wrapping_sub(b));
            }
            x if x == Op::Mul as u8 => {
                let (b, a) = (pop!(), pop!());
                push!(a.wrapping_mul(b));
            }
            x if x == Op::Div as u8 => {
                let (b, a) = (pop!(), pop!());
                push!(if b == 0 { 0 } else { a.wrapping_div(b) });
            }
            x if x == Op::Mod as u8 => {
                let (b, a) = (pop!(), pop!());
                push!(if b == 0 { 0 } else { a.wrapping_rem(b) });
            }
            x if x == Op::Neg as u8 => {
                let a = pop!();
                push!(a.wrapping_neg());
            }
            x if x == Op::Not as u8 => {
                let a = pop!();
                push!(i64::from(a == 0));
            }
            x if x == Op::Eq as u8 => {
                let (b, a) = (pop!(), pop!());
                push!(i64::from(a == b));
            }
            x if x == Op::Ne as u8 => {
                let (b, a) = (pop!(), pop!());
                push!(i64::from(a != b));
            }
            x if x == Op::Lt as u8 => {
                let (b, a) = (pop!(), pop!());
                push!(i64::from(a < b));
            }
            x if x == Op::Le as u8 => {
                let (b, a) = (pop!(), pop!());
                push!(i64::from(a <= b));
            }
            x if x == Op::Gt as u8 => {
                let (b, a) = (pop!(), pop!());
                push!(i64::from(a > b));
            }
            x if x == Op::Ge as u8 => {
                let (b, a) = (pop!(), pop!());
                push!(i64::from(a >= b));
            }
            x if x == Op::And as u8 => {
                let (b, a) = (pop!(), pop!());
                push!(i64::from(a != 0 && b != 0));
            }
            x if x == Op::Or as u8 => {
                let (b, a) = (pop!(), pop!());
                push!(i64::from(a != 0 || b != 0));
            }
            x if x == Op::Abs as u8 => {
                let a = pop!();
                push!(a.wrapping_abs());
            }
            x if x == Op::Min as u8 => {
                let (b, a) = (pop!(), pop!());
                push!(a.min(b));
            }
            x if x == Op::Max as u8 => {
                let (b, a) = (pop!(), pop!());
                push!(a.max(b));
            }
            x if x == Op::Jmp as u8 => {
                if pc + 2 > code.len() {
                    break;
                }
                pc = u16::from_be_bytes([code[pc], code[pc + 1]]) as usize;
            }
            x if x == Op::JmpIfFalse as u8 => {
                if pc + 2 > code.len() {
                    break;
                }
                let target = u16::from_be_bytes([code[pc], code[pc + 1]]) as usize;
                pc += 2;
                if pop!() == 0 {
                    pc = target;
                }
            }
            x if x == Op::CommitStar as u8 => {
                let (val, day) = (pop!(), pop!());
                if (1..=25).contains(&day) {
                    committed_star = Some((day as u8, val));
                }
            }
            x if x == Op::SortChunk as u8 => shell_sort_in_place(elems),
            x if x == Op::SwapPkt as u8 => {
                let (b, a) = (pop!(), pop!());
                if a >= 0 && b >= 0 && (a as usize) < elems.len() && (b as usize) < elems.len() {
                    elems.swap(a as usize, b as usize);
                }
            }
            x if x == Op::BitAnd as u8 => {
                let (b, a) = (pop!(), pop!());
                push!(a & b);
            }
            x if x == Op::BitOr as u8 => {
                let (b, a) = (pop!(), pop!());
                push!(a | b);
            }
            x if x == Op::BitXor as u8 => {
                let (b, a) = (pop!(), pop!());
                push!(a ^ b);
            }
            x if x == Op::Shl as u8 => {
                let (b, a) = (pop!(), pop!());
                push!(a.wrapping_shl((b as u32) & 63));
            }
            x if x == Op::Shr as u8 => {
                let (b, a) = (pop!(), pop!());
                push!(a.wrapping_shr((b as u32) & 63));
            }
            x if x == Op::PushZero as u8 => push!(0),
            x if x == Op::PushOne as u8 => push!(1),
            x if x == Op::PushI8 as u8 => {
                if pc >= code.len() {
                    break;
                }
                let val = (code[pc] as i8) as i64;
                pc += 1;
                push!(val);
            }
            x if x == Op::PushI16 as u8 => {
                if pc + 2 > code.len() {
                    break;
                }
                let val = i16::from_be_bytes([code[pc], code[pc + 1]]) as i64;
                pc += 2;
                push!(val);
            }
            x if x == Op::PushI32 as u8 => {
                if pc + 4 > code.len() {
                    break;
                }
                let val = i32::from_be_bytes(code[pc..pc + 4].try_into().unwrap()) as i64;
                pc += 4;
                push!(val);
            }
            x if x == Op::IncLocal as u8 => {
                if pc >= code.len() {
                    break;
                }
                let slot = (code[pc] as usize).min(MAX_LOCALS - 1);
                pc += 1;
                locals[slot] = locals[slot].wrapping_add(1);
            }
            x if x == Op::UShr as u8 => {
                let (b, a) = (pop!(), pop!());
                push!((a as u64).wrapping_shr((b as u32) & 63) as i64);
            }
            x if x == Op::PktTotal as u8 => push!(total_chunks as i64),
            x if x == Op::LoadRegIdx as u8 => {
                if pc + 4 > code.len() {
                    break;
                }
                let (base_off, elem_sz, len, signed) = (
                    code[pc] as usize,
                    code[pc + 1] as usize,
                    code[pc + 2] as usize,
                    code[pc + 3] != 0,
                );
                pc += 4;
                let idx = pop!();
                let val = if idx >= 0 && (idx as usize) < len {
                    read_reg(regs, base_off + (idx as usize) * elem_sz, elem_sz, signed)
                } else {
                    0
                };
                push!(val);
            }
            x if x == Op::StoreRegIdx as u8 => {
                if pc + 3 > code.len() {
                    break;
                }
                let (base_off, elem_sz, len) = (
                    code[pc] as usize,
                    code[pc + 1] as usize,
                    code[pc + 2] as usize,
                );
                pc += 3;
                let val = pop!();
                let idx = pop!();
                if idx >= 0 && (idx as usize) < len {
                    write_reg(regs, base_off + (idx as usize) * elem_sz, elem_sz, val);
                }
            }
            x if x == Op::Halt as u8 => break,
            _ => break,
        }
    }

    ExecOutcome {
        steps,
        committed_star,
    }
}

/// Zero-allocation in-place Shell sort for the current packet chunk.
fn shell_sort_in_place(elems: &mut [i64]) {
    let n = elems.len();
    let mut gap = n / 2;
    while gap > 0 {
        for i in gap..n {
            let tmp = elems[i];
            let mut j = i;
            while j >= gap && elems[j - gap] > tmp {
                elems[j] = elems[j - gap];
                j -= gap;
            }
            elems[j] = tmp;
        }
        gap /= 2;
    }
}

fn read_reg(regs: &[u8; 16], off: usize, sz: usize, signed: bool) -> i64 {
    if off + sz > 16 {
        return 0;
    }
    match sz {
        1 => regs[off] as i64,
        2 => u16::from_be_bytes([regs[off], regs[off + 1]]) as i64,
        4 => {
            let raw = u32::from_be_bytes([regs[off], regs[off + 1], regs[off + 2], regs[off + 3]]);
            if signed {
                (raw as i32) as i64
            } else {
                raw as i64
            }
        }
        8 => i64::from_be_bytes(regs[off..off + 8].try_into().unwrap()),
        _ => 0,
    }
}

fn write_reg(regs: &mut [u8; 16], off: usize, sz: usize, val: i64) {
    if off + sz > 16 {
        return;
    }
    match sz {
        1 => regs[off] = val as u8,
        2 => regs[off..off + 2].copy_from_slice(&(val as u16).to_be_bytes()),
        4 => regs[off..off + 4].copy_from_slice(&(val as u32).to_be_bytes()),
        8 => regs[off..off + 8].copy_from_slice(&val.to_be_bytes()),
        _ => {}
    }
}

/// Serialize metadata, `@reg` header, `.orbc` bytecode, and `i64` data elements into a stripe buffer.
#[allow(clippy::too_many_arguments)]
pub fn pack_workspace_stripe(
    out: &mut [u8],
    chunk_idx: u16,
    total_chunks: u16,
    regs: &[u8; 16],
    code: &[u8],
    elems: &[i64],
    pending_star: Option<(u8, i64)>,
    prog: u32,
) -> usize {
    pack_workspace_stripe_typed(
        out,
        chunk_idx,
        total_chunks,
        regs,
        code,
        elems,
        pending_star,
        prog,
        ElemEncoding::I64,
    )
}

/// Serialize metadata, `@reg` header, `.orbc` bytecode, and typed packed elements into a stripe buffer.
#[allow(clippy::too_many_arguments)]
pub fn pack_workspace_stripe_typed(
    out: &mut [u8],
    chunk_idx: u16,
    total_chunks: u16,
    regs: &[u8; 16],
    code: &[u8],
    elems: &[i64],
    pending_star: Option<(u8, i64)>,
    prog: u32,
    enc: ElemEncoding,
) -> usize {
    out[0..2].copy_from_slice(&chunk_idx.to_be_bytes());
    out[2..4].copy_from_slice(&total_chunks.to_be_bytes());
    out[4..6].copy_from_slice(&(elems.len() as u16).to_be_bytes());
    out[6..8].copy_from_slice(&(code.len() as u16).to_be_bytes());

    let (base_flags, star_day, star_val) = match pending_star {
        Some((day, val)) => (3u16, day, val),
        None => (1u16, 0u8, 0i64),
    };
    let flags = base_flags | ((enc as u16) << 2);
    out[8..10].copy_from_slice(&flags.to_be_bytes());
    out[10] = star_day;
    out[11..19].copy_from_slice(&star_val.to_be_bytes());
    out[19..35].copy_from_slice(regs);
    out[35..39].copy_from_slice(&0u32.to_be_bytes());
    out[39..43].copy_from_slice(&prog.to_be_bytes());
    out[WORKSPACE_HDR_LEN..WORKSPACE_HDR_LEN + code.len()].copy_from_slice(code);

    let data_start = WORKSPACE_HDR_LEN + code.len();
    let elem_sz = enc.byte_size();
    for (i, &elem) in elems.iter().enumerate() {
        enc.write_at(&mut out[data_start..], i, elem);
    }
    data_start + elems.len() * elem_sz
}

/// Unpack a workspace stripe on the stack, execute one pass, and write mutations back in place.
///
/// When `carry_regs` is `Some`, the incoming `@reg` state from the preceding chunk in a
/// multi-chunk sweep overrides the stripe's inline copy prior to execution. The caller must pass the
/// registers produced by step `due_step() - 1` (or `None` only for a single-chunk program or for chunk 0
/// on sweep 0). Each execution increments the chunk's `sweep`.
pub fn execute_workspace_stripe(
    stripe_buf: &mut [u8],
    carry_regs: Option<&[u8; 16]>,
) -> Option<WorkspaceStep> {
    if stripe_buf.len() < WORKSPACE_HDR_LEN {
        return None;
    }
    let chunk_idx = u16::from_be_bytes([stripe_buf[0], stripe_buf[1]]);
    let total_chunks = u16::from_be_bytes([stripe_buf[2], stripe_buf[3]]);
    let elem_count = u16::from_be_bytes([stripe_buf[4], stripe_buf[5]]) as usize;
    let code_len = u16::from_be_bytes([stripe_buf[6], stripe_buf[7]]) as usize;
    let flags = u16::from_be_bytes([stripe_buf[8], stripe_buf[9]]);
    let enc = ElemEncoding::from_flags(flags)?;
    let elem_sz = enc.byte_size();
    let data_start = WORKSPACE_HDR_LEN + code_len;

    if elem_count > MAX_ELEMS
        || code_len > 960
        || data_start + elem_count * elem_sz > stripe_buf.len()
    {
        return None;
    }

    let mut regs = [0u8; 16];
    if let Some(carried) = carry_regs {
        regs.copy_from_slice(carried);
    } else {
        regs.copy_from_slice(&stripe_buf[19..35]);
    }

    let mut code = [0u8; 960];
    code[..code_len].copy_from_slice(&stripe_buf[WORKSPACE_HDR_LEN..data_start]);

    let mut elems = [0i64; MAX_ELEMS];
    let data_slice = &stripe_buf[data_start..];
    for (i, slot) in elems.iter_mut().take(elem_count).enumerate() {
        *slot = enc.read_at(data_slice, i);
    }

    let outcome = execute_chunk_typed(
        &code[..code_len],
        &mut regs,
        &mut elems[..elem_count],
        chunk_idx as usize,
        total_chunks as usize,
        enc,
    );

    stripe_buf[19..35].copy_from_slice(&regs);
    let sweep = u32::from_be_bytes(stripe_buf[35..39].try_into().unwrap()).wrapping_add(1);
    stripe_buf[35..39].copy_from_slice(&sweep.to_be_bytes());
    if let Some((day, val)) = outcome.committed_star {
        let new_flags = flags | 3u16;
        stripe_buf[8..10].copy_from_slice(&new_flags.to_be_bytes());
        stripe_buf[10] = day;
        stripe_buf[11..19].copy_from_slice(&val.to_be_bytes());
    }
    let data_mut = &mut stripe_buf[data_start..];
    for (i, &elem) in elems.iter().take(elem_count).enumerate() {
        enc.write_at(data_mut, i, elem);
    }

    Some(WorkspaceStep {
        chunk_idx,
        total_chunks,
        regs,
        outcome,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use orbit_lang::compile_source;

    #[test]
    fn executes_sum_program_statelessly_across_chunks() {
        let src = r#"
            @reg reg phase: u8 = 0
            @reg reg answer: i64 = 0
            @ocean ring nums: [i64; 16]

            pass SUM when @reg.phase == 0 {
                let i = 0;
                while i < pkt.len {
                    @reg.answer = @reg.answer + pkt[i];
                    i = i + 1;
                }
                if pkt.is_last {
                    @reg.phase = 1;
                    commit_star(1, @reg.answer);
                }
            }
        "#;
        let (img, _) = compile_source(src).unwrap();
        let mut regs = img.init_regs;

        let mut c0 = [10i64, 20, 30, 40];
        let o0 = execute_chunk(&img.code, &mut regs, &mut c0, 0, 2);
        assert_eq!(o0.committed_star, None);

        let mut c1 = [5i64, 15, 25, 35];
        let o1 = execute_chunk(&img.code, &mut regs, &mut c1, 1, 2);
        assert_eq!(o1.committed_star, Some((1, 180)));
    }

    #[test]
    fn sorts_chunk_and_round_trips_workspace_stripe() {
        let src = r#"
            @reg reg phase: u8 = 0
            @reg reg top: i64 = 0
            @ocean ring nums: [i64; 8]

            pass SORT_TOP when @reg.phase == 0 {
                sort_chunk();
                @reg.top = pkt[pkt.len - 1];
                @reg.phase = 255;
                commit_star(2, @reg.top);
            }
        "#;
        let (img, _) = compile_source(src).unwrap();
        let mut stripe = [0u8; 2048];
        pack_workspace_stripe(
            &mut stripe,
            0,
            1,
            &img.init_regs,
            &img.code,
            &[9, -4, 42, 7],
            None,
            7,
        );

        let step = execute_workspace_stripe(&mut stripe, None).unwrap();
        assert_eq!(step.outcome.committed_star, Some((2, 42)));
        assert_eq!(stripe[10], 2);
        assert_eq!(i64::from_be_bytes(stripe[11..19].try_into().unwrap()), 42);
        let tag = WorkspaceTag::read(&stripe).unwrap();
        assert_eq!((tag.sweep, tag.prog), (1, 7));
    }

    #[test]
    fn workspace_tag_step_arithmetic() {
        let t = |chunk_idx, sweep| WorkspaceTag {
            chunk_idx,
            total_chunks: 3,
            sweep,
            prog: 1,
        };
        assert_eq!(t(0, 0).due_step(), 0);
        assert_eq!(t(0, 0).header_feeds(), None);
        assert_eq!(t(2, 0).due_step(), 2);
        // Chunk 2 ran once (step 2): its header feeds step 3 = chunk 0 on sweep 1.
        assert_eq!(t(2, 1).header_feeds(), Some(3));
        assert_eq!(t(0, 1).due_step(), 3);
        // Chunk 0 ran once (step 0): its header feeds step 1, not chunk 0's own next pass.
        assert_eq!(t(0, 1).header_feeds(), Some(1));
    }

    #[test]
    fn executes_bitwise_operations() {
        let src = r#"
            @reg reg phase: u8 = 0
            @reg reg acc: i64 = 0
            @ocean ring nums: [i64; 4]

            pass BITS when @reg.phase == 0 {
                let x = ((pkt[0] << 4) | pkt[1]) ^ 15;
                @reg.acc = (x & 255) >> 1;
                @reg.phase = 255;
                commit_star(3, @reg.acc);
            }
        "#;
        let (img, _) = compile_source(src).unwrap();
        let mut regs = img.init_regs;
        // ((3 << 4) | 5) ^ 15 = (48 | 5) ^ 15 = 53 ^ 15 = 58; (58 & 255) >> 1 = 29
        let outcome = execute_chunk(&img.code, &mut regs, &mut [3, 5], 0, 1);
        assert_eq!(outcome.committed_star, Some((3, 29)));
    }

    #[test]
    fn short_circuit_logical_ops_and_control_flow() {
        let src = r#"
            @reg reg phase: u8 = 0
            @reg reg acc: i64 = 0
            @ocean ring nums: [i64; 16]

            pass RUN when @reg.phase == 0 {
                // Verify short-circuit && and || in both condition and value contexts
                let i = 0;
                let sum = 0;
                while i < pkt.len {
                    if pkt[i] == 0 {
                        i += 1;
                        continue;
                    } else if pkt[i] < 0 {
                        break;
                    }
                    // Safe guarded lookup using short-circuit &&
                    let next_big = (i + 1 < pkt.len) && (pkt[i + 1] > 10);
                    let either = (pkt[i] == 5) || (pkt[i] == 99);
                    if next_big || either {
                        sum += pkt[i];
                    }
                    i += 1;
                }
                @reg.acc += sum;
                if pkt.is_last {
                    @reg.phase = 1;
                    commit_star(4, @reg.acc * pkt.total_chunks);
                }
            }
        "#;
        let (img, _) = compile_source(src).unwrap();
        let mut regs = img.init_regs;
        // Chunk 0: [5, 0, 7, 20, -1, 100]
        // i=0: val=5 (either=true -> +5)
        // i=1: val=0 (continue)
        // i=2: val=7, next=20>10 (next_big=true -> +7)
        // i=3: val=20, next=-1 (false)
        // i=4: val=-1 (break; 100 skipped!)
        // Chunk 0 sum = 12
        let mut c0 = [5i64, 0, 7, 20, -1, 100];
        let o0 = execute_chunk(&img.code, &mut regs, &mut c0, 0, 3);
        assert_eq!(o0.committed_star, None);

        // Chunk 1: [99] -> +99
        let mut c1 = [99i64];
        execute_chunk(&img.code, &mut regs, &mut c1, 1, 3);

        // Chunk 2 (last): [3, 15] -> i=0: val=3, next=15>10 -> +3; total = 114, * 3 chunks = 342
        let mut c2 = [3i64, 15];
        let o2 = execute_chunk(&img.code, &mut regs, &mut c2, 2, 3);
        assert_eq!(o2.committed_star, Some((4, 342)));

        // Explicitly verify RHS is NOT executed when LHS short-circuits (via step count):
        let sc_src = r#"
            @reg reg out: u8 = 0
            @ocean ring d: [i64; 4]
            pass SC when true {
                if pkt[0] != 0 && (pkt[1] + pkt[2] + pkt[3] + pkt[1] + pkt[2] + pkt[3]) > 0 {
                    @reg.out = 1;
                }
            }
        "#;
        let (sc_img, _) = compile_source(sc_src).unwrap();
        let mut r_skip = sc_img.init_regs;
        let o_skip = execute_chunk(&sc_img.code, &mut r_skip, &mut [0, 1, 2, 3], 0, 1);
        let mut r_eval = sc_img.init_regs;
        let o_eval = execute_chunk(&sc_img.code, &mut r_eval, &mut [1, 1, 2, 3], 0, 1);
        assert_eq!(r_skip[0], 0);
        assert_eq!(r_eval[0], 1);
        assert!(
            o_skip.steps + 10 < o_eval.steps,
            "short-circuit && should skip RHS ({} vs {} steps)",
            o_skip.steps,
            o_eval.steps
        );
    }

    #[test]
    fn unsigned_right_shift_and_hex_binary_literals() {
        let src = r#"
            @reg reg out: i64 = 0
            @ocean ring nums: [i64; 4]

            pass SHIFT when true {
                let hi = 0x8000_0000_0000_0000;
                let logical = hi >>> 60;      // 8 (unsigned shift)
                let arith = hi >> 60;         // -8 (sign-extending shift)
                let dyn_hi = pkt[0];
                let dyn_l = dyn_hi >>> 63;    // 1
                let dyn_a = dyn_hi >> 63;     // -1
                let mask = 0b1010_0101;       // 165
                @reg.out = (logical - arith) * 1000 + (dyn_l - dyn_a) * 100 + mask;
                commit_star(5, @reg.out);
            }
        "#;
        let (img, _) = compile_source(src).unwrap();
        let mut regs = img.init_regs;
        let mut chunk = [i64::MIN];
        let o = execute_chunk(&img.code, &mut regs, &mut chunk, 0, 1);
        // (8 - (-8))*1000 + (1 - (-1))*100 + 165 = 16000 + 200 + 165 = 16365
        assert_eq!(o.committed_star, Some((5, 16365)));
    }

    #[test]
    fn round_trips_all_typed_ocean_encodings() {
        let cases: &[(&str, ElemEncoding, &[i64], i64, i64)] = &[
            (
                "u8",
                ElemEncoding::U8,
                &[0, 65, 255, 300],
                0 + 65 + 255 + 44,
                44,
            ),
            ("u16", ElemEncoding::U16, &[0, 1000, 65535], 66535, 65535),
            (
                "i32",
                ElemEncoding::I32,
                &[-123_456, 200_000, -1],
                76_543,
                -1,
            ),
            (
                "u32",
                ElemEncoding::U32,
                &[0, 0xFFFF_FFFF],
                0xFFFF_FFFF,
                0xFFFF_FFFF,
            ),
            (
                "i64",
                ElemEncoding::I64,
                &[1_000_000_000_000, -500_000_000_000],
                500_000_000_000,
                -500_000_000_000,
            ),
        ];

        for &(ty_name, enc, input, expected_sum, expected_last_written) in cases {
            let src = format!(
                r#"
                @reg reg sum: i64 = 0
                @ocean ring data: [{ty_name}; 16]

                pass SUM when true {{
                    let i = 0;
                    while i < pkt.len {{
                        @reg.sum += pkt[i];
                        pkt[i] = pkt[i];
                        i += 1;
                    }}
                    commit_star(6, @reg.sum);
                }}
                "#
            );
            let (img, rep) = compile_source(&src).unwrap();
            assert_eq!(ElemEncoding::from_scalar(rep.primary_elem_type()), enc);

            let mut stripe = [0u8; 2048];
            let used = pack_workspace_stripe_typed(
                &mut stripe,
                0,
                1,
                &img.init_regs,
                &img.code,
                input,
                None,
                99,
                enc,
            );
            assert_eq!(
                used,
                WORKSPACE_HDR_LEN + img.code.len() + input.len() * enc.byte_size()
            );

            let step = execute_workspace_stripe(&mut stripe, None).unwrap();
            assert_eq!(
                step.outcome.committed_star,
                Some((6, expected_sum)),
                "encoding {ty_name} sum mismatch"
            );
            // Verify star commit preserved ElemEncoding bits in flags[8..10]!
            let flags = u16::from_be_bytes([stripe[8], stripe[9]]);
            assert_eq!(flags & 3, 3);
            assert_eq!(ElemEncoding::from_flags(flags), Some(enc));

            // Verify written-back last element matches wire width
            let data_start = WORKSPACE_HDR_LEN + img.code.len();
            let got_last = enc.read_at(&stripe[data_start..], input.len() - 1);
            assert_eq!(
                got_last, expected_last_written,
                "encoding {ty_name} writeback mismatch"
            );
        }
    }

    #[test]
    fn reg_arrays_support_indexing_and_safely_ignore_oob() {
        let src = r#"
            @reg reg guard_lo: u8 = 77
            @reg reg buckets: [u16; 4] = 5
            @reg reg guard_hi: u8 = 88
            @ocean ring data: [i64; 8]

            pass HIST when true {
                let i = 0;
                while i < pkt.len {
                    let b = pkt[i];
                    // Intentionally includes negative and >= 4 out-of-bounds indices!
                    @reg.buckets[b] += 10;
                    i += 1;
                }
                // Constant index + dynamic OOB read (must return 0)
                let oob_neg = @reg.buckets[-1];
                let oob_hi = @reg.buckets[4];
                let total = @reg.buckets[0] + @reg.buckets[1] + @reg.buckets[2] + @reg.buckets[3]
                    + oob_neg + oob_hi + @reg.guard_lo * 1000 + @reg.guard_hi * 1000000;
                commit_star(7, total);
            }
        "#;
        let (img, rep) = compile_source(src).unwrap();
        assert_eq!(rep.reg_bytes, 10);
        let mut regs = img.init_regs;
        // Initial buckets = [5, 5, 5, 5] (sum 20)
        // Valid writes: idx 0 (+10), idx 2 (+10), idx 2 (+10) -> [15, 5, 25, 5] (sum 50)
        // OOB writes (-1, 4, 99) must NOT corrupt guard_lo (77) or guard_hi (88)!
        let mut elems = [-1, 0, 2, 4, 2, 99];
        let o = execute_chunk(&img.code, &mut regs, &mut elems, 0, 1);
        assert_eq!(o.committed_star, Some((7, 88_077_050)));
        assert_eq!(regs[0], 77);
        assert_eq!(regs[9], 88);
    }
}
