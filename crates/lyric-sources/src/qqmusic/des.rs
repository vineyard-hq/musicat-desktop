//! The triple DES QQ Music encrypts its QRC sheets with. It is not standard DES: two S-box
//! entries differ and every block is read as two little-endian words, so the `des` crate cannot
//! stand in. Follows Brad Conte's public-domain DES as QQ ships it, checked against the
//! Apache-2.0 `lyrics-crypto` crate (<https://github.com/ChouChiu/Lyrics-Helper>).

/// The fixed key every QQ Music client decrypts QRC with.
const KEY: &[u8; 24] = b"!@#)(*$%123ZXC!@!@#)(NHL";

/// The DES S-boxes as QQ ships them. Box 2 has a 15 where DES has 14, and box 4 a 10 where DES
/// has 1.
const SBOX: [[u8; 64]; 8] = [
    [
        14, 4, 13, 1, 2, 15, 11, 8, 3, 10, 6, 12, 5, 9, 0, 7, 0, 15, 7, 4, 14, 2, 13, 1, 10, 6, 12,
        11, 9, 5, 3, 8, 4, 1, 14, 8, 13, 6, 2, 11, 15, 12, 9, 7, 3, 10, 5, 0, 15, 12, 8, 2, 4, 9,
        1, 7, 5, 11, 3, 14, 10, 0, 6, 13,
    ],
    [
        15, 1, 8, 14, 6, 11, 3, 4, 9, 7, 2, 13, 12, 0, 5, 10, 3, 13, 4, 7, 15, 2, 8, 15, 12, 0, 1,
        10, 6, 9, 11, 5, 0, 14, 7, 11, 10, 4, 13, 1, 5, 8, 12, 6, 9, 3, 2, 15, 13, 8, 10, 1, 3, 15,
        4, 2, 11, 6, 7, 12, 0, 5, 14, 9,
    ],
    [
        10, 0, 9, 14, 6, 3, 15, 5, 1, 13, 12, 7, 11, 4, 2, 8, 13, 7, 0, 9, 3, 4, 6, 10, 2, 8, 5,
        14, 12, 11, 15, 1, 13, 6, 4, 9, 8, 15, 3, 0, 11, 1, 2, 12, 5, 10, 14, 7, 1, 10, 13, 0, 6,
        9, 8, 7, 4, 15, 14, 3, 11, 5, 2, 12,
    ],
    [
        7, 13, 14, 3, 0, 6, 9, 10, 1, 2, 8, 5, 11, 12, 4, 15, 13, 8, 11, 5, 6, 15, 0, 3, 4, 7, 2,
        12, 1, 10, 14, 9, 10, 6, 9, 0, 12, 11, 7, 13, 15, 1, 3, 14, 5, 2, 8, 4, 3, 15, 0, 6, 10,
        10, 13, 8, 9, 4, 5, 11, 12, 7, 2, 14,
    ],
    [
        2, 12, 4, 1, 7, 10, 11, 6, 8, 5, 3, 15, 13, 0, 14, 9, 14, 11, 2, 12, 4, 7, 13, 1, 5, 0, 15,
        10, 3, 9, 8, 6, 4, 2, 1, 11, 10, 13, 7, 8, 15, 9, 12, 5, 6, 3, 0, 14, 11, 8, 12, 7, 1, 14,
        2, 13, 6, 15, 0, 9, 10, 4, 5, 3,
    ],
    [
        12, 1, 10, 15, 9, 2, 6, 8, 0, 13, 3, 4, 14, 7, 5, 11, 10, 15, 4, 2, 7, 12, 9, 5, 6, 1, 13,
        14, 0, 11, 3, 8, 9, 14, 15, 5, 2, 8, 12, 3, 7, 0, 4, 10, 1, 13, 11, 6, 4, 3, 2, 12, 9, 5,
        15, 10, 11, 14, 1, 7, 6, 0, 8, 13,
    ],
    [
        4, 11, 2, 14, 15, 0, 8, 13, 3, 12, 9, 7, 5, 10, 6, 1, 13, 0, 11, 7, 4, 9, 1, 10, 14, 3, 5,
        12, 2, 15, 8, 6, 1, 4, 11, 13, 12, 3, 7, 14, 10, 15, 6, 8, 0, 5, 9, 2, 6, 11, 13, 8, 1, 4,
        10, 7, 9, 5, 0, 15, 14, 2, 3, 12,
    ],
    [
        13, 2, 8, 4, 6, 15, 11, 1, 10, 9, 3, 14, 5, 0, 12, 7, 1, 15, 13, 8, 10, 3, 7, 4, 12, 5, 6,
        11, 0, 14, 9, 2, 7, 11, 4, 1, 9, 12, 14, 2, 0, 6, 10, 13, 15, 3, 5, 8, 2, 1, 14, 7, 4, 10,
        8, 13, 15, 12, 9, 0, 3, 5, 6, 11,
    ],
];
const SHIFTS: [u32; 16] = [1, 1, 2, 2, 2, 2, 2, 2, 1, 2, 2, 2, 2, 2, 2, 1];
const PERM_C: [usize; 28] = [
    56, 48, 40, 32, 24, 16, 8, 0, 57, 49, 41, 33, 25, 17, 9, 1, 58, 50, 42, 34, 26, 18, 10, 2, 59,
    51, 43, 35,
];
const PERM_D: [usize; 28] = [
    62, 54, 46, 38, 30, 22, 14, 6, 61, 53, 45, 37, 29, 21, 13, 5, 60, 52, 44, 36, 28, 20, 12, 4,
    27, 19, 11, 3,
];
const COMPRESSION: [usize; 48] = [
    13, 16, 10, 23, 0, 4, 2, 27, 14, 5, 20, 9, 22, 18, 11, 3, 25, 7, 15, 6, 26, 19, 12, 1, 40, 51,
    30, 36, 46, 54, 29, 39, 50, 44, 32, 47, 43, 48, 38, 55, 33, 52, 45, 41, 49, 35, 28, 31,
];
/// The P permutation closing every round: output bit `i` is state bit `PERM_P[i]`.
const PERM_P: [usize; 32] = [
    15, 6, 19, 20, 28, 11, 27, 16, 0, 14, 22, 25, 4, 17, 30, 9, 1, 7, 23, 13, 31, 26, 2, 8, 18, 12,
    29, 5, 21, 10, 3, 24,
];

