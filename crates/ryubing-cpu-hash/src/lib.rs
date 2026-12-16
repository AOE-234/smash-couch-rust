// MIT License
//
// Copyright (c) Ryujinx Team and Contributors
//
// Permission is hereby granted, free of charge, to any person obtaining a copy
// of this software and associated documentation files (the "Software"), to deal
// in the Software without restriction, including without limitation the rights
// to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
// copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in
// all copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN
// THE SOFTWARE.

#![forbid(unsafe_code)]

//! Register-only AArch64 CRC, AES, SHA-1 and SHA-256 instructions.
//!
//! Adapted from the ARMeilleure reference source from
//! AOE-234/metal-backend, Smash Couch 59.0.0.
//!
//! Vector lane zero occupies the least significant bits of a register.
//! All intermediate arithmetic uses unsigned integers. SHA additions wrap
//! independently within each 32-bit word.

use std::array;

// The only variable fields in the selected SetA64 declarations are
// Rd [4:0], Rn [9:5], and, for three-register instructions, Rm [20:16].
const TWO_REG_MASK: u32 = 0xffff_fc00;
const THREE_REG_MASK: u32 = 0xffe0_fc00;

// Reflected CRC polynomials.
const IEEE: u32 = 0xedb8_8320;
const CASTAGNOLI: u32 = 0x82f6_3b78;

type Words = [u32; 4];

/// Executes one supported AArch64 instruction.
///
/// Integer register 31 reads as zero and discards writes. All 32 vector
/// registers, including V31, are ordinary architectural registers.
///
/// Returns `true` for a recognized encoding, including a discarded X31
/// write. Returns `false` without modifying either register bank for every
/// other encoding.
///
/// No memory, flags, instruction pointer or external state are accessed.
#[must_use]
pub fn execute(op: u32, x: &mut [u64; 31], v: &mut [u128; 32]) -> bool {
    let rd = (op & 31) as usize;
    let rn = ((op >> 5) & 31) as usize;
    let rm = ((op >> 16) & 31) as usize;

    let op3 = op & THREE_REG_MASK;

    // Match sf and size together. Only the X forms permit sf = 1.
    let crc_params = match op3 {
        0x1ac0_4000 => Some((8, IEEE)),        // CRC32B
        0x1ac0_4400 => Some((16, IEEE)),       // CRC32H
        0x1ac0_4800 => Some((32, IEEE)),       // CRC32W
        0x9ac0_4c00 => Some((64, IEEE)),       // CRC32X
        0x1ac0_5000 => Some((8, CASTAGNOLI)),  // CRC32CB
        0x1ac0_5400 => Some((16, CASTAGNOLI)), // CRC32CH
        0x1ac0_5800 => Some((32, CASTAGNOLI)), // CRC32CW
        0x9ac0_5c00 => Some((64, CASTAGNOLI)), // CRC32CX
        _ => None,
    };

    if let Some((bits, polynomial)) = crc_params {
        // Snapshot both operands before taking a mutable destination.
        let seed = x.get(rn).copied().unwrap_or(0) as u32;
        let data = x.get(rm).copied().unwrap_or(0);

        if let Some(dst) = x.get_mut(rd) {
            *dst = u64::from(crc_update(seed, data, bits, polynomial));
        }

        return true;
    }

    // Every index is a five-bit field. Preserve the original destination
    // until the complete instruction result has been calculated.
    let d = v[rd];
    let n = v[rn];

    let result = match op & TWO_REG_MASK {
        0x4e28_4800 => aes_round(d ^ n, false), // AESE
        0x4e28_5800 => aes_round(d ^ n, true),  // AESD
        0x4e28_6800 => mix_columns(n, false),   // AESMC
        0x4e28_7800 => mix_columns(n, true),    // AESIMC

        // SHA1H writes a scalar S register and clears its upper bits.
        0x5e28_0800 => u128::from((n as u32).rotate_right(2)),

        0x5e28_1800 => pack(sha1su1(words(d), words(n))),
        0x5e28_2800 => pack(sha256su0(words(d), words(n))),

        _ => {
            let d = words(d);
            let n = words(n);
            let m = words(v[rm]);

            pack(match op3 {
                0x5e00_0000 => sha1_rounds(d, n[0], m, choose), // SHA1C
                0x5e00_1000 => sha1_rounds(d, n[0], m, parity), // SHA1P
                0x5e00_2000 => sha1_rounds(d, n[0], m, majority), // SHA1M
                0x5e00_3000 => sha1su0(d, n, m),

                // SHA256H2 takes ABCD from Rn and EFGH from the old Rd.
                0x5e00_4000 => sha256_rounds(d, n, m).0, // SHA256H
                0x5e00_5000 => sha256_rounds(n, d, m).1, // SHA256H2
                0x5e00_6000 => sha256su1(d, n, m),

                _ => return false,
            })
        }
    };

    v[rd] = result;
    true
}

