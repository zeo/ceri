// pure-rust fips 180-4 sha-512 and rfc 8032 ed25519 manifest signing and offline verification

use super::{app_files, read_regular_file_bounded};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

pub(super) const MANIFEST_FILENAME: &str = "ceri-manifest.json";
pub(super) const SIGNATURE_FILENAME: &str = "ceri-manifest.sig";
pub(super) const SBOM_FILENAME: &str = "ceri-sbom.json";
pub(super) const DETACHED_SIG_VERSION: u32 = 1;
pub(super) const DETACHED_SIG_DOMAIN: &str = "ceri-detached-sig-v1";
pub(super) const DEB_EMBEDDED_SIG_MEMBER: &str = "_ceri.sig";
pub(super) const MACOS_EMBEDDED_SIG_PATH: &str = "Contents/_CodeSignature/ceri-bundle.sig";
const MAX_KEY_FILE_BYTES: u64 = 4096;
const MAX_MANIFEST_BYTES: u64 = 16 * 1024 * 1024;
pub(super) const MAX_SIGNATURE_BYTES: u64 = 4096;
pub(super) const MAX_ARTIFACT_BYTES: u64 = super::MAX_BUNDLE_TOTAL_BYTES + 64 * 1024 * 1024;

const SHA512_INIT: [u64; 8] = [
    0x6a09e667f3bcc908,
    0xbb67ae8584caa73b,
    0x3c6ef372fe94f82b,
    0xa54ff53a5f1d36f1,
    0x510e527fade682d1,
    0x9b05688c2b3e6c1f,
    0x1f83d9abfb41bd6b,
    0x5be0cd19137e2179,
];

const SHA512_K: [u64; 80] = [
    0x428a2f98d728ae22,
    0x7137449123ef65cd,
    0xb5c0fbcfec4d3b2f,
    0xe9b5dba58189dbbc,
    0x3956c25bf348b538,
    0x59f111f1b605d019,
    0x923f82a4af194f9b,
    0xab1c5ed5da6d8118,
    0xd807aa98a3030242,
    0x12835b0145706fbe,
    0x243185be4ee4b28c,
    0x550c7dc3d5ffb4e2,
    0x72be5d74f27b896f,
    0x80deb1fe3b1696b1,
    0x9bdc06a725c71235,
    0xc19bf174cf692694,
    0xe49b69c19ef14ad2,
    0xefbe4786384f25e3,
    0x0fc19dc68b8cd5b5,
    0x240ca1cc77ac9c65,
    0x2de92c6f592b0275,
    0x4a7484aa6ea6e483,
    0x5cb0a9dcbd41fbd4,
    0x76f988da831153b5,
    0x983e5152ee66dfab,
    0xa831c66d2db43210,
    0xb00327c898fb213f,
    0xbf597fc7beef0ee4,
    0xc6e00bf33da88fc2,
    0xd5a79147930aa725,
    0x06ca6351e003826f,
    0x142929670a0e6e70,
    0x27b70a8546d22ffc,
    0x2e1b21385c26c926,
    0x4d2c6dfc5ac42aed,
    0x53380d139d95b3df,
    0x650a73548baf63de,
    0x766a0abb3c77b2a8,
    0x81c2c92e47edaee6,
    0x92722c851482353b,
    0xa2bfe8a14cf10364,
    0xa81a664bbc423001,
    0xc24b8b70d0f89791,
    0xc76c51a30654be30,
    0xd192e819d6ef5218,
    0xd69906245565a910,
    0xf40e35855771202a,
    0x106aa07032bbd1b8,
    0x19a4c116b8d2d0c8,
    0x1e376c085141ab53,
    0x2748774cdf8eeb99,
    0x34b0bcb5e19b48a8,
    0x391c0cb3c5c95a63,
    0x4ed8aa4ae3418acb,
    0x5b9cca4f7763e373,
    0x682e6ff3d6b2b8a3,
    0x748f82ee5defb2fc,
    0x78a5636f43172f60,
    0x84c87814a1f0ab72,
    0x8cc702081a6439ec,
    0x90befffa23631e28,
    0xa4506cebde82bde9,
    0xbef9a3f7b2c67915,
    0xc67178f2e372532b,
    0xca273eceea26619c,
    0xd186b8c721c0c207,
    0xeada7dd6cde0eb1e,
    0xf57d4f7fee6ed178,
    0x06f067aa72176fba,
    0x0a637dc5a2c898a6,
    0x113f9804bef90dae,
    0x1b710b35131c471b,
    0x28db77f523047d84,
    0x32caab7b40c72493,
    0x3c9ebe0a15c9bebc,
    0x431d67c49c100d4c,
    0x4cc5d4becb3e42b6,
    0x597f299cfc657e2a,
    0x5fcb6fab3ad6faec,
    0x6c44198c4a475817,
];

pub(super) struct Sha512 {
    state: [u64; 8],
    block: [u8; 128],
    block_len: usize,
    total_len: u128,
}

impl Sha512 {
    pub(super) fn new() -> Self {
        Self {
            state: SHA512_INIT,
            block: [0u8; 128],
            block_len: 0,
            total_len: 0,
        }
    }

    pub(super) fn update(&mut self, mut input: &[u8]) {
        self.total_len = self.total_len.wrapping_add(input.len() as u128);
        if self.block_len > 0 {
            let take = (128 - self.block_len).min(input.len());
            self.block[self.block_len..self.block_len + take].copy_from_slice(&input[..take]);
            self.block_len += take;
            input = &input[take..];
            if self.block_len == 128 {
                let block = self.block;
                compress_sha512(&mut self.state, &block);
                self.block_len = 0;
            }
        }
        while input.len() >= 128 {
            let block: &[u8; 128] = input[..128].try_into().unwrap();
            compress_sha512(&mut self.state, block);
            input = &input[128..];
        }
        if !input.is_empty() {
            self.block[..input.len()].copy_from_slice(input);
            self.block_len = input.len();
        }
    }

    pub(super) fn finalize(mut self) -> [u8; 64] {
        let bit_len = self.total_len.wrapping_mul(8);
        self.block[self.block_len] = 0x80;
        self.block_len += 1;
        if self.block_len > 112 {
            self.block[self.block_len..128].fill(0);
            let block = self.block;
            compress_sha512(&mut self.state, &block);
            self.block_len = 0;
        }
        self.block[self.block_len..112].fill(0);
        self.block[112..128].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.block;
        compress_sha512(&mut self.state, &block);
        let mut out = [0u8; 64];
        for (chunk, &word) in out.as_chunks_mut::<8>().0.iter_mut().zip(&self.state) {
            *chunk = word.to_be_bytes();
        }
        out
    }
}

#[cfg_attr(debug_assertions, inline(never))]
fn compress_sha512(state: &mut [u64; 8], block: &[u8; 128]) {
    let mut w = [0u64; 80];
    for (i, chunk) in block.as_chunks::<8>().0.iter().enumerate() {
        w[i] = u64::from_be_bytes(*chunk);
    }
    for i in 16..80 {
        let s0 = w[i - 15].rotate_right(1) ^ w[i - 15].rotate_right(8) ^ (w[i - 15] >> 7);
        let s1 = w[i - 2].rotate_right(19) ^ w[i - 2].rotate_right(61) ^ (w[i - 2] >> 6);
        w[i] = w[i - 16]
            .wrapping_add(s0)
            .wrapping_add(w[i - 7])
            .wrapping_add(s1);
    }
    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
    for i in 0..80 {
        let s1 = e.rotate_right(14) ^ e.rotate_right(18) ^ e.rotate_right(41);
        let ch = (e & f) ^ ((!e) & g);
        let t1 = h
            .wrapping_add(s1)
            .wrapping_add(ch)
            .wrapping_add(SHA512_K[i])
            .wrapping_add(w[i]);
        let s0 = a.rotate_right(28) ^ a.rotate_right(34) ^ a.rotate_right(39);
        let maj = (a & b) ^ (a & c) ^ (b & c);
        let t2 = s0.wrapping_add(maj);
        h = g;
        g = f;
        f = e;
        e = d.wrapping_add(t1);
        d = c;
        c = b;
        b = a;
        a = t1.wrapping_add(t2);
    }
    state[0] = state[0].wrapping_add(a);
    state[1] = state[1].wrapping_add(b);
    state[2] = state[2].wrapping_add(c);
    state[3] = state[3].wrapping_add(d);
    state[4] = state[4].wrapping_add(e);
    state[5] = state[5].wrapping_add(f);
    state[6] = state[6].wrapping_add(g);
    state[7] = state[7].wrapping_add(h);
}