type Schedule = [[u8; 6]; 16];

/// Decrypts `data` in place, or answers `None` when it is not a whole number of blocks.
pub(super) fn decrypt(data: &mut [u8]) -> Option<()> {
    if !data.len().is_multiple_of(8) {
        return None;
    }
    apply(
        data,
        &[
            schedule(&KEY[16..], true),
            schedule(&KEY[8..], false),
            schedule(&KEY[..8], true),
        ],
    );
    Some(())
}

/// The inverse of [`decrypt`], for tests that need real ciphertext. `data` is whole blocks.
#[cfg(test)]
pub(super) fn encrypt(data: &mut [u8]) {
    apply(
        data,
        &[
            schedule(&KEY[..8], false),
            schedule(&KEY[8..], true),
            schedule(&KEY[16..], false),
        ],
    );
}

fn apply(data: &mut [u8], keys: &[Schedule; 3]) {
    for block in data.as_chunks_mut::<8>().0 {
        for key in keys {
            *block = crypt(block, key);
        }
    }
}

/// Bit `b` of `a` read as little-endian 32-bit words, moved to bit `c`.
fn bitnum(a: &[u8], b: usize, c: usize) -> u32 {
    let byte = (b / 32) * 4 + 3 - (b % 32) / 8;
    u32::from((a[byte] >> (7 - (b % 8))) & 1) << c
}

fn bitnum_intr(a: u32, b: usize, c: usize) -> u8 {
    (((a >> (31 - b)) & 1) << c) as u8
}

fn bitnum_intl(a: u32, b: usize, c: usize) -> u32 {
    ((a << b) & 0x8000_0000) >> c
}

fn schedule(key: &[u8], decrypt: bool) -> Schedule {
    let mut c = PERM_C
        .iter()
        .enumerate()
        .fold(0, |c, (i, &at)| c | bitnum(key, at, 31 - i));
    let mut d = PERM_D
        .iter()
        .enumerate()
        .fold(0, |d, (i, &at)| d | bitnum(key, at, 31 - i));
    let mut schedule = [[0u8; 6]; 16];
    for (round, &shift) in SHIFTS.iter().enumerate() {
        c = ((c << shift) | (c >> (28 - shift))) & 0xffff_fff0;
        d = ((d << shift) | (d >> (28 - shift))) & 0xffff_fff0;
        let sub = &mut schedule[match decrypt {
            true => 15 - round,
            false => round,
        }];
        for (j, &at) in COMPRESSION.iter().enumerate() {
            sub[j / 8] |= match j < 24 {
                true => bitnum_intr(c, at, 7 - j % 8),
                false => bitnum_intr(d, at - 27, 7 - j % 8),
            };
        }
    }
    schedule
}

