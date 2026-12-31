//! Pure-Rust ISO/IEC 18004 QR Code encoder (Byte mode, Error Correction Level M, Versions 1..=10).
//! Zero external dependencies; produces standard scannable QR matrices for URLs and UTF-8 payloads.

#[derive(Debug, Clone)]
pub struct QrMatrix {
    pub size: usize,
    pub modules: Vec<bool>,
}

impl QrMatrix {
    pub fn get(&self, x: usize, y: usize) -> bool {
        self.modules[y * self.size + x]
    }
}

struct VersionSpec {
    version: usize,
    /// Total data codewords at Error Correction Level M.
    data_cw: usize,
    /// EC codewords per block.
    ec_per_block: usize,
    /// (num_blocks_group1, data_cw_group1, num_blocks_group2, data_cw_group2)
    blocks: (usize, usize, usize, usize),
    /// Alignment pattern center coordinates (empty for V1).
    align: &'static [usize],
}

// Standard ISO/IEC 18004 Table 9 specs for Error Correction Level M (Versions 1..=10).
const SPECS_M: &[VersionSpec] = &[
    VersionSpec { version: 1, data_cw: 16, ec_per_block: 10, blocks: (1, 16, 0, 0), align: &[] },
    VersionSpec { version: 2, data_cw: 28, ec_per_block: 16, blocks: (1, 28, 0, 0), align: &[6, 18] },
    VersionSpec { version: 3, data_cw: 44, ec_per_block: 26, blocks: (1, 44, 0, 0), align: &[6, 22] },
    VersionSpec { version: 4, data_cw: 64, ec_per_block: 18, blocks: (2, 32, 0, 0), align: &[6, 26] },
    VersionSpec { version: 5, data_cw: 86, ec_per_block: 24, blocks: (2, 43, 0, 0), align: &[6, 30] },
    VersionSpec { version: 6, data_cw: 108, ec_per_block: 16, blocks: (4, 27, 0, 0), align: &[6, 34] },
    VersionSpec { version: 7, data_cw: 124, ec_per_block: 18, blocks: (4, 31, 0, 0), align: &[6, 22, 38] },
    VersionSpec { version: 8, data_cw: 154, ec_per_block: 22, blocks: (2, 38, 2, 39), align: &[6, 24, 42] },
    VersionSpec { version: 9, data_cw: 182, ec_per_block: 22, blocks: (3, 36, 2, 37), align: &[6, 26, 46] },
    VersionSpec { version: 10, data_cw: 216, ec_per_block: 26, blocks: (4, 43, 1, 44), align: &[6, 28, 50] },
];