pub(super) fn sha512(data: &[u8]) -> [u8; 64] {
    let mut h = Sha512::new();
    h.update(data);
    h.finalize()
}

const SHA256_INIT: [u32; 8] = [
    0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
];

const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

#[cfg_attr(debug_assertions, inline(never))]
fn compress_sha256(state: &mut [u32; 8], block: &[u8; 64]) {
    let mut w = [0u32; 64];
    for (i, chunk) in block.as_chunks::<4>().0.iter().enumerate() {
        w[i] = u32::from_be_bytes(*chunk);
    }
    for i in 16..64 {
        let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
        let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
        w[i] = w[i - 16]
            .wrapping_add(s0)
            .wrapping_add(w[i - 7])
            .wrapping_add(s1);
    }
    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
    for i in 0..64 {
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let ch = (e & f) ^ ((!e) & g);
        let t1 = h
            .wrapping_add(s1)
            .wrapping_add(ch)
            .wrapping_add(SHA256_K[i])
            .wrapping_add(w[i]);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let maj = (a & b) ^ (a & c) ^ (b & c);
        let t2 = s0.wrapping_add(maj);
        h = g;
        g = f;
        f = e;
        e = d.wrapping_add(t1);
        d = c;
        c = b;
        b = a;
        a = t1.wrapping_add(t2);
    }
    state[0] = state[0].wrapping_add(a);
    state[1] = state[1].wrapping_add(b);
    state[2] = state[2].wrapping_add(c);
    state[3] = state[3].wrapping_add(d);
    state[4] = state[4].wrapping_add(e);
    state[5] = state[5].wrapping_add(f);
    state[6] = state[6].wrapping_add(g);
    state[7] = state[7].wrapping_add(h);
}

pub(super) fn sha256(mut input: &[u8]) -> [u8; 32] {
    let mut state = SHA256_INIT;
    let bit_len = (input.len() as u64).wrapping_mul(8);
    while input.len() >= 64 {
        let block: &[u8; 64] = input[..64].try_into().unwrap();
        compress_sha256(&mut state, block);
        input = &input[64..];
    }
    let mut tail = [0u8; 64];
    tail[..input.len()].copy_from_slice(input);
    tail[input.len()] = 0x80;
    if input.len() >= 56 {
        compress_sha256(&mut state, &tail);
        tail.fill(0);
    }
    tail[56..64].copy_from_slice(&bit_len.to_be_bytes());
    compress_sha256(&mut state, &tail);
    let mut out = [0u8; 32];
    for (chunk, &word) in out.as_chunks_mut::<4>().0.iter_mut().zip(&state) {
        *chunk = word.to_be_bytes();
    }
    out
}

// field arithmetic modulo p = 2^255 - 19 using five 51-bit limbs
const MASK51: u64 = (1u64 << 51) - 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Fe([u64; 5]);

impl Fe {
    const ZERO: Self = Self([0, 0, 0, 0, 0]);
    const ONE: Self = Self([1, 0, 0, 0, 0]);

    fn from_u64(v: u64) -> Self {
        Self([v & MASK51, v >> 51, 0, 0, 0])
    }

    fn from_bytes_unchecked(bytes: &[u8; 32]) -> Self {
        let load8 = |at: usize| u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap());
        let l0 = load8(0) & MASK51;
        let l1 = (load8(6) >> 3) & MASK51;
        let l2 = (load8(12) >> 6) & MASK51;
        let l3 = (load8(19) >> 1) & MASK51;
        let l4 = (load8(24) >> 12) & MASK51;
        Self([l0, l1, l2, l3, l4])
    }

    fn carry_reduce(mut limbs: [u64; 5]) -> Self {
        for _ in 0..2 {
            let c0 = limbs[0] >> 51;
            limbs[0] &= MASK51;
            limbs[1] += c0;
            let c1 = limbs[1] >> 51;
            limbs[1] &= MASK51;
            limbs[2] += c1;
            let c2 = limbs[2] >> 51;
            limbs[2] &= MASK51;
            limbs[3] += c2;
            let c3 = limbs[3] >> 51;
            limbs[3] &= MASK51;
            limbs[4] += c3;
            let c4 = limbs[4] >> 51;
            limbs[4] &= MASK51;
            limbs[0] += c4 * 19;
        }
        Self(limbs)
    }

    fn add(self, rhs: Self) -> Self {
        Self::carry_reduce([
            self.0[0] + rhs.0[0],
            self.0[1] + rhs.0[1],
            self.0[2] + rhs.0[2],
            self.0[3] + rhs.0[3],
            self.0[4] + rhs.0[4],
        ])
    }

    fn sub(self, rhs: Self) -> Self {
        // add 2p so limbwise subtraction never underflows
        const TWO_P0: u64 = 2 * (MASK51 - 18);
        const TWO_PI: u64 = 2 * MASK51;
        Self::carry_reduce([
            (self.0[0] + TWO_P0) - rhs.0[0],
            (self.0[1] + TWO_PI) - rhs.0[1],
            (self.0[2] + TWO_PI) - rhs.0[2],
            (self.0[3] + TWO_PI) - rhs.0[3],
            (self.0[4] + TWO_PI) - rhs.0[4],
        ])
    }

    fn neg(self) -> Self {
        Self::ZERO.sub(self)
    }

    fn mul(self, rhs: Self) -> Self {
        let a = self.0;
        let b = rhs.0;
        let b1_19 = u128::from(b[1]) * 19;
        let b2_19 = u128::from(b[2]) * 19;
        let b3_19 = u128::from(b[3]) * 19;
        let b4_19 = u128::from(b[4]) * 19;

        let t0 = u128::from(a[0]) * u128::from(b[0])
            + u128::from(a[1]) * b4_19
            + u128::from(a[2]) * b3_19
            + u128::from(a[3]) * b2_19
            + u128::from(a[4]) * b1_19;
        let t1 = u128::from(a[0]) * u128::from(b[1])
            + u128::from(a[1]) * u128::from(b[0])
            + u128::from(a[2]) * b4_19
            + u128::from(a[3]) * b3_19
            + u128::from(a[4]) * b2_19;
        let t2 = u128::from(a[0]) * u128::from(b[2])
            + u128::from(a[1]) * u128::from(b[1])
            + u128::from(a[2]) * u128::from(b[0])
            + u128::from(a[3]) * b4_19
            + u128::from(a[4]) * b3_19;
        let t3 = u128::from(a[0]) * u128::from(b[3])
            + u128::from(a[1]) * u128::from(b[2])
            + u128::from(a[2]) * u128::from(b[1])
            + u128::from(a[3]) * u128::from(b[0])
            + u128::from(a[4]) * b4_19;
        let t4 = u128::from(a[0]) * u128::from(b[4])
            + u128::from(a[1]) * u128::from(b[3])
            + u128::from(a[2]) * u128::from(b[2])
            + u128::from(a[3]) * u128::from(b[1])
            + u128::from(a[4]) * u128::from(b[0]);

        let mask = u128::from(MASK51);
        let mut r0 = t0 & mask;
        let mut r1 = t1 + (t0 >> 51);
        let r2 = t2 + (r1 >> 51);
        r1 &= mask;
        let r3 = t3 + (r2 >> 51);
        let r2 = r2 & mask;
        let r4 = t4 + (r3 >> 51);
        let r3 = r3 & mask;
        r0 += (r4 >> 51) * 19;
        let r4 = r4 & mask;
        r1 += r0 >> 51;
        r0 &= mask;
        Self::carry_reduce([r0 as u64, r1 as u64, r2 as u64, r3 as u64, r4 as u64])
    }

    fn square(self) -> Self {
        self.mul(self)
    }

    fn pow_bytes_le(self, exp: &[u8; 32]) -> Self {
        let mut res = Self::ONE;
        let mut base = self;
        for &byte in exp {
            for bit in 0..8 {
                if (byte >> bit) & 1 != 0 {
                    res = res.mul(base);
                }
                base = base.square();
            }
        }
        res
    }

    fn invert(self) -> Self {
        // p - 2 = 2^255 - 21
        let mut exp = [0xffu8; 32];
        exp[0] = 0xeb;
        exp[31] = 0x7f;
        self.pow_bytes_le(&exp)
    }

    fn pow_p_minus_5_div_8(self) -> Self {
        // (p - 5) / 8 = 2^252 - 3
        let mut exp = [0xffu8; 32];
        exp[0] = 0xfd;
        exp[31] = 0x0f;
        self.pow_bytes_le(&exp)
    }

    fn to_bytes(self) -> [u8; 32] {
        let r = Self::carry_reduce(self.0).0;
        let mut q = (r[0] + 19) >> 51;
        q = (r[1] + q) >> 51;
        q = (r[2] + q) >> 51;
        q = (r[3] + q) >> 51;
        q = (r[4] + q) >> 51;
        // if r >= p then q == 1 and adding 19*q clears the top bit after masking
        let mut h = r;
        h[0] += 19 * q;
        let c0 = h[0] >> 51;
        h[0] &= MASK51;
        h[1] += c0;
        let c1 = h[1] >> 51;
        h[1] &= MASK51;
        h[2] += c1;
        let c2 = h[2] >> 51;
        h[2] &= MASK51;
        h[3] += c2;
        let c3 = h[3] >> 51;
        h[3] &= MASK51;
        h[4] += c3;
        h[4] &= MASK51;

        let mut bits = [0u8; 32];
        for (limb_idx, &val) in h.iter().enumerate() {
            let bit_base = limb_idx * 51;
            for b in 0..51 {
                if (val >> b) & 1 != 0 {
                    let pos = bit_base + b;
                    bits[pos / 8] |= 1u8 << (pos % 8);
                }
            }
        }
        bits
    }

    fn is_zero(self) -> bool {
        self.to_bytes() == [0u8; 32]
    }
}