fn crypt(block: &[u8], key: &Schedule) -> [u8; 8] {
    // the initial permutation takes every eighth bit, starting from 57 to 63 and 56 to 62
    let half = |first: usize| {
        (0..32).fold(0, |state, bit| {
            state | bitnum(block, first + 2 * (bit / 8) - 8 * (bit % 8), 31 - bit)
        })
    };
    let (mut s0, mut s1) = (half(57), half(56));
    for sub in &key[..15] {
        let next = round(s1, sub) ^ s0;
        s0 = s1;
        s1 = next;
    }
    s0 ^= round(s1, &key[15]);

    let mut out = [0u8; 8];
    for offset in 0..8 {
        out[(offset + 4) % 8] = (0..4).fold(0, |byte, m| {
            byte | bitnum_intr(s1, offset + 8 * m, 7 - 2 * m)
                | bitnum_intr(s0, offset + 8 * m, 6 - 2 * m)
        });
    }
    out
}

fn round(state: u32, key: &[u8; 6]) -> u32 {
    let t1 = bitnum_intl(state, 31, 0)
        | ((state & 0xf000_0000) >> 1)
        | bitnum_intl(state, 4, 5)
        | bitnum_intl(state, 3, 6)
        | ((state & 0x0f00_0000) >> 3)
        | bitnum_intl(state, 8, 11)
        | bitnum_intl(state, 7, 12)
        | ((state & 0x00f0_0000) >> 5)
        | bitnum_intl(state, 12, 17)
        | bitnum_intl(state, 11, 18)
        | ((state & 0x000f_0000) >> 7)
        | bitnum_intl(state, 16, 23);
    let t2 = bitnum_intl(state, 15, 0)
        | ((state & 0x0000_f000) << 15)
        | bitnum_intl(state, 20, 5)
        | bitnum_intl(state, 19, 6)
        | ((state & 0x0000_0f00) << 13)
        | bitnum_intl(state, 24, 11)
        | bitnum_intl(state, 23, 12)
        | ((state & 0x0000_00f0) << 11)
        | bitnum_intl(state, 28, 17)
        | bitnum_intl(state, 27, 18)
        | ((state & 0x0000_000f) << 9)
        | bitnum_intl(state, 0, 23);
    let expanded = key
        .iter()
        .zip([t1 >> 24, t1 >> 16, t1 >> 8, t2 >> 24, t2 >> 16, t2 >> 8])
        .fold(0u64, |wide, (&key, part)| {
            (wide << 8) | u64::from((part as u8) ^ key)
        });
    let boxed = SBOX.iter().enumerate().fold(0u32, |boxed, (index, sbox)| {
        let six = ((expanded >> (42 - 6 * index)) & 0x3f) as u8;
        let at = (six & 0x20) | ((six & 0x1f) >> 1) | ((six & 0x01) << 4);
        boxed | u32::from(sbox[usize::from(at)]) << (28 - 4 * index)
    });
    PERM_P
        .iter()
        .enumerate()
        .fold(0, |out, (i, &at)| out | bitnum_intl(boxed, at, i))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The sample QRC ciphertext `lyrics-crypto` publishes in its README.
    const SAMPLE: &str = "61EA2D770702AE2B2B52DA9EDDEC07BB35F01431C529E8AE46B70CD635C127867E1AB832ABFF18CF7AABF1313EF7EF537021F03A5E957206";

    fn unhex(hex: &str) -> Vec<u8> {
        (0..hex.len())
            .step_by(2)
            .map(|at| u8::from_str_radix(&hex[at..at + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn a_known_sheet_decrypts_to_zlib() {
        let mut data = unhex(SAMPLE);
        decrypt(&mut data).unwrap();
        // a zlib stream at the default level opens with 0x78 0x9c
        assert_eq!(data[0], 0x78);
        assert_eq!((u16::from(data[0]) << 8 | u16::from(data[1])) % 31, 0);
    }

    #[test]
    fn encrypting_undoes_decrypting() {
        let plain: Vec<u8> = (0..64).collect();
        let mut data = plain.clone();
        encrypt(&mut data);
        assert_ne!(data, plain);
        decrypt(&mut data).unwrap();
        assert_eq!(data, plain);
    }

    #[test]
    fn a_partial_block_is_refused() {
        assert!(decrypt(&mut [0u8; 7]).is_none());
        assert!(decrypt(&mut []).is_some());
    }
}