pub fn encode(data: &str) -> Result<QrMatrix, String> {
    let bytes = data.as_bytes();
    let spec = SPECS_M
        .iter()
        .find(|s| {
            let count_bits = if s.version <= 9 { 8 } else { 16 };
            let header_bits = 4 + count_bits;
            header_bits + bytes.len() * 8 <= s.data_cw * 8
        })
        .ok_or_else(|| format!("qr payload too long ({} bytes, max 213 bytes)", bytes.len()))?;

    // 1. Encode data bitstream in Byte mode (0100).
    let mut bits: Vec<bool> = Vec::with_capacity(spec.data_cw * 8);
    push_bits(&mut bits, 0b0100, 4);
    let count_bits = if spec.version <= 9 { 8 } else { 16 };
    push_bits(&mut bits, bytes.len() as u32, count_bits);
    for &b in bytes {
        push_bits(&mut bits, b as u32, 8);
    }

    let capacity_bits = spec.data_cw * 8;
    let term_len = (capacity_bits - bits.len()).min(4);
    push_bits(&mut bits, 0, term_len);
    while bits.len() % 8 != 0 {
        bits.push(false);
    }

    let mut data_codewords: Vec<u8> = bits
        .chunks(8)
        .map(|ch| {
            let mut v = 0u8;
            for &bit in ch {
                v = (v << 1) | u8::from(bit);
            }
            v
        })
        .collect();

    let pad_bytes = [0xECu8, 0x11u8];
    let mut pi = 0usize;
    while data_codewords.len() < spec.data_cw {
        data_codewords.push(pad_bytes[pi & 1]);
        pi += 1;
    }

    // 2. Split into RS blocks, compute EC codewords, and interleave.
    let (g1_n, g1_len, g2_n, g2_len) = spec.blocks;
    let gen = rs_generator(spec.ec_per_block);
    let mut data_blocks: Vec<&[u8]> = Vec::with_capacity(g1_n + g2_n);
    let mut ec_blocks: Vec<Vec<u8>> = Vec::with_capacity(g1_n + g2_n);
    let mut offset = 0usize;
    for _ in 0..g1_n {
        let blk = &data_codewords[offset..offset + g1_len];
        offset += g1_len;
        ec_blocks.push(rs_remainder(blk, &gen));
        data_blocks.push(blk);
    }
    for _ in 0..g2_n {
        let blk = &data_codewords[offset..offset + g2_len];
        offset += g2_len;
        ec_blocks.push(rs_remainder(blk, &gen));
        data_blocks.push(blk);
    }

    let max_data_len = g1_len.max(g2_len);
    let mut final_cw = Vec::with_capacity(spec.data_cw + (g1_n + g2_n) * spec.ec_per_block);
    for i in 0..max_data_len {
        for blk in &data_blocks {
            if i < blk.len() {
                final_cw.push(blk[i]);
            }
        }
    }
    for i in 0..spec.ec_per_block {
        for ec in &ec_blocks {
            final_cw.push(ec[i]);
        }
    }

    // 3. Build function patterns and reserve format/version areas.
    let size = spec.version * 4 + 17;
    let mut modules = vec![false; size * size];
    let mut is_func = vec![false; size * size];

    place_finder(&mut modules, &mut is_func, size, 0, 0);
    place_finder(&mut modules, &mut is_func, size, size - 7, 0);
    place_finder(&mut modules, &mut is_func, size, 0, size - 7);

    // Alignment patterns
    for &ay in spec.align {
        for &ax in spec.align {
            let near_finder = (ax <= 8 && ay <= 8)
                || (ax >= size - 9 && ay <= 8)
                || (ax <= 8 && ay >= size - 9);
            if !near_finder {
                place_alignment(&mut modules, &mut is_func, size, ax, ay);
            }
        }
    }

    // Timing patterns
    for i in 8..(size - 8) {
        let dark = (i % 2) == 0;
        set_func(&mut modules, &mut is_func, size, i, 6, dark);
        set_func(&mut modules, &mut is_func, size, 6, i, dark);
    }

    // Dark module + reserve format info strips
    set_func(&mut modules, &mut is_func, size, 8, size - 8, true);
    reserve_format(&mut is_func, size);
    if spec.version >= 7 {
        place_version_info(&mut modules, &mut is_func, size, spec.version);
    }

    // 4. Place interleaved data bits in zigzag column pairs.
    place_data(&mut modules, &is_func, size, &final_cw);

    // 5. Evaluate all 8 masks and pick the lowest penalty score.
    let mut best_modules = modules.clone();
    let mut best_penalty = u32::MAX;
    for mask in 0..8u8 {
        let mut cand = modules.clone();
        apply_mask(&mut cand, &is_func, size, mask);
        place_format_info(&mut cand, size, mask);
        let pen = compute_penalty(&cand, size);
        if pen < best_penalty {
            best_penalty = pen;
            best_modules = cand;
        }
    }

    Ok(QrMatrix { size, modules: best_modules })
}

fn push_bits(out: &mut Vec<bool>, val: u32, len: usize) {
    for i in (0..len).rev() {
        out.push(((val >> i) & 1) != 0);
    }
}

fn gf_mul(mut x: u8, mut y: u8) -> u8 {
    let mut r = 0u8;
    for _ in 0..8 {
        if (y & 1) != 0 {
            r ^= x;
        }
        let hi = (x & 0x80) != 0;
        x <<= 1;
        if hi {
            x ^= 0x1d; // x^8 + x^4 + x^3 + x^2 + 1 (0x11d)
        }
        y >>= 1;
    }
    r
}

fn rs_generator(degree: usize) -> Vec<u8> {
    let mut poly = vec![0u8; degree];
    poly[degree - 1] = 1;
    let mut root = 1u8;
    for _ in 0..degree {
        for j in 0..degree {
            poly[j] = gf_mul(poly[j], root);
            if j + 1 < degree {
                poly[j] ^= poly[j + 1];
            }
        }
        root = gf_mul(root, 2);
    }
    poly
}