struct CurveConstants {
    d: Fe,
    d2: Fe,
    sqrt_m1: Fe,
    base: ExtPoint,
}

fn curve_constants() -> &'static CurveConstants {
    static CONSTS: OnceLock<CurveConstants> = OnceLock::new();
    CONSTS.get_or_init(|| {
        let d = Fe::from_u64(121_665)
            .neg()
            .mul(Fe::from_u64(121_666).invert());
        let d2 = d.add(d);
        // (p - 1) / 4 = 2^253 - 5
        let mut exp = [0xffu8; 32];
        exp[0] = 0xfb;
        exp[31] = 0x1f;
        let sqrt_m1 = Fe::from_u64(2).pow_bytes_le(&exp);
        let by = Fe::from_u64(4).mul(Fe::from_u64(5).invert());
        let mut by_bytes = by.to_bytes();
        // base point x coordinate is positive (even, bit 0 == 0) per rfc 8032 section 5.1
        by_bytes[31] &= 0x7f;
        let base = decode_point_with(&by_bytes, d, sqrt_m1).expect("rfc 8032 base point");
        CurveConstants {
            d,
            d2,
            sqrt_m1,
            base,
        }
    })
}

#[derive(Clone, Copy, Debug)]
struct ExtPoint {
    x: Fe,
    y: Fe,
    z: Fe,
    t: Fe,
}

impl ExtPoint {
    const IDENTITY: Self = Self {
        x: Fe::ZERO,
        y: Fe::ONE,
        z: Fe::ONE,
        t: Fe::ZERO,
    };

    fn double(self) -> Self {
        let a = self.x.square();
        let b = self.y.square();
        let z2 = self.z.square();
        let c = z2.add(z2);
        let h = a.add(b);
        let e = h.sub(self.x.add(self.y).square());
        let g = a.sub(b);
        let f = c.add(g);
        Self {
            x: e.mul(f),
            y: g.mul(h),
            z: f.mul(g),
            t: e.mul(h),
        }
    }

    fn add(self, other: Self, d2: Fe) -> Self {
        let a = self.y.sub(self.x).mul(other.y.sub(other.x));
        let b = self.y.add(self.x).mul(other.y.add(other.x));
        let c = self.t.mul(d2).mul(other.t);
        let zz = self.z.mul(other.z);
        let d = zz.add(zz);
        let e = b.sub(a);
        let f = d.sub(c);
        let g = d.add(c);
        let h = b.add(a);
        Self {
            x: e.mul(f),
            y: g.mul(h),
            z: f.mul(g),
            t: e.mul(h),
        }
    }

    fn scalar_mul(self, scalar_le: &[u8; 32], d2: Fe) -> Self {
        let mut acc = Self::IDENTITY;
        let mut addend = self;
        for &byte in scalar_le {
            for bit in 0..8 {
                if (byte >> bit) & 1 != 0 {
                    acc = acc.add(addend, d2);
                }
                addend = addend.double();
            }
        }
        acc
    }

    fn encode(self) -> [u8; 32] {
        let inv_z = self.z.invert();
        let x = self.x.mul(inv_z).to_bytes();
        let mut y = self.y.mul(inv_z).to_bytes();
        y[31] |= (x[0] & 1) << 7;
        y
    }
}

fn is_canonical_field_le(bytes: &[u8; 32]) -> bool {
    // p = 2^255 - 19; bytes[31] already has top sign bit cleared
    if bytes[31] > 0x7f {
        return false;
    }
    if bytes[31] < 0x7f {
        return true;
    }
    for &b in &bytes[1..31] {
        if b < 0xff {
            return true;
        }
    }
    bytes[0] < 0xed
}

fn decode_point_with(bytes: &[u8; 32], d: Fe, sqrt_m1: Fe) -> Result<ExtPoint, String> {
    let x_sign = bytes[31] >> 7;
    let mut y_bytes = *bytes;
    y_bytes[31] &= 0x7f;
    if !is_canonical_field_le(&y_bytes) {
        return Err("non-canonical ed25519 point encoding".to_string());
    }
    let y = Fe::from_bytes_unchecked(&y_bytes);
    let y2 = y.square();
    let u = y2.sub(Fe::ONE);
    let v = d.mul(y2).add(Fe::ONE);
    let v3 = v.square().mul(v);
    let v7 = v3.square().mul(v);
    let mut x = u.mul(v3).mul(u.mul(v7).pow_p_minus_5_div_8());
    let vx2 = v.mul(x.square());
    if vx2.to_bytes() != u.to_bytes() {
        if vx2.to_bytes() == u.neg().to_bytes() {
            x = x.mul(sqrt_m1);
        } else {
            return Err("invalid ed25519 curve point".to_string());
        }
    }
    if x.is_zero() {
        if x_sign == 1 {
            return Err("non-canonical negative zero x coordinate in ed25519 point".to_string());
        }
    } else if (x.to_bytes()[0] & 1) != x_sign {
        x = x.neg();
    }
    Ok(ExtPoint {
        x,
        y,
        z: Fe::ONE,
        t: x.mul(y),
    })
}

fn decode_point(bytes: &[u8; 32]) -> Result<ExtPoint, String> {
    let c = curve_constants();
    decode_point_with(bytes, c.d, c.sqrt_m1)
}

// group order l = 2^252 + 27742317777372353535851937790883648493 in 4 little-endian u64 words
const L_WORDS: [u64; 4] = [
    0x5812_631a_5cf5_d3ed,
    0x14de_f9de_a2f7_9cd6,
    0x0000_0000_0000_0000,
    0x1000_0000_0000_0000,
];

fn words_from_le_32(bytes: &[u8; 32]) -> [u64; 4] {
    [
        u64::from_le_bytes(bytes[0..8].try_into().unwrap()),
        u64::from_le_bytes(bytes[8..16].try_into().unwrap()),
        u64::from_le_bytes(bytes[16..24].try_into().unwrap()),
        u64::from_le_bytes(bytes[24..32].try_into().unwrap()),
    ]
}

fn words_to_le_32(w: [u64; 4]) -> [u8; 32] {
    let mut out = [0u8; 32];
    out[0..8].copy_from_slice(&w[0].to_le_bytes());
    out[8..16].copy_from_slice(&w[1].to_le_bytes());
    out[16..24].copy_from_slice(&w[2].to_le_bytes());
    out[24..32].copy_from_slice(&w[3].to_le_bytes());
    out
}

