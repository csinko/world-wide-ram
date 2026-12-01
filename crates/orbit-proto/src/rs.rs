//! Systematic GF(2^8) Reed-Solomon erasure coding over a Cauchy matrix.
//!
//! Uses primitive polynomial `x^8 + x^4 + x^3 + x^2 + 1` (0x11D). Every square
//! submatrix of a Cauchy matrix over GF(2^8) is invertible, so any `k` surviving
//! shards out of `k + m` reconstruct the original `k` data shards exactly.

pub const MAX_SHARDS: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RsError {
    InvalidParams,
    LengthMismatch,
    TooManyMissing,
    SingularMatrix,
}

/// Multiply two elements in GF(2^8) modulo `x^8 + x^4 + x^3 + x^2 + 1`.
#[inline]
fn gf_mul(mut a: u8, mut b: u8) -> u8 {
    let mut product = 0u8;
    for _ in 0..8 {
        if (b & 1) != 0 {
            product ^= a;
        }
        let carry = a & 0x80;
        a <<= 1;
        if carry != 0 {
            a ^= 0x1D;
        }
        b >>= 1;
    }
    product
}

fn gf_pow(mut base: u8, mut exp: u8) -> u8 {
    let mut acc = 1u8;
    while exp > 0 {
        if (exp & 1) != 0 {
            acc = gf_mul(acc, base);
        }
        base = gf_mul(base, base);
        exp >>= 1;
    }
    acc
}

/// Multiplicative inverse in GF(2^8): by Fermat's little theorem, `a^-1 = a^254`.
#[inline]
fn gf_inv(a: u8) -> u8 {
    debug_assert!(a != 0);
    gf_pow(a, 254)
}

/// Entry `(row, col)` of the systematic `(k + m) x k` encoding matrix.
///
/// Rows `0..k` form the `k x k` identity matrix; parity rows `k..k+m` use the
/// Cauchy construction `1 / (row ^ col)`, which is non-zero and invertible for
/// any `k + m <= MAX_SHARDS < 256`.
#[inline]
fn cauchy_entry(row: usize, col: usize, k: usize) -> u8 {
    if row < k {
        if row == col {
            1
        } else {
            0
        }
    } else {
        gf_inv((row as u8) ^ (col as u8))
    }
}

/// Generate `m` parity shards from `k` equal-length data shards.
pub fn encode_stripe(data: &[&[u8]], parity: &mut [&mut [u8]]) -> Result<(), RsError> {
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
        p_out.fill(0);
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

/// Reconstruct all `k` data shards from any `>= k` surviving shards in `present[0..k+m]`.
///
/// Returns the number of missing data shards that were mathematically healed.
pub fn reconstruct_stripe(
    k: usize,
    m: usize,
    present: &[Option<&[u8]>],
    out_data: &mut [&mut [u8]],
) -> Result<usize, RsError> {
    if k == 0 || k + m > MAX_SHARDS || present.len() != k + m || out_data.len() != k {
        return Err(RsError::InvalidParams);
    }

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

    // Fast path: all `k` data shards arrived without loss.
    if missing_data == 0 {
        for i in 0..k {
            out_data[i].copy_from_slice(present[i].unwrap());
        }
        return Ok(0);
    }

    // Assemble the `k x k` submatrix of surviving rows and invert via Gauss-Jordan.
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

    // Apply the inverted submatrix to the `k` surviving shards.
    for r in 0..k {
        out_data[r].fill(0);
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

    /// The two parity rows of the 4+2 encoding matrix, as quoted in the media fact sheet: encoding a unit
    /// byte in data shard `c` yields column `c` of each parity row.
    #[test]
    fn parity_rows_4_plus_2() {
        let mut rows = [[0u8; 4]; 2];
        for c in 0..4 {
            let mut d = [[0u8; 1]; 4];
            d[c][0] = 1;
            let (mut p0, mut p1) = ([0u8; 1], [0u8; 1]);
            let data: [&[u8]; 4] = [&d[0], &d[1], &d[2], &d[3]];
            encode_stripe(&data, &mut [&mut p0[..], &mut p1[..]]).unwrap();
            rows[0][c] = p0[0];
            rows[1][c] = p1[0];
        }
        assert_eq!(rows, [[0x47, 0xa7, 0x7a, 0xba], [0xa7, 0x47, 0xba, 0x7a]]);
    }

    #[test]
    fn heals_any_two_dropped_shards_out_of_six() {
        let d0 = *b"HELLO_ATLANTIC!!";
        let d1 = *b"TOKYO_PHOTON_RAM";
        let d2 = *b"SYDNEY_FIBER_007";
        let d3 = *b"ZERO_LOCAL_MEM!!";
        let mut p0 = [0u8; 16];
        let mut p1 = [0u8; 16];

        encode_stripe(&[&d0, &d1, &d2, &d3], &mut [&mut p0, &mut p1]).unwrap();

        let all: [&[u8]; 6] = [&d0, &d1, &d2, &d3, &p0, &p1];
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
                reconstruct_stripe(4, 2, &present, &mut [&mut r0, &mut r1, &mut r2, &mut r3])
                    .unwrap();
                assert_eq!([r0, r1, r2, r3], [d0, d1, d2, d3]);
            }
        }
    }

    #[test]
    fn returns_error_when_more_than_m_shards_are_missing() {
        let d0 = [1u8; 8];
        let present = [
            Some(&d0[..]),
            Some(&d0[..]),
            Some(&d0[..]),
            None,
            None,
            None,
        ];
        let mut out = [[0u8; 8]; 4];
        let [o0, o1, o2, o3] = &mut out;
        let err = reconstruct_stripe(4, 2, &present, &mut [o0, o1, o2, o3]).unwrap_err();
        assert_eq!(err, RsError::TooManyMissing);
    }
}
