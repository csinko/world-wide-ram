//! Pure, zero-heap, stateless ORBIT VM executor.
//! Given a single reconstructed stripe + 16-byte @air registers, runs one pass
//! strictly on stack memory and returns the mutated data + updated @air registers.

use orbit_lang::Op;

pub const MAX_ELEMS: usize = 220;
pub const MAX_STACK: usize = 64;
pub const MAX_LOCALS: usize = 32;
pub const MAX_STEPS: usize = 100_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExecOutcome {
    pub steps: usize,
    pub committed_star: Option<(u8, i64)>,
}

/// Pure stateless bytecode execution on a single packet chunk + 16-byte @air register file.
/// Zero heap allocations (`Vec`/`Box` forbidden).
pub fn execute_chunk(
    code: &[u8],
    air: &mut [u8; 16],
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
                if pc + 8 > code.len() { break; }
                let v = i64::from_be_bytes(code[pc..pc + 8].try_into().unwrap());
                pc += 8;
                push!(v);
            }
            x if x == Op::LoadLocal as u8 => {
                if pc >= code.len() { break; }
                let s = (code[pc] as usize).min(MAX_LOCALS - 1);
                pc += 1;
                push!(locals[s]);
            }
            x if x == Op::StoreLocal as u8 => {
                if pc >= code.len() { break; }
                let s = (code[pc] as usize).min(MAX_LOCALS - 1);
                pc += 1;
                locals[s] = pop!();
            }
            x if x == Op::LoadAir as u8 => {
                if pc + 3 > code.len() { break; }
                let off = code[pc] as usize;
                let sz = code[pc + 1] as usize;
                let signed = code[pc + 2] != 0;
                pc += 3;
                let val = read_air(air, off, sz, signed);
                push!(val);
            }
            x if x == Op::StoreAir as u8 => {
                if pc + 2 > code.len() { break; }
                let off = code[pc] as usize;
                let sz = code[pc + 1] as usize;
                pc += 2;
                let val = pop!();
                write_air(air, off, sz, val);
            }
            x if x == Op::PktLen as u8 => push!(elems.len() as i64),
            x if x == Op::PktIdx as u8 => push!(pkt_idx as i64),
            x if x == Op::PktIsLast as u8 => push!(if is_last { 1 } else { 0 }),
            x if x == Op::PktGet as u8 => {
                let idx = pop!();
                let v = if idx >= 0 && (idx as usize) < elems.len() {
                    elems[idx as usize]
                } else {
                    0
                };
                push!(v);
            }
            x if x == Op::PktSet as u8 => {
                let val = pop!();
                let idx = pop!();
                if idx >= 0 && (idx as usize) < elems.len() {
                    elems[idx as usize] = val;
                }
            }
            x if x == Op::Add as u8 => { let b = pop!(); let a = pop!(); push!(a.wrapping_add(b)); }
            x if x == Op::Sub as u8 => { let b = pop!(); let a = pop!(); push!(a.wrapping_sub(b)); }
            x if x == Op::Mul as u8 => { let b = pop!(); let a = pop!(); push!(a.wrapping_mul(b)); }
            x if x == Op::Div as u8 => { let b = pop!(); let a = pop!(); push!(if b == 0 { 0 } else { a.wrapping_div(b) }); }
            x if x == Op::Mod as u8 => { let b = pop!(); let a = pop!(); push!(if b == 0 { 0 } else { a.wrapping_rem(b) }); }
            x if x == Op::Neg as u8 => { let a = pop!(); push!(a.wrapping_neg()); }
            x if x == Op::Not as u8 => { let a = pop!(); push!(if a == 0 { 1 } else { 0 }); }
            x if x == Op::Eq as u8 => { let b = pop!(); let a = pop!(); push!(if a == b { 1 } else { 0 }); }
            x if x == Op::Ne as u8 => { let b = pop!(); let a = pop!(); push!(if a != b { 1 } else { 0 }); }
            x if x == Op::Lt as u8 => { let b = pop!(); let a = pop!(); push!(if a < b { 1 } else { 0 }); }
            x if x == Op::Le as u8 => { let b = pop!(); let a = pop!(); push!(if a <= b { 1 } else { 0 }); }
            x if x == Op::Gt as u8 => { let b = pop!(); let a = pop!(); push!(if a > b { 1 } else { 0 }); }
            x if x == Op::Ge as u8 => { let b = pop!(); let a = pop!(); push!(if a >= b { 1 } else { 0 }); }
            x if x == Op::And as u8 => { let b = pop!(); let a = pop!(); push!(if a != 0 && b != 0 { 1 } else { 0 }); }
            x if x == Op::Or as u8 => { let b = pop!(); let a = pop!(); push!(if a != 0 || b != 0 { 1 } else { 0 }); }
            x if x == Op::Abs as u8 => { let a = pop!(); push!(a.wrapping_abs()); }
            x if x == Op::Min as u8 => { let b = pop!(); let a = pop!(); push!(a.min(b)); }
            x if x == Op::Max as u8 => { let b = pop!(); let a = pop!(); push!(a.max(b)); }
            x if x == Op::Jmp as u8 => {
                if pc + 2 > code.len() { break; }
                pc = u16::from_be_bytes([code[pc], code[pc + 1]]) as usize;
            }
            x if x == Op::JmpIfFalse as u8 => {
                if pc + 2 > code.len() { break; }
                let target = u16::from_be_bytes([code[pc], code[pc + 1]]) as usize;
                pc += 2;
                if pop!() == 0 {
                    pc = target;
                }
            }
            x if x == Op::CommitStar as u8 => {
                let val = pop!();
                let day = pop!();
                if (1..=25).contains(&day) {
                    committed_star = Some((day as u8, val));
                }
            }
            x if x == Op::SortChunk as u8 => {
                // Zero-allocation in-place insertion/shell sort on this packet's elements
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
            x if x == Op::SwapPkt as u8 => {
                let b = pop!();
                let a = pop!();
                if a >= 0 && b >= 0 && (a as usize) < elems.len() && (b as usize) < elems.len() {
                    elems.swap(a as usize, b as usize);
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

fn read_air(air: &[u8; 16], off: usize, sz: usize, signed: bool) -> i64 {
    if off + sz > 16 {
        return 0;
    }
    match sz {
        1 => air[off] as i64,
        2 => u16::from_be_bytes([air[off], air[off + 1]]) as i64,
        4 => {
            let raw = u32::from_be_bytes([air[off], air[off + 1], air[off + 2], air[off + 3]]);
            if signed { (raw as i32) as i64 } else { raw as i64 }
        }
        8 => i64::from_be_bytes(air[off..off + 8].try_into().unwrap()),
        _ => 0,
    }
}

fn write_air(air: &mut [u8; 16], off: usize, sz: usize, val: i64) {
    if off + sz > 16 {
        return;
    }
    match sz {
        1 => air[off] = val as u8,
        2 => air[off..off + 2].copy_from_slice(&(val as u16).to_be_bytes()),
        4 => air[off..off + 4].copy_from_slice(&(val as u32).to_be_bytes()),
        8 => air[off..off + 8].copy_from_slice(&val.to_be_bytes()),
        _ => {}
    }
}

/// Wire layout inside a reconstructed Workspace Stripe (up to 2048 bytes):
/// [0..2]:   chunk_idx (u16 BE)
/// [2..4]:   total_chunks (u16 BE)
/// [4..6]:   elem_count (u16 BE)
/// [6..8]:   code_len (u16 BE)
/// [8..10]:  flags (u16 BE: bit0 = active, bit1 = star_pending)
/// [10]:     pending_star_day (u8)
/// [11..19]: pending_star_val (i64 BE)
/// [19..35]: inline @air snapshot (16 bytes, synced with room-air L1!)
/// [35..35+code_len]: compiled .orbc bytecode
/// [35+code_len..]:   elem_count * 8 bytes (i64 BE elements)
pub const WORKSPACE_HDR_LEN: usize = 35;

pub fn pack_workspace_stripe(
    out: &mut [u8],
    chunk_idx: u16,
    total_chunks: u16,
    air: &[u8; 16],
    code: &[u8],
    elems: &[i64],
    pending_star: Option<(u8, i64)>,
) -> usize {
    out[0..2].copy_from_slice(&chunk_idx.to_be_bytes());
    out[2..4].copy_from_slice(&total_chunks.to_be_bytes());
    out[4..6].copy_from_slice(&(elems.len() as u16).to_be_bytes());
    out[6..8].copy_from_slice(&(code.len() as u16).to_be_bytes());
    let (flags, sday, sval) = match pending_star {
        Some((d, v)) => (3u16, d, v),
        None => (1u16, 0u8, 0i64),
    };
    out[8..10].copy_from_slice(&flags.to_be_bytes());
    out[10] = sday;
    out[11..19].copy_from_slice(&sval.to_be_bytes());
    out[19..35].copy_from_slice(air);
    out[35..35 + code.len()].copy_from_slice(code);
    let mut off = 35 + code.len();
    for &e in elems {
        out[off..off + 8].copy_from_slice(&e.to_be_bytes());
        off += 8;
    }
    off
}

pub fn execute_workspace_stripe(
    stripe_buf: &mut [u8],
    external_air: &mut [u8; 16],
    use_external_air: bool,
) -> Option<(u16, u16, ExecOutcome)> {
    if stripe_buf.len() < WORKSPACE_HDR_LEN {
        return None;
    }
    let chunk_idx = u16::from_be_bytes([stripe_buf[0], stripe_buf[1]]);
    let total_chunks = u16::from_be_bytes([stripe_buf[2], stripe_buf[3]]);
    let elem_count = u16::from_be_bytes([stripe_buf[4], stripe_buf[5]]) as usize;
    let code_len = u16::from_be_bytes([stripe_buf[6], stripe_buf[7]]) as usize;
    let data_start = WORKSPACE_HDR_LEN + code_len;
    if elem_count > MAX_ELEMS || data_start + elem_count * 8 > stripe_buf.len() {
        return None;
    }

    let mut air = [0u8; 16];
    if use_external_air {
        air.copy_from_slice(external_air);
    } else {
        air.copy_from_slice(&stripe_buf[19..35]);
    }

    let mut code_copy = [0u8; 960];
    if code_len > code_copy.len() {
        return None;
    }
    code_copy[..code_len].copy_from_slice(&stripe_buf[WORKSPACE_HDR_LEN..data_start]);

    let mut elems = [0i64; MAX_ELEMS];
    for i in 0..elem_count {
        let off = data_start + i * 8;
        elems[i] = i64::from_be_bytes(stripe_buf[off..off + 8].try_into().unwrap());
    }

    let is_last = (chunk_idx + 1) >= total_chunks;
    let outcome = execute_chunk(
        &code_copy[..code_len],
        &mut air,
        &mut elems[..elem_count],
        chunk_idx as usize,
        is_last,
    );

    // Write mutated elements & synced @air back into the stripe (zero local retention!)
    *external_air = air;
    stripe_buf[19..35].copy_from_slice(&air);
    if let Some((day, val)) = outcome.committed_star {
        stripe_buf[8..10].copy_from_slice(&3u16.to_be_bytes());
        stripe_buf[10] = day;
        stripe_buf[11..19].copy_from_slice(&val.to_be_bytes());
    }
    for i in 0..elem_count {
        let off = data_start + i * 8;
        stripe_buf[off..off + 8].copy_from_slice(&elems[i].to_be_bytes());
    }

    Some((chunk_idx, total_chunks, outcome))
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
        let mut air = img.init_air;

        let mut c0 = [10i64, 20, 30, 40];
        let o0 = execute_chunk(&img.code, &mut air, &mut c0, 0, false);
        assert_eq!(o0.committed_star, None);

        let mut c1 = [5i64, 15, 25, 35];
        let o1 = execute_chunk(&img.code, &mut air, &mut c1, 1, true);
        assert_eq!(o1.committed_star, Some((1, 180)));
    }
}
