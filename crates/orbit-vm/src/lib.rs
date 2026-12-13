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
pub const LOCAL_POOL: usize = 256;
pub const MAX_CALL_DEPTH: usize = 16;
pub const SCRATCH_LEN: usize = 1024;
pub const MAX_STEPS: usize = 500_000;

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
///  8..10   flags            (u16 BE: bit0 = active, bit1 = star_pending, bits2..4 = ElemEncoding, high byte = map laps)
///  10      pending_star_day (u8)
///  11..19  pending_star_val (i64 BE)
///  19..35  @reg registers   (16 bytes inline: this chunk's output from its last pass)
///  35..39  sweep            (u32 BE: how many times this chunk has executed)
///  39..43  prog             (u32 BE: random id of this injected program instance)
///  43..    compiled .orbc bytecode (code_len bytes)
///  ..end   elem_count x packed payload elements (1/2/4/8 bytes each per ElemEncoding)
/// ```
///
/// `sweep` makes the register chain exactly-once across SIGKILLs: an ordered step
/// `t = sweep * total_chunks + chunk_idx` may only run with the registers produced by step `t - 1`
/// (see [`WorkspaceTag`]). The ALU never guesses an input from a stale header.
pub const WORKSPACE_HDR_LEN: usize = 43;

/// Position of one workspace chunk in the program's register chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkspaceTag {
    pub chunk_idx: u16,
    pub total_chunks: u16,
    pub sweep: u32,
    pub map_laps: u8,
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
            map_laps: stripe_buf[8],
            prog: u32::from_be_bytes(stripe_buf[39..43].try_into().unwrap()),
        })
    }

    /// Each mapper owns its packet and inline registers. Only the last
    /// stripe on the final map sweep feeds the ordered reduction chain.
    pub fn mapping(self) -> bool {
        self.sweep < u32::from(self.map_laps)
    }

    pub fn feeds_chain(self) -> bool {
        self.due_step() + 1 >= self.map_laps as u64 * self.total_chunks as u64
    }

    /// Global step index of this chunk's next execution.
    pub fn due_step(&self) -> u64 {
        self.sweep as u64 * self.total_chunks.max(1) as u64 + self.chunk_idx as u64
    }

    /// The step that the registers in this chunk's header feed (`None` if it never ran: the header
    /// then still holds the program's initial registers).
    pub fn header_feeds(&self) -> Option<u64> {
        let previous = Self {
            sweep: self.sweep.checked_sub(1)?,
            ..*self
        };
        previous.feeds_chain().then(|| previous.due_step() + 1)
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
    let mut locals = [0i64; LOCAL_POOL];
    let mut fp: usize = 0;
    let mut call_stack = [(0usize, 0usize); MAX_CALL_DEPTH];
    let mut csp: usize = 0;
    // Strictly ephemeral pass-local scratch (zeroed on entry, dropped on return; 0 B persistent RAM).
    let mut scratch = [0i64; SCRATCH_LEN];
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
    macro_rules! lidx {
        ($slot:expr) => {
            (fp + ($slot as usize)).min(LOCAL_POOL - 1)
        };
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
                let slot = lidx!(code[pc]);
                pc += 1;
                push!(locals[slot]);
            }
            x if x == Op::StoreLocal as u8 => {
                if pc >= code.len() {
                    break;
                }
                let slot = lidx!(code[pc]);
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
                let slot = lidx!(code[pc]);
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
            x if x == Op::BitGet as u8 => {
                let w = pop!().clamp(1, 32) as u32;
                let bit = pop!();
                let mut out = 0u64;
                if bit >= 0 {
                    let by = (bit as usize) >> 3;
                    let sh = (bit as u32) & 7;
                    let bytes_needed = ((sh + w + 7) >> 3) as usize;
                    for k in 0..bytes_needed {
                        if by + k < elems.len() {
                            out |= ((elems[by + k] as u8) as u64) << (k * 8);
                        }
                    }
                    let mask = if w == 32 {
                        0xFFFF_FFFF
                    } else {
                        (1u64 << w) - 1
                    };
                    out = (out >> sh) & mask;
                }
                push!(out as i64);
            }
            x if x == Op::BitSet as u8 => {
                let val = pop!() as u64;
                let w = pop!().clamp(1, 32) as u32;
                let bit = pop!();
                if bit >= 0 {
                    let by = (bit as usize) >> 3;
                    let sh = (bit as u32) & 7;
                    let mask = if w == 32 {
                        0xFFFF_FFFF
                    } else {
                        (1u64 << w) - 1
                    };
                    let bytes_needed = ((sh + w + 7) >> 3) as usize;
                    let mut cur = 0u64;
                    for k in 0..bytes_needed {
                        if by + k < elems.len() {
                            cur |= ((elems[by + k] as u8) as u64) << (k * 8);
                        }
                    }
                    cur = (cur & !(mask << sh)) | ((val & mask) << sh);
                    for k in 0..bytes_needed {
                        if by + k < elems.len() {
                            elems[by + k] = enc.normalize(((cur >> (k * 8)) & 0xFF) as i64);
                        }
                    }
                }
            }
            x if x == Op::RegLoad as u8 => {
                let len = pop!().clamp(0, 16) as usize;
                let pkt_off = pop!();
                let reg_off = pop!();
                if pkt_off >= 0 && reg_off >= 0 {
                    let (po, ro) = (pkt_off as usize, reg_off as usize);
                    for k in 0..len {
                        if ro + k < 16 && po + k < elems.len() {
                            regs[ro + k] = elems[po + k] as u8;
                        }
                    }
                }
            }
            x if x == Op::RegStore as u8 => {
                let len = pop!().clamp(0, 16) as usize;
                let pkt_off = pop!();
                let reg_off = pop!();
                if pkt_off >= 0 && reg_off >= 0 {
                    let (po, ro) = (pkt_off as usize, reg_off as usize);
                    for k in 0..len {
                        if ro + k < 16 && po + k < elems.len() {
                            elems[po + k] = enc.normalize(regs[ro + k] as i64);
                        }
                    }
                }
            }
            x if x == Op::SortRange as u8 => {
                let len = pop!();
                let start = pop!();
                if let Some((s, e)) = clamp_range(start, len, elems.len()) {
                    shell_sort_in_place(&mut elems[s..e]);
                }
            }
            x if x == Op::BSearch as u8 => {
                let target = pop!();
                let len = pop!();
                let start = pop!();
                let res = clamp_range(start, len, elems.len())
                    .and_then(|(s, e)| {
                        elems[s..e]
                            .binary_search(&target)
                            .ok()
                            .map(|i| (s + i) as i64)
                    })
                    .unwrap_or(-1);
                push!(res);
            }
            x if x == Op::Find as u8 => {
                let val = pop!();
                let len = pop!();
                let start = pop!();
                let res = clamp_range(start, len, elems.len())
                    .and_then(|(s, e)| {
                        elems[s..e]
                            .iter()
                            .position(|&v| v == val)
                            .map(|i| (s + i) as i64)
                    })
                    .unwrap_or(-1);
                push!(res);
            }
            x if x == Op::Count as u8 => {
                let val = pop!();
                let len = pop!();
                let start = pop!();
                let res = clamp_range(start, len, elems.len())
                    .map(|(s, e)| elems[s..e].iter().filter(|&&v| v == val).count() as i64)
                    .unwrap_or(0);
                push!(res);
            }
            x if x == Op::Sum as u8 => {
                let len = pop!();
                let start = pop!();
                let res = clamp_range(start, len, elems.len())
                    .map(|(s, e)| elems[s..e].iter().fold(0i64, |acc, &v| acc.wrapping_add(v)))
                    .unwrap_or(0);
                push!(res);
            }
            x if x == Op::Fill as u8 => {
                let val = enc.normalize(pop!());
                let len = pop!();
                let start = pop!();
                if let Some((s, e)) = clamp_range(start, len, elems.len()) {
                    elems[s..e].fill(val);
                }
            }
            x if x == Op::Copy as u8 => {
                let len = pop!();
                let src = pop!();
                let dst = pop!();
                if len > 0 && src >= 0 && dst >= 0 {
                    let (s, d, n) = (src as usize, dst as usize, len as usize);
                    if s < elems.len() && d < elems.len() {
                        let avail = n.min(elems.len() - s).min(elems.len() - d);
                        elems.copy_within(s..s + avail, d);
                    }
                }
            }
            x if x == Op::Hash as u8 => {
                let len = pop!();
                let start = pop!();
                let mut h = 0xcbf2_9ce4_8422_2325u64;
                if let Some((s, e)) = clamp_range(start, len, elems.len()) {
                    for &v in &elems[s..e] {
                        for b in v.to_be_bytes() {
                            h ^= b as u64;
                            h = h.wrapping_mul(0x0000_0100_0000_01B3);
                        }
                    }
                }
                push!(h as i64);
            }
            x if x == Op::ParseInt as u8 => {
                let start = pop!();
                push!(parse_int_at(elems, start).0);
            }
            x if x == Op::IntEnd as u8 => {
                let start = pop!();
                push!(parse_int_at(elems, start).1);
            }
            x if x == Op::PopCnt as u8 => {
                let a = pop!();
                push!((a as u64).count_ones() as i64);
            }
            x if x == Op::Ctz as u8 => {
                let a = pop!();
                push!((a as u64).trailing_zeros() as i64);
            }
            x if x == Op::Clz as u8 => {
                let a = pop!();
                push!((a as u64).leading_zeros() as i64);
            }
            x if x == Op::Gcd as u8 => {
                let (b, a) = (pop!(), pop!());
                push!(gcd_u64(a.unsigned_abs(), b.unsigned_abs()) as i64);
            }
            x if x == Op::ModPow as u8 => {
                let (m, e, b) = (pop!(), pop!(), pop!());
                push!(mod_pow(b, e, m));
            }
            x if x == Op::Clamp as u8 => {
                let (hi, lo, x_val) = (pop!(), pop!(), pop!());
                push!(if lo <= hi { x_val.clamp(lo, hi) } else { x_val });
            }
            x if x == Op::ScratchGet as u8 => {
                let idx = pop!();
                let val = if idx >= 0 && (idx as usize) < SCRATCH_LEN {
                    scratch[idx as usize]
                } else {
                    0
                };
                push!(val);
            }
            x if x == Op::ScratchSet as u8 => {
                let val = pop!();
                let idx = pop!();
                if idx >= 0 && (idx as usize) < SCRATCH_LEN {
                    scratch[idx as usize] = val;
                }
            }
            x if x == Op::ScratchFill as u8 => {
                let val = pop!();
                let len = pop!();
                let start = pop!();
                if let Some((s, e)) = clamp_range(start, len, SCRATCH_LEN) {
                    scratch[s..e].fill(val);
                }
            }
            x if x == Op::ScratchSort as u8 => {
                let len = pop!();
                let start = pop!();
                if let Some((s, e)) = clamp_range(start, len, SCRATCH_LEN) {
                    shell_sort_in_place(&mut scratch[s..e]);
                }
            }
            x if x == Op::ScratchBSearch as u8 => {
                let target = pop!();
                let len = pop!();
                let start = pop!();
                let res = clamp_range(start, len, SCRATCH_LEN)
                    .and_then(|(s, e)| {
                        scratch[s..e]
                            .binary_search(&target)
                            .ok()
                            .map(|i| (s + i) as i64)
                    })
                    .unwrap_or(-1);
                push!(res);
            }
            x if x == Op::Call as u8 => {
                if pc + 4 > code.len() {
                    break;
                }
                let target = u16::from_be_bytes([code[pc], code[pc + 1]]) as usize;
                let argc = code[pc + 2] as usize;
                let caller_slots = code[pc + 3] as usize;
                pc += 4;
                if csp >= MAX_CALL_DEPTH {
                    break;
                }
                let new_fp = fp + caller_slots;
                if new_fp + argc >= LOCAL_POOL {
                    break;
                }
                call_stack[csp] = (pc, fp);
                csp += 1;
                for a in (0..argc).rev() {
                    locals[new_fp + a] = pop!();
                }
                fp = new_fp;
                pc = target;
            }
            x if x == Op::Ret as u8 => {
                let rv = pop!();
                if csp == 0 {
                    break;
                }
                csp -= 1;
                let (ret_pc, old_fp) = call_stack[csp];
                fp = old_fp;
                pc = ret_pc;
                push!(rv);
            }
            x if x == Op::DecLocal as u8 => {
                if pc >= code.len() {
                    break;
                }
                let slot = lidx!(code[pc]);
                pc += 1;
                locals[slot] = locals[slot].wrapping_sub(1);
            }
            x if x == Op::AddLocalImm as u8 => {
                if pc + 2 > code.len() {
                    break;
                }
                let slot = lidx!(code[pc]);
                let imm = (code[pc + 1] as i8) as i64;
                pc += 2;
                locals[slot] = locals[slot].wrapping_add(imm);
            }
            x if (Op::LoadLocal0 as u8..=Op::LoadLocal7 as u8).contains(&x) => {
                let slot = lidx!(x - Op::LoadLocal0 as u8);
                push!(locals[slot]);
            }
            x if (Op::StoreLocal0 as u8..=Op::StoreLocal7 as u8).contains(&x) => {
                let slot = lidx!(x - Op::StoreLocal0 as u8);
                locals[slot] = pop!();
            }
            x if x == Op::LoadPktLocal as u8 => {
                if pc >= code.len() {
                    break;
                }
                let slot = lidx!(code[pc]);
                pc += 1;
                let idx = locals[slot];
                let val = if idx >= 0 && (idx as usize) < elems.len() {
                    elems[idx as usize]
                } else {
                    0
                };
                push!(val);
            }
            x if x == Op::JmpIfGe as u8 => {
                if pc + 2 > code.len() {
                    break;
                }
                let target = u16::from_be_bytes([code[pc], code[pc + 1]]) as usize;
                pc += 2;
                let (b, a) = (pop!(), pop!());
                if a >= b {
                    pc = target;
                }
            }
            x if x == Op::JmpIfGt as u8 => {
                if pc + 2 > code.len() {
                    break;
                }
                let target = u16::from_be_bytes([code[pc], code[pc + 1]]) as usize;
                pc += 2;
                let (b, a) = (pop!(), pop!());
                if a > b {
                    pc = target;
                }
            }
            x if x == Op::JmpIfLe as u8 => {
                if pc + 2 > code.len() {
                    break;
                }
                let target = u16::from_be_bytes([code[pc], code[pc + 1]]) as usize;
                pc += 2;
                let (b, a) = (pop!(), pop!());
                if a <= b {
                    pc = target;
                }
            }
            x if x == Op::JmpIfLt as u8 => {
                if pc + 2 > code.len() {
                    break;
                }
                let target = u16::from_be_bytes([code[pc], code[pc + 1]]) as usize;
                pc += 2;
                let (b, a) = (pop!(), pop!());
                if a < b {
                    pc = target;
                }
            }
            x if x == Op::JmpIfNe as u8 => {
                if pc + 2 > code.len() {
                    break;
                }
                let target = u16::from_be_bytes([code[pc], code[pc + 1]]) as usize;
                pc += 2;
                let (b, a) = (pop!(), pop!());
                if a != b {
                    pc = target;
                }
            }
            x if x == Op::JmpIfEq as u8 => {
                if pc + 2 > code.len() {
                    break;
                }
                let target = u16::from_be_bytes([code[pc], code[pc + 1]]) as usize;
                pc += 2;
                let (b, a) = (pop!(), pop!());
                if a == b {
                    pc = target;
                }
            }
            x if x == Op::JmpIfTrue as u8 => {
                if pc + 2 > code.len() {
                    break;
                }
                let target = u16::from_be_bytes([code[pc], code[pc + 1]]) as usize;
                pc += 2;
                if pop!() != 0 {
                    pc = target;
                }
            }
            x if x == Op::ScratchBitGet as u8 => {
                let bit = pop!();
                let val = if bit >= 0 && (bit as usize) < SCRATCH_LEN * 64 {
                    let b = bit as usize;
                    ((scratch[b >> 6] as u64) >> (b & 63)) & 1
                } else {
                    0
                };
                push!(val as i64);
            }
            x if x == Op::ScratchBitSet as u8 => {
                let val = pop!();
                let bit = pop!();
                if bit >= 0 && (bit as usize) < SCRATCH_LEN * 64 {
                    let b = bit as usize;
                    let mask = 1u64 << (b & 63);
                    let w = scratch[b >> 6] as u64;
                    scratch[b >> 6] = (if val != 0 { w | mask } else { w & !mask }) as i64;
                }
            }
            x if x == Op::Pop as u8 => {
                let _ = pop!();
            }
            x if x == Op::ScratchBfs as u8 => {
                let (goal, start, h, w) = (pop!(), pop!(), pop!(), pop!());
                push!(scratch_bfs(&scratch, w, h, start, goal));
            }
            x if x == Op::ScratchFlood as u8 => {
                let (start, h, w) = (pop!(), pop!(), pop!());
                push!(scratch_flood(&mut scratch, w, h, start));
            }
            x if x == Op::ScratchNbr4 as u8 => {
                let (c, r, h, w) = (pop!(), pop!(), pop!(), pop!());
                push!(scratch_nbr4(&scratch, w, h, r, c));
            }
            x if x == Op::ScratchNbr8 as u8 => {
                let (c, r, h, w) = (pop!(), pop!(), pop!(), pop!());
                push!(scratch_nbr8(&scratch, w, h, r, c));
            }
            x if x == Op::ScratchLifeStep as u8 => {
                let (survive, birth, h, w) = (pop!(), pop!(), pop!(), pop!());
                push!(scratch_life_step(
                    &mut scratch,
                    w,
                    h,
                    birth as u32,
                    survive as u32
                ));
            }
            x if x == Op::HeapPush as u8 => {
                let (val, len, base) = (pop!(), pop!(), pop!());
                push!(scratch_heap_push(&mut scratch, base, len, val));
            }
            x if x == Op::HeapPop as u8 => {
                let (len, base) = (pop!(), pop!());
                push!(scratch_heap_pop(&mut scratch, base, len));
            }
            x if x == Op::DsuInit as u8 => {
                let (n, base) = (pop!(), pop!());
                if let Some((s, e)) = clamp_range(base, n, SCRATCH_LEN) {
                    scratch[s..e].fill(-1);
                }
            }
            x if x == Op::DsuFind as u8 => {
                let (x_node, base) = (pop!(), pop!());
                push!(scratch_dsu_find(&mut scratch, base, x_node));
            }
            x if x == Op::DsuUnion as u8 => {
                let (b, a, base) = (pop!(), pop!(), pop!());
                push!(scratch_dsu_union(&mut scratch, base, a, b));
            }
            x if x == Op::ParseAllInts as u8 => {
                let (len, start, dst) = (pop!(), pop!(), pop!());
                push!(parse_all_ints(elems, &mut scratch, dst, start, len));
            }
            x if x == Op::FindSeq as u8 => {
                let (s_len, s_off, len, start) = (pop!(), pop!(), pop!(), pop!());
                push!(find_seq(elems, &scratch, start, len, s_off, s_len));
            }
            x if x == Op::PackBits as u8 => {
                let match_val = pop!();
                push!(pack_ascii_bits_to_scratch(elems, &mut scratch, match_val));
            }
            x if x == Op::ISqrt as u8 => {
                let v = pop!();
                push!(if v <= 0 {
                    0
                } else {
                    isqrt_u64(v as u64) as i64
                });
            }
            x if x == Op::Lcm as u8 => {
                let (b, a) = (pop!(), pop!());
                let (ua, ub) = (a.unsigned_abs(), b.unsigned_abs());
                let res = if ua == 0 || ub == 0 {
                    0
                } else {
                    (ua / gcd_u64(ua, ub)).wrapping_mul(ub)
                };
                push!(res as i64);
            }
            x if x == Op::ModInv as u8 => {
                let (m, a) = (pop!(), pop!());
                push!(mod_inv(a, m));
            }
            x if x == Op::MulMod as u8 => {
                let (m, b, a) = (pop!(), pop!(), pop!());
                let res = if m <= 0 {
                    0
                } else {
                    let um = m as u128;
                    let ua = (a as i128).rem_euclid(m as i128) as u128;
                    let ub = (b as i128).rem_euclid(m as i128) as u128;
                    ((ua * ub) % um) as i64
                };
                push!(res);
            }
            x if x == Op::BitRev as u8 => {
                let (bits, v) = (pop!(), pop!());
                let n = bits.clamp(0, 64) as u32;
                let res = if n == 0 {
                    0
                } else if n == 64 {
                    (v as u64).reverse_bits() as i64
                } else {
                    ((v as u64).reverse_bits() >> (64 - n)) as i64
                };
                push!(res);
            }
            x if x == Op::MinRange as u8 => {
                let (len, start) = (pop!(), pop!());
                let res = clamp_range(start, len, elems.len())
                    .and_then(|(s, e)| elems[s..e].iter().copied().min())
                    .unwrap_or(0);
                push!(res);
            }
            x if x == Op::MaxRange as u8 => {
                let (len, start) = (pop!(), pop!());
                let res = clamp_range(start, len, elems.len())
                    .and_then(|(s, e)| elems[s..e].iter().copied().max())
                    .unwrap_or(0);
                push!(res);
            }
            x if (Op::LoadLocal8 as u8..=Op::LoadLocal15 as u8).contains(&x) => {
                let slot = lidx!(8 + (x - Op::LoadLocal8 as u8));
                push!(locals[slot]);
            }
            x if (Op::StoreLocal8 as u8..=Op::StoreLocal15 as u8).contains(&x) => {
                let slot = lidx!(8 + (x - Op::StoreLocal8 as u8));
                locals[slot] = pop!();
            }
            x if x == Op::LoadRegFast as u8 => {
                if pc >= code.len() {
                    break;
                }
                let meta = code[pc];
                pc += 1;
                let off = (meta & 0x0F) as usize;
                let sz = 1usize << ((meta >> 4) & 0x03);
                let signed = (meta & 0x40) != 0;
                push!(read_reg(regs, off, sz, signed));
            }
            x if x == Op::StoreRegFast as u8 => {
                if pc >= code.len() {
                    break;
                }
                let meta = code[pc];
                pc += 1;
                let off = (meta & 0x0F) as usize;
                let sz = 1usize << ((meta >> 4) & 0x03);
                let val = pop!();
                write_reg(regs, off, sz, val);
            }
            x if x == Op::PushU16 as u8 => {
                if pc + 2 > code.len() {
                    break;
                }
                let val = u16::from_be_bytes([code[pc], code[pc + 1]]) as i64;
                pc += 2;
                push!(val);
            }
            x if (Op::Push2 as u8..=Op::Push8 as u8).contains(&x) => {
                push!((2 + (x - Op::Push2 as u8)) as i64);
            }
            x if x == Op::JmpBack as u8 => {
                if pc >= code.len() {
                    break;
                }
                let back = code[pc] as usize;
                pc = (pc + 1).saturating_sub(back);
            }
            x if x == Op::LoadScratchLocal as u8 => {
                if pc >= code.len() {
                    break;
                }
                let slot = lidx!(code[pc]);
                pc += 1;
                let idx = locals[slot];
                let val = if idx >= 0 && (idx as usize) < SCRATCH_LEN {
                    scratch[idx as usize]
                } else {
                    0
                };
                push!(val);
            }
            x if x == Op::ScratchBitCount as u8 => {
                let (len, start) = (pop!(), pop!());
                push!(scratch_bit_count(&scratch, start, len));
            }
            x if x == Op::Halt as u8 => break,
            _ => break,
        }
    }

    // Explicitly wipe ephemeral scratch before returning (0 B persistent RAM invariant).
    scratch.fill(0);

    ExecOutcome {
        steps,
        committed_star,
    }
}