fn ge_l(a: [u64; 4]) -> bool {
    for i in (0..4).rev() {
        if a[i] > L_WORDS[i] {
            return true;
        }
        if a[i] < L_WORDS[i] {
            return false;
        }
    }
    true
}

fn sub_l(a: [u64; 4]) -> [u64; 4] {
    let mut out = [0u64; 4];
    let mut borrow = 0u128;
    for i in 0..4 {
        let lhs = u128::from(a[i]);
        let rhs = u128::from(L_WORDS[i]) + borrow;
        if lhs >= rhs {
            out[i] = (lhs - rhs) as u64;
            borrow = 0;
        } else {
            out[i] = ((1u128 << 64) + lhs - rhs) as u64;
            borrow = 1;
        }
    }
    out
}

fn scalar_is_canonical(s: &[u8; 32]) -> bool {
    !ge_l(words_from_le_32(s))
}

fn scalar_reduce_le(bytes: &[u8]) -> [u8; 32] {
    let mut acc = [0u64; 4];
    for &byte in bytes.iter().rev() {
        for bit in (0..8).rev() {
            let mut carry = u64::from((byte >> bit) & 1);
            for slot in &mut acc {
                let next_carry = *slot >> 63;
                *slot = (*slot << 1) | carry;
                carry = next_carry;
            }
            if carry != 0 || ge_l(acc) {
                acc = sub_l(acc);
            }
        }
    }
    words_to_le_32(acc)
}

fn scalar_mul_add_mod_l(k: &[u8; 32], a: &[u8; 32], r: &[u8; 32]) -> [u8; 32] {
    // schoolbook 32x32 -> 64 byte little-endian product plus r, then reduce mod l
    let kw = words_from_le_32(k);
    let aw = words_from_le_32(a);
    let rw = words_from_le_32(r);
    let mut prod = [0u64; 8];
    for i in 0..4 {
        let mut carry = 0u128;
        for j in 0..4 {
            let sum = u128::from(prod[i + j]) + u128::from(kw[i]) * u128::from(aw[j]) + carry;
            prod[i + j] = sum as u64;
            carry = sum >> 64;
        }
        prod[i + 4] = carry as u64;
    }
    let mut carry = 0u128;
    for i in 0..4 {
        let sum = u128::from(prod[i]) + u128::from(rw[i]) + carry;
        prod[i] = sum as u64;
        carry = sum >> 64;
    }
    for slot in &mut prod[4..8] {
        let sum = u128::from(*slot) + carry;
        *slot = sum as u64;
        carry = sum >> 64;
    }
    let mut bytes = [0u8; 64];
    for (i, &w) in prod.iter().enumerate() {
        bytes[i * 8..i * 8 + 8].copy_from_slice(&w.to_le_bytes());
    }
    scalar_reduce_le(&bytes)
}

fn clamp_scalar(mut bytes: [u8; 32]) -> [u8; 32] {
    bytes[0] &= 248;
    bytes[31] &= 127;
    bytes[31] |= 64;
    bytes
}

pub(super) fn ed25519_public_key(seed: &[u8; 32]) -> [u8; 32] {
    let h = sha512(seed);
    let a = clamp_scalar(h[0..32].try_into().unwrap());
    let c = curve_constants();
    c.base.scalar_mul(&a, c.d2).encode()
}

#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn ed25519_sign(seed: &[u8; 32], message: &[u8]) -> [u8; 64] {
    let h = sha512(seed);
    let a = clamp_scalar(h[0..32].try_into().unwrap());
    let prefix = &h[32..64];
    let c = curve_constants();
    let pub_key = c.base.scalar_mul(&a, c.d2).encode();

    let mut rh = Sha512::new();
    rh.update(prefix);
    rh.update(message);
    let r = scalar_reduce_le(&rh.finalize());
    let r_enc = c.base.scalar_mul(&r, c.d2).encode();

    let mut kh = Sha512::new();
    kh.update(&r_enc);
    kh.update(&pub_key);
    kh.update(message);
    let k = scalar_reduce_le(&kh.finalize());
    let s = scalar_mul_add_mod_l(&k, &a, &r);

    let mut sig = [0u8; 64];
    sig[0..32].copy_from_slice(&r_enc);
    sig[32..64].copy_from_slice(&s);
    sig
}

#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn ed25519_verify(
    public_key: &[u8; 32],
    message: &[u8],
    signature: &[u8; 64],
) -> Result<(), String> {
    let r_bytes: [u8; 32] = signature[0..32].try_into().unwrap();
    let s_bytes: [u8; 32] = signature[32..64].try_into().unwrap();
    if !scalar_is_canonical(&s_bytes) {
        return Err("non-canonical ed25519 signature scalar s >= l".to_string());
    }
    let a_pt = decode_point(public_key)?;
    let r_pt = decode_point(&r_bytes)?;
    let mut kh = Sha512::new();
    kh.update(&r_bytes);
    kh.update(public_key);
    kh.update(message);
    let k = scalar_reduce_le(&kh.finalize());

    let c = curve_constants();
    let lhs = c.base.scalar_mul(&s_bytes, c.d2);
    let rhs = r_pt.add(a_pt.scalar_mul(&k, c.d2), c.d2);
    if lhs.encode() != rhs.encode() {
        return Err("ed25519 signature verification failed".to_string());
    }
    Ok(())
}

pub(super) fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

pub(super) fn hex_decode<const N: usize>(text: &str) -> Result<[u8; N], String> {
    let clean = text.trim();
    if clean.len() != N * 2 {
        return Err(format!(
            "expected {} hex characters, got {}",
            N * 2,
            clean.len()
        ));
    }
    let nibble = |b: u8| -> Result<u8, String> {
        match b {
            b'0'..=b'9' => Ok(b - b'0'),
            b'a'..=b'f' => Ok(b - b'a' + 10),
            b'A'..=b'F' => Ok(b - b'A' + 10),
            _ => Err(format!("invalid hex digit 0x{b:02x}")),
        }
    };
    let bytes = clean.as_bytes();
    let mut out = [0u8; N];
    for i in 0..N {
        out[i] = (nibble(bytes[i * 2])? << 4) | nibble(bytes[i * 2 + 1])?;
    }
    Ok(out)
}

pub(super) fn load_signing_seed(path: &Path) -> Result<[u8; 32], String> {
    let raw = read_regular_file_bounded(path, MAX_KEY_FILE_BYTES, "signing key")?;
    if raw.len() == 32 {
        return Ok(raw.try_into().unwrap());
    }
    let text = std::str::from_utf8(&raw)
        .map_err(|_| "signing key must be 32 raw bytes or 64 hex characters".to_string())?;
    hex_decode::<32>(text)
}

