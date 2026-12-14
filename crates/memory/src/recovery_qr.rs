//! QR encoder for the one payload the recovery key needs: 102 bytes, version 6, error correction M, byte mode, 41x41 modules.
//!
//! It exists so that every buffer holding key-derived bits (data words, Reed-Solomon remainders, interleaved codewords and
//! every candidate matrix) lives in [`Scratch`], which is overwritten with `zeroize` when it drops. Third-party encoders keep
//! those buffers private and do not wipe them (ADR 0016). The output is the standard symbol: the four mask penalty rules pick
//! the mask, and the format bits carry level M.
//!
//! Limits: register and stack copies the compiler makes of single bytes are out of reach, and the arithmetic is not
//! constant time. Both are outside what this issue wipes.
use anyhow::{Result, bail};
use zeroize::{Zeroize, Zeroizing};

/// Length of `footnote-recovery-v1:<64 hex>:<16 hex>`. `recovery.rs` asserts it against the format constants.
pub(crate) const PAYLOAD_LEN: u8 = 102;

const SIZE: usize = 41;
const MODULES: usize = SIZE * SIZE;
const BLOCKS: usize = 4;
const DATA_PER_BLOCK: usize = 27;
const EC_PER_BLOCK: usize = 16;
const DATA_WORDS: usize = BLOCKS * DATA_PER_BLOCK;
const EC_WORDS: usize = BLOCKS * EC_PER_BLOCK;
const ALL_WORDS: usize = DATA_WORDS + EC_WORDS;
/// Centre of the one alignment pattern version 6 draws; the other two would overlap finder patterns.
const ALIGN: i32 = 34;

/// All key-derived state. Never moved after the first secret byte is written; wiped on drop.
struct Scratch {
    data: [u8; DATA_WORDS],
    ec: [u8; EC_WORDS],
    words: [u8; ALL_WORDS],
    /// Function patterns plus unmasked data modules.
    base: [u8; MODULES],
    trial: [u8; MODULES],
    best: [u8; MODULES],
}

impl Scratch {
    fn new() -> Self {
        Self {
            data: [0; DATA_WORDS],
            ec: [0; EC_WORDS],
            words: [0; ALL_WORDS],
            base: [0; MODULES],
            trial: [0; MODULES],
            best: [0; MODULES],
        }
    }

    /// Destructures every field, so adding one without wiping it does not compile.
    fn wipe(&mut self) {
        let Self {
            data,
            ec,
            words,
            base,
            trial,
            best,
        } = self;
        data.zeroize();
        ec.zeroize();
        words.zeroize();
        base.zeroize();
        trial.zeroize();
        best.zeroize();
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        self.wipe();
    }
}

/// Return the symbol width and its modules (0 light, 1 dark). The matrix is the secret.
pub(crate) fn encode(payload: &[u8]) -> Result<(usize, Zeroizing<Vec<u8>>)> {
    let mut scratch = Scratch::new();
    build(&mut scratch, payload, None)?;
    Ok((SIZE, Zeroizing::new(scratch.best.to_vec())))
}

/// Leave the finished matrix in `s.best`. `force` pins the mask, for tests.
fn build(s: &mut Scratch, payload: &[u8], force: Option<u8>) -> Result<()> {
    if payload.len() != usize::from(PAYLOAD_LEN) {
        bail!("recovery QR payload has the wrong length");
    }
    fill_data_words(s, payload);
    fill_ec_words(s);
    interleave(s);
    let (dark, func) = function_modules();
    s.base = dark;
    place_words(s, &func);
    let mut best_score = u32::MAX;
    for mask in force.map_or(0..8, |m| m..m + 1) {
        s.trial.copy_from_slice(&s.base);
        for y in 0..SIZE {
            for x in 0..SIZE {
                if !func[y * SIZE + x] && mask_hit(mask, x, y) {
                    s.trial[y * SIZE + x] ^= 1;
                }
            }
        }
        format_cells(mask, |x, y, dark| s.trial[y * SIZE + x] = u8::from(dark));
        let score = penalty(&s.trial);
        if score < best_score {
            best_score = score;
            s.best.copy_from_slice(&s.trial);
        }
    }
    Ok(())
}