fn rs_remainder(data: &[u8], gen: &[u8]) -> Vec<u8> {
    let deg = gen.len();
    let mut rem = vec![0u8; deg];
    for &b in data {
        let factor = b ^ rem[0];
        rem.rotate_left(1);
        rem[deg - 1] = 0;
        for (r, &g) in rem.iter_mut().zip(gen.iter()) {
            *r ^= gf_mul(g, factor);
        }
    }
    rem
}

fn set_func(modules: &mut [bool], is_func: &mut [bool], size: usize, x: usize, y: usize, dark: bool) {
    modules[y * size + x] = dark;
    is_func[y * size + x] = true;
}

fn place_finder(modules: &mut [bool], is_func: &mut [bool], size: usize, ox: usize, oy: usize) {
    for dy in -1i32..=7 {
        for dx in -1i32..=7 {
            let x = ox as i32 + dx;
            let y = oy as i32 + dy;
            if x < 0 || y < 0 || x >= size as i32 || y >= size as i32 {
                continue;
            }
            let dist = (dx - 3).abs().max((dy - 3).abs());
            let dark = dist != 2 && dist != 4;
            set_func(modules, is_func, size, x as usize, y as usize, dark);
        }
    }
}

fn place_alignment(modules: &mut [bool], is_func: &mut [bool], size: usize, cx: usize, cy: usize) {
    for dy in -2i32..=2 {
        for dx in -2i32..=2 {
            let dist = dx.abs().max(dy.abs());
            let dark = dist != 1;
            set_func(modules, is_func, size, (cx as i32 + dx) as usize, (cy as i32 + dy) as usize, dark);
        }
    }
}

fn reserve_format(is_func: &mut [bool], size: usize) {
    for i in 0..9 {
        if i != 6 {
            is_func[8 * size + i] = true;
            is_func[i * size + 8] = true;
        }
    }
    for i in 0..8 {
        is_func[8 * size + (size - 1 - i)] = true;
        is_func[(size - 1 - i) * size + 8] = true;
    }
}

fn place_format_info(modules: &mut [bool], size: usize, mask: u8) {
    // Error correction level M format bits = 00.
    let data = (0b00u32 << 3) | (mask as u32 & 0b111);
    let mut rem = data;
    for _ in 0..10 {
        rem = (rem << 1) ^ (((rem >> 9) & 1) * 0x537);
    }
    let bits = ((data << 10) | rem) ^ 0x5412;

    // First copy around top-left finder
    for i in 0..6 {
        modules[i * size + 8] = ((bits >> i) & 1) != 0;
    }
    modules[7 * size + 8] = ((bits >> 6) & 1) != 0;
    modules[8 * size + 8] = ((bits >> 7) & 1) != 0;
    modules[8 * size + 7] = ((bits >> 8) & 1) != 0;
    for i in 9..15 {
        modules[8 * size + (14 - i)] = ((bits >> i) & 1) != 0;
    }

    // Second copy split across top-right and bottom-left finders
    for i in 0..8 {
        modules[8 * size + (size - 1 - i)] = ((bits >> i) & 1) != 0;
    }
    for i in 8..15 {
        modules[(size - 15 + i) * size + 8] = ((bits >> i) & 1) != 0;
    }
}

fn place_version_info(modules: &mut [bool], is_func: &mut [bool], size: usize, version: usize) {
    let mut rem = version as u32;
    for _ in 0..12 {
        rem = (rem << 1) ^ (((rem >> 11) & 1) * 0x1f25);
    }
    let bits = ((version as u32) << 12) | rem;
    for i in 0..18 {
        let dark = ((bits >> i) & 1) != 0;
        let a = size - 11 + (i % 3);
        let b = i / 3;
        set_func(modules, is_func, size, a, b, dark);
        set_func(modules, is_func, size, b, a, dark);
    }
}