pub(super) fn load_public_key(path: &Path) -> Result<[u8; 32], String> {
    let raw = read_regular_file_bounded(path, MAX_KEY_FILE_BYTES, "public key")?;
    if raw.len() == 32 {
        return Ok(raw.try_into().unwrap());
    }
    let text = std::str::from_utf8(&raw)
        .map_err(|_| "public key must be 32 raw bytes or 64 hex characters".to_string())?;
    hex_decode::<32>(text)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct ManifestFileEntry {
    pub(super) path: String,
    pub(super) size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) sha256: Option<String>,
    pub(super) sha512: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct BundleManifest {
    pub(super) version: u32,
    pub(super) identifier: String,
    pub(super) app_version: String,
    pub(super) executable: String,
    pub(super) files: Vec<ManifestFileEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SbomComponent {
    pub(super) identifier: String,
    pub(super) version: String,
    pub(super) executable: String,
    pub(super) size: u64,
    pub(super) sha256: String,
    pub(super) sha512: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SbomFileEntry {
    pub(super) path: String,
    pub(super) size: u64,
    pub(super) sha256: String,
    pub(super) sha512: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct BundleSbom {
    pub(super) bom_format: String,
    pub(super) spec_version: String,
    pub(super) version: u32,
    pub(super) component: SbomComponent,
    pub(super) files: Vec<SbomFileEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ManifestSignatureEnvelope {
    pub(super) algorithm: String,
    pub(super) key_id: String,
    pub(super) public_key: String,
    pub(super) manifest_sha512: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) sbom_sha256: Option<String>,
    pub(super) signature: String,
}

pub(super) fn ed25519_key_id(public_key: &[u8; 32]) -> String {
    hex_encode(&sha256(public_key))
}

pub(super) fn validate_ed25519_key_metadata(
    kind: &str,
    algorithm: &str,
    public_key: &[u8; 32],
    key_id: &str,
) -> Result<(), String> {
    if algorithm != "ed25519" {
        return Err(format!(
            "unsupported {kind} signature algorithm {algorithm:?}"
        ));
    }
    let expected = ed25519_key_id(public_key);
    if key_id != expected {
        return Err(format!(
            "{kind} signature key_id {key_id:?} does not match public key digest {expected}"
        ));
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct VerifiedManifest {
    pub(super) manifest: BundleManifest,
    pub(super) public_key: [u8; 32],
    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) signature: [u8; 64],
    pub(super) sbom_verified: bool,
}

pub(super) fn is_signature_metadata_file(relative: &str) -> bool {
    relative.eq_ignore_ascii_case(MANIFEST_FILENAME)
        || relative.eq_ignore_ascii_case(SIGNATURE_FILENAME)
        || relative.eq_ignore_ascii_case(SBOM_FILENAME)
}

// signs all regular payload files in the staged app folder and writes manifest, sbom, and signature
#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn sign_app_manifest(
    app: &Path,
    identifier: &str,
    app_version: &str,
    executable: &str,
    seed: &[u8; 32],
) -> Result<ManifestSignatureEnvelope, String> {
    let mut entries = Vec::new();
    let mut sbom_files = Vec::new();
    for (relative, full_path) in app_files(app).map_err(|e| e.to_string())? {
        if is_signature_metadata_file(&relative) {
            continue;
        }
        let bytes =
            read_regular_file_bounded(&full_path, super::MAX_BUNDLE_TOTAL_BYTES, "bundle file")?;
        let digest256 = hex_encode(&sha256(&bytes));
        let digest512 = hex_encode(&sha512(&bytes));
        let size = bytes.len() as u64;
        entries.push(ManifestFileEntry {
            path: relative.clone(),
            size,
            sha256: Some(digest256.clone()),
            sha512: digest512.clone(),
        });
        sbom_files.push(SbomFileEntry {
            path: relative,
            size,
            sha256: digest256,
            sha512: digest512,
        });
    }
    if entries.is_empty() {
        return Err("cannot sign an empty bundle manifest".to_string());
    }
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    sbom_files.sort_by(|a, b| a.path.cmp(&b.path));
    let main_component = sbom_files
        .iter()
        .find(|f| f.path == executable)
        .ok_or_else(|| format!("cannot sign bundle missing executable {executable:?}"))?
        .clone();
    let manifest = BundleManifest {
        version: 1,
        identifier: identifier.to_string(),
        app_version: app_version.to_string(),
        executable: executable.to_string(),
        files: entries,
    };
    let sbom = BundleSbom {
        bom_format: "CycloneDX".to_string(),
        spec_version: "1.5".to_string(),
        version: 1,
        component: SbomComponent {
            identifier: identifier.to_string(),
            version: app_version.to_string(),
            executable: executable.to_string(),
            size: main_component.size,
            sha256: main_component.sha256,
            sha512: main_component.sha512,
        },
        files: sbom_files,
    };
    let manifest_bytes = serde_json::to_vec_pretty(&manifest)
        .map_err(|e| format!("failed to serialize bundle manifest: {e}"))?;
    let sbom_bytes = serde_json::to_vec_pretty(&sbom)
        .map_err(|e| format!("failed to serialize bundle sbom: {e}"))?;
    let sbom_digest = hex_encode(&sha256(&sbom_bytes));
    let public_key = ed25519_public_key(seed);
    let key_id = ed25519_key_id(&public_key);
    let signature = ed25519_sign(seed, &manifest_bytes);
    let envelope = ManifestSignatureEnvelope {
        algorithm: "ed25519".to_string(),
        key_id,
        public_key: hex_encode(&public_key),
        manifest_sha512: hex_encode(&sha512(&manifest_bytes)),
        sbom_sha256: Some(sbom_digest),
        signature: hex_encode(&signature),
    };
    let sig_bytes = serde_json::to_vec_pretty(&envelope)
        .map_err(|e| format!("failed to serialize manifest signature: {e}"))?;
    std::fs::write(app.join(MANIFEST_FILENAME), &manifest_bytes)
        .map_err(|e| format!("cannot write {MANIFEST_FILENAME}: {e}"))?;
    std::fs::write(app.join(SBOM_FILENAME), &sbom_bytes)
        .map_err(|e| format!("cannot write {SBOM_FILENAME}: {e}"))?;
    std::fs::write(app.join(SIGNATURE_FILENAME), &sig_bytes)
        .map_err(|e| format!("cannot write {SIGNATURE_FILENAME}: {e}"))?;
    Ok(envelope)
}

pub(super) fn extract_manifest_public_key(sig_bytes: &[u8]) -> Result<[u8; 32], String> {
    if sig_bytes.len() as u64 > MAX_SIGNATURE_BYTES {
        return Err("manifest signature envelope exceeds size limit".to_string());
    }
    let envelope: ManifestSignatureEnvelope = serde_json::from_slice(sig_bytes)
        .map_err(|e| format!("invalid signature envelope json: {e}"))?;
    let pk = hex_decode::<32>(&envelope.public_key)?;
    validate_ed25519_key_metadata("manifest", &envelope.algorithm, &pk, &envelope.key_id)?;
    Ok(pk)
}

// verifies an ed25519 manifest signature and sbom component/file digests against an in-memory map
#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn verify_manifest_signature_entries(
    entries: &BTreeMap<String, Vec<u8>>,
    expected_public_key: &[u8; 32],
) -> Result<VerifiedManifest, String> {
    let manifest_bytes = entries
        .get(MANIFEST_FILENAME)
        .ok_or_else(|| format!("missing signed manifest {MANIFEST_FILENAME}"))?;
    let sig_bytes = entries
        .get(SIGNATURE_FILENAME)
        .ok_or_else(|| format!("missing manifest signature {SIGNATURE_FILENAME}"))?;
    if manifest_bytes.len() as u64 > MAX_MANIFEST_BYTES {
        return Err("signed manifest exceeds size limit".to_string());
    }
    if sig_bytes.len() as u64 > MAX_SIGNATURE_BYTES {
        return Err("manifest signature envelope exceeds size limit".to_string());
    }
    let envelope: ManifestSignatureEnvelope = serde_json::from_slice(sig_bytes)
        .map_err(|e| format!("invalid signature envelope json: {e}"))?;
    let embedded_pk = hex_decode::<32>(&envelope.public_key)?;
    validate_ed25519_key_metadata(
        "manifest",
        &envelope.algorithm,
        &embedded_pk,
        &envelope.key_id,
    )?;
    if &embedded_pk != expected_public_key {
        return Err("manifest signature public key does not match trusted key".to_string());
    }
    let digest_hex = hex_encode(&sha512(manifest_bytes));
    if envelope.manifest_sha512 != digest_hex {
        return Err("manifest sha-512 digest mismatch".to_string());
    }
    let signature = hex_decode::<64>(&envelope.signature)?;
    ed25519_verify(expected_public_key, manifest_bytes, &signature)?;

    let manifest: BundleManifest = serde_json::from_slice(manifest_bytes)
        .map_err(|e| format!("invalid signed manifest json: {e}"))?;
    if manifest.version != 1 {
        return Err(format!("unsupported manifest version {}", manifest.version));
    }
    let mut actual_payload: BTreeMap<&str, &[u8]> = BTreeMap::new();
    for (rel, data) in entries {
        if !is_signature_metadata_file(rel) {
            actual_payload.insert(rel.as_str(), data.as_slice());
        }
    }
    if manifest.files.len() != actual_payload.len() {
        return Err(format!(
            "signed manifest lists {} files but bundle holds {}",
            manifest.files.len(),
            actual_payload.len()
        ));
    }
    let mut verified_digests: BTreeMap<&str, (u64, String, String)> = BTreeMap::new();
    for file in &manifest.files {
        let Some(bytes) = actual_payload.remove(file.path.as_str()) else {
            return Err(format!("signed bundle missing file {}", file.path));
        };
        if bytes.len() as u64 != file.size {
            return Err(format!(
                "signed file {} size {} does not match manifest {}",
                file.path,
                bytes.len(),
                file.size
            ));
        }
        let actual_512 = hex_encode(&sha512(bytes));
        if actual_512 != file.sha512 {
            return Err(format!("signed file {} sha-512 hash mismatch", file.path));
        }
        let actual_256 = hex_encode(&sha256(bytes));
        if let Some(expected_256) = file.sha256.as_deref()
            && actual_256 != expected_256
        {
            return Err(format!("signed file {} sha-256 hash mismatch", file.path));
        }
        verified_digests.insert(file.path.as_str(), (file.size, actual_256, actual_512));
    }
    if let Some((extra, _)) = actual_payload.into_iter().next() {
        return Err(format!("unexpected unsigned file {extra} in bundle"));
    }

    let expected_sbom_256 = envelope
        .sbom_sha256
        .as_deref()
        .ok_or_else(|| "manifest signature envelope missing required sbom_sha256".to_string())?;
    let sbom_bytes = entries
        .get(SBOM_FILENAME)
        .ok_or_else(|| format!("missing signed sbom {SBOM_FILENAME}"))?;
    if sbom_bytes.len() as u64 > MAX_MANIFEST_BYTES {
        return Err("sbom exceeds size limit".to_string());
    }
    let actual_sbom_256 = hex_encode(&sha256(sbom_bytes));
    if actual_sbom_256 != expected_sbom_256 {
        return Err("sbom sha-256 digest mismatch".to_string());
    }
    let sbom: BundleSbom =
        serde_json::from_slice(sbom_bytes).map_err(|e| format!("invalid sbom json: {e}"))?;
    if sbom.version != 1 || sbom.bom_format != "CycloneDX" || sbom.spec_version != "1.5" {
        return Err(format!(
            "unsupported sbom format {:?} {} version {}",
            sbom.bom_format, sbom.spec_version, sbom.version
        ));
    }
    if sbom.component.identifier != manifest.identifier
        || sbom.component.version != manifest.app_version
        || sbom.component.executable != manifest.executable
    {
        return Err("sbom component metadata does not match signed manifest".to_string());
    }
    let Some((comp_size, comp_256, comp_512)) =
        verified_digests.get(sbom.component.executable.as_str())
    else {
        return Err(format!(
            "sbom component executable {:?} missing from payload",
            sbom.component.executable
        ));
    };
    if sbom.component.size != *comp_size
        || &sbom.component.sha256 != comp_256
        || &sbom.component.sha512 != comp_512
    {
        return Err(format!(
            "sbom component hash mismatch for executable {:?}",
            sbom.component.executable
        ));
    }
    if sbom.files.len() != verified_digests.len() {
        return Err(format!(
            "sbom lists {} files but signed manifest lists {}",
            sbom.files.len(),
            verified_digests.len()
        ));
    }
    let mut seen = BTreeMap::new();
    for entry in &sbom.files {
        if seen.insert(entry.path.as_str(), ()).is_some() {
            return Err(format!("duplicate sbom entry {}", entry.path));
        }
        let Some((expected_size, expected_256, expected_512)) =
            verified_digests.get(entry.path.as_str())
        else {
            return Err(format!("sbom references unknown file {}", entry.path));
        };
        if entry.size != *expected_size {
            return Err(format!("sbom file {} size mismatch", entry.path));
        }
        if &entry.sha256 != expected_256 {
            return Err(format!("sbom file {} sha-256 hash mismatch", entry.path));
        }
        if &entry.sha512 != expected_512 {
            return Err(format!("sbom file {} sha-512 hash mismatch", entry.path));
        }
    }

    Ok(VerifiedManifest {
        manifest,
        public_key: *expected_public_key,
        signature,
        sbom_verified: true,
    })
}

// verifies an ed25519 signed manifest directory on disk completely offline
#[cfg_attr(not(test), allow(dead_code))]
#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn verify_manifest_signature(
    app: &Path,
    expected_public_key: &[u8; 32],
) -> Result<VerifiedManifest, String> {
    let mut entries = BTreeMap::new();
    for (relative, full_path) in app_files(app).map_err(|e| e.to_string())? {
        let bytes =
            read_regular_file_bounded(&full_path, super::MAX_BUNDLE_TOTAL_BYTES, "bundle file")?;
        entries.insert(relative, bytes);
    }
    verify_manifest_signature_entries(&entries, expected_public_key)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DetachedSignatureEnvelope {
    pub(super) version: u32,
    pub(super) algorithm: String,
    pub(super) key_id: String,
    pub(super) artifact: String,
    pub(super) identifier: String,
    pub(super) app_version: String,
    pub(super) target_os: String,
    pub(super) target_arch: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) source_date_epoch: Option<u64>,
    pub(super) size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) sha256: Option<String>,
    pub(super) sha512: String,
    pub(super) public_key: String,
    pub(super) signature: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct VerifiedDetachedSignature {
    pub(super) envelope: DetachedSignatureEnvelope,
    pub(super) public_key: [u8; 32],
    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) signature: [u8; 64],
}

pub(super) fn parse_source_date_epoch(raw: Option<&str>) -> Result<Option<u64>, String> {
    let Some(value) = raw else {
        return Ok(None);
    };
    let parsed = value
        .trim()
        .parse::<u64>()
        .map_err(|_| format!("invalid SOURCE_DATE_EPOCH value {value:?}"))?;
    Ok(Some(parsed))
}

pub(super) fn detached_signature_path(artifact: &Path) -> PathBuf {
    let mut name = artifact.as_os_str().to_os_string();
    name.push(".sig");
    PathBuf::from(name)
}

fn check_detached_field(label: &str, value: &str, reject_path_sep: bool) -> Result<(), String> {
    if value.is_empty() || value.len() > 256 {
        return Err(format!(
            "detached signature {label} length {} outside 1..=256",
            value.len()
        ));
    }
    if value.chars().any(char::is_control) {
        return Err(format!(
            "detached signature {label} contains control characters"
        ));
    }
    if reject_path_sep
        && (value.contains('/') || value.contains('\\') || value == "." || value == "..")
    {
        return Err(format!(
            "detached signature {label} {value:?} must be a plain basename"
        ));
    }
    Ok(())
}

// builds a domain-separated canonical byte payload covering algorithm, key_id, metadata, and digest
#[allow(clippy::too_many_arguments)]
fn detached_signing_payload(
    algorithm: &str,
    key_id: &str,
    artifact: &str,
    identifier: &str,
    app_version: &str,
    target_os: &str,
    target_arch: &str,
    source_date_epoch: Option<u64>,
    size: u64,
    sha256_hex: Option<&str>,
    sha512_hex: &str,
) -> Result<Vec<u8>, String> {
    if algorithm != "ed25519" {
        return Err(format!("unsupported signature algorithm {algorithm:?}"));
    }
    check_detached_field("key_id", key_id, true)?;
    check_detached_field("artifact", artifact, true)?;
    check_detached_field("identifier", identifier, true)?;
    check_detached_field("app_version", app_version, false)?;
    check_detached_field("target_os", target_os, true)?;
    check_detached_field("target_arch", target_arch, true)?;
    let epoch = source_date_epoch.map_or_else(|| "none".to_string(), |v| v.to_string());
    let mut payload = format!(
        "{DETACHED_SIG_DOMAIN}\nalgorithm={algorithm}\nkey_id={key_id}\n\
         artifact={artifact}\nidentifier={identifier}\n\
         app_version={app_version}\ntarget_os={target_os}\ntarget_arch={target_arch}\n\
         source_date_epoch={epoch}\nsize={size}\nsha512={sha512_hex}\n"
    );
    if let Some(sha256_hex) = sha256_hex {
        payload.push_str("sha256=");
        payload.push_str(sha256_hex);
        payload.push('\n');
    }
    Ok(payload.into_bytes())
}

#[allow(clippy::too_many_arguments)]
#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn sign_artifact_bytes_with_meta(
    artifact_name: &str,
    artifact_bytes: &[u8],
    identifier: &str,
    app_version: &str,
    target_os: &str,
    target_arch: &str,
    source_date_epoch: Option<u64>,
    seed: &[u8; 32],
) -> Result<(DetachedSignatureEnvelope, Vec<u8>), String> {
    let sha256_hex = hex_encode(&sha256(artifact_bytes));
    let sha512_hex = hex_encode(&sha512(artifact_bytes));
    let size = artifact_bytes.len() as u64;
    let public_key = ed25519_public_key(seed);
    let key_id = ed25519_key_id(&public_key);
    let payload = detached_signing_payload(
        "ed25519",
        &key_id,
        artifact_name,
        identifier,
        app_version,
        target_os,
        target_arch,
        source_date_epoch,
        size,
        Some(&sha256_hex),
        &sha512_hex,
    )?;
    let signature = ed25519_sign(seed, &payload);
    let envelope = DetachedSignatureEnvelope {
        version: DETACHED_SIG_VERSION,
        algorithm: "ed25519".to_string(),
        key_id,
        artifact: artifact_name.to_string(),
        identifier: identifier.to_string(),
        app_version: app_version.to_string(),
        target_os: target_os.to_string(),
        target_arch: target_arch.to_string(),
        source_date_epoch,
        size,
        sha256: Some(sha256_hex),
        sha512: sha512_hex,
        public_key: hex_encode(&public_key),
        signature: hex_encode(&signature),
    };
    let mut json = serde_json::to_vec_pretty(&envelope)
        .map_err(|e| format!("failed to serialize detached signature: {e}"))?;
    json.push(b'\n');
    Ok((envelope, json))
}