// -------------------------------------------------------------------------
// Integer CRC instructions
// -------------------------------------------------------------------------

// Consume exactly the selected number of low bits, least significant first.
// The instruction uses the accumulator directly, with no initial
// or final complement.
fn crc_update(mut crc: u32, mut data: u64, bits: u32, polynomial: u32) -> u32 {
    for _ in 0..bits {
        let feedback = (crc ^ data as u32) & 1;
        crc = (crc >> 1) ^ (polynomial & 0u32.wrapping_sub(feedback));
        data >>= 1;
    }

    crc
}

// -------------------------------------------------------------------------
// Vector representation
// -------------------------------------------------------------------------

fn words(value: u128) -> Words {
    [
        value as u32,
        (value >> 32) as u32,
        (value >> 64) as u32,
        (value >> 96) as u32,
    ]
}

fn pack([a, b, c, d]: Words) -> u128 {
    u128::from(a) | (u128::from(b) << 32) | (u128::from(c) << 64) | (u128::from(d) << 96)
}

// -------------------------------------------------------------------------
// AES
// -------------------------------------------------------------------------

// Multiplication in GF(2^8), reduced modulo x^8 + x^4 + x^3 + x + 1.
const fn gf_mul(mut a: u8, mut b: u8) -> u8 {
    let mut product = 0u8;

    while b != 0 {
        if b & 1 != 0 {
            product ^= a;
        }

        let high = a & 0x80;
        a <<= 1;

        if high != 0 {
            a ^= 0x1b;
        }

        b >>= 1;
    }

    product
}

// Generate both substitution tables at compile time.
//
// The multiplicative inverse of a nonzero byte is its 254th power.
// The same calculation maps zero to zero before the affine transform.
const fn make_sboxes() -> ([u8; 256], [u8; 256]) {
    let mut forward = [0u8; 256];
    let mut inverse = [0u8; 256];
    let mut i = 0usize;

    while i < 256 {
        let mut power = i as u8;
        let mut reciprocal = 1u8;
        let mut k = 0;

        // 254 = 2 + 4 + 8 + 16 + 32 + 64 + 128.
        while k < 7 {
            power = gf_mul(power, power);
            reciprocal = gf_mul(reciprocal, power);
            k += 1;
        }

        let s = reciprocal
            ^ reciprocal.rotate_left(1)
            ^ reciprocal.rotate_left(2)
            ^ reciprocal.rotate_left(3)
            ^ reciprocal.rotate_left(4)
            ^ 0x63;

        forward[i] = s;
        inverse[s as usize] = i as u8;
        i += 1;
    }

    (forward, inverse)
}

static SBOXES: ([u8; 256], [u8; 256]) = make_sboxes();

// Input is the XOR of the original destination and source registers.
// Each column consists of four consecutive low-to-high register bytes.
fn aes_round(input: u128, inverse: bool) -> u128 {
    let src = input.to_le_bytes();
    let table = if inverse { &SBOXES.1 } else { &SBOXES.0 };

    let out = array::from_fn(|i| {
        let row = i & 3;
        let shift = row * 4;

        // Gather the byte belonging to this output row and column.
        // i is at most 15 and shift is at most 12.
        let index = if inverse {
            (i + 16 - shift) & 15
        } else {
            (i + shift) & 15
        };

        table[usize::from(src[index])]
    });

    u128::from_le_bytes(out)
}