fn place_data(modules: &mut [bool], is_func: &[bool], size: usize, codewords: &[u8]) {
    let total_bits = codewords.len() * 8;
    let mut bit_idx = 0usize;
    let mut right = size as i32 - 1;
    let mut upward = true;

    while right >= 1 {
        if right == 6 {
            right -= 1;
        }
        for step in 0..size {
            let y = if upward { size - 1 - step } else { step };
            for dx in 0..2 {
                let x = (right - dx) as usize;
                let idx = y * size + x;
                if !is_func[idx] {
                    let dark = if bit_idx < total_bits {
                        ((codewords[bit_idx >> 3] >> (7 - (bit_idx & 7))) & 1) != 0
                    } else {
                        false
                    };
                    modules[idx] = dark;
                    bit_idx += 1;
                }
            }
        }
        right -= 2;
        upward = !upward;
    }
}

fn apply_mask(modules: &mut [bool], is_func: &[bool], size: usize, mask: u8) {
    for y in 0..size {
        for x in 0..size {
            let idx = y * size + x;
            if is_func[idx] {
                continue;
            }
            let invert = match mask {
                0 => (x + y) % 2 == 0,
                1 => y % 2 == 0,
                2 => x % 3 == 0,
                3 => (x + y) % 3 == 0,
                4 => (y / 2 + x / 3) % 2 == 0,
                5 => (x * y) % 2 + (x * y) % 3 == 0,
                6 => ((x * y) % 2 + (x * y) % 3) % 2 == 0,
                _ => ((x + y) % 2 + (x * y) % 3) % 2 == 0,
            };
            if invert {
                modules[idx] = !modules[idx];
            }
        }
    }
}

fn compute_penalty(modules: &[bool], size: usize) -> u32 {
    let mut penalty = 0u32;

    // Rule 1: runs of 5+ same-color modules in rows and columns.
    for y in 0..size {
        let mut run_col = modules[y * size];
        let mut run_len = 1u32;
        for x in 1..size {
            let c = modules[y * size + x];
            if c == run_col {
                run_len += 1;
            } else {
                if run_len >= 5 {
                    penalty += 3 + (run_len - 5);
                }
                run_col = c;
                run_len = 1;
            }
        }
        if run_len >= 5 {
            penalty += 3 + (run_len - 5);
        }
    }
    for x in 0..size {
        let mut run_col = modules[x];
        let mut run_len = 1u32;
        for y in 1..size {
            let c = modules[y * size + x];
            if c == run_col {
                run_len += 1;
            } else {
                if run_len >= 5 {
                    penalty += 3 + (run_len - 5);
                }
                run_col = c;
                run_len = 1;
            }
        }
        if run_len >= 5 {
            penalty += 3 + (run_len - 5);
        }
    }

    // Rule 2: 2x2 blocks of same color.
    for y in 0..(size - 1) {
        for x in 0..(size - 1) {
            let c = modules[y * size + x];
            if c == modules[y * size + x + 1]
                && c == modules[(y + 1) * size + x]
                && c == modules[(y + 1) * size + x + 1]
            {
                penalty += 3;
            }
        }
    }

    // Rule 3: finder-like 1:1:3:1:1 patterns flanked by 4 light modules.
    let pat1 = [true, false, true, true, true, false, true, false, false, false, false];
    let pat2 = [false, false, false, false, true, false, true, true, true, false, true];
    for y in 0..size {
        for x in 0..size.saturating_sub(10) {
            let mut m1 = true;
            let mut m2 = true;
            for k in 0..11 {
                let v = modules[y * size + x + k];
                if v != pat1[k] {
                    m1 = false;
                }
                if v != pat2[k] {
                    m2 = false;
                }
            }
            if m1 || m2 {
                penalty += 40;
            }
        }
    }
    for x in 0..size {
        for y in 0..size.saturating_sub(10) {
            let mut m1 = true;
            let mut m2 = true;
            for k in 0..11 {
                let v = modules[(y + k) * size + x];
                if v != pat1[k] {
                    m1 = false;
                }
                if v != pat2[k] {
                    m2 = false;
                }
            }
            if m1 || m2 {
                penalty += 40;
            }
        }
    }

    // Rule 4: dark/light balance deviation from 50%.
    let dark_count = modules.iter().filter(|&&b| b).count();
    let total = size * size;
    let pct = (dark_count * 100) / total;
    let diff = pct.abs_diff(50) / 5;
    penalty += (diff as u32) * 10;

    penalty
}
