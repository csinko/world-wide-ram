//! Pure-Rust, zero-dependency GF(2^8) Systematic Reed-Solomon Erasure Coding.
//! Primitive polynomial: x^8 + x^4 + x^3 + x^2 + 1 (0x11D).
//! Reconstructs ANY `m` lost packets in a `(k + m)` planetary stripe!

pub const MAX_SHARDS: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RsError {
    InvalidParams,
    LengthMismatch,
    TooManyMissing,
    SingularMatrix,
}

#[inline]
fn gf_mul(mut a: u8, mut b: u8) -> u8 {
    let mut p = 0u8;
    for _ in 0..8 {
        if (b & 1) != 0 {
            p ^= a;
        }
        let hi = a & 0x80;
        a <<= 1;
        if hi != 0 {
            a ^= 0x1D;
        }
        b >>= 1;
    }
    p
}

fn gf_pow(mut base: u8, mut exp: u8) -> u8 {
    let mut res = 1u8;
    while exp > 0 {
        if (exp & 1) != 0 {
            res = gf_mul(res, base);
        }
        base = gf_mul(base, base);
        exp >>= 1;
    }
    res
}

#[inline]
fn gf_inv(a: u8) -> u8 {
    debug_assert!(a != 0);
    // In GF(2^8), a^254 = a^-1
    gf_pow(a, 254)
}

/// Cauchy encoding matrix entry for systematic RS:
/// Row `r` in 0..k is identity row `e_r`.
/// Parity row `r = k + p` (0 <= p < m) has entry `1 / (x_p ^ y_c)` where
/// `x_p = (k + p) as u8` and `y_c = c as u8` (guaranteed distinct since k + m <= 16 < 256).
/// Every square submatrix of a Cauchy matrix over GF(2^8) is guaranteed invertible!
#[inline]
fn cauchy_entry(row: usize, col: usize, k: usize) -> u8 {
    if row < k {
        if row == col { 1 } else { 0 }
    } else {
        gf_inv((row as u8) ^ (col as u8))
    }
}

/// Encode `k` data shards into `m` parity shards.
/// All shards must have the exact same byte length.
pub fn encode_stripe(
    data: &[&[u8]],
    parity: &mut [&mut [u8]],
) -> Result<(), RsError> {
    let k = data.len();
    let m = parity.len();
    if k == 0 || k + m > MAX_SHARDS {
        return Err(RsError::InvalidParams);
    }
    let shard_len = data[0].len();
    if data.iter().any(|s| s.len() != shard_len) || parity.iter().any(|s| s.len() != shard_len) {
        return Err(RsError::LengthMismatch);
    }

    for (p_idx, p_out) in parity.iter_mut().enumerate() {
        for b in p_out.iter_mut() {
            *b = 0;
        }
        let row = k + p_idx;
        for (c_idx, d_in) in data.iter().enumerate() {
            let coeff = cauchy_entry(row, c_idx, k);
            for i in 0..shard_len {
                p_out[i] ^= gf_mul(coeff, d_in[i]);
            }
        }
    }
    Ok(())
}

