//! Self-contained ISO/IEC 18004 QR Code encoder (Byte mode, ECC Level L,
//! Versions 1–8, up to 192 bytes) with Unicode terminal and SVG renderers.

struct VersionSpec {
    version: usize,
    total_data: usize,
    ec_per_block: usize,
    blocks: usize,
    align: &'static [usize],
    version_bits: u32,
}

const SPECS: &[VersionSpec] = &[
    VersionSpec {
        version: 1,
        total_data: 19,
        ec_per_block: 7,
        blocks: 1,
        align: &[],
        version_bits: 0,
    },
    VersionSpec {
        version: 2,
        total_data: 34,
        ec_per_block: 10,
        blocks: 1,
        align: &[6, 18],
        version_bits: 0,
    },
    VersionSpec {
        version: 3,
        total_data: 55,
        ec_per_block: 15,
        blocks: 1,
        align: &[6, 22],
        version_bits: 0,
    },
    VersionSpec {
        version: 4,
        total_data: 80,
        ec_per_block: 20,
        blocks: 1,
        align: &[6, 26],
        version_bits: 0,
    },
    VersionSpec {
        version: 5,
        total_data: 108,
        ec_per_block: 26,
        blocks: 1,
        align: &[6, 30],
        version_bits: 0,
    },
    VersionSpec {
        version: 6,
        total_data: 136,
        ec_per_block: 18,
        blocks: 2,
        align: &[6, 34],
        version_bits: 0,
    },
    VersionSpec {
        version: 7,
        total_data: 156,
        ec_per_block: 20,
        blocks: 2,
        align: &[6, 22, 38],
        version_bits: 0x07C94,
    },
    VersionSpec {
        version: 8,
        total_data: 194,
        ec_per_block: 24,
        blocks: 2,
        align: &[6, 24, 42],
        version_bits: 0x085BC,
    },
];

pub struct QrCode {
    pub size: usize,
    modules: Vec<bool>,
}

impl QrCode {
    pub fn encode(data: &[u8]) -> Option<Self> {
        // Byte mode header: 4-bit mode (0100) + 8-bit length (for V1..=9) + payload + up to 4-bit terminator.
        let needed_bytes = (4 + 8 + data.len() * 8).div_ceil(8);
        let spec = SPECS.iter().find(|s| s.total_data >= needed_bytes)?;
        let codewords = encode_codewords(data, spec);

        let size = 17 + spec.version * 4;
        let mut base = vec![false; size * size];
        let mut is_func = vec![false; size * size];

        place_finder(&mut base, &mut is_func, size, 0, 0);
        place_finder(&mut base, &mut is_func, size, 0, size - 7);
        place_finder(&mut base, &mut is_func, size, size - 7, 0);

        for i in 8..(size - 8) {
            set_func(&mut base, &mut is_func, size, 6, i, i % 2 == 0);
            set_func(&mut base, &mut is_func, size, i, 6, i % 2 == 0);
        }

        for &r in spec.align {
            for &c in spec.align {
                if (r <= 8 && c <= 8) || (r <= 8 && c >= size - 8) || (r >= size - 8 && c <= 8) {
                    continue;
                }
                for dr in -2isize..=2 {
                    for dc in -2isize..=2 {
                        let dist = dr.abs().max(dc.abs());
                        let dark = dist != 1;
                        set_func(
                            &mut base,
                            &mut is_func,
                            size,
                            (r as isize + dr) as usize,
                            (c as isize + dc) as usize,
                            dark,
                        );
                    }
                }
            }
        }

        // Reserve format info areas & dark module.
        for i in 0..9 {
            if i != 6 {
                is_func[8 * size + i] = true;
                is_func[i * size + 8] = true;
            }
        }
        for i in 0..8 {
            is_func[8 * size + (size - 8 + i)] = true;
            is_func[(size - 1 - i) * size + 8] = true;
        }
        set_func(&mut base, &mut is_func, size, size - 8, 8, true);

        if spec.version >= 7 {
            for i in 0..18 {
                let bit = ((spec.version_bits >> i) & 1) != 0;
                let a = size - 11 + (i % 3);
                let b = i / 3;
                set_func(&mut base, &mut is_func, size, b, a, bit);
                set_func(&mut base, &mut is_func, size, a, b, bit);
            }
        }

        // Zigzag data placement.
        let mut bit_idx = 0usize;
        let total_bits = codewords.len() * 8;
        let mut right = (size - 1) as isize;
        let mut upward = true;
        while right >= 1 {
            if right == 6 {
                right -= 1;
            }
            for step in 0..size {
                let r = if upward { size - 1 - step } else { step };
                for dc in 0..2 {
                    let c = (right - dc) as usize;
                    if !is_func[r * size + c] {
                        let dark = if bit_idx < total_bits {
                            ((codewords[bit_idx / 8] >> (7 - (bit_idx % 8))) & 1) != 0
                        } else {
                            false
                        };
                        base[r * size + c] = dark;
                        bit_idx += 1;
                    }
                }
            }
            upward = !upward;
            right -= 2;
        }

        // Pick lowest-penalty mask among 0..8.
        let mut best_modules = base.clone();
        let mut best_penalty = u32::MAX;
        for mask in 0..8u8 {
            let mut candidate = base.clone();
            for r in 0..size {
                for c in 0..size {
                    if !is_func[r * size + c] && mask_bit(mask, r, c) {
                        candidate[r * size + c] = !candidate[r * size + c];
                    }
                }
            }
            write_format_bits(&mut candidate, size, mask);
            let pen = penalty(&candidate, size);
            if pen < best_penalty {
                best_penalty = pen;
                best_modules = candidate;
            }
        }

        Some(Self {
            size,
            modules: best_modules,
        })
    }