#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn sign_artifact_detached(
    artifact_path: &Path,
    identifier: &str,
    app_version: &str,
    source_date_epoch: Option<u64>,
    seed: &[u8; 32],
) -> Result<(PathBuf, DetachedSignatureEnvelope), String> {
    let bytes = read_regular_file_bounded(artifact_path, MAX_ARTIFACT_BYTES, "bundle artifact")?;
    let artifact_name = artifact_path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| {
            format!(
                "artifact path {} must end in a valid utf-8 filename",
                artifact_path.display()
            )
        })?;
    let (envelope, json) = sign_artifact_bytes_with_meta(
        artifact_name,
        &bytes,
        identifier,
        app_version,
        std::env::consts::OS,
        std::env::consts::ARCH,
        source_date_epoch,
        seed,
    )?;
    let sig_path = detached_signature_path(artifact_path);
    std::fs::write(&sig_path, &json).map_err(|e| {
        format!(
            "cannot write detached signature {}: {e}",
            sig_path.display()
        )
    })?;
    Ok((sig_path, envelope))
}

pub(super) fn extract_detached_envelope_public_key(
    envelope: &DetachedSignatureEnvelope,
) -> Result<[u8; 32], String> {
    if envelope.version != DETACHED_SIG_VERSION {
        return Err(format!(
            "unsupported detached signature version {}",
            envelope.version
        ));
    }
    let pk = hex_decode::<32>(&envelope.public_key)?;
    validate_ed25519_key_metadata("detached", &envelope.algorithm, &pk, &envelope.key_id)?;
    Ok(pk)
}