fn put_bits(data: &mut [u8], pos: &mut usize, value: u32, len: usize) {
    for i in (0..len).rev() {
        if (value >> i) & 1 == 1 {
            data[*pos >> 3] |= 0x80 >> (*pos & 7);
        }
        *pos += 1;
    }
}

/// Mode 0100, 8-bit count, bytes, 4-bit terminator (the stream is then byte aligned), then 0xEC 0x11 padding.
fn fill_data_words(s: &mut Scratch, payload: &[u8]) {
    let mut pos = 0;
    put_bits(&mut s.data, &mut pos, 0b0100, 4);
    put_bits(&mut s.data, &mut pos, u32::from(PAYLOAD_LEN), 8);
    for &b in payload {
        put_bits(&mut s.data, &mut pos, u32::from(b), 8);
    }
    put_bits(&mut s.data, &mut pos, 0, 4);
    let mut pad = 0xEC;
    for word in &mut s.data[pos >> 3..] {
        *word = pad;
        pad ^= 0xEC ^ 0x11;
    }
}

/// Multiply in GF(256) with the QR polynomial 0x11D.
fn gf_mul(x: u8, y: u8) -> u8 {
    let (x, mut z) = (u32::from(x), 0_u32);
    for i in (0..8).rev() {
        z = (z << 1) ^ ((z >> 7) * 0x11D);
        z ^= ((u32::from(y) >> i) & 1) * x;
    }
    // Only the low byte is meaningful: the 0x11D term clears bit 8 each round.
    u8::try_from(z & 0xFF).unwrap_or(0)
}

/// Generator polynomial of degree `EC_PER_BLOCK`, without its leading 1. It does not depend on the key.
fn rs_divisor() -> [u8; EC_PER_BLOCK] {
    let mut out = [0_u8; EC_PER_BLOCK];
    out[EC_PER_BLOCK - 1] = 1;
    let mut root = 1_u8;
    for _ in 0..EC_PER_BLOCK {
        for j in 0..EC_PER_BLOCK {
            out[j] = gf_mul(out[j], root);
            if j + 1 < EC_PER_BLOCK {
                out[j] ^= out[j + 1];
            }
        }
        root = gf_mul(root, 2);
    }
    out
}

fn fill_ec_words(s: &mut Scratch) {
    let divisor = rs_divisor();
    for (block, rem) in s
        .data
        .as_chunks::<DATA_PER_BLOCK>()
        .0
        .iter()
        .zip(s.ec.as_chunks_mut::<EC_PER_BLOCK>().0.iter_mut())
    {
        for &byte in block {
            let factor = byte ^ rem[0];
            rem.rotate_left(1);
            rem[EC_PER_BLOCK - 1] = 0;
            for (r, &c) in rem.iter_mut().zip(&divisor) {
                *r ^= gf_mul(c, factor);
            }
        }
    }
}

/// Data words column by column across the four blocks, then the remainders the same way.
fn interleave(s: &mut Scratch) {
    let mut at = 0;
    for i in 0..DATA_PER_BLOCK {
        for b in 0..BLOCKS {
            s.words[at] = s.data[b * DATA_PER_BLOCK + i];
            at += 1;
        }
    }
    for i in 0..EC_PER_BLOCK {
        for b in 0..BLOCKS {
            s.words[at] = s.ec[b * EC_PER_BLOCK + i];
            at += 1;
        }
    }
}