    pub fn get(&self, row: usize, col: usize) -> bool {
        row < self.size && col < self.size && self.modules[row * self.size + col]
    }

    /// Renders the QR code using compact Unicode half-block characters (`▀`, `▄`, `█`, ` `)
    /// with a 2-module quiet zone.
    pub fn render_unicode(&self) -> String {
        let quiet = 2isize;
        let total = self.size as isize + quiet * 2;
        let dark_at = |r: isize, c: isize| -> bool {
            let qr = r - quiet;
            let qc = c - quiet;
            qr >= 0 && qc >= 0 && self.get(qr as usize, qc as usize)
        };
        let mut out = String::new();
        let mut r = 0isize;
        while r < total {
            for c in 0..total {
                let top = dark_at(r, c);
                let bot = if r + 1 < total {
                    dark_at(r + 1, c)
                } else {
                    false
                };
                // Light background quiet-zone friendly inverted rendering works on dark terminals:
                // render light modules as solid white blocks and dark modules as spaces so phone
                // cameras always see a crisp dark-on-light quiet zone regardless of terminal bg!
                let ch = match (top, bot) {
                    (false, false) => '█',
                    (false, true) => '▀',
                    (true, false) => '▄',
                    (true, true) => ' ',
                };
                out.push(ch);
            }
            out.push('\n');
            r += 2;
        }
        out
    }

    /// Renders a compact crisp `<svg>` string with a 2-module quiet zone.
    pub fn render_svg(&self) -> String {
        let quiet = 2usize;
        let dim = self.size + quiet * 2;
        let mut path = String::new();
        for r in 0..self.size {
            for c in 0..self.size {
                if self.get(r, c) {
                    path.push_str(&format!("M{},{}h1v1h-1z", c + quiet, r + quiet));
                }
            }
        }
        format!(
            "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 {dim} {dim}\" shape-rendering=\"crispEdges\">\
             <rect width=\"{dim}\" height=\"{dim}\" fill=\"#fff\"/>\
             <path d=\"{path}\" fill=\"#000\"/></svg>"
        )
    }
}

