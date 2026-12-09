/// Lightweight zero-dependency ISO/IEC 18004 Byte-mode QR Code encoder (Versions 1..=6, EC Level M).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QrMatrix {
    pub size: usize,
    pub modules: Vec<bool>,
}

impl QrMatrix {
    #[inline]
    pub fn get(&self, r: usize, c: usize) -> bool {
        self.modules[r * self.size + c]
    }
}

pub fn build_join_qr_payload(code: &str, pin: &str, coord_url: &str, default_coord_url: &str) -> String {
    let digits: String = code.chars().filter(|c| c.is_ascii_digit()).collect();
    let pin_clean = pin.trim();
    let mut s = if pin_clean.is_empty() {
        format!("lantern://join?c={digits}")
    } else {
        format!("lantern://join?c={digits}&p={}", pct_encode_qr(pin_clean))
    };
    let cu = coord_url.trim().trim_end_matches('/');
    let def = default_coord_url.trim().trim_end_matches('/');
    if !cu.is_empty() && cu != def {
        s.push_str("&u=");
        s.push_str(&pct_encode_qr(cu));
    }
    s
}

fn pct_encode_qr(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for b in raw.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(*b, b'-' | b'_' | b'.' | b'~') {
            out.push(*b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

#[derive(Clone, Copy)]
struct VersionSpec {
    version: usize,
    max_bytes: usize,
    data_per_block: usize,
    ec_per_block: usize,
    num_blocks: usize,
    align_pos: usize,
}

const SPECS_M: &[VersionSpec] = &[
    VersionSpec { version: 1, max_bytes: 14, data_per_block: 16, ec_per_block: 10, num_blocks: 1, align_pos: 0 },
    VersionSpec { version: 2, max_bytes: 26, data_per_block: 28, ec_per_block: 16, num_blocks: 1, align_pos: 18 },
    VersionSpec { version: 3, max_bytes: 42, data_per_block: 44, ec_per_block: 26, num_blocks: 1, align_pos: 22 },
    VersionSpec { version: 4, max_bytes: 62, data_per_block: 32, ec_per_block: 18, num_blocks: 2, align_pos: 26 },
    VersionSpec { version: 5, max_bytes: 84, data_per_block: 43, ec_per_block: 24, num_blocks: 2, align_pos: 30 },
    VersionSpec { version: 6, max_bytes: 106, data_per_block: 27, ec_per_block: 16, num_blocks: 4, align_pos: 34 },
];

#[inline]
fn gf_mul(mut a: u8, mut b: u8) -> u8 {
    let mut r = 0u8;
    for _ in 0..8 {
        if (b & 1) != 0 {
            r ^= a;
        }
        let hi = (a & 0x80) != 0;
        a <<= 1;
        if hi {
            a ^= 0x1D;
        }
        b >>= 1;
    }
    r
}

fn rs_generator(ec_len: usize) -> Vec<u8> {
    let mut g = vec![0u8; ec_len];
    g[ec_len - 1] = 1;
    let mut root = 1u8;
    for _ in 0..ec_len {
        for j in 0..ec_len {
            g[j] = gf_mul(g[j], root);
            if j + 1 < ec_len {
                g[j] ^= g[j + 1];
            }
        }
        root = gf_mul(root, 2);
    }
    g
}

fn rs_remainder(data: &[u8], ec_len: usize) -> Vec<u8> {
    let gen = rs_generator(ec_len);
    let mut rem = vec![0u8; ec_len];
    for &b in data {
        let factor = b ^ rem[0];
        rem.copy_within(1..ec_len, 0);
        rem[ec_len - 1] = 0;
        for j in 0..ec_len {
            rem[j] ^= gf_mul(gen[j], factor);
        }
    }
    rem
}

fn push_bits(bits: &mut Vec<u8>, val: u32, len: usize) {
    for i in (0..len).rev() {
        bits.push(((val >> i) & 1) as u8);
    }
}

fn build_codewords(payload: &[u8], spec: VersionSpec) -> Vec<u8> {
    let total_data = spec.data_per_block * spec.num_blocks;
    let mut bits = Vec::with_capacity(total_data * 8);
    push_bits(&mut bits, 0b0100, 4); // Byte mode
    push_bits(&mut bits, payload.len() as u32, 8);
    for &b in payload {
        push_bits(&mut bits, b as u32, 8);
    }
    let cap_bits = total_data * 8;
    let term = (cap_bits - bits.len()).min(4);
    for _ in 0..term {
        bits.push(0);
    }
    while bits.len() % 8 != 0 {
        bits.push(0);
    }
    let mut data_cw = Vec::with_capacity(total_data);
    for chunk in bits.chunks_exact(8) {
        let mut b = 0u8;
        for &bit in chunk {
            b = (b << 1) | bit;
        }
        data_cw.push(b);
    }
    let mut pad = 0usize;
    while data_cw.len() < total_data {
        data_cw.push(if pad % 2 == 0 { 0xEC } else { 0x11 });
        pad += 1;
    }

    let mut data_blocks = Vec::with_capacity(spec.num_blocks);
    let mut ec_blocks = Vec::with_capacity(spec.num_blocks);
    for blk in 0..spec.num_blocks {
        let start = blk * spec.data_per_block;
        let slice = &data_cw[start..start + spec.data_per_block];
        ec_blocks.push(rs_remainder(slice, spec.ec_per_block));
        data_blocks.push(slice);
    }

    let mut out = Vec::with_capacity(total_data + spec.ec_per_block * spec.num_blocks);
    for i in 0..spec.data_per_block {
        for b in &data_blocks {
            out.push(b[i]);
        }
    }
    for i in 0..spec.ec_per_block {
        for e in &ec_blocks {
            out.push(e[i]);
        }
    }
    out
}

fn draw_finder(grid: &mut [bool], is_func: &mut [bool], size: usize, r0: usize, c0: usize) {
    for dr in -1isize..=7 {
        for dc in -1isize..=7 {
            let rr = r0 as isize + dr;
            let cc = c0 as isize + dc;
            if rr < 0 || cc < 0 || rr >= size as isize || cc >= size as isize {
                continue;
            }
            let r = rr as usize;
            let c = cc as usize;
            let dark = if dr < 0 || dr > 6 || dc < 0 || dc > 6 {
                false
            } else {
                dr == 0 || dr == 6 || dc == 0 || dc == 6 || ((2..=4).contains(&dr) && (2..=4).contains(&dc))
            };
            grid[r * size + c] = dark;
            is_func[r * size + c] = true;
        }
    }
}

fn draw_alignment(grid: &mut [bool], is_func: &mut [bool], size: usize, cr: usize, cc: usize) {
    for dr in -2isize..=2 {
        for dc in -2isize..=2 {
            let r = (cr as isize + dr) as usize;
            let c = (cc as isize + dc) as usize;
            let dark = dr.abs() == 2 || dc.abs() == 2 || (dr == 0 && dc == 0);
            grid[r * size + c] = dark;
            is_func[r * size + c] = true;
        }
    }
}

fn draw_function_patterns(grid: &mut [bool], is_func: &mut [bool], spec: VersionSpec, size: usize) {
    draw_finder(grid, is_func, size, 0, 0);
    draw_finder(grid, is_func, size, 0, size - 7);
    draw_finder(grid, is_func, size, size - 7, 0);

    if spec.align_pos > 0 {
        draw_alignment(grid, is_func, size, spec.align_pos, spec.align_pos);
    }

    for i in 8..size - 8 {
        let dark = i % 2 == 0;
        grid[6 * size + i] = dark;
        is_func[6 * size + i] = true;
        grid[i * size + 6] = dark;
        is_func[i * size + 6] = true;
    }

    // Reserve format areas + dark module
    for i in 0..=8 {
        if i != 6 {
            is_func[8 * size + i] = true;
            is_func[i * size + 8] = true;
        }
    }
    for i in (size - 8)..size {
        is_func[8 * size + i] = true;
    }
    for i in (size - 7)..size {
        is_func[i * size + 8] = true;
    }
    grid[(size - 8) * size + 8] = true;
    is_func[(size - 8) * size + 8] = true;
}

fn draw_codewords(grid: &mut [bool], is_func: &[bool], size: usize, codewords: &[u8]) {
    let mut bit_idx = 0usize;
    let total_bits = codewords.len() * 8;
    let mut right = (size as isize) - 1;
    while right >= 1 {
        if right == 6 {
            right = 5;
        }
        let upward = (((size as isize - 1 - right) / 2) % 2) == 0;
        for step in 0..size {
            let r = if upward { size - 1 - step } else { step };
            for dx in 0..2 {
                let c = (right as usize) - dx;
                if !is_func[r * size + c] && bit_idx < total_bits {
                    let b = (codewords[bit_idx / 8] >> (7 - (bit_idx % 8))) & 1;
                    grid[r * size + c] = b != 0;
                    bit_idx += 1;
                }
            }
        }
        right -= 2;
    }
}

fn draw_format_bits(grid: &mut [bool], size: usize, mask: u32) {
    // EC Level M = 0b00
    let data = mask & 0x07;
    let mut rem = data << 10;
    for i in (10..=14).rev() {
        if ((rem >> i) & 1) != 0 {
            rem ^= 0x537 << (i - 10);
        }
    }
    let fmt = ((data << 10) | rem) ^ 0x5412;

    let bit = |k: u32| ((fmt >> k) & 1) != 0;
    // Top-left horizontal (row 8, cols 0,1,2,3,4,5,7,8 -> bits 14..7)
    let tl_cols = [0usize, 1, 2, 3, 4, 5, 7, 8];
    for (idx, &c) in tl_cols.iter().enumerate() {
        grid[8 * size + c] = bit(14 - idx as u32);
    }
    // Top-left vertical (col 8, rows 7,5,4,3,2,1,0 -> bits 6..0)
    let tl_rows = [7usize, 5, 4, 3, 2, 1, 0];
    for (idx, &r) in tl_rows.iter().enumerate() {
        grid[r * size + 8] = bit(6 - idx as u32);
    }
    // Bottom-left vertical (col 8, rows size-1..size-7 -> bits 14..8)
    for i in 0..7 {
        grid[(size - 1 - i) * size + 8] = bit(14 - i as u32);
    }
    // Top-right horizontal (row 8, cols size-8..size-1 -> bits 7..0)
    for i in 0..8 {
        grid[8 * size + (size - 8 + i)] = bit(7 - i as u32);
    }
}

fn mask_bit(mask: u32, r: usize, c: usize) -> bool {
    match mask {
        0 => (r + c) % 2 == 0,
        1 => r % 2 == 0,
        2 => c % 3 == 0,
        3 => (r + c) % 3 == 0,
        4 => ((r / 2) + (c / 3)) % 2 == 0,
        5 => ((r * c) % 2 + (r * c) % 3) == 0,
        6 => (((r * c) % 2 + (r * c) % 3) % 2) == 0,
        _ => (((r + c) % 2 + (r * c) % 3) % 2) == 0,
    }
}

fn penalty_score(grid: &[bool], size: usize) -> i32 {
    let mut score = 0i32;
    // N1: 5+ same-color consecutive modules in row / col
    for r in 0..size {
        let mut run = 1i32;
        let mut prev = grid[r * size];
        for c in 1..size {
            let cur = grid[r * size + c];
            if cur == prev {
                run += 1;
                if run == 5 {
                    score += 3;
                } else if run > 5 {
                    score += 1;
                }
            } else {
                prev = cur;
                run = 1;
            }
        }
    }
    for c in 0..size {
        let mut run = 1i32;
        let mut prev = grid[c];
        for r in 1..size {
            let cur = grid[r * size + c];
            if cur == prev {
                run += 1;
                if run == 5 {
                    score += 3;
                } else if run > 5 {
                    score += 1;
                }
            } else {
                prev = cur;
                run = 1;
            }
        }
    }
    // N2: 2x2 blocks
    for r in 0..size - 1 {
        for c in 0..size - 1 {
            let v = grid[r * size + c];
            if grid[r * size + c + 1] == v
                && grid[(r + 1) * size + c] == v
                && grid[(r + 1) * size + c + 1] == v
            {
                score += 3;
            }
        }
    }
    // N3: 1:1:3:1:1 finder-like patterns + 4 light padding
    let pat_a = [true, false, true, true, true, false, true, false, false, false, false];
    let pat_b = [false, false, false, false, true, false, true, true, true, false, true];
    for r in 0..size {
        if size >= 11 {
            for c in 0..=size - 11 {
                let matches_a = (0..11).all(|k| grid[r * size + c + k] == pat_a[k]);
                let matches_b = (0..11).all(|k| grid[r * size + c + k] == pat_b[k]);
                if matches_a || matches_b {
                    score += 40;
                }
            }
        }
    }
    for c in 0..size {
        if size >= 11 {
            for r in 0..=size - 11 {
                let matches_a = (0..11).all(|k| grid[(r + k) * size + c] == pat_a[k]);
                let matches_b = (0..11).all(|k| grid[(r + k) * size + c] == pat_b[k]);
                if matches_a || matches_b {
                    score += 40;
                }
            }
        }
    }
    // N4: dark ratio balance
    let dark = grid.iter().filter(|&&m| m).count() as i32;
    let total = (size * size) as i32;
    let pct = (dark * 100) / total;
    let diff = ((pct - 50).abs()) / 5;
    score + diff * 10
}

pub fn encode_qr(data: &str) -> Option<QrMatrix> {
    let bytes = data.as_bytes();
    let spec = SPECS_M.iter().copied().find(|s| bytes.len() <= s.max_bytes)?;
    let size = 17 + 4 * spec.version;
    let cw = build_codewords(bytes, spec);

    let mut base = vec![false; size * size];
    let mut is_func = vec![false; size * size];
    draw_function_patterns(&mut base, &mut is_func, spec, size);
    draw_codewords(&mut base, &is_func, size, &cw);

    let mut best_score = i32::MAX;
    let mut best_grid = Vec::new();
    for mask in 0..8u32 {
        let mut candidate = base.clone();
        for r in 0..size {
            for c in 0..size {
                if !is_func[r * size + c] && mask_bit(mask, r, c) {
                    candidate[r * size + c] = !candidate[r * size + c];
                }
            }
        }
        draw_format_bits(&mut candidate, size, mask);
        let sc = penalty_score(&candidate, size);
        if sc < best_score {
            best_score = sc;
            best_grid = candidate;
        }
    }

    Some(QrMatrix {
        size,
        modules: best_grid,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_lantern_join_uri_and_places_finders() {
        let payload = build_join_qr_payload(
            "805230375",
            "4740",
            "https://lantern-coord-edge.khaihoang004.workers.dev",
            "https://lantern-coord-edge.khaihoang004.workers.dev",
        );
        assert_eq!(payload, "lantern://join?c=805230375&p=4740");
        let qr = encode_qr(&payload).expect("Version 2..3 QR expected");
        assert!(qr.size == 25 || qr.size == 29, "unexpected size {}", qr.size);
        // Top-left 7x7 finder corners + dark center
        assert!(qr.get(0, 0));
        assert!(qr.get(0, 6));
        assert!(qr.get(6, 0));
        assert!(qr.get(3, 3));
        assert!(!qr.get(1, 1));
        // Dark module
        assert!(qr.get(qr.size - 8, 8));
    }

    #[test]
    fn encodes_custom_coord_uri_up_to_version6() {
        let payload = build_join_qr_payload(
            "515 737 209",
            "1234",
            "https://custom.coord.example:8443",
            "https://lantern-coord-edge.khaihoang004.workers.dev",
        );
        assert!(payload.contains("c=515737209&p=1234&u=https"));
        let qr = encode_qr(&payload).expect("QR up to V6");
        assert!(qr.size >= 29 && qr.size <= 41);
    }
}