pub(super) fn extract_detached_public_key(sig_bytes: &[u8]) -> Result<[u8; 32], String> {
    if sig_bytes.len() as u64 > MAX_SIGNATURE_BYTES {
        return Err("detached signature envelope exceeds size limit".to_string());
    }
    let envelope: DetachedSignatureEnvelope = serde_json::from_slice(sig_bytes)
        .map_err(|e| format!("invalid detached signature json: {e}"))?;
    extract_detached_envelope_public_key(&envelope)
}

#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn verify_detached_envelope(
    expected_artifact_name: Option<&str>,
    artifact_bytes: &[u8],
    envelope: DetachedSignatureEnvelope,
    expected_public_key: &[u8; 32],
) -> Result<VerifiedDetachedSignature, String> {
    let embedded_pk = extract_detached_envelope_public_key(&envelope)?;
    if let Some(expected_name) = expected_artifact_name
        && envelope.artifact != expected_name
    {
        return Err(format!(
            "detached signature artifact {:?} does not match {:?}",
            envelope.artifact, expected_name
        ));
    }
    if &embedded_pk != expected_public_key {
        return Err("detached signature public key does not match trusted key".to_string());
    }
    if envelope.size != artifact_bytes.len() as u64 {
        return Err(format!(
            "detached signature size {} does not match artifact length {}",
            envelope.size,
            artifact_bytes.len()
        ));
    }
    let actual_sha512 = hex_encode(&sha512(artifact_bytes));
    if envelope.sha512 != actual_sha512 {
        return Err("detached signature sha-512 digest mismatch".to_string());
    }
    if let Some(expected_sha256) = envelope.sha256.as_deref() {
        let actual_sha256 = hex_encode(&sha256(artifact_bytes));
        if expected_sha256 != actual_sha256 {
            return Err("detached signature sha-256 digest mismatch".to_string());
        }
    }
    let payload = detached_signing_payload(
        &envelope.algorithm,
        &envelope.key_id,
        &envelope.artifact,
        &envelope.identifier,
        &envelope.app_version,
        &envelope.target_os,
        &envelope.target_arch,
        envelope.source_date_epoch,
        envelope.size,
        envelope.sha256.as_deref(),
        &envelope.sha512,
    )?;
    let signature = hex_decode::<64>(&envelope.signature)?;
    ed25519_verify(expected_public_key, &payload, &signature)?;
    Ok(VerifiedDetachedSignature {
        envelope,
        public_key: *expected_public_key,
        signature,
    })
}

#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn verify_artifact_signature_bytes(
    expected_artifact_name: Option<&str>,
    artifact_bytes: &[u8],
    sig_bytes: &[u8],
    expected_public_key: &[u8; 32],
) -> Result<VerifiedDetachedSignature, String> {
    if sig_bytes.len() as u64 > MAX_SIGNATURE_BYTES {
        return Err("detached signature envelope exceeds size limit".to_string());
    }
    let envelope: DetachedSignatureEnvelope = serde_json::from_slice(sig_bytes)
        .map_err(|e| format!("invalid detached signature json: {e}"))?;
    verify_detached_envelope(
        expected_artifact_name,
        artifact_bytes,
        envelope,
        expected_public_key,
    )
}