fn encode_codewords(data: &[u8], spec: &VersionSpec) -> Vec<u8> {
    let mut bits = Vec::with_capacity(spec.total_data * 8);
    push_bits(&mut bits, 0b0100, 4);
    push_bits(&mut bits, data.len() as u32, 8);
    for &b in data {
        push_bits(&mut bits, u32::from(b), 8);
    }
    let cap_bits = spec.total_data * 8;
    let term = (cap_bits - bits.len()).min(4);
    push_bits(&mut bits, 0, term);
    while bits.len() % 8 != 0 {
        bits.push(false);
    }
    let mut data_words = Vec::with_capacity(spec.total_data);
    for chunk in bits.as_chunks::<8>().0 {
        let mut byte = 0u8;
        for (i, &bit) in chunk.iter().enumerate() {
            if bit {
                byte |= 1 << (7 - i);
            }
        }
        data_words.push(byte);
    }
    let pads = [0xECu8, 0x11u8];
    let mut pad_i = 0;
    while data_words.len() < spec.total_data {
        data_words.push(pads[pad_i & 1]);
        pad_i += 1;
    }

    let block_len = spec.total_data / spec.blocks;
    let generator = rs_generator(spec.ec_per_block);
    let mut data_blocks = Vec::with_capacity(spec.blocks);
    let mut ec_blocks = Vec::with_capacity(spec.blocks);
    for b in 0..spec.blocks {
        let slice = &data_words[b * block_len..(b + 1) * block_len];
        data_blocks.push(slice);
        ec_blocks.push(rs_remainder(slice, &generator));
    }

    let mut out = Vec::with_capacity(spec.total_data + spec.blocks * spec.ec_per_block);
    for i in 0..block_len {
        for block in &data_blocks {
            out.push(block[i]);
        }
    }
    for i in 0..spec.ec_per_block {
        for block in &ec_blocks {
            out.push(block[i]);
        }
    }
    out
}

fn push_bits(bits: &mut Vec<bool>, val: u32, count: usize) {
    for i in (0..count).rev() {
        bits.push(((val >> i) & 1) != 0);
    }
}

fn gf_mul(mut a: u8, mut b: u8) -> u8 {
    let mut p = 0u8;
    for _ in 0..8 {
        if (b & 1) != 0 {
            p ^= a;
        }
        let hi = (a & 0x80) != 0;
        a <<= 1;
        if hi {
            a ^= 0x1D;
        }
        b >>= 1;
    }
    p
}

fn rs_generator(degree: usize) -> Vec<u8> {
    let mut g = vec![1u8];
    let mut root = 1u8;
    for _ in 0..degree {
        let mut next = vec![0u8; g.len() + 1];
        for (i, &coef) in g.iter().enumerate() {
            next[i] ^= coef;
            next[i + 1] ^= gf_mul(coef, root);
        }
        g = next;
        root = gf_mul(root, 0x02);
    }
    g
}

fn rs_remainder(data: &[u8], generator: &[u8]) -> Vec<u8> {
    let ec_len = generator.len() - 1;
    let mut rem = vec![0u8; ec_len];
    for &byte in data {
        let factor = byte ^ rem[0];
        rem.copy_within(1.., 0);
        rem[ec_len - 1] = 0;
        for (r, &g) in rem.iter_mut().zip(&generator[1..]) {
            *r ^= gf_mul(g, factor);
        }
    }
    rem
}

fn set_func(grid: &mut [bool], is_func: &mut [bool], size: usize, r: usize, c: usize, dark: bool) {
    grid[r * size + c] = dark;
    is_func[r * size + c] = true;
}

fn place_finder(grid: &mut [bool], is_func: &mut [bool], size: usize, top: usize, left: usize) {
    for dr in -1isize..=7 {
        for dc in -1isize..=7 {
            let r = top as isize + dr;
            let c = left as isize + dc;
            if r < 0 || c < 0 || r >= size as isize || c >= size as isize {
                continue;
            }
            let in_finder = (0..=6).contains(&dr) && (0..=6).contains(&dc);
            let dark = if in_finder {
                let dist = (dr - 3).abs().max((dc - 3).abs());
                dist != 2
            } else {
                false
            };
            set_func(grid, is_func, size, r as usize, c as usize, dark);
        }
    }
}

fn mask_bit(mask: u8, r: usize, c: usize) -> bool {
    match mask {
        0 => (r + c).is_multiple_of(2),
        1 => r.is_multiple_of(2),
        2 => c.is_multiple_of(3),
        3 => (r + c).is_multiple_of(3),
        4 => (r / 2 + c / 3).is_multiple_of(2),
        5 => (r * c) % 2 + (r * c) % 3 == 0,
        6 => ((r * c) % 2 + (r * c) % 3).is_multiple_of(2),
        _ => ((r + c) % 2 + (r * c) % 3).is_multiple_of(2),
    }
}