/// Finder, timing and alignment patterns, the format area and the dark module. Holds no key material.
fn function_modules() -> ([u8; MODULES], [bool; MODULES]) {
    let mut dark = [0_u8; MODULES];
    let mut func = [false; MODULES];
    let size = i32::try_from(SIZE).unwrap_or(0);
    let mut set = |x: i32, y: i32, on: bool| {
        if let (Ok(x), Ok(y)) = (usize::try_from(x), usize::try_from(y))
            && x < SIZE
            && y < SIZE
        {
            dark[y * SIZE + x] = u8::from(on);
            func[y * SIZE + x] = true;
        }
    };
    for i in 0..size {
        set(6, i, i % 2 == 0);
        set(i, 6, i % 2 == 0);
    }
    for (cx, cy) in [(3, 3), (size - 4, 3), (3, size - 4)] {
        for dy in -4_i32..=4 {
            for dx in -4_i32..=4 {
                let dist = dx.abs().max(dy.abs());
                set(cx + dx, cy + dy, dist != 2 && dist != 4);
            }
        }
    }
    for dy in -2_i32..=2 {
        for dx in -2_i32..=2 {
            set(ALIGN + dx, ALIGN + dy, dx.abs().max(dy.abs()) != 1);
        }
    }
    format_cells(0, |x, y, on| {
        set(
            i32::try_from(x).unwrap_or(0),
            i32::try_from(y).unwrap_or(0),
            on,
        );
    });
    (dark, func)
}

/// Both copies of the 15 format bits (level M, then the mask), plus the always-dark module.
fn format_cells(mask: u8, mut f: impl FnMut(usize, usize, bool)) {
    let data = u32::from(mask); // level M is 0b00 in the two high bits
    let mut rem = data;
    for _ in 0..10 {
        rem = (rem << 1) ^ ((rem >> 9) * 0x537);
    }
    let bits = ((data << 10) | rem) ^ 0x5412;
    let bit = |i: usize| (bits >> i) & 1 == 1;
    for i in 0..6 {
        f(8, i, bit(i));
    }
    f(8, 7, bit(6));
    f(8, 8, bit(7));
    f(7, 8, bit(8));
    for i in 9..15 {
        f(14 - i, 8, bit(i));
    }
    for i in 0..8 {
        f(SIZE - 1 - i, 8, bit(i));
    }
    for i in 8..15 {
        f(8, SIZE - 15 + i, bit(i));
    }
    f(8, SIZE - 8, true);
}

/// Zigzag over column pairs from the right, skipping the timing column; the 7 remainder modules stay light.
fn place_words(s: &mut Scratch, func: &[bool; MODULES]) {
    let mut i = 0;
    let mut right = SIZE - 1;
    while right >= 1 {
        if right == 6 {
            right = 5;
        }
        for vert in 0..SIZE {
            for j in 0..2 {
                let x = right - j;
                let y = if (right + 1) & 2 == 0 {
                    SIZE - 1 - vert
                } else {
                    vert
                };
                if !func[y * SIZE + x] && i < ALL_WORDS * 8 {
                    s.base[y * SIZE + x] = (s.words[i >> 3] >> (7 - (i & 7))) & 1;
                    i += 1;
                }
            }
        }
        let Some(next) = right.checked_sub(2) else {
            break;
        };
        right = next;
    }
}

fn mask_hit(mask: u8, x: usize, y: usize) -> bool {
    match mask {
        0 => (x + y).is_multiple_of(2),
        1 => y.is_multiple_of(2),
        2 => x.is_multiple_of(3),
        3 => (x + y).is_multiple_of(3),
        4 => (x / 3 + y / 2).is_multiple_of(2),
        5 => (x * y % 2 + x * y % 3) == 0,
        6 => (x * y % 2 + x * y % 3).is_multiple_of(2),
        _ => ((x + y) % 2 + x * y % 3).is_multiple_of(2),
    }
}