/// Reconstruct all `k` original data shards from any `>= k` surviving shards out of `k + m`.
/// `present[i]` is `Some(bytes)` if shard `i` arrived from the ocean, or `None` if dropped!
/// Writes the `k` reconstructed data shards into `out_data[0..k]`.
/// Returns the number of missing data shards that were healed via Reed-Solomon!
pub fn reconstruct_stripe(
    k: usize,
    m: usize,
    present: &[Option<&[u8]>],
    out_data: &mut [&mut [u8]],
) -> Result<usize, RsError> {
    if k == 0 || k + m > MAX_SHARDS || present.len() != k + m || out_data.len() != k {
        return Err(RsError::InvalidParams);
    }

    // Determine shard_len & collect indices of first `k` available shards
    let mut avail_idx = [0usize; MAX_SHARDS];
    let mut avail_count = 0usize;
    let mut shard_len: Option<usize> = None;
    let mut missing_data = 0usize;

    for (i, slot) in present.iter().enumerate() {
        if let Some(bytes) = slot {
            match shard_len {
                None => shard_len = Some(bytes.len()),
                Some(len) if len != bytes.len() => return Err(RsError::LengthMismatch),
                _ => {}
            }
            if avail_count < k {
                avail_idx[avail_count] = i;
                avail_count += 1;
            }
        } else if i < k {
            missing_data += 1;
        }
    }

    let shard_len = shard_len.ok_or(RsError::TooManyMissing)?;
    if avail_count < k {
        return Err(RsError::TooManyMissing);
    }
    if out_data.iter().any(|s| s.len() != shard_len) {
        return Err(RsError::LengthMismatch);
    }

    // Fast path: all `k` data shards arrived intact!
    if missing_data == 0 {
        for i in 0..k {
            out_data[i].copy_from_slice(present[i].unwrap());
        }
        return Ok(0);
    }

    // Build k x k submatrix from the `k` surviving rows and invert via Gauss-Jordan over GF(2^8)
    let mut mat = [[0u8; MAX_SHARDS]; MAX_SHARDS];
    let mut inv = [[0u8; MAX_SHARDS]; MAX_SHARDS];

    for r in 0..k {
        let orig_row = avail_idx[r];
        for c in 0..k {
            mat[r][c] = cauchy_entry(orig_row, c, k);
        }
        inv[r][r] = 1;
    }

    for col in 0..k {
        // Find non-zero pivot
        let mut pivot = col;
        while pivot < k && mat[pivot][col] == 0 {
            pivot += 1;
        }
        if pivot == k {
            return Err(RsError::SingularMatrix);
        }
        if pivot != col {
            mat.swap(col, pivot);
            inv.swap(col, pivot);
        }

        let inv_piv = gf_inv(mat[col][col]);
        for j in 0..k {
            mat[col][j] = gf_mul(mat[col][j], inv_piv);
            inv[col][j] = gf_mul(inv[col][j], inv_piv);
        }

        for r in 0..k {
            if r != col && mat[r][col] != 0 {
                let factor = mat[r][col];
                for j in 0..k {
                    mat[r][j] ^= gf_mul(factor, mat[col][j]);
                    inv[r][j] ^= gf_mul(factor, inv[col][j]);
                }
            }
        }
    }

    // Multiply inverted submatrix by the `k` surviving shards to recover all `k` data shards
    for r in 0..k {
        for b in out_data[r].iter_mut() {
            *b = 0;
        }
        for c in 0..k {
            let coeff = inv[r][c];
            if coeff == 0 {
                continue;
            }
            let src = present[avail_idx[c]].unwrap();
            for i in 0..shard_len {
                out_data[r][i] ^= gf_mul(coeff, src[i]);
            }
        }
    }

    Ok(missing_data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heals_any_two_dropped_shards_out_of_six() {
        let d0 = *b"HELLO_ATLANTIC!!";
        let d1 = *b"TOKYO_PHOTON_RAM";
        let d2 = *b"SYDNEY_FIBER_007";
        let d3 = *b"ZERO_LOCAL_MEM!!";
        let mut p0 = [0u8; 16];
        let mut p1 = [0u8; 16];

        let data_refs: [&[u8]; 4] = [&d0, &d1, &d2, &d3];
        let mut parity_refs: [&mut [u8]; 2] = [&mut p0, &mut p1];
        encode_stripe(&data_refs, &mut parity_refs).unwrap();

        let all: [&[u8]; 6] = [&d0, &d1, &d2, &d3, &p0, &p1];

        // Test every pair (drop_a, drop_b) out of 6 shards!
        for drop_a in 0..6 {
            for drop_b in (drop_a + 1)..6 {
                let mut present: [Option<&[u8]>; 6] = [None; 6];
                for i in 0..6 {
                    if i != drop_a && i != drop_b {
                        present[i] = Some(all[i]);
                    }
                }
                let mut r0 = [0u8; 16];
                let mut r1 = [0u8; 16];
                let mut r2 = [0u8; 16];
                let mut r3 = [0u8; 16];
                let mut out: [&mut [u8]; 4] = [&mut r0, &mut r1, &mut r2, &mut r3];
                reconstruct_stripe(4, 2, &present, &mut out).unwrap();
                assert_eq!(r0, d0);
                assert_eq!(r1, d1);
                assert_eq!(r2, d2);
                assert_eq!(r3, d3);
            }
        }
    }
}