fn mix_columns(input: u128, inverse: bool) -> u128 {
    let src = input.to_le_bytes();
    let mut out = [0u8; 16];

    // Each subsequent matrix row is a cyclic shift of the first.
    let coefficients = if inverse {
        [0x0e, 0x0b, 0x0d, 0x09]
    } else {
        [0x02, 0x03, 0x01, 0x01]
    };

    for base in [0usize, 4, 8, 12] {
        for row in 0..4 {
            let mut result = 0u8;

            for (j, &factor) in coefficients.iter().enumerate() {
                let index = base + ((row + j) & 3);
                result ^= gf_mul(src[index], factor);
            }

            out[base + row] = result;
        }
    }

    u128::from_le_bytes(out)
}

// -------------------------------------------------------------------------
// SHA Boolean functions
// -------------------------------------------------------------------------

fn choose(x: u32, y: u32, z: u32) -> u32 {
    (x & y) ^ (!x & z)
}

fn parity(x: u32, y: u32, z: u32) -> u32 {
    x ^ y ^ z
}

fn majority(x: u32, y: u32, z: u32) -> u32 {
    (x & y) ^ (x & z) ^ (y & z)
}

// -------------------------------------------------------------------------
// SHA-1
// -------------------------------------------------------------------------

// Rm contains four successive message-plus-constant words.
// Rn supplies only its low 32-bit word.
fn sha1_rounds(mut abcd: Words, mut e: u32, wk: Words, f: fn(u32, u32, u32) -> u32) -> Words {
    for word in wk {
        let [a, b, c, d] = abcd;

        let next = a
            .rotate_left(5)
            .wrapping_add(f(b, c, d))
            .wrapping_add(e)
            .wrapping_add(word);

        abcd = [next, a, b.rotate_right(2), c];
        e = d;
    }

    abcd
}

fn sha1su0(d: Words, n: Words, m: Words) -> Words {
    let middle = [d[2], d[3], n[0], n[1]];
    array::from_fn(|i| d[i] ^ middle[i] ^ m[i])
}

fn sha1su1(d: Words, n: Words) -> Words {
    let first = (d[0] ^ n[1]).rotate_left(1);

    [
        first,
        (d[1] ^ n[2]).rotate_left(1),
        (d[2] ^ n[3]).rotate_left(1),
        // The fourth word depends on the newly generated first word.
        (d[3] ^ first).rotate_left(1),
    ]
}

// -------------------------------------------------------------------------
// SHA-256
// -------------------------------------------------------------------------

fn big_sigma0(x: u32) -> u32 {
    x.rotate_right(2) ^ x.rotate_right(13) ^ x.rotate_right(22)
}

fn big_sigma1(x: u32) -> u32 {
    x.rotate_right(6) ^ x.rotate_right(11) ^ x.rotate_right(25)
}

fn small_sigma0(x: u32) -> u32 {
    x.rotate_right(7) ^ x.rotate_right(18) ^ (x >> 3)
}

fn small_sigma1(x: u32) -> u32 {
    x.rotate_right(17) ^ x.rotate_right(19) ^ (x >> 10)
}

// Return both halves of the state after four rounds.
// The decoder selects the half written by SHA256H or SHA256H2.
fn sha256_rounds(mut abcd: Words, mut efgh: Words, wk: Words) -> (Words, Words) {
    for word in wk {
        let [a, b, c, d] = abcd;
        let [e, f, g, h] = efgh;

        let t1 = h
            .wrapping_add(big_sigma1(e))
            .wrapping_add(choose(e, f, g))
            .wrapping_add(word);

        let t2 = big_sigma0(a).wrapping_add(majority(a, b, c));

        abcd = [t1.wrapping_add(t2), a, b, c];
        efgh = [d.wrapping_add(t1), e, f, g];
    }

    (abcd, efgh)
}

