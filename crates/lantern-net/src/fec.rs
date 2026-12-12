use std::sync::OnceLock;

pub const MAX_DATA_SHARDS: usize = 128;
pub const MAX_PARITY_SHARDS: usize = 32;
pub const FEC_SUBHDR_LEN: usize = 6; // [m: u8, _reserved: u8, orig_len: u32 LE]

struct GfTables {
    exp: [u8; 512],
    log: [u8; 256],
    inv: [u8; 256],
    mul: Box<[[u8; 256]; 256]>,
}

static GF: OnceLock<GfTables> = OnceLock::new();

fn gf_tables() -> &'static GfTables {
    GF.get_or_init(|| {
        let mut exp = [0u8; 512];
        let mut log = [0u8; 256];
        let mut x: u16 = 1;
        for i in 0..255usize {
            exp[i] = x as u8;
            exp[i + 255] = x as u8;
            log[x as usize] = i as u8;
            x <<= 1;
            if (x & 0x100) != 0 {
                x ^= 0x11D; // x^8 + x^4 + x^3 + x^2 + 1
            }
        }
        exp[510] = exp[0];
        exp[511] = exp[1];
        let mut inv = [0u8; 256];
        for a in 1..=255usize {
            inv[a] = exp[255 - log[a] as usize];
        }
        let mut mul = Box::new([[0u8; 256]; 256]);
        for c in 1..=255usize {
            let log_c = log[c] as usize;
            for v in 1..=255usize {
                mul[c][v] = exp[log_c + log[v] as usize];
            }
        }
        GfTables { exp, log, inv, mul }
    })
}

#[inline]
fn gf_mul(t: &GfTables, a: u8, b: u8) -> u8 {
    if a == 0 || b == 0 {
        0
    } else {
        t.exp[t.log[a as usize] as usize + t.log[b as usize] as usize]
    }
}

#[inline]
fn cauchy_entry(t: &GfTables, parity_idx: usize, data_idx: usize, m: usize) -> u8 {
    // x_i = parity_idx in 0..m, y_j = m + data_idx in m..m+k (m+k <= 160 <= 255 -> distinct!)
    t.inv[((parity_idx as u8) ^ ((m + data_idx) as u8)) as usize]
}

fn mul_slice_xor(t: &GfTables, dst: &mut [u8], src: &[u8], coeff: u8) {
    if coeff == 0 || dst.is_empty() || src.is_empty() {
        return;
    }
    let len = dst.len().min(src.len());
    if coeff == 1 {
        for i in 0..len {
            dst[i] ^= src[i];
        }
        return;
    }
    let row = &t.mul[coeff as usize];
    for i in 0..len {
        dst[i] ^= row[src[i] as usize];
    }
}

/// Computes the adaptive number of RS parity shards for a frame given its data chunk count `k`,
/// adaptive `fec_pct` (0..=35), and frame importance (`is_keyframe`, `is_audio`).
pub fn parity_count_for_frame(
    k: usize,
    fec_pct: u8,
    is_keyframe: bool,
    is_audio: bool,
) -> usize {
    if fec_pct == 0 || k == 0 || k > MAX_DATA_SHARDS {
        return 0;
    }
    if is_audio && k == 1 {
        // Opus already uses in-band FEC / fast PLC; duplicating every 5ms audio packet doubles audio bandwidth.
        return 0;
    }
    if !is_keyframe && k <= 2 && fec_pct <= 15 {
        return 0;
    }
    let mut raw = (k * fec_pct as usize).div_ceil(100);
    if is_keyframe {
        raw = raw.max(2);
    }
    raw.clamp(1, MAX_PARITY_SHARDS)
}

/// Encodes `m` Reed-Solomon parity shards (over `GF(2^8)`) of `shard_len` bytes each.
pub fn rs_encode_parity(data_chunks: &[&[u8]], shard_len: usize, m: usize) -> Vec<Vec<u8>> {
    let k = data_chunks.len();
    if k == 0 || k > MAX_DATA_SHARDS || m == 0 || m > MAX_PARITY_SHARDS || shard_len == 0 {
        return Vec::new();
    }
    let t = gf_tables();
    let mut parities = vec![vec![0u8; shard_len]; m];
    for (p, parity_buf) in parities.iter_mut().enumerate() {
        for (d_idx, chunk) in data_chunks.iter().enumerate() {
            let coeff = cauchy_entry(t, p, d_idx, m);
            let n = chunk.len().min(shard_len);
            mul_slice_xor(t, &mut parity_buf[..n], &chunk[..n], coeff);
        }
    }
    parities
}

