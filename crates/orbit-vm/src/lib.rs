//! Stateless stack-machine executor for ORBIT `.orbc` bytecode.
//!
//! `execute_chunk` allocates zero heap memory (`Vec`/`Box` are never used)
//! and operates solely on a fixed stack frame, a single stripe's elements,
//! and the 16-byte `@reg` register header carried inside the stripe.

use orbit_lang::Op;

pub const MAX_ELEMS: usize = 220;
pub const MAX_STACK: usize = 64;
pub const MAX_LOCALS: usize = 32;
pub const MAX_STEPS: usize = 100_000;

/// Wire layout inside a reconstructed 2,048-byte Workspace Stripe:
///
/// ```text
///  0..2    chunk_idx        (u16 BE)
///  2..4    total_chunks     (u16 BE)
///  4..6    elem_count       (u16 BE)
///  6..8    code_len         (u16 BE)
///  8..10   flags            (u16 BE: bit0 = active, bit1 = star_pending)
///  10      pending_star_day (u8)
///  11..19  pending_star_val (i64 BE)
///  19..35  @reg registers   (16 bytes inline: this chunk's output from its last pass)
///  35..39  sweep            (u32 BE: how many times this chunk has executed)
///  39..43  prog             (u32 BE: random id of this injected program instance)
///  43..    compiled .orbc bytecode (code_len bytes)
///  ..end   elem_count x i64 BE payload elements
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

/// Execute compiled `.orbc` bytecode against one packet chunk and its 16-byte `@reg` header.
pub fn execute_chunk(
    code: &[u8],
    regs: &mut [u8; 16],
    elems: &mut [i64],
    pkt_idx: usize,
    is_last: bool,
) -> ExecOutcome {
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
                    elems[idx as usize] = val;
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

/// Serialize metadata, `@reg` header, `.orbc` bytecode, and data elements into a stripe buffer.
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
    out[0..2].copy_from_slice(&chunk_idx.to_be_bytes());
    out[2..4].copy_from_slice(&total_chunks.to_be_bytes());
    out[4..6].copy_from_slice(&(elems.len() as u16).to_be_bytes());
    out[6..8].copy_from_slice(&(code.len() as u16).to_be_bytes());

    let (flags, star_day, star_val) = match pending_star {
        Some((day, val)) => (3u16, day, val),
        None => (1u16, 0u8, 0i64),
    };
    out[8..10].copy_from_slice(&flags.to_be_bytes());
    out[10] = star_day;
    out[11..19].copy_from_slice(&star_val.to_be_bytes());
    out[19..35].copy_from_slice(regs);
    out[35..39].copy_from_slice(&0u32.to_be_bytes());
    out[39..43].copy_from_slice(&prog.to_be_bytes());
    out[WORKSPACE_HDR_LEN..WORKSPACE_HDR_LEN + code.len()].copy_from_slice(code);

    let mut off = WORKSPACE_HDR_LEN + code.len();
    for &elem in elems {
        out[off..off + 8].copy_from_slice(&elem.to_be_bytes());
        off += 8;
    }
    off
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
    let data_start = WORKSPACE_HDR_LEN + code_len;

    if elem_count > MAX_ELEMS || code_len > 960 || data_start + elem_count * 8 > stripe_buf.len() {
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
    for (i, slot) in elems.iter_mut().take(elem_count).enumerate() {
        let off = data_start + i * 8;
        *slot = i64::from_be_bytes(stripe_buf[off..off + 8].try_into().unwrap());
    }

    let is_last = (chunk_idx + 1) >= total_chunks;
    let outcome = execute_chunk(
        &code[..code_len],
        &mut regs,
        &mut elems[..elem_count],
        chunk_idx as usize,
        is_last,
    );

    stripe_buf[19..35].copy_from_slice(&regs);
    let sweep = u32::from_be_bytes(stripe_buf[35..39].try_into().unwrap()).wrapping_add(1);
    stripe_buf[35..39].copy_from_slice(&sweep.to_be_bytes());
    if let Some((day, val)) = outcome.committed_star {
        stripe_buf[8..10].copy_from_slice(&3u16.to_be_bytes());
        stripe_buf[10] = day;
        stripe_buf[11..19].copy_from_slice(&val.to_be_bytes());
    }
    for (i, &elem) in elems.iter().take(elem_count).enumerate() {
        let off = data_start + i * 8;
        stripe_buf[off..off + 8].copy_from_slice(&elem.to_be_bytes());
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
        let o0 = execute_chunk(&img.code, &mut regs, &mut c0, 0, false);
        assert_eq!(o0.committed_star, None);

        let mut c1 = [5i64, 15, 25, 35];
        let o1 = execute_chunk(&img.code, &mut regs, &mut c1, 1, true);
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
        let t = |chunk_idx, sweep| WorkspaceTag { chunk_idx, total_chunks: 3, sweep, prog: 1 };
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
        let outcome = execute_chunk(&img.code, &mut regs, &mut [3, 5], 0, true);
        assert_eq!(outcome.committed_star, Some((3, 29)));
    }
}