/// Computes 15-bit BCH format info for ECC Level L (`0b01`) and `mask`.
pub fn format_bits_ecc_l(mask: u8) -> u16 {
    let data = (0b01u16 << 3) | u16::from(mask & 0x07);
    let mut rem = data << 10;
    for bit in (10..15).rev() {
        if ((rem >> bit) & 1) != 0 {
            rem ^= 0x537 << (bit - 10);
        }
    }
    ((data << 10) | rem) ^ 0x5412
}

fn write_format_bits(grid: &mut [bool], size: usize, mask: u8) {
    let bits = format_bits_ecc_l(mask);
    let bit = |i: u8| ((bits >> i) & 1) != 0;

    let tl_coords = [
        (8, 0, 14),
        (8, 1, 13),
        (8, 2, 12),
        (8, 3, 11),
        (8, 4, 10),
        (8, 5, 9),
        (8, 7, 8),
        (8, 8, 7),
        (7, 8, 6),
        (5, 8, 5),
        (4, 8, 4),
        (3, 8, 3),
        (2, 8, 2),
        (1, 8, 1),
        (0, 8, 0),
    ];
    for (r, c, b) in tl_coords {
        grid[r * size + c] = bit(b);
    }
    for i in 0..7usize {
        grid[(size - 1 - i) * size + 8] = bit((14 - i) as u8);
    }
    for i in 0..8usize {
        grid[8 * size + (size - 8 + i)] = bit((7 - i) as u8);
    }
}

fn penalty(grid: &[bool], size: usize) -> u32 {
    let mut score = 0u32;
    // Rule 1: runs of >=5 identical modules in rows & cols.
    for r in 0..size {
        let mut run = 1usize;
        for c in 1..size {
            if grid[r * size + c] == grid[r * size + c - 1] {
                run += 1;
            } else {
                if run >= 5 {
                    score += 3 + (run - 5) as u32;
                }
                run = 1;
            }
        }
        if run >= 5 {
            score += 3 + (run - 5) as u32;
        }
    }
    for c in 0..size {
        let mut run = 1usize;
        for r in 1..size {
            if grid[r * size + c] == grid[(r - 1) * size + c] {
                run += 1;
            } else {
                if run >= 5 {
                    score += 3 + (run - 5) as u32;
                }
                run = 1;
            }
        }
        if run >= 5 {
            score += 3 + (run - 5) as u32;
        }
    }
    // Rule 2: 2x2 blocks.
    for r in 0..(size - 1) {
        for c in 0..(size - 1) {
            let v = grid[r * size + c];
            if grid[r * size + c + 1] == v
                && grid[(r + 1) * size + c] == v
                && grid[(r + 1) * size + c + 1] == v
            {
                score += 3;
            }
        }
    }
    score
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_bits_match_iso_18004_annex_c() {
        // ISO/IEC 18004 Table C.1 for ECC Level L (01), Masks 0..=7:
        let expected = [
            0x77C4, 0x72F3, 0x7DAA, 0x789D, 0x662F, 0x6318, 0x6C41, 0x6976,
        ];
        for (mask, &exp) in expected.iter().enumerate() {
            assert_eq!(format_bits_ecc_l(mask as u8), exp, "mask {mask}");
        }
    }

    #[test]
    fn encodes_pairing_urls_across_versions() {
        let short = QrCode::encode(b"http://10.8.0.1:7420/#t=abc").unwrap();
        assert_eq!(short.size, 25); // Version 2 (<=32 bytes)
        assert!(!short.render_unicode().is_empty());
        assert!(short.render_svg().starts_with("<svg"));

        let full =
            QrCode::encode(b"http://10.8.0.1:7420/#t=0123456789abcdef0123456789abcdef0123456789a")
                .unwrap();
        assert_eq!(full.size, 33); // Version 4 (<=78 bytes)

        let v6 = QrCode::encode(&[b'x'; 120]).unwrap();
        assert_eq!(v6.size, 41); // Version 6 (2 RS blocks)

        let v8 = QrCode::encode(&[b'y'; 180]).unwrap();
        assert_eq!(v8.size, 49); // Version 8 (version info bits)
    }
}