/// Recovers missing data shards via `GF(2^8)` Cauchy matrix Gauss-Jordan inversion and assembles
/// the original contiguous frame payload truncated to `orig_len`.
pub fn rs_recover_frame(
    data_chunks: &[Option<Vec<u8>>],
    parity_chunks: &[Option<Vec<u8>>],
    k: usize,
    m: usize,
    orig_len: usize,
) -> Option<Vec<u8>> {
    if k == 0
        || k > MAX_DATA_SHARDS
        || m == 0
        || m > MAX_PARITY_SHARDS
        || data_chunks.len() != k
        || parity_chunks.len() < m
    {
        return None;
    }

    let missing: Vec<usize> = (0..k).filter(|&i| data_chunks[i].is_none()).collect();
    if missing.is_empty() {
        let mut out = Vec::with_capacity(orig_len);
        for ch in data_chunks.iter().flatten() {
            out.extend_from_slice(ch);
        }
        if out.len() < orig_len {
            return None;
        }
        out.truncate(orig_len);
        return Some(out);
    }

    let avail_parities: Vec<usize> = (0..m).filter(|&p| parity_chunks[p].is_some()).collect();
    if avail_parities.len() < missing.len() {
        return None;
    }

    let shard_len = avail_parities
        .iter()
        .filter_map(|&p| parity_chunks[p].as_ref().map(|v| v.len()))
        .chain(data_chunks.iter().flatten().map(|v| v.len()))
        .max()
        .unwrap_or(0);
    if shard_len == 0 || shard_len.saturating_mul(k) < orig_len {
        return None;
    }

    let t = gf_tables();
    let e = missing.len();
    let used_p = &avail_parities[..e];

    // Subtract known data shards from selected parity shards -> right-hand side `b[u]`
    let mut b = Vec::with_capacity(e);
    for &p in used_p {
        let mut rhs = parity_chunks[p].as_ref()?.clone();
        rhs.resize(shard_len, 0);
        for (j, ch_opt) in data_chunks.iter().enumerate() {
            if let Some(chunk) = ch_opt {
                let coeff = cauchy_entry(t, p, j, m);
                let n = chunk.len().min(shard_len);
                mul_slice_xor(t, &mut rhs[..n], &chunk[..n], coeff);
            }
        }
        b.push(rhs);
    }

    // Invert e x e Cauchy submatrix A[u][v] = cauchy_entry(used_p[u], missing[v], m)
    let mut mat = vec![vec![0u8; e]; e];
    let mut inv_mat = vec![vec![0u8; e]; e];
    for u in 0..e {
        inv_mat[u][u] = 1;
        for v in 0..e {
            mat[u][v] = cauchy_entry(t, used_p[u], missing[v], m);
        }
    }

    for col in 0..e {
        let pivot_row = (col..e).find(|&r| mat[r][col] != 0)?;
        if pivot_row != col {
            mat.swap(col, pivot_row);
            inv_mat.swap(col, pivot_row);
        }
        let inv_piv = t.inv[mat[col][col] as usize];
        if inv_piv == 0 {
            return None;
        }
        if inv_piv != 1 {
            for c in 0..e {
                mat[col][c] = gf_mul(t, mat[col][c], inv_piv);
                inv_mat[col][c] = gf_mul(t, inv_mat[col][c], inv_piv);
            }
        }
        for r in 0..e {
            if r == col {
                continue;
            }
            let factor = mat[r][col];
            if factor != 0 {
                for c in 0..e {
                    let mv = mat[col][c];
                    let iv = inv_mat[col][c];
                    mat[r][c] ^= gf_mul(t, factor, mv);
                    inv_mat[r][c] ^= gf_mul(t, factor, iv);
                }
            }
        }
    }

    // Reconstruct each missing shard: rec[v] = sum_u inv_mat[v][u] * b[u]
    let mut rec = vec![vec![0u8; shard_len]; e];
    for v in 0..e {
        for u in 0..e {
            mul_slice_xor(t, &mut rec[v], &b[u], inv_mat[v][u]);
        }
    }

    let mut out = Vec::with_capacity(k * shard_len);
    for j in 0..k {
        if let Some(chunk) = &data_chunks[j] {
            out.extend_from_slice(chunk);
            if j + 1 < k && chunk.len() < shard_len {
                out.resize(out.len() + (shard_len - chunk.len()), 0);
            }
        } else {
            let pos = missing.iter().position(|&idx| idx == j)?;
            out.extend_from_slice(&rec[pos]);
        }
    }
    if out.len() < orig_len {
        return None;
    }
    out.truncate(orig_len);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gf256_field_axioms_and_inverses() {
        let t = gf_tables();
        for a in 1..=255u8 {
            assert_ne!(t.inv[a as usize], 0);
            assert_eq!(gf_mul(t, a, t.inv[a as usize]), 1);
        }
        assert_eq!(gf_mul(t, 0, 123), 0);
        assert_eq!(gf_mul(t, 123, 0), 0);
        assert_eq!(gf_mul(t, 0x57, 0x83), gf_mul(t, 0x83, 0x57));
    }

    #[test]
    fn rs_recovers_any_missing_data_shards_including_short_last_chunk() {
        // 5000 bytes -> chunks of 1160 bytes: k=5 (4 * 1160 + 360 = 5000)
        let orig: Vec<u8> = (0..5000).map(|i| ((i * 37 + 11) % 251) as u8).collect();
        let chunks: Vec<&[u8]> = orig.chunks(1160).collect();
        let k = chunks.len();
        assert_eq!(k, 5);
        let m = 2;
        let parities = rs_encode_parity(&chunks, 1160, m);
        assert_eq!(parities.len(), m);

        // Drop EVERY possible pair of shards (including last short shard + middle shard)
        for drop1 in 0..(k + m) {
            for drop2 in (drop1 + 1)..(k + m) {
                let mut d_recv: Vec<Option<Vec<u8>>> =
                    chunks.iter().map(|c| Some(c.to_vec())).collect();
                let mut p_recv: Vec<Option<Vec<u8>>> =
                    parities.iter().map(|p| Some(p.clone())).collect();
                for d in [drop1, drop2] {
                    if d < k {
                        d_recv[d] = None;
                    } else {
                        p_recv[d - k] = None;
                    }
                }
                let recovered = rs_recover_frame(&d_recv, &p_recv, k, m, orig.len())
                    .expect("should recover any 2 missing shards");
                assert_eq!(recovered, orig);
            }
        }
    }

    #[test]
    fn rs_recovers_single_chunk_frame_from_parity_alone() {
        let orig = b"opus-audio-frame-single-packet-payload".to_vec();
        let chunks = vec![orig.as_slice()];
        let parities = rs_encode_parity(&chunks, orig.len(), 1);
        let recovered = rs_recover_frame(&[None], &[Some(parities[0].clone())], 1, 1, orig.len())
            .expect("k=1 m=1 should recover from parity alone");
        assert_eq!(recovered, orig);
    }

    #[test]
    fn rs_recovers_large_idr_frame_64_chunks_with_burst_loss() {
        let orig_len = 63 * 1160 + 512;
        let orig: Vec<u8> = (0..orig_len).map(|i| ((i * 13 + 7) % 253) as u8).collect();
        let chunks: Vec<&[u8]> = orig.chunks(1160).collect();
        let k = chunks.len();
        assert_eq!(k, 64);
        let m = parity_count_for_frame(k, 25, true, false);
        assert_eq!(m, 16);
        let parities = rs_encode_parity(&chunks, 1160, m);

        // Simulate burst loss dropping 10 consecutive chunks + 6 scattered chunks (= 16 missing)
        let mut d_recv: Vec<Option<Vec<u8>>> = chunks.iter().map(|c| Some(c.to_vec())).collect();
        for idx in (10..20).chain([0, 3, 25, 40, 55, 63]) {
            d_recv[idx] = None;
        }
        let p_recv: Vec<Option<Vec<u8>>> = parities.into_iter().map(Some).collect();
        let recovered = rs_recover_frame(&d_recv, &p_recv, k, m, orig.len())
            .expect("RS(64,16) should recover 16 lost shards");
        assert_eq!(recovered, orig);
    }
}