/// The standard's four penalty rules: runs of five or more, 2x2 blocks, 1:1:3:1:1 finder look-alikes, dark balance.
fn penalty(m: &[u8; MODULES]) -> u32 {
    let at = |x: usize, y: usize| m[y * SIZE + x];
    let mut score = 0_u32;
    for a in 0..SIZE {
        for transposed in [false, true] {
            let get = |i: usize| if transposed { at(a, i) } else { at(i, a) };
            let mut run = 1_u32;
            for i in 1..SIZE {
                if get(i) == get(i - 1) {
                    run += 1;
                } else {
                    if run >= 5 {
                        score += run - 2;
                    }
                    run = 1;
                }
            }
            if run >= 5 {
                score += run - 2;
            }
            for start in 0..=SIZE - 11 {
                let window = (0..11).fold(0_u16, |acc, k| (acc << 1) | u16::from(get(start + k)));
                if window == 0b101_1101_0000 || window == 0b000_0101_1101 {
                    score += 40;
                }
            }
        }
    }
    for y in 0..SIZE - 1 {
        for x in 0..SIZE - 1 {
            let c = at(x, y);
            if c == at(x + 1, y) && c == at(x, y + 1) && c == at(x + 1, y + 1) {
                score += 3;
            }
        }
    }
    let dark = m.iter().map(|&v| usize::from(v)).sum::<usize>();
    let k = (dark * 20)
        .abs_diff(MODULES * 10)
        .div_ceil(MODULES)
        .saturating_sub(1);
    score + u32::try_from(k).unwrap_or(0) * 10
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEYS: [[u8; 32]; 3] = [[0x23; 32], [0x00; 32], [0xff; 32]];

    fn payload_for(key: &[u8; 32]) -> Zeroizing<String> {
        crate::recovery::encode(key)
    }

    fn scan(modules: &[u8]) -> Vec<u8> {
        let scale = 6;
        let edge = (SIZE + 8) * scale;
        let mut image = vec![255_u8; edge * edge];
        for y in 0..SIZE {
            for x in 0..SIZE {
                if modules[y * SIZE + x] == 1 {
                    for py in (y + 4) * scale..(y + 5) * scale {
                        for px in (x + 4) * scale..(x + 5) * scale {
                            image[py * edge + px] = 0;
                        }
                    }
                }
            }
        }
        let mut scanner = quircs::Quirc::default();
        let codes: Vec<_> = scanner.identify(edge, edge, &image).collect();
        assert_eq!(codes.len(), 1);
        let code = codes.into_iter().next().unwrap().unwrap();
        code.decode().unwrap().payload.as_slice().to_vec()
    }

    #[test]
    fn payload_length_matches_the_recovery_format() {
        assert_eq!(
            payload_for(&[1; 32]).len(),
            usize::from(PAYLOAD_LEN),
            "recovery text length changed: the fixed QR version must change with it"
        );
    }

    #[test]
    fn every_mask_decodes_to_the_exact_payload() {
        for key in KEYS {
            let payload = payload_for(&key);
            for mask in 0..8 {
                let mut s = Scratch::new();
                build(&mut s, payload.as_bytes(), Some(mask)).unwrap();
                assert_eq!(scan(&s.best), payload.as_bytes(), "mask {mask}");
            }
        }
    }

    #[test]
    fn chosen_mask_decodes_for_random_keys() {
        for _ in 0..32 {
            let key = crate::recovery::generate().unwrap();
            let payload = payload_for(&key);
            let (width, modules) = encode(payload.as_bytes()).unwrap();
            assert_eq!(width, SIZE);
            assert_eq!(modules.len(), MODULES);
            assert_eq!(scan(&modules), payload.as_bytes());
        }
    }

    #[test]
    fn rejects_a_payload_of_another_length() {
        assert!(encode(b"short").is_err());
        assert!(encode(&[b'a'; 103]).is_err());
    }

    #[test]
    fn scratch_wipes_every_buffer_and_does_so_on_drop() {
        let payload = payload_for(&[0x5a; 32]);
        let mut s = Scratch::new();
        build(&mut s, payload.as_bytes(), None).unwrap();
        let live = |s: &Scratch| {
            [
                s.data.iter().any(|&b| b != 0),
                s.ec.iter().any(|&b| b != 0),
                s.words.iter().any(|&b| b != 0),
                s.base.iter().any(|&b| b != 0),
                s.trial.iter().any(|&b| b != 0),
                s.best.iter().any(|&b| b != 0),
            ]
        };
        assert_eq!(
            live(&s),
            [true; 6],
            "the encoder must have used every buffer"
        );
        s.wipe();
        assert_eq!(live(&s), [false; 6]);
        assert!(std::mem::needs_drop::<Scratch>());
    }
}