fn sha256su0(d: Words, n: Words) -> Words {
    let next = [d[1], d[2], d[3], n[0]];
    array::from_fn(|i| d[i].wrapping_add(small_sigma0(next[i])))
}

fn sha256su1(d: Words, n: Words, m: Words) -> Words {
    let schedule =
        |a: u32, b: u32, previous: u32| a.wrapping_add(b).wrapping_add(small_sigma1(previous));

    let first = schedule(d[0], n[1], m[2]);
    let second = schedule(d[1], n[2], m[3]);

    [
        first,
        second,
        schedule(d[2], n[3], first),
        schedule(d[3], m[0], second),
    ]
}

// -------------------------------------------------------------------------
// Deferred synthetic register tests
// -------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::execute;

    // Expected values are supplied independently of the implementation.
    // Each helper compares both complete architectural register banks.

    fn check_integer(op: u32, mut x: [u64; 31], write: Option<(usize, u64)>) {
        let mut expected = x;
        let mut v = [0xa5a5_5a5a_1234_5678u128; 32];
        let original_v = v;

        if let Some((rd, value)) = write {
            expected[rd] = value;
        }

        assert!(execute(op, &mut x, &mut v), "rejected {op:08x}");
        assert_eq!(x, expected, "integer result for {op:08x}");
        assert_eq!(v, original_v, "vector side effect for {op:08x}");
    }

    fn check_vector(op: u32, mut v: [u128; 32], rd: usize, value: u128) {
        let mut expected = v;
        expected[rd] = value;

        let mut x = [0xdead_beef_1122_3344u64; 31];
        let original_x = x;

        assert!(execute(op, &mut x, &mut v), "rejected {op:08x}");
        assert_eq!(v, expected, "vector result for {op:08x}");
        assert_eq!(x, original_x, "integer side effect for {op:08x}");
    }

    fn reject(op: u32) {
        let mut x: [u64; 31] = std::array::from_fn(|i| 0x1234_5678_9abc_def0u64 ^ i as u64);
        let mut v: [u128; 32] =
            std::array::from_fn(|i| 0x01234567_89abcdef_fedcba98_76543210u128 ^ i as u128);

        let original_x = x;
        let original_v = v;

        assert!(!execute(op, &mut x, &mut v), "accepted {op:08x}");
        assert_eq!(x, original_x, "integer mutation for {op:08x}");
        assert_eq!(v, original_v, "vector mutation for {op:08x}");
    }

    #[test]
    fn crc_all_widths_and_polynomials() {
        // A single set bit followed by zero, one, two or three zero
        // bits produces the reflected polynomial shifted accordingly.
        // High data bits outside the selected width must be ignored.
        let cases: [(u32, u64, u64); 8] = [
            (0x1ac2_4020, 0xffff_ffff_ffff_ff80, 0xedb8_8320),
            (0x1ac2_4420, 0xffff_ffff_ffff_4000, 0x76dc_4190),
            (0x1ac2_4820, 0xffff_ffff_2000_0000, 0x3b6e_20c8),
            (0x9ac2_4c20, 0x1000_0000_0000_0000, 0x1db7_1064),
            (0x1ac2_5020, 0xffff_ffff_ffff_ff80, 0x82f6_3b78),
            (0x1ac2_5420, 0xffff_ffff_ffff_4000, 0x417b_1dbc),
            (0x1ac2_5820, 0xffff_ffff_2000_0000, 0x20bd_8ede),
            (0x9ac2_5c20, 0x1000_0000_0000_0000, 0x105e_c76f),
        ];

        for (op, data, expected) in cases {
            let mut x = [u64::MAX; 31];
            x[1] = 0xffff_ffff_0000_0000;
            x[2] = data;

            check_integer(op, x, Some((0, expected)));
        }
    }

    #[test]
    fn crc_zero_register_and_overlapping_operands() {
        let mut x = [u64::MAX; 31];

        // CRC32B W30, W30, WZR
        // CRC32B(0, 1) = 0x77073096, XOR the shifted accumulator.
        x[30] = 0xdead_beef_1234_5601;
        check_integer(0x1adf_43de, x, Some((30, 0x7715_04c0)));

        // CRC32CB W2, WZR, W2
        x[2] = 0xffff_ffff_ffff_ff01;
        check_integer(0x1ac2_53e2, x, Some((2, 0xf26b_8303)));

        // CRC32W W3, W3, W3
        // Identical low words cancel before polynomial reduction.
        x[3] = 0x0123_4567_89ab_cdef;
        check_integer(0x1ac3_4863, x, Some((3, 0)));

        // CRC32X W2, W1, X2
        // The low word cancels the accumulator. Only bit 63 remains.
        x[1] = 0xdead_beef_89ab_cdef;
        x[2] = 0x8000_0000_89ab_cdef;
        check_integer(0x9ac2_4c22, x, Some((2, 0xedb8_8320)));

        // CRC32CX WZR, W1, X2
        check_integer(0x9ac2_5c3f, x, None);

        // CRC32B W0, WZR, WZR
        check_integer(0x1adf_43e0, x, Some((0, 0)));
    }

    #[test]
    fn aes_rounds_apply_xor_before_substitution() {
        let mut v = [u128::MAX; 32];

        // The XOR of the two input registers contains bytes 00 through 0f.
        v[0] = 0x00000000_00000000_07060504_03020100;
        v[1] = 0x0f0e0d0c_0b0a0908_00000000_00000000;

        // Forward row gathering uses input byte indices
        // 0, 5, 10, 15, 4, 9, 14, 3, 8, 13, 2, 7, 12, 1, 6, 11.
        let encrypted = u128::from_le_bytes([
            0x63, 0x6b, 0x67, 0x76, 0xf2, 0x01, 0xab, 0x7b, 0x30, 0xd7, 0x77, 0xc5, 0xfe, 0x7c,
            0x6f, 0x2b,
        ]);

        let decrypted = u128::from_le_bytes([
            0x52, 0xf3, 0xa3, 0x38, 0x30, 0x09, 0xd7, 0x9e, 0xbf, 0x36, 0x6a, 0xfb, 0x81, 0x40,
            0xa5, 0xd5,
        ]);

        check_vector(0x4e28_4820, v, 0, encrypted);
        check_vector(0x4e28_5820, v, 0, decrypted);
    }

    #[test]
    fn aes_rounds_with_identical_operands_and_v31() {
        let mut v = [0u128; 32];
        v[31] = 0x01234567_89abcdef_fedcba98_76543210;

        // V31 XOR V31 is zero in every byte.
        check_vector(0x4e28_4bff, v, 31, u128::from_le_bytes([0x63; 16]));
        check_vector(0x4e28_5bff, v, 31, u128::from_le_bytes([0x52; 16]));
    }

    #[test]
    fn aes_mix_columns_independent_basis_vectors() {
        let mut v = [u128::MAX; 32];

        // Each column isolates one matrix coefficient column.
        // The last column also exercises reduction of a high input bit.
        v[1] = 0x80000000_00010000_00000100_00000001;

        let forward = 0x1b9b8080_01020301_01010203_03010102;
        let inverse = 0x41f7daec_090e0b0d_0d090e0b_0b0d090e;

        check_vector(0x4e28_6820, v, 0, forward);
        check_vector(0x4e28_7820, v, 0, inverse);

        // In-place AESMC and AESIMC must snapshot the complete source.
        v[31] = v[1];
        check_vector(0x4e28_6bff, v, 31, forward);
        check_vector(0x4e28_7bff, v, 31, inverse);
    }

    #[test]
    fn aes_mix_zero_and_uniform_columns() {
        let mut v = [0u128; 32];
        v[0] = u128::MAX;

        check_vector(0x4e28_6820, v, 0, 0);
        check_vector(0x4e28_7820, v, 0, 0);

        // The coefficients in each row XOR to one.
        v[1] = 0xffffffff_80808080_55555555_01010101;

        check_vector(0x4e28_6820, v, 0, v[1]);
        check_vector(0x4e28_7820, v, 0, v[1]);
    }

    #[test]
    fn sha1_round_functions_and_scalar_source() {
        let mut v = [0u128; 32];

        // Initial ABCD = [1, 2, 3, 4], E = 5, WK = [6, 7, 8, 9].
        // The upper 96 bits of Rn must have no effect.
        v[0] = 0x00000004_00000003_00000002_00000001;
        v[1] = 0xffffffff_ffffffff_ffffffff_00000005;
        v[2] = 0x00000009_00000008_00000007_00000006;

        // Successive A values for SHA1C are
        // 00000031, 0000062d, 8000c5ab, c018b585.
        check_vector(0x5e02_0020, v, 0, 0x4000000c_4000018b_8000c5ab_c018b585);

        // Successive A values for SHA1P are
        // 00000030, 8000060d, c000c1eb, 40184382.
        check_vector(0x5e02_1020, v, 0, 0x0000000c_60000183_c000c1eb_40184382);

        // Successive A values for SHA1M are
        // 0000002d, 000005ac, 0000b58b, c016b171.
        check_vector(0x5e02_2020, v, 0, 0x4000000b_0000016b_0000b58b_c016b171);
    }

    #[test]
    fn sha1h_clears_upper_bits() {
        let mut v = [u128::MAX; 32];
        v[31] = 0xffffffff_ffffffff_ffffffff_80000003;

        // ROR32(0x80000003, 2) = 0xe0000000.
        check_vector(0x5e28_0bff, v, 31, 0xe000_0000);

        v[1] = 1;
        check_vector(0x5e28_0820, v, 0, 0x4000_0000);

        v[1] = 0xffff_ffff_0000_0000;
        check_vector(0x5e28_0820, v, 0, 0);
    }

    #[test]
    fn sha1_schedule_and_overlapping_source() {
        let mut v = [0u128; 32];

        v[0] = 0x00000008_00000004_00000002_00000001;
        v[1] = 0x00000080_00000040_00000020_00000010;
        v[2] = 0x00000800_00000400_00000200_00000100;

        check_vector(0x5e02_3020, v, 0, 0x00000828_00000414_0000020a_00000105);

        // SHA1SU0 V0.4S, V1.4S, V0.4S
        // The original Rd and Rm cancel word for word.
        check_vector(0x5e00_3020, v, 0, 0x00000020_00000010_00000008_00000004);

        v[0] = 0x00000008_00000004_80000001_80000000;

        // SHA1SU1 produces [0x41, 0x83, 0x108, 0x92].
        // The fourth result is ROL32(8 XOR 0x41, 1).
        check_vector(0x5e28_1820, v, 0, 0x00000092_00000108_00000083_00000041);
    }

    #[test]
    fn sha256_round_halves_and_wrapping() {
        let mut v = [0u128; 32];

        // ABCD = [0, 0, 0, 1], EFGH = [0, 0, 0, 2].
        // WK = [0xfffffffd, 2, 3, 4].
        v[0] = 0x00000001_00000000_00000000_00000000;
        v[1] = 0x00000002_00000000_00000000_00000000;
        v[2] = 0x00000004_00000003_00000002_fffffffd;

        // After round 1, A = ffffffff and E = 0.
        // After round 2, A = 1 and E = 2.
        // After round 3, A = 48480504 and E = 08400103.
        // Round 4 gives T1 = 0c408986 and T2 = 626c5725.

        // SHA256H Q0, Q1, V2.4S
        check_vector(0x5e02_4020, v, 0, 0xffffffff_00000001_48480504_6eace0ab);

        // SHA256H2 Q1, Q0, V2.4S uses the same original state.
        check_vector(0x5e02_5001, v, 1, 0x00000000_00000002_08400103_0c408986);
    }

    #[test]
    fn sha256_schedule_and_word_dependencies() {
        let mut v = [0u128; 32];

        v[0] = 0x00000004_00000002_00000001_ffffffff;
        v[1] = 0x00000040_00000020_00000010_00000008;
        v[2] = 0x00000002_00000001_00000100_00000080;

        // Small sigma0 at 1, 2, 4 and 8 gives
        // 02004000, 04008000, 08010000, 10020001.
        check_vector(0x5e28_2820, v, 0, 0x10020005_08010002_04008001_02003fff);

        // The first two newly generated words are a00f and 14021.
        // Small sigma1 of those words gives 44066028 and 8814a050.
        check_vector(0x5e02_6020, v, 0, 0x8814a0d4_4406606a_00014021_0000a00f);

        // SHA256SU1 V31.4S, V31.4S, V31.4S
        v[31] = 1;
        check_vector(0x5e1f_63ff, v, 31, 0x00000001_0000a000_00000000_00000001);
    }

    #[test]
    fn sha_zero_state_and_all_registers_aliased() {
        let v = [0u128; 32];

        for op in [
            0x5e1f_03ff, // SHA1C
            0x5e1f_13ff, // SHA1P
            0x5e1f_23ff, // SHA1M
            0x5e1f_33ff, // SHA1SU0
            0x5e1f_43ff, // SHA256H
            0x5e1f_53ff, // SHA256H2
            0x5e1f_63ff, // SHA256SU1
            0x5e28_0bff, // SHA1H
            0x5e28_1bff, // SHA1SU1
            0x5e28_2bff, // SHA256SU0
        ] {
            check_vector(op, v, 31, 0);
        }
    }

    #[test]
    fn reject_invalid_crc_sf_and_size_combinations() {
        // Each encoding has the opposite sf bit from its SetA64 entry.
        for op in [
            0x9ac2_4020,
            0x9ac2_4420,
            0x9ac2_4820,
            0x1ac2_4c20,
            0x9ac2_5020,
            0x9ac2_5420,
            0x9ac2_5820,
            0x1ac2_5c20,
        ] {
            reject(op);
        }
    }

    #[test]
    fn reject_invalid_two_register_fixed_fields() {
        // Bits 20:16 are fixed to 01000 in every supported two-register
        // instruction. A three-register mask here would accept bad words.
        let templates = [
            0x4e20_4820, // AESE
            0x4e20_5820, // AESD
            0x4e20_6820, // AESMC
            0x4e20_7820, // AESIMC
            0x5e20_0820, // SHA1H
            0x5e20_1820, // SHA1SU1
            0x5e20_2820, // SHA256SU0
        ];

        for base in templates {
            for field in 0..32u32 {
                if field != 8 {
                    reject(base | (field << 16));
                }
            }
        }
    }

    #[test]
    fn reject_reserved_and_unrelated_encodings_atomically() {
        for op in [
            0x0000_0000,
            0xffff_ffff,
            0xd503_201f, // NOP
            0x8b02_0020, // ADD
            0xf940_0020, // LDR
            0x1ac2_2020, // unrelated integer operation
            0x1ac2_6020, // outside CRC opcode range
            0x3ac2_4020, // changed fixed CRC prefix
            0x0e28_4820, // invalid AES vector width
            0x4e68_4820, // invalid AES size
            0x4ea8_6820, // invalid AES size
            0x4e28_4020, // invalid AES subopcode
            0x4e28_4c20, // changed AES bit 10
            0x4e28_7c20, // changed AESIMC bit 10
            0x5e28_3820, // unsupported SHA two-register subopcode
            0x5e28_0c20, // changed SHA1H bit 10
            0x5e68_1820, // invalid SHA1SU1 size
            0x5e02_7020, // unsupported SHA three-register subopcode
            0x5e02_0420, // changed SHA1C bit 10
            0x5e02_4820, // changed SHA256H bit 11
            0x5e42_4020, // invalid SHA256H size
            0x5e22_5020, // changed SHA256H2 bit 21
            0x1e02_6020, // invalid SHA vector prefix
            0x7e02_0020, // invalid SHA prefix
            0x4e22_e020, // PMULL2 is outside this crate
        ] {
            reject(op);
        }
    }
}