fn clamp_range(start: i64, len: i64, cap: usize) -> Option<(usize, usize)> {
    if start < 0 || len <= 0 {
        return None;
    }
    let s = start as usize;
    if s >= cap {
        return None;
    }
    let e = s.saturating_add(len as usize).min(cap);
    (e > s).then_some((s, e))
}

fn parse_int_at(elems: &[i64], start: i64) -> (i64, i64) {
    if start < 0 || (start as usize) >= elems.len() {
        return (0, start.max(0));
    }
    let mut i = start as usize;
    let neg = if elems[i] == b'-' as i64
        && i + 1 < elems.len()
        && (b'0' as i64..=b'9' as i64).contains(&elems[i + 1])
    {
        i += 1;
        true
    } else {
        false
    };
    let mut val = 0i64;
    while i < elems.len() {
        let ch = elems[i];
        if (b'0' as i64..=b'9' as i64).contains(&ch) {
            val = val.wrapping_mul(10).wrapping_add(ch - b'0' as i64);
            i += 1;
        } else {
            break;
        }
    }
    (if neg { val.wrapping_neg() } else { val }, i as i64)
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

fn isqrt_u64(n: u64) -> u64 {
    if n < 2 {
        return n;
    }
    let mut x = 1u64 << ((64 - n.leading_zeros()).div_ceil(2));
    loop {
        let nx = (x + n / x) >> 1;
        if nx >= x {
            return x;
        }
        x = nx;
    }
}

fn mod_inv(a: i64, m: i64) -> i64 {
    if m <= 1 {
        return -1;
    }
    let (mut t, mut new_t) = (0i128, 1i128);
    let (mut r, mut new_r) = (m as i128, (a as i128).rem_euclid(m as i128));
    while new_r != 0 {
        let q = r / new_r;
        let next_t = t - q * new_t;
        t = new_t;
        new_t = next_t;
        let next_r = r - q * new_r;
        r = new_r;
        new_r = next_r;
    }
    if r != 1 {
        return -1;
    }
    t.rem_euclid(m as i128) as i64
}

#[inline]
fn sbit_read(scratch: &[i64; SCRATCH_LEN], bit: usize) -> bool {
    (((scratch[bit >> 6] as u64) >> (bit & 63)) & 1) != 0
}

#[inline]
fn sbit_write(scratch: &mut [i64; SCRATCH_LEN], bit: usize, val: bool) {
    let mask = 1u64 << (bit & 63);
    let w = scratch[bit >> 6] as u64;
    scratch[bit >> 6] = (if val { w | mask } else { w & !mask }) as i64;
}

fn scratch_bit_count(scratch: &[i64; SCRATCH_LEN], start: i64, len: i64) -> i64 {
    let cap = SCRATCH_LEN * 64;
    let Some((s, e)) = clamp_range(start, len, cap) else {
        return 0;
    };
    let w0 = s >> 6;
    let w1 = (e - 1) >> 6;
    if w0 == w1 {
        let shift = s & 63;
        let bits = e - s;
        let mask = if bits == 64 {
            u64::MAX
        } else {
            ((1u64 << bits) - 1) << shift
        };
        return ((scratch[w0] as u64) & mask).count_ones() as i64;
    }
    let mut total = ((scratch[w0] as u64) >> (s & 63)).count_ones() as i64;
    for w in &scratch[(w0 + 1)..w1] {
        total += (*w as u64).count_ones() as i64;
    }
    let tail_bits = e & 63;
    let tail_mask = if tail_bits == 0 {
        u64::MAX
    } else {
        (1u64 << tail_bits) - 1
    };
    total += ((scratch[w1] as u64) & tail_mask).count_ones() as i64;
    total
}

fn scratch_nbr4(scratch: &[i64; SCRATCH_LEN], w: i64, h: i64, r: i64, c: i64) -> i64 {
    if w <= 0 || h <= 0 || r < 0 || c < 0 || r >= h || c >= w {
        return 0;
    }
    let (wu, hu, ru, cu) = (w as usize, h as usize, r as usize, c as usize);
    if wu.saturating_mul(hu) > SCRATCH_LEN * 64 {
        return 0;
    }
    let mut cnt = 0i64;
    if ru > 0 && sbit_read(scratch, (ru - 1) * wu + cu) {
        cnt += 1;
    }
    if ru + 1 < hu && sbit_read(scratch, (ru + 1) * wu + cu) {
        cnt += 1;
    }
    if cu > 0 && sbit_read(scratch, ru * wu + cu - 1) {
        cnt += 1;
    }
    if cu + 1 < wu && sbit_read(scratch, ru * wu + cu + 1) {
        cnt += 1;
    }
    cnt
}

fn scratch_nbr8(scratch: &[i64; SCRATCH_LEN], w: i64, h: i64, r: i64, c: i64) -> i64 {
    if w <= 0 || h <= 0 || r < 0 || c < 0 || r >= h || c >= w {
        return 0;
    }
    let (wu, hu, ru, cu) = (w as usize, h as usize, r as usize, c as usize);
    if wu.saturating_mul(hu) > SCRATCH_LEN * 64 {
        return 0;
    }
    let r0 = ru.saturating_sub(1);
    let r1 = (ru + 1).min(hu - 1);
    let c0 = cu.saturating_sub(1);
    let c1 = (cu + 1).min(wu - 1);
    let mut cnt = 0i64;
    for rr in r0..=r1 {
        let row = rr * wu;
        for cc in c0..=c1 {
            if (rr != ru || cc != cu) && sbit_read(scratch, row + cc) {
                cnt += 1;
            }
        }
    }
    cnt
}

fn scratch_life_step(
    scratch: &mut [i64; SCRATCH_LEN],
    w: i64,
    h: i64,
    birth_mask: u32,
    survive_mask: u32,
) -> i64 {
    if w <= 0 || h <= 0 {
        return 0;
    }
    let (wu, hu) = (w as usize, h as usize);
    let total = wu.saturating_mul(hu);
    if total == 0 || total > SCRATCH_LEN * 64 {
        return 0;
    }
    let mut next = [0u64; SCRATCH_LEN];
    let mut changed = 0i64;
    for r in 0..hu {
        let r0 = r.saturating_sub(1);
        let r1 = (r + 1).min(hu - 1);
        let base = r * wu;
        for c in 0..wu {
            let c0 = c.saturating_sub(1);
            let c1 = (c + 1).min(wu - 1);
            let mut n = 0u32;
            for rr in r0..=r1 {
                let row = rr * wu;
                for cc in c0..=c1 {
                    if (rr != r || cc != c) && sbit_read(scratch, row + cc) {
                        n += 1;
                    }
                }
            }
            let idx = base + c;
            let alive = sbit_read(scratch, idx);
            let will_live = if alive {
                ((survive_mask >> n) & 1) != 0
            } else {
                ((birth_mask >> n) & 1) != 0
            };
            if will_live {
                next[idx >> 6] |= 1u64 << (idx & 63);
            }
            if will_live != alive {
                changed += 1;
            }
        }
    }
    let words = total.div_ceil(64);
    for i in 0..words {
        scratch[i] = next[i] as i64;
    }
    changed
}

/// 4-neighbor BFS on the ephemeral 65,536-bit `sbit` grid (1 = wall, 0 = open).
/// If `goal >= 0`, returns shortest path length or `-1` if unreachable.
/// If `goal < 0`, returns total reachable open cell count from `start`.
fn scratch_bfs(scratch: &[i64; SCRATCH_LEN], w: i64, h: i64, start: i64, goal: i64) -> i64 {
    if w <= 0 || h <= 0 || start < 0 {
        return -1;
    }
    let (wu, hu) = (w as usize, h as usize);
    let total = wu.saturating_mul(hu);
    if total == 0 || total > SCRATCH_LEN * 64 || (start as usize) >= total {
        return -1;
    }
    let su = start as usize;
    if sbit_read(scratch, su) {
        return if goal < 0 { 0 } else { -1 };
    }
    if goal >= 0 && su == goal as usize {
        return 0;
    }
    const QCAP: usize = 8192;
    let mut visited = [0u64; SCRATCH_LEN];
    let mut q = [0u16; QCAP];
    let (mut head, mut tail, mut qlen) = (0usize, 0usize, 0usize);
    visited[su >> 6] |= 1u64 << (su & 63);
    q[tail] = su as u16;
    tail = (tail + 1) & (QCAP - 1);
    qlen += 1;
    let mut dist = 0i64;
    let mut reached = 1i64;

    while qlen > 0 {
        let level = qlen;
        dist += 1;
        for _ in 0..level {
            let cur = q[head] as usize;
            head = (head + 1) & (QCAP - 1);
            qlen -= 1;
            let (r, c) = (cur / wu, cur % wu);
            let nbrs = [
                if r > 0 { Some(cur - wu) } else { None },
                if r + 1 < hu { Some(cur + wu) } else { None },
                if c > 0 { Some(cur - 1) } else { None },
                if c + 1 < wu { Some(cur + 1) } else { None },
            ];
            for nb in nbrs.into_iter().flatten() {
                let mask = 1u64 << (nb & 63);
                if (visited[nb >> 6] & mask) != 0 || sbit_read(scratch, nb) {
                    continue;
                }
                if goal >= 0 && nb == goal as usize {
                    return dist;
                }
                visited[nb >> 6] |= mask;
                reached += 1;
                if qlen < QCAP {
                    q[tail] = nb as u16;
                    tail = (tail + 1) & (QCAP - 1);
                    qlen += 1;
                }
            }
        }
    }
    if goal < 0 {
        reached
    } else {
        -1
    }
}

/// Flood-fills the 4-connected region matching `sbit[start]`, flips every visited cell's bit
/// (so repeated scans never revisit an island), and returns `(area << 32) | perimeter`.
fn scratch_flood(scratch: &mut [i64; SCRATCH_LEN], w: i64, h: i64, start: i64) -> i64 {
    if w <= 0 || h <= 0 || start < 0 {
        return 0;
    }
    let (wu, hu) = (w as usize, h as usize);
    let total = wu.saturating_mul(hu);
    if total == 0 || total > SCRATCH_LEN * 64 || (start as usize) >= total {
        return 0;
    }
    let su = start as usize;
    let target = sbit_read(scratch, su);
    const SCAP: usize = 8192;
    let mut visited = [0u64; SCRATCH_LEN];
    let mut st = [0u16; SCAP];
    let mut sp = 0usize;
    visited[su >> 6] |= 1u64 << (su & 63);
    st[sp] = su as u16;
    sp += 1;
    let mut area = 0u64;
    let mut perim = 0u64;

    while sp > 0 {
        sp -= 1;
        let cur = st[sp] as usize;
        area += 1;
        let (r, c) = (cur / wu, cur % wu);
        let nbrs = [
            if r > 0 { Some(cur - wu) } else { None },
            if r + 1 < hu { Some(cur + wu) } else { None },
            if c > 0 { Some(cur - 1) } else { None },
            if c + 1 < wu { Some(cur + 1) } else { None },
        ];
        for opt in nbrs {
            match opt {
                Some(nb) if sbit_read(scratch, nb) == target => {
                    let mask = 1u64 << (nb & 63);
                    if (visited[nb >> 6] & mask) == 0 {
                        visited[nb >> 6] |= mask;
                        if sp < SCAP {
                            st[sp] = nb as u16;
                            sp += 1;
                        }
                    }
                }
                _ => perim += 1,
            }
        }
    }
    let words = total.div_ceil(64);
    for i in 0..words {
        scratch[i] = ((scratch[i] as u64) ^ visited[i]) as i64;
    }
    ((area << 32) | (perim & 0xFFFF_FFFF)) as i64
}

fn scratch_heap_push(scratch: &mut [i64; SCRATCH_LEN], base: i64, len: i64, val: i64) -> i64 {
    if base < 0 || len < 0 {
        return len;
    }
    let (b, mut i) = (base as usize, len as usize);
    if b + i >= SCRATCH_LEN {
        return len;
    }
    scratch[b + i] = val;
    while i > 0 {
        let p = (i - 1) >> 1;
        if scratch[b + i] < scratch[b + p] {
            scratch.swap(b + i, b + p);
            i = p;
        } else {
            break;
        }
    }
    len + 1
}

fn scratch_heap_pop(scratch: &mut [i64; SCRATCH_LEN], base: i64, len: i64) -> i64 {
    if base < 0 || len <= 0 {
        return 0;
    }
    let (b, n) = (base as usize, len as usize);
    if b + n > SCRATCH_LEN {
        return 0;
    }
    let top = scratch[b];
    let last = n - 1;
    scratch[b] = scratch[b + last];
    let mut i = 0usize;
    loop {
        let l = i * 2 + 1;
        if l >= last {
            break;
        }
        let r = l + 1;
        let smallest = if r < last && scratch[b + r] < scratch[b + l] {
            r
        } else {
            l
        };
        if scratch[b + smallest] < scratch[b + i] {
            scratch.swap(b + i, b + smallest);
            i = smallest;
        } else {
            break;
        }
    }
    top
}

fn scratch_dsu_find(scratch: &mut [i64; SCRATCH_LEN], base: i64, x: i64) -> i64 {
    if base < 0 || x < 0 {
        return -1;
    }
    let b = base as usize;
    let mut cur = x as usize;
    if b + cur >= SCRATCH_LEN {
        return -1;
    }
    while scratch[b + cur] >= 0 {
        let p = scratch[b + cur] as usize;
        if b + p >= SCRATCH_LEN || p == cur {
            break;
        }
        cur = p;
    }
    let root = cur as i64;
    let mut walk = x as usize;
    while walk != cur && b + walk < SCRATCH_LEN {
        let next = scratch[b + walk];
        if next < 0 {
            break;
        }
        scratch[b + walk] = root;
        walk = next as usize;
    }
    root
}

fn scratch_dsu_union(scratch: &mut [i64; SCRATCH_LEN], base: i64, a: i64, b_node: i64) -> i64 {
    let ra = scratch_dsu_find(scratch, base, a);
    let rb = scratch_dsu_find(scratch, base, b_node);
    if ra < 0 || rb < 0 || ra == rb {
        return 0;
    }
    let b = base as usize;
    let (mut ia, mut ib) = (ra as usize, rb as usize);
    // Negative values store component size (-size); attach smaller to larger.
    if scratch[b + ia] > scratch[b + ib] {
        std::mem::swap(&mut ia, &mut ib);
    }
    scratch[b + ia] += scratch[b + ib];
    scratch[b + ib] = ia as i64;
    1
}

fn parse_all_ints(
    elems: &[i64],
    scratch: &mut [i64; SCRATCH_LEN],
    dst: i64,
    start: i64,
    len: i64,
) -> i64 {
    if dst < 0 || (dst as usize) >= SCRATCH_LEN {
        return 0;
    }
    let Some((mut i, e)) = clamp_range(start, len, elems.len()) else {
        return 0;
    };
    let mut out = dst as usize;
    let mut cnt = 0i64;
    while i < e && out < SCRATCH_LEN {
        let ch = elems[i];
        let is_digit = (b'0' as i64..=b'9' as i64).contains(&ch);
        let is_neg =
            ch == b'-' as i64 && i + 1 < e && (b'0' as i64..=b'9' as i64).contains(&elems[i + 1]);
        if is_digit || is_neg {
            let neg = is_neg;
            if neg {
                i += 1;
            }
            let mut v = 0i64;
            while i < e && (b'0' as i64..=b'9' as i64).contains(&elems[i]) {
                v = v.wrapping_mul(10).wrapping_add(elems[i] - b'0' as i64);
                i += 1;
            }
            scratch[out] = if neg { v.wrapping_neg() } else { v };
            out += 1;
            cnt += 1;
        } else {
            i += 1;
        }
    }
    cnt
}

fn find_seq(
    elems: &[i64],
    scratch: &[i64; SCRATCH_LEN],
    start: i64,
    len: i64,
    s_off: i64,
    s_len: i64,
) -> i64 {
    let Some((ps, pe)) = clamp_range(start, len, elems.len()) else {
        return -1;
    };
    let Some((ss, se)) = clamp_range(s_off, s_len, SCRATCH_LEN) else {
        return -1;
    };
    let pat = &scratch[ss..se];
    let hay = &elems[ps..pe];
    if pat.is_empty() || pat.len() > hay.len() {
        return -1;
    }
    for i in 0..=(hay.len() - pat.len()) {
        if &hay[i..i + pat.len()] == pat {
            return (ps + i) as i64;
        }
    }
    -1
}

fn pack_ascii_bits_to_scratch(
    elems: &[i64],
    scratch: &mut [i64; SCRATCH_LEN],
    match_val: i64,
) -> i64 {
    let mut pos = 0usize;
    let mut width = 0usize;
    let max_bits = SCRATCH_LEN * 64;
    for &ch in elems {
        if ch == b'\n' as i64 && width == 0 && pos > 0 {
            width = pos;
        }
        if ch > 32 && pos < max_bits {
            sbit_write(scratch, pos, ch == match_val);
            pos += 1;
        }
    }
    if width == 0 {
        width = pos;
    }
    (((pos as u64) << 16) | ((width as u64) & 0xFFFF)) as i64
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
/// on sweep 0, or during independent map sweeps). Each execution increments the chunk's `sweep`.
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

    let mapping = WorkspaceTag::read(stripe_buf)?.mapping();
    let mut regs = [0u8; 16];
    if let Some(carried) = carry_regs.filter(|_| !mapping) {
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

    if mapping && (outcome.committed_star.is_some() || regs[0] >= 254 || outcome.steps == MAX_STEPS)
    {
        // A mapper may only publish its packet, never a partial answer.
        return None;
    }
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
            map_laps: 0,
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
        let mapped = |chunk_idx, sweep| WorkspaceTag {
            map_laps: 2,
            ..t(chunk_idx, sweep)
        };
        assert_eq!(mapped(2, 1).header_feeds(), None);
        assert_eq!(mapped(0, 2).header_feeds(), None);
        assert_eq!(mapped(2, 2).header_feeds(), Some(6));
        assert_eq!(mapped(0, 3).header_feeds(), Some(7));
    }

    #[test]
    fn mapper_cannot_publish_partial_answer() {
        let (img, _) = compile_source("pass BAD when true { commit_star(1, 99); }").unwrap();
        let mut stripe = [0; 2048];
        pack_workspace_stripe(&mut stripe, 0, 2, &img.init_regs, &img.code, &[1], None, 7);
        stripe[8] = 1;
        let before = stripe;
        assert!(execute_workspace_stripe(&mut stripe, None).is_none());
        assert_eq!(before, stripe);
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

    #[test]
    fn executes_v06_atomic_vector_bitfield_parse_math_scratch_and_fn() {
        let src = r#"
            const COMMA = ',';
            @reg reg phase: u8 = 0
            @reg reg bus: [u8; 8] = 0
            @ocean ring data: [u8; 64]

            fn fib(n) {
                if n <= 1 { return n; }
                return fib(n - 1) + fib(n - 2);
            }

            pass TEST when @reg.phase == 0 {
                // 1. Atomic ASCII parsing: "-42,1337"
                let v1 = parse_int(0);
                let e1 = int_end(0);
                let cpos = find(0, pkt.len, COMMA);
                let v2 = parse_int(cpos + 1);
                let e2 = int_end(cpos + 1);

                // 2. Atomic math & bit-twiddling
                let m = gcd(84, 36) + modpow(2, 10, 1000) + popcnt(0b101101)
                      + ctz(40) + clz(1) + clamp(99, 0, 50);

                // 3. Bitfields across byte boundaries (5-bit & 11-bit fields)
                fill(16, 8, 0);
                bset(16 * 8, 5, 29);
                bset(16 * 8 + 5, 11, 1375);
                let bf = bget(16 * 8, 5) * 10000 + bget(16 * 8 + 5, 11);

                // 4. Bulk reg_load / reg_store (4 bytes)
                reg_load(1, 0, 4);
                reg_store(1, 24, 4);
                let copied_eq = pkt[24] == '-' && pkt[25] == '4' && pkt[26] == '2' && pkt[27] == ',';

                // 5. Slice copy, sort_range, bsearch, count, sum, hash
                copy(32, 0, 4);
                sort_range(32, 4);
                let bs = bsearch(32, 4, '4');
                let cnt = count(0, 8, '3');
                let sm = sum(32, 4);
                let h1 = hash(32, 4);
                let h2 = hash(32, 4);

                // 6. Ephemeral scratch + sfill + ssort + sbsearch + 65536-bit sbit + for/continue + recursive fn
                sfill(0, 6, 100);
                for i in 0..6 {
                    if i == 2 { continue; }
                    scratch[i] = (6 - i) * 10;
                }
                ssort(0, 6);
                let sb_hit = sbsearch(0, 6, 30);
                let sb_miss = sbsearch(0, 6, 40);
                sbit_set(19599, 1);
                let bit_ok = sbit_get(19599) && !sbit_get(19598);
                let f8 = fib(8);

                // Verify everything matches expected values!
                let ok = (v1 == -42) && (e1 == 3) && (cpos == 3) && (v2 == 1337) && (e2 == 8)
                      && (m == 12 + 24 + 4 + 3 + 63 + 50)
                      && (bf == 291375)
                      && copied_eq
                      && (bs >= 32) && (cnt == 2)
                      && (sm == 45 + 52 + 50 + 44)
                      && (h1 == h2) && (h1 != 0)
                      && (scratch[0] == 10) && (scratch[5] == 100)
                      && (sb_hit == 2) && (sb_miss == -1)
                      && bit_ok && (f8 == 21);
                @reg.phase = 1;
                commit_star(12, ok);
            }
        "#;
        let (img, _) = compile_source(src).unwrap();
        let mut regs = img.init_regs;
        let mut elems = [0i64; 40];
        for (i, &b) in b"-42,1337".iter().enumerate() {
            elems[i] = b as i64;
        }
        let o = execute_chunk_typed(&img.code, &mut regs, &mut elems, 0, 1, ElemEncoding::U8);
        assert_eq!(o.committed_star, Some((12, 1)));
        assert_eq!(regs[0], 1);
    }

    #[test]
    fn ephemeral_scratch_is_zeroed_between_passes() {
        let src = r#"
            @reg reg phase: u8 = 0
            @ocean ring data: [i64; 8]

            pass W when @reg.phase == 0 {
                scratch[0] = 999999;
                sbit_set(500, 1);
                @reg.phase = 1;
            }
            pass R when @reg.phase == 1 {
                @reg.phase = 2;
                commit_star(13, scratch[0] + sbit_get(500));
            }
        "#;
        let (img, _) = compile_source(src).unwrap();
        let mut regs = img.init_regs;
        let mut elems = [0i64; 4];
        let _ = execute_chunk(&img.code, &mut regs, &mut elems, 0, 1);
        let o2 = execute_chunk(&img.code, &mut regs, &mut elems, 0, 1);
        // Ephemeral scratch MUST be wiped between passes (0 B persistent RAM invariant!)
        assert_eq!(o2.committed_star, Some((13, 0)));
    }

    #[test]
    fn executes_v07_aoc_coprocessor_bfs_flood_life_heap_dsu_parse_and_math() {
        // 1. Maze BFS + Flood-Fill + Game of Life + Neighbor counts + sbit_count
        let grid_src = r#"
            @reg reg phase: u8 = 0
            @ocean ring g: [u8; 64]

            pass GRID when @reg.phase == 0 {
                let hdr = pack_bits('#');
                let w = hdr & 0xFFFF;
                let h = (hdr >> 16) / w;
                // Shortest path from (0,0)=0 to (4,4)=24 around '#' walls
                let dist = sbfs(w, h, 0, 24);
                let reach = sbfs(w, h, 0, -1);
                let n4 = snbr4(w, h, 1, 1);
                let n8 = snbr8(w, h, 1, 1);
                let walls = sbit_count(0, w * h);

                // Flood-fill the wall island starting at (0,1)=1
                let ap = sflood(w, h, 1);
                let area = ap >> 32;
                let perim = ap & 0xFFFFFFFF;
                let walls_after_flood = sbit_count(0, w * h);

                // Game of Life blinker on 5x5: clear scratch, place horizontal blinker at row 2 cols 1..3
                sfill(0, 8, 0);
                sbit_set(2 * 5 + 1, 1);
                sbit_set(2 * 5 + 2, 1);
                sbit_set(2 * 5 + 3, 1);
                let chg = sgrid_step(5, 5, 1 << 3, (1 << 2) | (1 << 3));
                let life_ok = (chg == 4) && sbit_get(1 * 5 + 2) && sbit_get(2 * 5 + 2)
                           && sbit_get(3 * 5 + 2) && !sbit_get(2 * 5 + 1)
                           && (sbit_count(0, 25) == 3);

                let ok = (w == 5) && (h == 5) && (dist == 12) && (reach == 17)
                      && (n4 == 2) && (n8 == 5) && (walls == 8)
                      && (area == 4) && (perim == 10) && (walls_after_flood == 4)
                      && life_ok;
                @reg.phase = 1;
                commit_star(14, ok);
            }
        "#;
        // 5x5 S-maze: col 1 rows 0..3 (4 walls -> area=4, perim=10), col 3 rows 1..4 (4 walls).
        // Shortest path (0,0)->(4,4) = 16 steps; 17 open cells reachable; cell (1,1) has 2 wall neighbors.
        let grid_src = grid_src
            .replace("dist == 12", "dist == 16")
            .replace("n8 == 5", "n8 == 2");
        let maze = b".#...\n.#.#.\n.#.#.\n.#.#.\n...#.\n";
        let (img, _) = compile_source(&grid_src).unwrap();
        let mut regs = img.init_regs;
        let mut elems: Vec<i64> = maze.iter().map(|&b| b as i64).collect();
        let o = execute_chunk_typed(&img.code, &mut regs, &mut elems, 0, 1, ElemEncoding::U8);
        assert_eq!(o.committed_star, Some((14, 1)));

        // 2. Binary Min-Heap + DSU + parse_all + find_seq + CRT math + min/max_range
        let alg_src = r#"
            @reg reg phase: u8 = 0
            @ocean ring txt: [u8; 64]

            pass ALG when @reg.phase == 0 {
                // parse_all on "Sensor x=2, y=-18: beacon x=94, y=34"
                let n = parse_all(0, 0, pkt.len);
                let parse_ok = (n == 4) && (scratch[0] == 2) && (scratch[1] == -18)
                            && (scratch[2] == 94) && (scratch[3] == 34);

                // find_seq for "beacon"
                scratch[10] = 'b'; scratch[11] = 'e'; scratch[12] = 'a';
                scratch[13] = 'c'; scratch[14] = 'o'; scratch[15] = 'n';
                let pos = find_seq(0, pkt.len, 10, 6);

                // Min-heap at scratch[20..]
                let hlen = 0;
                hlen = heap_push(20, hlen, 50);
                hlen = heap_push(20, hlen, 10);
                hlen = heap_push(20, hlen, 30);
                hlen = heap_push(20, hlen, 20);
                let p0 = heap_pop(20, hlen); hlen -= 1;
                let p1 = heap_pop(20, hlen); hlen -= 1;
                let p2 = heap_pop(20, hlen); hlen -= 1;
                let p3 = heap_pop(20, hlen); hlen -= 1;
                let heap_ok = (p0 == 10) && (p1 == 20) && (p2 == 30) && (p3 == 50);

                // DSU at scratch[40..45]
                dsu_init(40, 5);
                let u1 = dsu_union(40, 0, 1);
                let u2 = dsu_union(40, 1, 2);
                let u3 = dsu_union(40, 0, 2); // already connected -> 0
                let dsu_ok = (u1 == 1) && (u2 == 1) && (u3 == 0)
                          && (dsu_find(40, 0) == dsu_find(40, 2))
                          && (dsu_find(40, 0) != dsu_find(40, 4));

                // Number theory & range ops
                let math_ok = (isqrt(1000000) == 1000) && (isqrt(999999) == 999)
                           && (lcm(12, 18) == 36)
                           && (modinv(3, 11) == 4) && (modinv(2, 4) == -1)
                           && (mulmod(1000000007, 1000000007, 97) == 32)
                           && (bitrev(0b10110, 5) == 0b01101)
                           && (min_range(0, 6) == 'S') && (max_range(0, 6) == 's');

                @reg.phase = 1;
                commit_star(15, parse_ok && (pos == 19) && heap_ok && dsu_ok && math_ok);
            }
        "#;
        let line = b"Sensor x=2, y=-18: beacon x=94, y=34";
        let (img2, _) = compile_source(alg_src).unwrap();
        let mut regs2 = img2.init_regs;
        let mut elems2: Vec<i64> = line.iter().map(|&b| b as i64).collect();
        let o2 = execute_chunk_typed(&img2.code, &mut regs2, &mut elems2, 0, 1, ElemEncoding::U8);
        assert_eq!(o2.committed_star, Some((15, 1)));
    }
}