#[cfg_attr(not(test), allow(dead_code))]
#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn verify_artifact_signature(
    artifact_path: &Path,
    sig_path: &Path,
    expected_public_key: &[u8; 32],
) -> Result<VerifiedDetachedSignature, String> {
    let artifact_bytes =
        read_regular_file_bounded(artifact_path, MAX_ARTIFACT_BYTES, "bundle artifact")?;
    let sig_bytes = read_regular_file_bounded(sig_path, MAX_SIGNATURE_BYTES, "detached signature")?;
    let artifact_name = artifact_path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| {
            format!(
                "artifact path {} must end in a valid utf-8 filename",
                artifact_path.display()
            )
        })?;
    verify_artifact_signature_bytes(
        Some(artifact_name),
        &artifact_bytes,
        &sig_bytes,
        expected_public_key,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg_attr(debug_assertions, inline(never))]
    fn assert_detached_sig_tamper_matrix(
        payload: &[u8],
        sig_json: &[u8],
        envelope: &DetachedSignatureEnvelope,
        pub_key: &[u8; 32],
    ) {
        // single bit flip or length change in artifact fails
        let mut flipped_body = payload.to_vec();
        flipped_body[0] ^= 0x01;
        assert!(
            verify_artifact_signature_bytes(
                Some("demo_1.0.0.bin"),
                &flipped_body,
                sig_json,
                pub_key
            )
            .is_err()
        );
        let mut extended = payload.to_vec();
        extended.push(0);
        assert!(
            verify_artifact_signature_bytes(Some("demo_1.0.0.bin"), &extended, sig_json, pub_key)
                .is_err()
        );

        // mismatched expected artifact filename fails
        assert!(
            verify_artifact_signature_bytes(Some("other.bin"), payload, sig_json, pub_key).is_err()
        );

        // wrong trusted public key fails
        let wrong_pk = ed25519_public_key(&[0xab; 32]);
        assert!(
            verify_artifact_signature_bytes(Some("demo_1.0.0.bin"), payload, sig_json, &wrong_pk)
                .is_err()
        );

        // altering any bound metadata field inside the envelope fails
        let mut bad_ver = envelope.clone();
        bad_ver.app_version = "9.9.9".into();
        assert!(verify_detached_envelope(None, payload, bad_ver, pub_key).is_err());

        let mut bad_id = envelope.clone();
        bad_id.identifier = "dev.evil.app".into();
        assert!(verify_detached_envelope(None, payload, bad_id, pub_key).is_err());

        let mut bad_epoch = envelope.clone();
        bad_epoch.source_date_epoch = Some(1_700_000_001);
        assert!(verify_detached_envelope(None, payload, bad_epoch, pub_key).is_err());

        let mut bad_os = envelope.clone();
        bad_os.target_os = "freebsd".into();
        assert!(verify_detached_envelope(None, payload, bad_os, pub_key).is_err());

        let mut bad_arch = envelope.clone();
        bad_arch.target_arch = "riscv64".into();
        assert!(verify_detached_envelope(None, payload, bad_arch, pub_key).is_err());

        let mut bad_alg = envelope.clone();
        bad_alg.algorithm = "rsa-sha256".into();
        assert!(verify_detached_envelope(None, payload, bad_alg, pub_key).is_err());

        let mut bad_key_id = envelope.clone();
        bad_key_id.key_id = "0".repeat(64);
        assert!(verify_detached_envelope(None, payload, bad_key_id, pub_key).is_err());

        assert_eq!(envelope.key_id, ed25519_key_id(pub_key));

        // unknown injected json field and oversized signature envelope fail
        let injected =
            String::from_utf8(sig_json.to_vec())
                .unwrap()
                .replacen('{', "{\"extra\":1,", 1);
        assert!(
            verify_artifact_signature_bytes(
                Some("demo_1.0.0.bin"),
                payload,
                injected.as_bytes(),
                pub_key
            )
            .is_err()
        );
        let huge = vec![b' '; (MAX_SIGNATURE_BYTES as usize) + 1];
        assert!(verify_artifact_signature_bytes(None, payload, &huge, pub_key).is_err());
    }

    #[test]
    fn detached_artifact_signatures_are_deterministic_and_reject_metadata_or_body_tampering() {
        let seed = [0x33u8; 32];
        let pub_key = ed25519_public_key(&seed);
        let payload = b"CERI_DETACHED_ARTIFACT_PAYLOAD_V1";
        let (env1, json1) = sign_artifact_bytes_with_meta(
            "demo_1.0.0.bin",
            payload,
            "dev.ceri.demo",
            "1.0.0",
            "linux",
            "x86_64",
            Some(1_700_000_000),
            &seed,
        )
        .expect("sign detached 1");
        let (env2, json2) = sign_artifact_bytes_with_meta(
            "demo_1.0.0.bin",
            payload,
            "dev.ceri.demo",
            "1.0.0",
            "linux",
            "x86_64",
            Some(1_700_000_000),
            &seed,
        )
        .expect("sign detached 2");
        assert_eq!(env1, env2);
        assert_eq!(json1, json2);

        let verified =
            verify_artifact_signature_bytes(Some("demo_1.0.0.bin"), payload, &json1, &pub_key)
                .expect("detached sig verifies");
        assert_eq!(verified.envelope, env1);
        assert_detached_sig_tamper_matrix(payload, &json1, &env1, &pub_key);

        // reject path separators or control characters in artifact metadata
        assert!(
            sign_artifact_bytes_with_meta(
                "../escape.bin",
                payload,
                "dev.ceri.demo",
                "1.0.0",
                "linux",
                "x86_64",
                None,
                &seed,
            )
            .is_err()
        );
        assert_eq!(parse_source_date_epoch(None).unwrap(), None);
        assert_eq!(
            parse_source_date_epoch(Some(" 1700000000 ")).unwrap(),
            Some(1_700_000_000)
        );
        assert!(parse_source_date_epoch(Some("bad")).is_err());

        // on-disk detached .sig roundtrip and tamper rejection
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("ceri-detached-sig-{}-{nonce}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let artifact = dir.join("demo_1.0.0.bin");
        std::fs::write(&artifact, payload).unwrap();
        let (sig_path, _) = sign_artifact_detached(
            &artifact,
            "dev.ceri.demo",
            "1.0.0",
            Some(1_700_000_000),
            &seed,
        )
        .expect("write detached .sig");
        assert_eq!(sig_path, detached_signature_path(&artifact));
        assert!(verify_artifact_signature(&artifact, &sig_path, &pub_key).is_ok());

        std::fs::write(&artifact, b"CERI_DETACHED_ARTIFACT_PAYLOAD_V2").unwrap();
        assert!(verify_artifact_signature(&artifact, &sig_path, &pub_key).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sha512_and_ed25519_match_official_rfc8032_section_7_1_test_vectors() {
        // nist fips 180-4 sha-256 test vectors
        assert_eq!(
            hex_encode(&sha256(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hex_encode(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            hex_encode(&sha256(
                b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
            )),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        // nist fips 180-4 sha-512("abc") vector
        let abc_hash = hex_encode(&sha512(b"abc"));
        assert_eq!(
            abc_hash,
            "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f"
        );

        // rfc 8032 section 7.1 test 1 (empty message)
        let sk1 =
            hex_decode::<32>("9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60")
                .unwrap();
        let pk1 =
            hex_decode::<32>("d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a")
                .unwrap();
        let sig1 = hex_decode::<64>(
            "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e065224901555fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b",
        )
        .unwrap();
        assert_eq!(ed25519_public_key(&sk1), pk1);
        assert_eq!(ed25519_sign(&sk1, b""), sig1);
        assert!(ed25519_verify(&pk1, b"", &sig1).is_ok());

        // rfc 8032 section 7.1 test 2 (1-byte message 0x72)
        let sk2 =
            hex_decode::<32>("4ccd089b28ff96da9db6c346ec114e0f5b8a319f35aba624da8cf6ed4fb8a6fb")
                .unwrap();
        let pk2 =
            hex_decode::<32>("3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c")
                .unwrap();
        let sig2 = hex_decode::<64>(
            "92a009a9f0d4cab8720e820b5f642540a2b27b5416503f8fb3762223ebdb69da085ac1e43e15996e458f3613d0f11d8c387b2eaeb4302aeeb00d291612bb0c00",
        )
        .unwrap();
        assert_eq!(ed25519_public_key(&sk2), pk2);
        assert_eq!(ed25519_sign(&sk2, &[0x72]), sig2);
        assert!(ed25519_verify(&pk2, &[0x72], &sig2).is_ok());

        // rfc 8032 section 7.1 test 3 (2-byte message 0xaf82)
        let sk3 =
            hex_decode::<32>("c5aa8df43f9f837bedb7442f31dcb7b166d38535076f094b85ce3a2e0b4458f7")
                .unwrap();
        let pk3 =
            hex_decode::<32>("fc51cd8e6218a1a38da47ed00230f0580816ed13ba3303ac5deb911548908025")
                .unwrap();
        let sig3 = hex_decode::<64>(
            "6291d657deec24024827e69c3abe01a30ce548a284743a445e3680d7db5ac3ac18ff9b538d16f290ae67f760984dc6594a7c15e9716ed28dc027beceea1ec40a",
        )
        .unwrap();
        assert_eq!(ed25519_public_key(&sk3), pk3);
        assert_eq!(ed25519_sign(&sk3, &[0xaf, 0x82]), sig3);
        assert!(ed25519_verify(&pk3, &[0xaf, 0x82], &sig3).is_ok());

        // tampered message, wrong key, flipped signature bit, and non-canonical s >= l must fail
        assert!(ed25519_verify(&pk3, &[0xaf, 0x83], &sig3).is_err());
        assert!(ed25519_verify(&pk2, &[0xaf, 0x82], &sig3).is_err());
        let mut flipped = sig3;
        flipped[10] ^= 0x01;
        assert!(ed25519_verify(&pk3, &[0xaf, 0x82], &flipped).is_err());
        let mut malleable = sig1;
        let l_bytes = words_to_le_32(L_WORDS);
        let mut carry = 0u16;
        for i in 0..32 {
            let sum = u16::from(malleable[32 + i]) + u16::from(l_bytes[i]) + carry;
            malleable[32 + i] = sum as u8;
            carry = sum >> 8;
        }
        assert!(ed25519_verify(&pk1, b"", &malleable).is_err());
    }
}
