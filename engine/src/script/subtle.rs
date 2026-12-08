// pure-rust webcrypto subtlecrypto: digest, hmac, aes-gcm/cbc/ctr, hkdf, pbkdf2, ecdsa/ecdh p-256, ed25519, x25519, rsa-pss, rsa-oaep

use super::*;
use super::{curve25519, p256, rsa};

const MAX_DERIVE_BYTES: usize = 16 * 1024 * 1024;
const MAX_AES_GCM_PLAINTEXT: usize = 64 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CryptoKeyType {
    Secret,
    Public,
    Private,
}

impl CryptoKeyType {
    fn as_str(self) -> &'static str {
        match self {
            Self::Secret => "secret",
            Self::Public => "public",
            Self::Private => "private",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum CryptoKeyAlgorithm {
    Hmac {
        hash: String,
    },
    AesGcm {
        length_bits: u16,
    },
    AesCbc {
        length_bits: u16,
    },
    AesCtr {
        length_bits: u16,
    },
    Hkdf,
    Pbkdf2,
    Ecdsa {
        named_curve: &'static str,
    },
    Ecdh {
        named_curve: &'static str,
    },
    Ed25519,
    X25519,
    RsaPss {
        modulus_length: u32,
        public_exponent: Vec<u8>,
        hash: String,
    },
    RsaOaep {
        modulus_length: u32,
        public_exponent: Vec<u8>,
        hash: String,
    },
}

impl CryptoKeyAlgorithm {
    fn name(&self) -> &'static str {
        match self {
            Self::Hmac { .. } => "HMAC",
            Self::AesGcm { .. } => "AES-GCM",
            Self::AesCbc { .. } => "AES-CBC",
            Self::AesCtr { .. } => "AES-CTR",
            Self::Hkdf => "HKDF",
            Self::Pbkdf2 => "PBKDF2",
            Self::Ecdsa { .. } => "ECDSA",
            Self::Ecdh { .. } => "ECDH",
            Self::Ed25519 => "Ed25519",
            Self::X25519 => "X25519",
            Self::RsaPss { .. } => "RSA-PSS",
            Self::RsaOaep { .. } => "RSA-OAEP",
        }
    }
}

pub(super) struct CryptoKeyData {
    pub(super) key_type: CryptoKeyType,
    pub(super) extractable: bool,
    pub(super) algorithm: CryptoKeyAlgorithm,
    pub(super) usages: Vec<String>,
    pub(super) bytes: Vec<u8>,
}

const AES_INV_SBOX: [u8; 256] = [
    0x52, 0x09, 0x6a, 0xd5, 0x30, 0x36, 0xa5, 0x38, 0xbf, 0x40, 0xa3, 0x9e, 0x81, 0xf3, 0xd7, 0xfb,
    0x7c, 0xe3, 0x39, 0x82, 0x9b, 0x2f, 0xff, 0x87, 0x34, 0x8e, 0x43, 0x44, 0xc4, 0xde, 0xe9, 0xcb,
    0x54, 0x7b, 0x94, 0x32, 0xa6, 0xc2, 0x23, 0x3d, 0xee, 0x4c, 0x95, 0x0b, 0x42, 0xfa, 0xc3, 0x4e,
    0x08, 0x2e, 0xa1, 0x66, 0x28, 0xd9, 0x24, 0xb2, 0x76, 0x5b, 0xa2, 0x49, 0x6d, 0x8b, 0xd1, 0x25,
    0x72, 0xf8, 0xf6, 0x64, 0x86, 0x68, 0x98, 0x16, 0xd4, 0xa4, 0x5c, 0xcc, 0x5d, 0x65, 0xb6, 0x92,
    0x6c, 0x70, 0x48, 0x50, 0xfd, 0xed, 0xb9, 0xda, 0x5e, 0x15, 0x46, 0x57, 0xa7, 0x8d, 0x9d, 0x84,
    0x90, 0xd8, 0xab, 0x00, 0x8c, 0xbc, 0xd3, 0x0a, 0xf7, 0xe4, 0x58, 0x05, 0xb8, 0xb3, 0x45, 0x06,
    0xd0, 0x2c, 0x1e, 0x8f, 0xca, 0x3f, 0x0f, 0x02, 0xc1, 0xaf, 0xbd, 0x03, 0x01, 0x13, 0x8a, 0x6b,
    0x3a, 0x91, 0x11, 0x41, 0x4f, 0x67, 0xdc, 0xea, 0x97, 0xf2, 0xcf, 0xce, 0xf0, 0xb4, 0xe6, 0x73,
    0x96, 0xac, 0x74, 0x22, 0xe7, 0xad, 0x35, 0x85, 0xe2, 0xf9, 0x37, 0xe8, 0x1c, 0x75, 0xdf, 0x6e,
    0x47, 0xf1, 0x1a, 0x71, 0x1d, 0x29, 0xc5, 0x89, 0x6f, 0xb7, 0x62, 0x0e, 0xaa, 0x18, 0xbe, 0x1b,
    0xfc, 0x56, 0x3e, 0x4b, 0xc6, 0xd2, 0x79, 0x20, 0x9a, 0xdb, 0xc0, 0xfe, 0x78, 0xcd, 0x5a, 0xf4,
    0x1f, 0xdd, 0xa8, 0x33, 0x88, 0x07, 0xc7, 0x31, 0xb1, 0x12, 0x10, 0x59, 0x27, 0x80, 0xec, 0x5f,
    0x60, 0x51, 0x7f, 0xa9, 0x19, 0xb5, 0x4a, 0x0d, 0x2d, 0xe5, 0x7a, 0x9f, 0x93, 0xc9, 0x9c, 0xef,
    0xa0, 0xe0, 0x3b, 0x4d, 0xae, 0x2a, 0xf5, 0xb0, 0xc8, 0xeb, 0xbb, 0x3c, 0x83, 0x53, 0x99, 0x61,
    0x17, 0x2b, 0x04, 0x7e, 0xba, 0x77, 0xd6, 0x26, 0xe1, 0x69, 0x14, 0x63, 0x55, 0x21, 0x0c, 0x7d,
];

const AES_SBOX: [u8; 256] = [
    0x63, 0x7c, 0x77, 0x7b, 0xf2, 0x6b, 0x6f, 0xc5, 0x30, 0x01, 0x67, 0x2b, 0xfe, 0xd7, 0xab, 0x76,
    0xca, 0x82, 0xc9, 0x7d, 0xfa, 0x59, 0x47, 0xf0, 0xad, 0xd4, 0xa2, 0xaf, 0x9c, 0xa4, 0x72, 0xc0,
    0xb7, 0xfd, 0x93, 0x26, 0x36, 0x3f, 0xf7, 0xcc, 0x34, 0xa5, 0xe5, 0xf1, 0x71, 0xd8, 0x31, 0x15,
    0x04, 0xc7, 0x23, 0xc3, 0x18, 0x96, 0x05, 0x9a, 0x07, 0x12, 0x80, 0xe2, 0xeb, 0x27, 0xb2, 0x75,
    0x09, 0x83, 0x2c, 0x1a, 0x1b, 0x6e, 0x5a, 0xa0, 0x52, 0x3b, 0xd6, 0xb3, 0x29, 0xe3, 0x2f, 0x84,
    0x53, 0xd1, 0x00, 0xed, 0x20, 0xfc, 0xb1, 0x5b, 0x6a, 0xcb, 0xbe, 0x39, 0x4a, 0x4c, 0x58, 0xcf,
    0xd0, 0xef, 0xaa, 0xfb, 0x43, 0x4d, 0x33, 0x85, 0x45, 0xf9, 0x02, 0x7f, 0x50, 0x3c, 0x9f, 0xa8,
    0x51, 0xa3, 0x40, 0x8f, 0x92, 0x9d, 0x38, 0xf5, 0xbc, 0xb6, 0xda, 0x21, 0x10, 0xff, 0xf3, 0xd2,
    0xcd, 0x0c, 0x13, 0xec, 0x5f, 0x97, 0x44, 0x17, 0xc4, 0xa7, 0x7e, 0x3d, 0x64, 0x5d, 0x19, 0x73,
    0x60, 0x81, 0x4f, 0xdc, 0x22, 0x2a, 0x90, 0x88, 0x46, 0xee, 0xb8, 0x14, 0xde, 0x5e, 0x0b, 0xdb,
    0xe0, 0x32, 0x3a, 0x0a, 0x49, 0x06, 0x24, 0x5c, 0xc2, 0xd3, 0xac, 0x62, 0x91, 0x95, 0xe4, 0x79,
    0xe7, 0xc8, 0x37, 0x6d, 0x8d, 0xd5, 0x4e, 0xa9, 0x6c, 0x56, 0xf4, 0xea, 0x65, 0x7a, 0xae, 0x08,
    0xba, 0x78, 0x25, 0x2e, 0x1c, 0xa6, 0xb4, 0xc6, 0xe8, 0xdd, 0x74, 0x1f, 0x4b, 0xbd, 0x8b, 0x8a,
    0x70, 0x3e, 0xb5, 0x66, 0x48, 0x03, 0xf6, 0x0e, 0x61, 0x35, 0x57, 0xb9, 0x86, 0xc1, 0x1d, 0x9e,
    0xe1, 0xf8, 0x98, 0x11, 0x69, 0xd9, 0x8e, 0x94, 0x9b, 0x1e, 0x87, 0xe9, 0xce, 0x55, 0x28, 0xdf,
    0x8c, 0xa1, 0x89, 0x0d, 0xbf, 0xe6, 0x42, 0x68, 0x41, 0x99, 0x2d, 0x0f, 0xb0, 0x54, 0xbb, 0x16,
];

const AES_RCON: [u8; 11] = [
    0x00, 0x01, 0x02, 0x04, 0x08, 0x10, 0x20, 0x40, 0x80, 0x1b, 0x36,
];

struct AesKey {
    rounds: usize,
    round_keys: [[u8; 16]; 15],
}

impl AesKey {
    fn new(key: &[u8]) -> Option<Self> {
        let nk = match key.len() {
            16 => 4,
            24 => 6,
            32 => 8,
            _ => return None,
        };
        let rounds = nk + 6;
        let total_words = 4 * (rounds + 1);
        let mut w = [0u32; 60];
        for (i, chunk) in key.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*chunk);
        }
        let sub_word = |word: u32| -> u32 {
            let b = word.to_be_bytes();
            u32::from_be_bytes([
                AES_SBOX[usize::from(b[0])],
                AES_SBOX[usize::from(b[1])],
                AES_SBOX[usize::from(b[2])],
                AES_SBOX[usize::from(b[3])],
            ])
        };
        for i in nk..total_words {
            let mut temp = w[i - 1];
            if i % nk == 0 {
                temp = sub_word(temp.rotate_left(8)) ^ (u32::from(AES_RCON[i / nk]) << 24);
            } else if nk > 6 && i % nk == 4 {
                temp = sub_word(temp);
            }
            w[i] = w[i - nk] ^ temp;
        }
        let mut round_keys = [[0u8; 16]; 15];
        for (r, rk) in round_keys[..=rounds].iter_mut().enumerate() {
            for col in 0..4 {
                let bytes = w[r * 4 + col].to_be_bytes();
                rk[col * 4..col * 4 + 4].copy_from_slice(&bytes);
            }
        }
        Some(Self { rounds, round_keys })
    }

    fn encrypt_block(&self, block: [u8; 16]) -> [u8; 16] {
        let mut s = block;
        let add_rk = |state: &mut [u8; 16], rk: &[u8; 16]| {
            for (dst, &k) in state.iter_mut().zip(rk.iter()) {
                *dst ^= k;
            }
        };
        let xtime = |x: u8| -> u8 { (x << 1) ^ (0u8.wrapping_sub(x >> 7) & 0x1b) };

        add_rk(&mut s, &self.round_keys[0]);
        for r in 1..=self.rounds {
            for byte in &mut s {
                *byte = AES_SBOX[usize::from(*byte)];
            }
            // shift rows
            let t1 = s[1];
            s[1] = s[5];
            s[5] = s[9];
            s[9] = s[13];
            s[13] = t1;
            s.swap(2, 10);
            s.swap(6, 14);
            let t3 = s[15];
            s[15] = s[11];
            s[11] = s[7];
            s[7] = s[3];
            s[3] = t3;

            if r < self.rounds {
                for col in 0..4 {
                    let i = col * 4;
                    let (a0, a1, a2, a3) = (s[i], s[i + 1], s[i + 2], s[i + 3]);
                    let t = a0 ^ a1 ^ a2 ^ a3;
                    s[i] = a0 ^ t ^ xtime(a0 ^ a1);
                    s[i + 1] = a1 ^ t ^ xtime(a1 ^ a2);
                    s[i + 2] = a2 ^ t ^ xtime(a2 ^ a3);
                    s[i + 3] = a3 ^ t ^ xtime(a3 ^ a0);
                }
            }
            add_rk(&mut s, &self.round_keys[r]);
        }
        s
    }

    fn decrypt_block(&self, block: [u8; 16]) -> [u8; 16] {
        let mut s = block;
        let add_rk = |state: &mut [u8; 16], rk: &[u8; 16]| {
            for (dst, &k) in state.iter_mut().zip(rk.iter()) {
                *dst ^= k;
            }
        };
        let xtime = |x: u8| -> u8 { (x << 1) ^ (0u8.wrapping_sub(x >> 7) & 0x1b) };
        let mul = |x: u8, c: u8| -> u8 {
            let x2 = xtime(x);
            let x4 = xtime(x2);
            let x8 = xtime(x4);
            match c {
                9 => x8 ^ x,
                11 => x8 ^ x2 ^ x,
                13 => x8 ^ x4 ^ x,
                _ => x8 ^ x4 ^ x2,
            }
        };

        add_rk(&mut s, &self.round_keys[self.rounds]);
        for r in (0..self.rounds).rev() {
            // inverse shift rows
            let t1 = s[13];
            s[13] = s[9];
            s[9] = s[5];
            s[5] = s[1];
            s[1] = t1;
            s.swap(2, 10);
            s.swap(6, 14);
            let t3 = s[3];
            s[3] = s[7];
            s[7] = s[11];
            s[11] = s[15];
            s[15] = t3;

            for byte in &mut s {
                *byte = AES_INV_SBOX[usize::from(*byte)];
            }
            add_rk(&mut s, &self.round_keys[r]);
            if r > 0 {
                for col in 0..4 {
                    let i = col * 4;
                    let (a0, a1, a2, a3) = (s[i], s[i + 1], s[i + 2], s[i + 3]);
                    s[i] = mul(a0, 14) ^ mul(a1, 11) ^ mul(a2, 13) ^ mul(a3, 9);
                    s[i + 1] = mul(a0, 9) ^ mul(a1, 14) ^ mul(a2, 11) ^ mul(a3, 13);
                    s[i + 2] = mul(a0, 13) ^ mul(a1, 9) ^ mul(a2, 14) ^ mul(a3, 11);
                    s[i + 3] = mul(a0, 11) ^ mul(a1, 13) ^ mul(a2, 9) ^ mul(a3, 14);
                }
            }
        }
        s
    }
}

// constant-time gf(2^128) multiplication with nist reduction polynomial x^128 + x^7 + x^2 + x + 1
fn gf128_mul(x: u128, y: u128) -> u128 {
    let mut z = 0u128;
    let mut v = x;
    for i in 0..128 {
        let bit = (y >> (127 - i)) & 1;
        z ^= v & 0u128.wrapping_sub(bit);
        let lsb = v & 1;
        v = (v >> 1) ^ (0xE100_0000_0000_0000_0000_0000_0000_0000u128 & 0u128.wrapping_sub(lsb));
    }
    z
}

fn ghash_update(state: &mut u128, h: u128, data: &[u8]) {
    let (chunks, rem) = data.as_chunks::<16>();
    for chunk in chunks {
        *state = gf128_mul(*state ^ u128::from_be_bytes(*chunk), h);
    }
    if !rem.is_empty() {
        let mut block = [0u8; 16];
        block[..rem.len()].copy_from_slice(rem);
        *state = gf128_mul(*state ^ u128::from_be_bytes(block), h);
    }
}

fn ghash_auth(h: u128, aad: &[u8], ct: &[u8]) -> [u8; 16] {
    let mut y = 0u128;
    ghash_update(&mut y, h, aad);
    ghash_update(&mut y, h, ct);
    let mut len_block = [0u8; 16];
    len_block[..8].copy_from_slice(&((aad.len() as u64).wrapping_mul(8)).to_be_bytes());
    len_block[8..].copy_from_slice(&((ct.len() as u64).wrapping_mul(8)).to_be_bytes());
    y = gf128_mul(y ^ u128::from_be_bytes(len_block), h);
    y.to_be_bytes()
}

fn gcm_j0(h: u128, iv: &[u8]) -> [u8; 16] {
    if iv.len() == 12 {
        let mut j0 = [0u8; 16];
        j0[..12].copy_from_slice(iv);
        j0[15] = 1;
        return j0;
    }
    let mut y = 0u128;
    ghash_update(&mut y, h, iv);
    let mut len_block = [0u8; 16];
    len_block[8..].copy_from_slice(&((iv.len() as u64).wrapping_mul(8)).to_be_bytes());
    y = gf128_mul(y ^ u128::from_be_bytes(len_block), h);
    y.to_be_bytes()
}

fn inc32(counter: &mut [u8; 16]) {
    let v =
        u32::from_be_bytes([counter[12], counter[13], counter[14], counter[15]]).wrapping_add(1);
    counter[12..16].copy_from_slice(&v.to_be_bytes());
}

fn gctr(aes: &AesKey, icb: [u8; 16], input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    let mut cb = icb;
    for chunk in input.chunks(16) {
        let ks = aes.encrypt_block(cb);
        for (&p, &k) in chunk.iter().zip(ks.iter()) {
            out.push(p ^ k);
        }
        inc32(&mut cb);
    }
    out
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter()
        .zip(b.iter())
        .fold(0u8, |acc, (&x, &y)| acc | (x ^ y))
        == 0
}

pub(super) fn aes_gcm_encrypt(
    key: &[u8],
    iv: &[u8],
    aad: &[u8],
    plaintext: &[u8],
    tag_bits: u32,
) -> Result<Vec<u8>, (&'static str, String)> {
    if iv.is_empty() {
        return Err(("OperationError", "AES-GCM iv must not be empty".to_string()));
    }
    if plaintext.len() > MAX_AES_GCM_PLAINTEXT {
        return Err((
            "OperationError",
            "AES-GCM plaintext exceeds maximum size".to_string(),
        ));
    }
    if !matches!(tag_bits, 32 | 64 | 96 | 104 | 112 | 120 | 128) {
        return Err((
            "OperationError",
            format!("AES-GCM tagLength {tag_bits} is not supported"),
        ));
    }
    let aes = AesKey::new(key).ok_or_else(|| {
        (
            "DataError",
            "AES-GCM key must be 128, 192, or 256 bits".to_string(),
        )
    })?;
    let h = u128::from_be_bytes(aes.encrypt_block([0u8; 16]));
    let j0 = gcm_j0(h, iv);
    let mut icb = j0;
    inc32(&mut icb);
    let mut out = gctr(&aes, icb, plaintext);
    let s = ghash_auth(h, aad, &out);
    let e_j0 = aes.encrypt_block(j0);
    let tag_bytes = (tag_bits / 8) as usize;
    for i in 0..tag_bytes {
        out.push(s[i] ^ e_j0[i]);
    }
    Ok(out)
}

pub(super) fn aes_gcm_decrypt(
    key: &[u8],
    iv: &[u8],
    aad: &[u8],
    ciphertext_and_tag: &[u8],
    tag_bits: u32,
) -> Result<Vec<u8>, (&'static str, String)> {
    if iv.is_empty() {
        return Err(("OperationError", "AES-GCM iv must not be empty".to_string()));
    }
    if !matches!(tag_bits, 32 | 64 | 96 | 104 | 112 | 120 | 128) {
        return Err((
            "OperationError",
            format!("AES-GCM tagLength {tag_bits} is not supported"),
        ));
    }
    let tag_bytes = (tag_bits / 8) as usize;
    if ciphertext_and_tag.len() < tag_bytes {
        return Err((
            "OperationError",
            "AES-GCM ciphertext is shorter than authentication tag".to_string(),
        ));
    }
    let aes = AesKey::new(key).ok_or_else(|| {
        (
            "DataError",
            "AES-GCM key must be 128, 192, or 256 bits".to_string(),
        )
    })?;
    let ct_len = ciphertext_and_tag.len() - tag_bytes;
    let (ct, tag) = ciphertext_and_tag.split_at(ct_len);
    let h = u128::from_be_bytes(aes.encrypt_block([0u8; 16]));
    let j0 = gcm_j0(h, iv);
    let s = ghash_auth(h, aad, ct);
    let e_j0 = aes.encrypt_block(j0);
    let mut expected_tag = [0u8; 16];
    for i in 0..tag_bytes {
        expected_tag[i] = s[i] ^ e_j0[i];
    }
    // verify authentication tag in constant time before exposing any plaintext
    if !ct_eq(tag, &expected_tag[..tag_bytes]) {
        return Err((
            "OperationError",
            "AES-GCM authentication tag verification failed".to_string(),
        ));
    }
    let mut icb = j0;
    inc32(&mut icb);
    Ok(gctr(&aes, icb, ct))
}

#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn aes_cbc_encrypt(
    key: &[u8],
    iv: &[u8],
    plaintext: &[u8],
) -> Result<Vec<u8>, (&'static str, String)> {
    if iv.len() != 16 {
        return Err(("OperationError", "AES-CBC iv must be 16 bytes".to_string()));
    }
    if plaintext.len() > MAX_AES_GCM_PLAINTEXT {
        return Err((
            "OperationError",
            "AES-CBC plaintext exceeds maximum size".to_string(),
        ));
    }
    let aes = AesKey::new(key).ok_or_else(|| {
        (
            "DataError",
            "AES-CBC key must be 128, 192, or 256 bits".to_string(),
        )
    })?;
    let pad = 16 - (plaintext.len() % 16);
    let total = plaintext.len() + pad;
    let mut out = Vec::with_capacity(total);
    let mut prev = [0u8; 16];
    prev.copy_from_slice(iv);
    let full = plaintext.len() - (plaintext.len() % 16);
    for chunk in plaintext[..full].as_chunks::<16>().0 {
        let mut x = *chunk;
        for (dst, &p) in x.iter_mut().zip(prev.iter()) {
            *dst ^= p;
        }
        let enc = aes.encrypt_block(x);
        out.extend_from_slice(&enc);
        prev = enc;
    }
    let mut last = [pad as u8; 16];
    let rem = &plaintext[full..];
    last[..rem.len()].copy_from_slice(rem);
    for (dst, &p) in last.iter_mut().zip(prev.iter()) {
        *dst ^= p;
    }
    out.extend_from_slice(&aes.encrypt_block(last));
    Ok(out)
}

#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn aes_cbc_decrypt(
    key: &[u8],
    iv: &[u8],
    ciphertext: &[u8],
) -> Result<Vec<u8>, (&'static str, String)> {
    if iv.len() != 16 {
        return Err(("OperationError", "AES-CBC iv must be 16 bytes".to_string()));
    }
    if ciphertext.is_empty() || !ciphertext.len().is_multiple_of(16) {
        return Err((
            "OperationError",
            "AES-CBC ciphertext must be a non-empty multiple of 16 bytes".to_string(),
        ));
    }
    let aes = AesKey::new(key).ok_or_else(|| {
        (
            "DataError",
            "AES-CBC key must be 128, 192, or 256 bits".to_string(),
        )
    })?;
    let mut out = Vec::with_capacity(ciphertext.len());
    let mut prev = [0u8; 16];
    prev.copy_from_slice(iv);
    for chunk in ciphertext.as_chunks::<16>().0 {
        let dec = aes.decrypt_block(*chunk);
        let mut pt = [0u8; 16];
        for i in 0..16 {
            pt[i] = dec[i] ^ prev[i];
        }
        out.extend_from_slice(&pt);
        prev = *chunk;
    }
    // constant-time pkcs7 padding validation over the final block
    let last_block = &out[out.len() - 16..];
    let pad = last_block[15];
    let mut bad = u8::from(pad == 0 || pad > 16);
    for (idx, &byte) in last_block.iter().enumerate() {
        let in_pad = u8::from(idx >= 16usize.saturating_sub(usize::from(pad)));
        bad |= (byte ^ pad) & 0u8.wrapping_sub(in_pad);
    }
    if bad != 0 {
        return Err((
            "OperationError",
            "AES-CBC invalid PKCS#7 padding".to_string(),
        ));
    }
    out.truncate(out.len() - usize::from(pad));
    Ok(out)
}

#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn aes_ctr_crypt(
    key: &[u8],
    counter: &[u8],
    length_bits: u32,
    input: &[u8],
) -> Result<Vec<u8>, (&'static str, String)> {
    if counter.len() != 16 {
        return Err((
            "OperationError",
            "AES-CTR counter must be 16 bytes".to_string(),
        ));
    }
    if length_bits == 0 || length_bits > 128 {
        return Err((
            "OperationError",
            format!("AES-CTR counter length {length_bits} must be in 1..=128"),
        ));
    }
    if input.len() > MAX_AES_GCM_PLAINTEXT {
        return Err((
            "OperationError",
            "AES-CTR input exceeds maximum size".to_string(),
        ));
    }
    let blocks = input.len().div_ceil(16);
    if length_bits < 128 && (blocks as u128) > (1u128 << length_bits) {
        return Err((
            "OperationError",
            "AES-CTR message exceeds counter period".to_string(),
        ));
    }
    let aes = AesKey::new(key).ok_or_else(|| {
        (
            "DataError",
            "AES-CTR key must be 128, 192, or 256 bits".to_string(),
        )
    })?;
    let mut cb_arr = [0u8; 16];
    cb_arr.copy_from_slice(counter);
    let mut cb = u128::from_be_bytes(cb_arr);
    let mask = if length_bits == 128 {
        u128::MAX
    } else {
        (1u128 << length_bits) - 1
    };
    let mut out = Vec::with_capacity(input.len());
    for chunk in input.chunks(16) {
        let ks = aes.encrypt_block(cb.to_be_bytes());
        for (&p, &k) in chunk.iter().zip(ks.iter()) {
            out.push(p ^ k);
        }
        let next_low = cb.wrapping_add(1) & mask;
        cb = (cb & !mask) | next_low;
    }
    Ok(out)
}

fn hash_output_size(hash: &str) -> Option<usize> {
    match hash {
        "SHA-1" => Some(20),
        "SHA-256" => Some(32),
        "SHA-384" => Some(48),
        "SHA-512" => Some(64),
        _ => None,
    }
}

fn hmac_pads(hash: &str, key: &[u8]) -> Result<(Vec<u8>, Vec<u8>), String> {
    let block_size =
        subtle_hash_block_size(hash).ok_or_else(|| format!("unsupported hash {hash}"))?;
    let mut key_block = vec![0u8; block_size];
    if key.len() > block_size {
        let hashed = subtle_digest(hash, key)?;
        key_block[..hashed.len()].copy_from_slice(&hashed);
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }
    let ipad: Vec<u8> = key_block.iter().map(|&b| b ^ 0x36).collect();
    let opad: Vec<u8> = key_block.iter().map(|&b| b ^ 0x5c).collect();
    Ok((ipad, opad))
}

fn hmac_with_pads(
    hash: &str,
    ipad: &[u8],
    opad: &[u8],
    data: &[u8],
    scratch: &mut Vec<u8>,
) -> Result<Vec<u8>, String> {
    scratch.clear();
    scratch.extend_from_slice(ipad);
    scratch.extend_from_slice(data);
    let inner = subtle_digest(hash, scratch)?;
    scratch.clear();
    scratch.extend_from_slice(opad);
    scratch.extend_from_slice(&inner);
    subtle_digest(hash, scratch)
}

pub(super) fn hkdf_derive(
    hash: &str,
    ikm: &[u8],
    salt: &[u8],
    info: &[u8],
    out_len: usize,
) -> Result<Vec<u8>, (&'static str, String)> {
    let hash_len = hash_output_size(hash).ok_or_else(|| {
        (
            "NotSupportedError",
            format!("HKDF does not support hash {hash}"),
        )
    })?;
    if out_len == 0 {
        return Ok(Vec::new());
    }
    let n = out_len.div_ceil(hash_len);
    if n > 255 {
        return Err((
            "OperationError",
            "HKDF derived length exceeds 255 * hash length".to_string(),
        ));
    }
    let prk = subtle_hmac(hash, salt, ikm).map_err(|m| ("NotSupportedError", m))?;
    let (ipad, opad) = hmac_pads(hash, &prk).map_err(|m| ("NotSupportedError", m))?;
    let mut okm = Vec::with_capacity(n * hash_len);
    let mut t_prev: Vec<u8> = Vec::new();
    let mut input = Vec::with_capacity(hash_len + info.len() + 1);
    let mut scratch = Vec::with_capacity(ipad.len() + hash_len + info.len() + 1);
    for counter in 1..=(n as u8) {
        input.clear();
        input.extend_from_slice(&t_prev);
        input.extend_from_slice(info);
        input.push(counter);
        t_prev = hmac_with_pads(hash, &ipad, &opad, &input, &mut scratch)
            .map_err(|m| ("OperationError", m))?;
        okm.extend_from_slice(&t_prev);
    }
    okm.truncate(out_len);
    Ok(okm)
}

pub(super) fn pbkdf2_derive(
    hash: &str,
    password: &[u8],
    salt: &[u8],
    iterations: u32,
    out_len: usize,
) -> Result<Vec<u8>, (&'static str, String)> {
    let hash_len = hash_output_size(hash).ok_or_else(|| {
        (
            "NotSupportedError",
            format!("PBKDF2 does not support hash {hash}"),
        )
    })?;
    if iterations == 0 {
        return Err((
            "OperationError",
            "PBKDF2 iterations must be greater than 0".to_string(),
        ));
    }
    if out_len > MAX_DERIVE_BYTES {
        return Err((
            "OperationError",
            "PBKDF2 derived length exceeds maximum size".to_string(),
        ));
    }
    if out_len == 0 {
        return Ok(Vec::new());
    }
    let (ipad, opad) = hmac_pads(hash, password).map_err(|m| ("NotSupportedError", m))?;
    let blocks = out_len.div_ceil(hash_len);
    let mut out = Vec::with_capacity(blocks * hash_len);
    let mut init_buf = Vec::with_capacity(salt.len() + 4);
    let mut scratch = Vec::with_capacity(ipad.len() + salt.len().max(hash_len) + 4);
    for block_idx in 1..=(blocks as u32) {
        init_buf.clear();
        init_buf.extend_from_slice(salt);
        init_buf.extend_from_slice(&block_idx.to_be_bytes());
        let mut u = hmac_with_pads(hash, &ipad, &opad, &init_buf, &mut scratch)
            .map_err(|m| ("OperationError", m))?;
        let mut t = u.clone();
        for _ in 1..iterations {
            u = hmac_with_pads(hash, &ipad, &opad, &u, &mut scratch)
                .map_err(|m| ("OperationError", m))?;
            for (dst, &src) in t.iter_mut().zip(u.iter()) {
                *dst ^= src;
            }
        }
        out.extend_from_slice(&t);
    }
    out.truncate(out_len);
    Ok(out)
}

fn aes_jwk_alg(alg_name: &str, bits: u16) -> &'static str {
    match (alg_name, bits) {
        ("AES-GCM", 128) => "A128GCM",
        ("AES-GCM", 192) => "A192GCM",
        ("AES-GCM", _) => "A256GCM",
        ("AES-CBC", 128) => "A128CBC",
        ("AES-CBC", 192) => "A192CBC",
        ("AES-CBC", _) => "A256CBC",
        ("AES-CTR", 128) => "A128CTR",
        ("AES-CTR", 192) => "A192CTR",
        _ => "A256CTR",
    }
}

fn jwk_aes_bytes(
    alg_name: &str,
    value: Option<&Value>,
    extractable: bool,
) -> Result<Vec<u8>, (&'static str, String)> {
    let Some(Value::Object(obj)) = value.map(Value::resolve) else {
        return Err(("TypeError", "JWK keyData must be an object".to_string()));
    };
    let obj = obj.borrow();
    let kty = obj.get("kty").map(Value::string_value).unwrap_or_default();
    if kty != "oct" {
        return Err((
            "DataError",
            format!("{alg_name} JWK kty must be oct, got {kty}"),
        ));
    }
    if let Some(ext_val) = obj.get("ext")
        && extractable
        && !ext_val.truthy()
    {
        return Err((
            "DataError",
            "JWK ext is false for extractable key".to_string(),
        ));
    }
    let Some(k_val) = obj.get("k") else {
        return Err(("DataError", format!("{alg_name} JWK requires k")));
    };
    let bytes = subtle_base64url_decode(&k_val.string_value()).ok_or_else(|| {
        (
            "DataError",
            format!("{alg_name} JWK k is not valid base64url"),
        )
    })?;
    if !matches!(bytes.len(), 16 | 24 | 32) {
        return Err((
            "DataError",
            format!("{alg_name} key length {} bits is invalid", bytes.len() * 8),
        ));
    }
    if let Some(alg_val) = obj.get("alg") {
        let alg = alg_val.string_value();
        let expected = aes_jwk_alg(alg_name, (bytes.len() * 8) as u16);
        if alg != expected {
            return Err((
                "DataError",
                format!("{alg_name} JWK alg {alg} does not match {expected}"),
            ));
        }
    }
    Ok(bytes)
}

fn parse_named_curve(value: Option<&Value>) -> Result<&'static str, SubtleErr> {
    let Some(Value::Object(obj)) = value.map(Value::resolve) else {
        return Err(("TypeError", "EC algorithm requires namedCurve".to_string()));
    };
    let curve = obj
        .borrow()
        .get("namedCurve")
        .map(Value::string_value)
        .unwrap_or_default();
    match curve.as_str() {
        "P-256" => Ok("P-256"),
        "P-384" => Ok("P-384"),
        other => Err((
            "NotSupportedError",
            format!("unsupported namedCurve '{other}'"),
        )),
    }
}

fn parse_jwk_ec_key(
    alg_name: &str,
    named_curve: &str,
    value: Option<&Value>,
    extractable: bool,
) -> Result<(CryptoKeyType, Vec<u8>), SubtleErr> {
    let Some(Value::Object(obj)) = value.map(Value::resolve) else {
        return Err(("TypeError", "JWK keyData must be an object".to_string()));
    };
    let obj = obj.borrow();
    let kty = obj.get("kty").map(Value::string_value).unwrap_or_default();
    if kty != "EC" {
        return Err((
            "DataError",
            format!("{alg_name} JWK kty must be EC, got {kty}"),
        ));
    }
    let crv = obj.get("crv").map(Value::string_value).unwrap_or_default();
    if crv != named_curve {
        return Err((
            "DataError",
            format!("{alg_name} JWK crv must be {named_curve}, got {crv}"),
        ));
    }
    if let Some(ext_val) = obj.get("ext")
        && extractable
        && !ext_val.truthy()
    {
        return Err((
            "DataError",
            "JWK ext is false for extractable key".to_string(),
        ));
    }
    let expected_alg = if named_curve == "P-384" {
        "ES384"
    } else {
        "ES256"
    };
    if alg_name == "ECDSA"
        && let Some(alg_val) = obj.get("alg")
    {
        let alg = alg_val.string_value();
        if alg != expected_alg {
            return Err((
                "DataError",
                format!("ECDSA {named_curve} JWK alg {alg} does not match {expected_alg}"),
            ));
        }
    }
    let coord_len = if named_curve == "P-384" { 48 } else { 32 };
    let decode_coord = |field: &str| -> Result<Vec<u8>, SubtleErr> {
        let Some(v) = obj.get(field) else {
            return Err(("DataError", format!("{alg_name} JWK requires {field}")));
        };
        let raw = subtle_base64url_decode(&v.string_value()).ok_or_else(|| {
            (
                "DataError",
                format!("{alg_name} JWK {field} is not valid base64url"),
            )
        })?;
        if raw.len() != coord_len {
            return Err((
                "DataError",
                format!("{alg_name} JWK {field} must be {coord_len} bytes"),
            ));
        }
        Ok(raw)
    };
    let x = decode_coord("x")?;
    let y = decode_coord("y")?;
    let mut raw_pub = Vec::with_capacity(1 + 2 * coord_len);
    raw_pub.push(0x04);
    raw_pub.extend_from_slice(&x);
    raw_pub.extend_from_slice(&y);
    let pub_vec = if named_curve == "P-384" {
        p384::decode_public_point(&raw_pub)
            .map_err(|m| ("DataError", m))?
            .to_vec()
    } else {
        p256::decode_public_point(&raw_pub)
            .map_err(|m| ("DataError", m))?
            .to_vec()
    };
    if obj.get("d").is_some() {
        let d = decode_coord("d")?;
        let derived = if named_curve == "P-384" {
            let d_arr: [u8; 48] = d.as_slice().try_into().expect("48-byte d");
            p384::public_from_private(&d_arr)
                .map_err(|m| ("DataError", m))?
                .to_vec()
        } else {
            let d_arr: [u8; 32] = d.as_slice().try_into().expect("32-byte d");
            p256::public_from_private(&d_arr)
                .map_err(|m| ("DataError", m))?
                .to_vec()
        };
        if derived != pub_vec {
            return Err((
                "DataError",
                "EC JWK public coordinates do not match private d".to_string(),
            ));
        }
        let mut stored = Vec::with_capacity(coord_len + pub_vec.len());
        stored.extend_from_slice(&d);
        stored.extend_from_slice(&pub_vec);
        Ok((CryptoKeyType::Private, stored))
    } else {
        Ok((CryptoKeyType::Public, pub_vec))
    }
}

fn rsa_jwk_alg(alg_name: &str, hash: &str) -> Result<&'static str, SubtleErr> {
    match (alg_name, hash) {
        ("RSA-PSS", "SHA-1") => Ok("PS1"),
        ("RSA-PSS", "SHA-256") => Ok("PS256"),
        ("RSA-PSS", "SHA-384") => Ok("PS384"),
        ("RSA-PSS", "SHA-512") => Ok("PS512"),
        ("RSA-OAEP", "SHA-1") => Ok("RSA-OAEP"),
        ("RSA-OAEP", "SHA-256") => Ok("RSA-OAEP-256"),
        ("RSA-OAEP", "SHA-384") => Ok("RSA-OAEP-384"),
        ("RSA-OAEP", "SHA-512") => Ok("RSA-OAEP-512"),
        _ => Err(("NotSupportedError", format!("unsupported hash {hash}"))),
    }
}

#[cfg_attr(debug_assertions, inline(never))]
fn parse_jwk_okp_key(
    kind: curve25519::OkpKind,
    value: Option<&Value>,
    extractable: bool,
) -> Result<(CryptoKeyType, Vec<u8>), SubtleErr> {
    let alg_name = match kind {
        curve25519::OkpKind::Ed25519 => "Ed25519",
        curve25519::OkpKind::X25519 => "X25519",
    };
    let Some(Value::Object(obj)) = value.map(Value::resolve) else {
        return Err(("TypeError", "JWK keyData must be an object".to_string()));
    };
    let obj = obj.borrow();
    let kty = obj.get("kty").map(Value::string_value).unwrap_or_default();
    if kty != "OKP" {
        return Err((
            "DataError",
            format!("{alg_name} JWK kty must be OKP, got {kty}"),
        ));
    }
    let crv = obj.get("crv").map(Value::string_value).unwrap_or_default();
    if crv != alg_name {
        return Err((
            "DataError",
            format!("{alg_name} JWK crv must be {alg_name}, got {crv}"),
        ));
    }
    if let Some(ext_val) = obj.get("ext")
        && extractable
        && !ext_val.truthy()
    {
        return Err((
            "DataError",
            "JWK ext is false for extractable key".to_string(),
        ));
    }
    if let Some(alg_val) = obj.get("alg") {
        let alg = alg_val.string_value();
        let ok = match kind {
            curve25519::OkpKind::Ed25519 => alg == "Ed25519" || alg == "EdDSA",
            curve25519::OkpKind::X25519 => alg == "X25519",
        };
        if !ok {
            return Err(("DataError", format!("{alg_name} JWK alg {alg} is invalid")));
        }
    }
    if let Some(use_val) = obj.get("use") {
        let use_str = use_val.string_value();
        let expected_use = match kind {
            curve25519::OkpKind::Ed25519 => "sig",
            curve25519::OkpKind::X25519 => "enc",
        };
        if use_str != expected_use {
            return Err((
                "DataError",
                format!("{alg_name} JWK use {use_str} does not match {expected_use}"),
            ));
        }
    }
    let decode32 = |field: &str| -> Result<[u8; 32], SubtleErr> {
        let Some(v) = obj.get(field) else {
            return Err(("DataError", format!("{alg_name} JWK requires {field}")));
        };
        let raw = subtle_base64url_decode(&v.string_value()).ok_or_else(|| {
            (
                "DataError",
                format!("{alg_name} JWK {field} is not valid base64url"),
            )
        })?;
        if raw.len() != 32 {
            return Err((
                "DataError",
                format!("{alg_name} JWK {field} must be 32 bytes"),
            ));
        }
        let mut arr = [0u8; 32];
        arr.copy_from_slice(&raw);
        Ok(arr)
    };
    let x = decode32("x")?;
    if kind == curve25519::OkpKind::Ed25519 {
        curve25519::validate_ed25519_public(&x).map_err(|m| ("DataError", m))?;
    }
    if obj.get("d").is_some() {
        let d = decode32("d")?;
        let derived = match kind {
            curve25519::OkpKind::Ed25519 => curve25519::ed25519_public_key(&d),
            curve25519::OkpKind::X25519 => curve25519::x25519_public_key(&d),
        };
        if derived != x {
            return Err((
                "DataError",
                format!("{alg_name} JWK public x does not match private d"),
            ));
        }
        let mut stored = Vec::with_capacity(64);
        stored.extend_from_slice(&d);
        stored.extend_from_slice(&x);
        Ok((CryptoKeyType::Private, stored))
    } else {
        Ok((CryptoKeyType::Public, x.to_vec()))
    }
}

#[cfg_attr(debug_assertions, inline(never))]
fn parse_jwk_rsa_key(
    alg_name: &str,
    hash: &str,
    value: Option<&Value>,
    extractable: bool,
) -> Result<(CryptoKeyType, rsa::RsaKeyMaterial), SubtleErr> {
    let Some(Value::Object(obj)) = value.map(Value::resolve) else {
        return Err(("TypeError", "JWK keyData must be an object".to_string()));
    };
    let obj = obj.borrow();
    let kty = obj.get("kty").map(Value::string_value).unwrap_or_default();
    if kty != "RSA" {
        return Err((
            "DataError",
            format!("{alg_name} JWK kty must be RSA, got {kty}"),
        ));
    }
    if let Some(ext_val) = obj.get("ext")
        && extractable
        && !ext_val.truthy()
    {
        return Err((
            "DataError",
            "JWK ext is false for extractable key".to_string(),
        ));
    }
    if let Some(alg_val) = obj.get("alg") {
        let alg = alg_val.string_value();
        let expected = rsa_jwk_alg(alg_name, hash)?;
        if alg != expected {
            return Err((
                "DataError",
                format!("{alg_name} JWK alg {alg} does not match {expected}"),
            ));
        }
    }
    let decode_req = |field: &str| -> Result<Vec<u8>, SubtleErr> {
        let Some(v) = obj.get(field) else {
            return Err(("DataError", format!("{alg_name} JWK requires {field}")));
        };
        subtle_base64url_decode(&v.string_value()).ok_or_else(|| {
            (
                "DataError",
                format!("{alg_name} JWK {field} is not valid base64url"),
            )
        })
    };
    let decode_opt = |field: &str| -> Result<Option<Vec<u8>>, SubtleErr> {
        let Some(v) = obj.get(field) else {
            return Ok(None);
        };
        subtle_base64url_decode(&v.string_value())
            .map(Some)
            .ok_or_else(|| {
                (
                    "DataError",
                    format!("{alg_name} JWK {field} is not valid base64url"),
                )
            })
    };
    let (n, e) = rsa::validate_public_components(&decode_req("n")?, &decode_req("e")?)
        .map_err(|m| ("DataError", m))?;
    if obj.get("d").is_some() {
        let d = decode_req("d")?;
        let p = decode_opt("p")?;
        let q = decode_opt("q")?;
        let dp = decode_opt("dp")?;
        let dq = decode_opt("dq")?;
        let qi = decode_opt("qi")?;
        let crt_count = [
            p.is_some(),
            q.is_some(),
            dp.is_some(),
            dq.is_some(),
            qi.is_some(),
        ]
        .into_iter()
        .filter(|&b| b)
        .count();
        if crt_count != 0 && crt_count != 5 {
            return Err((
                "DataError",
                format!("{alg_name} private JWK must provide all or none of p, q, dp, dq, qi"),
            ));
        }
        Ok((
            CryptoKeyType::Private,
            rsa::RsaKeyMaterial {
                n,
                e,
                d: Some(d),
                p,
                q,
                dp,
                dq,
                qi,
            },
        ))
    } else {
        Ok((
            CryptoKeyType::Public,
            rsa::RsaKeyMaterial {
                n,
                e,
                d: None,
                p: None,
                q: None,
                dp: None,
                dq: None,
                qi: None,
            },
        ))
    }
}

fn parse_rsa_keygen_params(value: Option<&Value>) -> Result<(u32, Vec<u8>, String), SubtleErr> {
    let Some(Value::Object(obj)) = value.map(Value::resolve) else {
        return Err(("TypeError", "RSA algorithm must be an object".to_string()));
    };
    let hash = parse_hash_prop(value)?;
    let (mod_val, exp_val) = {
        let b = obj.borrow();
        (
            b.get("modulusLength").cloned(),
            b.get("publicExponent").cloned(),
        )
    };
    let mod_f = mod_val.and_then(|v| v.number().ok()).ok_or_else(|| {
        (
            "TypeError",
            "RSA modulusLength must be a number".to_string(),
        )
    })?;
    if !mod_f.is_finite() || mod_f < 512.0 || mod_f > 4096.0 {
        return Err((
            "OperationError",
            "RSA modulusLength must be between 512 and 4096 bits".to_string(),
        ));
    }
    let modulus_length = mod_f.trunc() as u32;
    if !modulus_length.is_multiple_of(8) {
        return Err((
            "OperationError",
            "RSA modulusLength must be a multiple of 8".to_string(),
        ));
    }
    let public_exponent = subtle_buffer_bytes(exp_val.as_ref()).map_err(|m| ("TypeError", m))?;
    Ok((modulus_length, public_exponent, hash))
}

fn parse_rsa_pss_salt_length(value: Option<&Value>) -> Result<usize, SubtleErr> {
    let Some(Value::Object(obj)) = value.map(Value::resolve) else {
        return Err(("TypeError", "RSA-PSS params must be an object".to_string()));
    };
    let salt_f = obj
        .borrow()
        .get("saltLength")
        .and_then(|v| v.number().ok())
        .ok_or_else(|| {
            (
                "TypeError",
                "RSA-PSS saltLength must be a number".to_string(),
            )
        })?;
    if !salt_f.is_finite() || salt_f < 0.0 || salt_f > 4096.0 {
        return Err((
            "OperationError",
            "RSA-PSS saltLength is out of range".to_string(),
        ));
    }
    Ok(salt_f.trunc() as usize)
}

fn parse_rsa_oaep_label(value: Option<&Value>) -> Result<Vec<u8>, SubtleErr> {
    let Some(Value::Object(obj)) = value.map(Value::resolve) else {
        return Ok(Vec::new());
    };
    let label_val = obj.borrow().get("label").cloned();
    match label_val {
        None | Some(Value::Undefined) => Ok(Vec::new()),
        Some(v) => subtle_buffer_bytes(Some(&v)).map_err(|m| ("TypeError", m)),
    }
}

fn parse_aes_cbc_params(value: Option<&Value>) -> Result<Vec<u8>, SubtleErr> {
    let Some(Value::Object(obj)) = value.map(Value::resolve) else {
        return Err((
            "TypeError",
            "AES-CBC algorithm must be an object".to_string(),
        ));
    };
    let iv_val = obj.borrow().get("iv").cloned();
    subtle_buffer_bytes(iv_val.as_ref()).map_err(|m| ("TypeError", m))
}

fn parse_aes_ctr_params(value: Option<&Value>) -> Result<(Vec<u8>, u32), SubtleErr> {
    let Some(Value::Object(obj)) = value.map(Value::resolve) else {
        return Err((
            "TypeError",
            "AES-CTR algorithm must be an object".to_string(),
        ));
    };
    let (ctr_val, len_val) = {
        let b = obj.borrow();
        (b.get("counter").cloned(), b.get("length").cloned())
    };
    let counter = subtle_buffer_bytes(ctr_val.as_ref()).map_err(|m| ("TypeError", m))?;
    let len_f = len_val
        .and_then(|v| v.number().ok())
        .ok_or_else(|| ("TypeError", "AES-CTR length must be a number".to_string()))?;
    if !len_f.is_finite() || len_f < 1.0 || len_f > 128.0 {
        return Err((
            "OperationError",
            "AES-CTR length must be between 1 and 128".to_string(),
        ));
    }
    Ok((counter, len_f.trunc() as u32))
}

fn parse_hash_prop(value: Option<&Value>) -> Result<String, (&'static str, String)> {
    let Some(Value::Object(obj)) = value.map(Value::resolve) else {
        return Err(("TypeError", "algorithm requires a hash".to_string()));
    };
    let hash_val = obj.borrow().get("hash").cloned();
    let hash = subtle_algorithm_name(hash_val.as_ref()).map_err(|e| ("TypeError", e.message))?;
    if subtle_hash_block_size(&hash).is_none() {
        return Err(("NotSupportedError", format!("unsupported hash {hash}")));
    }
    Ok(hash)
}

fn parse_aes_gcm_length(value: Option<&Value>) -> Result<u16, (&'static str, String)> {
    let Some(Value::Object(obj)) = value.map(Value::resolve) else {
        return Err(("TypeError", "AES-GCM algorithm requires length".to_string()));
    };
    let len = obj
        .borrow()
        .get("length")
        .and_then(|v| v.number().ok())
        .ok_or_else(|| ("TypeError", "AES-GCM length must be a number".to_string()))?;
    if !len.is_finite() {
        return Err((
            "OperationError",
            "AES-GCM length must be finite".to_string(),
        ));
    }
    match len as i64 {
        128 => Ok(128),
        192 => Ok(192),
        256 => Ok(256),
        other => Err((
            "OperationError",
            format!("AES-GCM length must be 128, 192, or 256, got {other}"),
        )),
    }
}

type SubtleErr = (&'static str, String);

fn parse_aes_gcm_params(value: Option<&Value>) -> Result<(Vec<u8>, Vec<u8>, u32), SubtleErr> {
    let Some(Value::Object(obj)) = value.map(Value::resolve) else {
        return Err((
            "TypeError",
            "AES-GCM algorithm must be an object".to_string(),
        ));
    };
    let (iv_val, aad_val, tag_val) = {
        let b = obj.borrow();
        (
            b.get("iv").cloned(),
            b.get("additionalData").cloned(),
            b.get("tagLength").cloned(),
        )
    };
    let iv = subtle_buffer_bytes(iv_val.as_ref()).map_err(|m| ("TypeError", m))?;
    let aad = match aad_val {
        None | Some(Value::Undefined) => Vec::new(),
        Some(v) => subtle_buffer_bytes(Some(&v)).map_err(|m| ("TypeError", m))?,
    };
    let tag_bits = match tag_val {
        None | Some(Value::Undefined) => 128u32,
        Some(v) => {
            let n = v
                .number()
                .map_err(|_| ("TypeError", "tagLength must be a number".to_string()))?;
            if !n.is_finite() || n < 0.0 || n > 255.0 {
                return Err(("OperationError", "invalid AES-GCM tagLength".to_string()));
            }
            n as u32
        }
    };
    Ok((iv, aad, tag_bits))
}

impl ScriptRuntime {
    #[cfg_attr(debug_assertions, inline(never))]
    pub(super) fn call_builtin_subtle(
        &mut self,
        builtin: Builtin,
        arguments: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        match builtin {
            Builtin::SubtleDigest => self.subtle_call_digest(&arguments),
            Builtin::SubtleImportKey => self.subtle_call_import_key(&arguments),
            Builtin::SubtleExportKey => self.subtle_call_export_key(&arguments),
            Builtin::SubtleGenerateKey => self.subtle_call_generate_key(&arguments),
            Builtin::SubtleSign => self.subtle_call_sign(&arguments),
            Builtin::SubtleVerify => self.subtle_call_verify(&arguments),
            Builtin::SubtleEncrypt => self.subtle_call_encrypt_decrypt(&arguments, true),
            Builtin::SubtleDecrypt => self.subtle_call_encrypt_decrypt(&arguments, false),
            Builtin::SubtleDeriveBits => self.subtle_call_derive_bits(&arguments),
            Builtin::SubtleDeriveKey => self.subtle_call_derive_key(&arguments),
            _ => unreachable!(),
        }
    }

    fn subtle_reject(&mut self, name: &str, msg: String) -> Result<Value, ScriptError> {
        Ok(Value::Promise(
            self.rejected_promise_value(subtle_error_value(name, msg)),
        ))
    }

    fn subtle_key_usages_for_opt(
        &mut self,
        value: Option<&Value>,
        allowed: &[&str],
        alg_label: &str,
        allow_empty: bool,
    ) -> Result<Vec<String>, (&'static str, String)> {
        let Some(value) = value.map(Value::resolve) else {
            return Err(("TypeError", "key usages are required".to_string()));
        };
        let items = self
            .iterate_to_vec(value)
            .map_err(|e| ("TypeError", e.message))?;
        let mut usages = Vec::new();
        for item in items {
            let name = item.string_value();
            if !allowed.contains(&name.as_str()) {
                return Err((
                    "SyntaxError",
                    format!("unsupported {alg_label} key usage '{name}'"),
                ));
            }
            if !usages.contains(&name) {
                usages.push(name);
            }
        }
        if !allow_empty && usages.is_empty() {
            return Err(("SyntaxError", "key usages cannot be empty".to_string()));
        }
        Ok(usages)
    }

    fn subtle_key_usages_for(
        &mut self,
        value: Option<&Value>,
        allowed: &[&str],
        alg_label: &str,
    ) -> Result<Vec<String>, (&'static str, String)> {
        self.subtle_key_usages_for_opt(value, allowed, alg_label, false)
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn make_crypto_key(
        &mut self,
        key_type: CryptoKeyType,
        extractable: bool,
        algorithm: CryptoKeyAlgorithm,
        usages: Vec<String>,
        bytes: Vec<u8>,
    ) -> Value {
        let alg_obj = match &algorithm {
            CryptoKeyAlgorithm::Hmac { hash } => {
                let hash_obj = plain_object(vec![(
                    "name".to_string(),
                    Value::String(hash.clone().into()),
                )]);
                plain_object(vec![
                    ("name".to_string(), Value::String("HMAC".into())),
                    ("hash".to_string(), hash_obj),
                    (
                        "length".to_string(),
                        Value::Number((bytes.len() * 8) as f64),
                    ),
                ])
            }
            CryptoKeyAlgorithm::AesGcm { length_bits }
            | CryptoKeyAlgorithm::AesCbc { length_bits }
            | CryptoKeyAlgorithm::AesCtr { length_bits } => plain_object(vec![
                ("name".to_string(), Value::String(algorithm.name().into())),
                ("length".to_string(), Value::Number(f64::from(*length_bits))),
            ]),
            CryptoKeyAlgorithm::Hkdf => {
                plain_object(vec![("name".to_string(), Value::String("HKDF".into()))])
            }
            CryptoKeyAlgorithm::Pbkdf2 => {
                plain_object(vec![("name".to_string(), Value::String("PBKDF2".into()))])
            }
            CryptoKeyAlgorithm::Ecdsa { named_curve }
            | CryptoKeyAlgorithm::Ecdh { named_curve } => plain_object(vec![
                ("name".to_string(), Value::String(algorithm.name().into())),
                (
                    "namedCurve".to_string(),
                    Value::String((*named_curve).into()),
                ),
            ]),
            CryptoKeyAlgorithm::Ed25519 => {
                plain_object(vec![("name".to_string(), Value::String("Ed25519".into()))])
            }
            CryptoKeyAlgorithm::X25519 => {
                plain_object(vec![("name".to_string(), Value::String("X25519".into()))])
            }
            CryptoKeyAlgorithm::RsaPss {
                modulus_length,
                public_exponent,
                hash,
            }
            | CryptoKeyAlgorithm::RsaOaep {
                modulus_length,
                public_exponent,
                hash,
            } => {
                let hash_obj = plain_object(vec![(
                    "name".to_string(),
                    Value::String(hash.clone().into()),
                )]);
                let exp_buf = Rc::new(RefCell::new(ByteBuffer::from(public_exponent.clone())));
                let exp_arr =
                    typed::new_typed(typed::ElementKind::Uint8, exp_buf, 0, public_exponent.len());
                plain_object(vec![
                    ("name".to_string(), Value::String(algorithm.name().into())),
                    (
                        "modulusLength".to_string(),
                        Value::Number(f64::from(*modulus_length)),
                    ),
                    ("publicExponent".to_string(), exp_arr),
                    ("hash".to_string(), hash_obj),
                ])
            }
        };
        let usages_arr = Self::new_array(
            usages
                .iter()
                .map(|u| Value::String(u.clone().into()))
                .collect(),
        );
        let obj = new_object(JsObject::new());
        {
            let mut borrowed = obj.borrow_mut();
            borrowed.insert("type".to_string(), Value::String(key_type.as_str().into()));
            borrowed.insert("extractable".to_string(), Value::Bool(extractable));
            borrowed.insert("algorithm".to_string(), alg_obj);
            borrowed.insert("usages".to_string(), usages_arr);
            borrowed.define(
                "@@toStringTag".to_string(),
                object::Property::hidden(Value::String("CryptoKey".into())),
            );
        }
        self.crypto_keys.insert(
            obj.id(),
            CryptoKeyData {
                key_type,
                extractable,
                algorithm,
                usages,
                bytes,
            },
        );
        Value::Object(obj)
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn subtle_call_digest(&mut self, arguments: &[Value]) -> Result<Value, ScriptError> {
        let algorithm = match subtle_algorithm_name(arguments.first()) {
            Ok(algorithm) => algorithm,
            Err(error) => return self.subtle_reject("TypeError", error.message),
        };
        let bytes = match subtle_buffer_bytes(arguments.get(1)) {
            Ok(bytes) => bytes,
            Err(msg) => return self.subtle_reject("TypeError", msg),
        };
        match subtle_digest(&algorithm, &bytes) {
            Ok(digest) => Ok(Value::Promise(
                self.fulfilled_promise(Value::Bytes(Rc::new(RefCell::new(digest.into())))),
            )),
            Err(error) => self.subtle_reject("NotSupportedError", error),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn subtle_call_import_key(&mut self, arguments: &[Value]) -> Result<Value, ScriptError> {
        let format = arguments
            .first()
            .map(Value::string_value)
            .unwrap_or_default();
        let alg_name = match subtle_algorithm_name(arguments.get(2)) {
            Ok(name) => name,
            Err(err) => return self.subtle_reject("TypeError", err.message),
        };
        let extractable = arguments.get(3).is_some_and(Value::truthy);
        match alg_name.as_str() {
            "HMAC" => {
                let hash = match subtle_hmac_hash(arguments.get(2)) {
                    Ok(h) => h,
                    Err((n, m)) => return self.subtle_reject(n, m),
                };
                let usages =
                    match self.subtle_key_usages_for(arguments.get(4), &["sign", "verify"], "HMAC")
                    {
                        Ok(u) => u,
                        Err((n, m)) => return self.subtle_reject(n, m),
                    };
                let key_bytes = match format.as_str() {
                    "raw" => match subtle_buffer_bytes(arguments.get(1)) {
                        Ok(b) => b,
                        Err(m) => return self.subtle_reject("TypeError", m),
                    },
                    "jwk" => match subtle_jwk_hmac_bytes(arguments.get(1), &hash, extractable) {
                        Ok(b) => b,
                        Err((n, m)) => return self.subtle_reject(n, m),
                    },
                    _ => {
                        return self.subtle_reject(
                            "NotSupportedError",
                            format!("SubtleCrypto.importKey does not support format {format}"),
                        );
                    }
                };
                let key = self.make_crypto_key(
                    CryptoKeyType::Secret,
                    extractable,
                    CryptoKeyAlgorithm::Hmac { hash },
                    usages,
                    key_bytes,
                );
                Ok(Value::Promise(self.fulfilled_promise(key)))
            }
            "AES-GCM" | "AES-CBC" | "AES-CTR" => {
                let usages = match self.subtle_key_usages_for(
                    arguments.get(4),
                    &["encrypt", "decrypt", "wrapKey", "unwrapKey"],
                    &alg_name,
                ) {
                    Ok(u) => u,
                    Err((n, m)) => return self.subtle_reject(n, m),
                };
                let key_bytes = match format.as_str() {
                    "raw" => {
                        let b = match subtle_buffer_bytes(arguments.get(1)) {
                            Ok(b) => b,
                            Err(m) => return self.subtle_reject("TypeError", m),
                        };
                        if !matches!(b.len(), 16 | 24 | 32) {
                            return self.subtle_reject(
                                "DataError",
                                format!("{alg_name} key length {} bits is invalid", b.len() * 8),
                            );
                        }
                        b
                    }
                    "jwk" => match jwk_aes_bytes(&alg_name, arguments.get(1), extractable) {
                        Ok(b) => b,
                        Err((n, m)) => return self.subtle_reject(n, m),
                    },
                    _ => {
                        return self.subtle_reject(
                            "NotSupportedError",
                            format!("SubtleCrypto.importKey does not support format {format}"),
                        );
                    }
                };
                let length_bits = (key_bytes.len() * 8) as u16;
                let alg = match alg_name.as_str() {
                    "AES-GCM" => CryptoKeyAlgorithm::AesGcm { length_bits },
                    "AES-CBC" => CryptoKeyAlgorithm::AesCbc { length_bits },
                    _ => CryptoKeyAlgorithm::AesCtr { length_bits },
                };
                let key = self.make_crypto_key(
                    CryptoKeyType::Secret,
                    extractable,
                    alg,
                    usages,
                    key_bytes,
                );
                Ok(Value::Promise(self.fulfilled_promise(key)))
            }
            "ECDSA" | "ECDH" => {
                self.subtle_import_ec_key(&format, &alg_name, arguments, extractable)
            }
            "ED25519" | "X25519" => {
                self.subtle_import_okp_key(&format, &alg_name, arguments, extractable)
            }
            "RSA-PSS" | "RSA-OAEP" => {
                self.subtle_import_rsa_key(&format, &alg_name, arguments, extractable)
            }
            "HKDF" | "PBKDF2" => {
                if format != "raw" {
                    return self.subtle_reject(
                        "NotSupportedError",
                        format!("{alg_name} importKey only supports raw format"),
                    );
                }
                if extractable {
                    return self.subtle_reject(
                        "SyntaxError",
                        format!("{alg_name} keys must not be extractable"),
                    );
                }
                let usages = match self.subtle_key_usages_for(
                    arguments.get(4),
                    &["deriveBits", "deriveKey"],
                    &alg_name,
                ) {
                    Ok(u) => u,
                    Err((n, m)) => return self.subtle_reject(n, m),
                };
                let key_bytes = match subtle_buffer_bytes(arguments.get(1)) {
                    Ok(b) => b,
                    Err(m) => return self.subtle_reject("TypeError", m),
                };
                let alg = if alg_name == "HKDF" {
                    CryptoKeyAlgorithm::Hkdf
                } else {
                    CryptoKeyAlgorithm::Pbkdf2
                };
                let key =
                    self.make_crypto_key(CryptoKeyType::Secret, false, alg, usages, key_bytes);
                Ok(Value::Promise(self.fulfilled_promise(key)))
            }
            _ => self.subtle_reject(
                "NotSupportedError",
                format!("SubtleCrypto.importKey does not support algorithm {alg_name}"),
            ),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn subtle_import_ec_key(
        &mut self,
        format: &str,
        alg_name: &str,
        arguments: &[Value],
        extractable: bool,
    ) -> Result<Value, ScriptError> {
        let named_curve = match parse_named_curve(arguments.get(2)) {
            Ok(c) => c,
            Err((n, m)) => return self.subtle_reject(n, m),
        };
        let (key_type, key_bytes) = match format {
            "raw" => {
                let raw = match subtle_buffer_bytes(arguments.get(1)) {
                    Ok(b) => b,
                    Err(m) => return self.subtle_reject("TypeError", m),
                };
                let pt = if named_curve == "P-384" {
                    p384::decode_public_point(&raw).map(|p| p.to_vec())
                } else {
                    p256::decode_public_point(&raw).map(|p| p.to_vec())
                };
                match pt {
                    Ok(p) => (CryptoKeyType::Public, p),
                    Err(m) => return self.subtle_reject("DataError", m),
                }
            }
            "spki" => {
                let der = match subtle_buffer_bytes(arguments.get(1)) {
                    Ok(b) => b,
                    Err(m) => return self.subtle_reject("TypeError", m),
                };
                let pt = if named_curve == "P-384" {
                    p384::decode_spki(&der).map(|p| p.to_vec())
                } else {
                    p256::decode_spki(&der).map(|p| p.to_vec())
                };
                match pt {
                    Ok(p) => (CryptoKeyType::Public, p),
                    Err(m) => return self.subtle_reject("DataError", m),
                }
            }
            "pkcs8" => {
                let der = match subtle_buffer_bytes(arguments.get(1)) {
                    Ok(b) => b,
                    Err(m) => return self.subtle_reject("TypeError", m),
                };
                let stored = if named_curve == "P-384" {
                    match p384::decode_pkcs8(&der) {
                        Ok((d, pt)) => {
                            let mut s = Vec::with_capacity(145);
                            s.extend_from_slice(&d);
                            s.extend_from_slice(&pt);
                            s
                        }
                        Err(m) => return self.subtle_reject("DataError", m),
                    }
                } else {
                    match p256::decode_pkcs8(&der) {
                        Ok((d, pt)) => {
                            let mut s = Vec::with_capacity(97);
                            s.extend_from_slice(&d);
                            s.extend_from_slice(&pt);
                            s
                        }
                        Err(m) => return self.subtle_reject("DataError", m),
                    }
                };
                (CryptoKeyType::Private, stored)
            }
            "jwk" => match parse_jwk_ec_key(alg_name, named_curve, arguments.get(1), extractable) {
                Ok(pair) => pair,
                Err((n, m)) => return self.subtle_reject(n, m),
            },
            _ => {
                return self.subtle_reject(
                    "NotSupportedError",
                    format!("SubtleCrypto.importKey does not support format {format}"),
                );
            }
        };
        let (allowed, allow_empty): (&[&str], bool) = match (alg_name, key_type) {
            ("ECDSA", CryptoKeyType::Public) => (&["verify"], true),
            ("ECDSA", CryptoKeyType::Private) => (&["sign"], false),
            ("ECDH", CryptoKeyType::Public) => (&[], true),
            ("ECDH", CryptoKeyType::Private) => (&["deriveBits", "deriveKey"], false),
            _ => unreachable!(),
        };
        let usages = match self.subtle_key_usages_for_opt(
            arguments.get(4),
            allowed,
            alg_name,
            allow_empty,
        ) {
            Ok(u) => u,
            Err((n, m)) => return self.subtle_reject(n, m),
        };
        let alg = if alg_name == "ECDSA" {
            CryptoKeyAlgorithm::Ecdsa { named_curve }
        } else {
            CryptoKeyAlgorithm::Ecdh { named_curve }
        };
        let key = self.make_crypto_key(key_type, extractable, alg, usages, key_bytes);
        Ok(Value::Promise(self.fulfilled_promise(key)))
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn subtle_import_okp_key(
        &mut self,
        format: &str,
        alg_name: &str,
        arguments: &[Value],
        extractable: bool,
    ) -> Result<Value, ScriptError> {
        let kind = if alg_name == "ED25519" {
            curve25519::OkpKind::Ed25519
        } else {
            curve25519::OkpKind::X25519
        };
        let label = match kind {
            curve25519::OkpKind::Ed25519 => "Ed25519",
            curve25519::OkpKind::X25519 => "X25519",
        };
        let (key_type, key_bytes) = match format {
            "raw" => {
                let raw = match subtle_buffer_bytes(arguments.get(1)) {
                    Ok(b) => b,
                    Err(m) => return self.subtle_reject("TypeError", m),
                };
                if kind == curve25519::OkpKind::Ed25519 {
                    let pk = match curve25519::validate_ed25519_public(&raw) {
                        Ok(p) => p,
                        Err(m) => return self.subtle_reject("DataError", m),
                    };
                    (CryptoKeyType::Public, pk.to_vec())
                } else {
                    if raw.len() != 32 {
                        return self.subtle_reject(
                            "DataError",
                            format!("X25519 raw key must be 32 bytes, got {}", raw.len()),
                        );
                    }
                    (CryptoKeyType::Public, raw)
                }
            }
            "spki" => {
                let der = match subtle_buffer_bytes(arguments.get(1)) {
                    Ok(b) => b,
                    Err(m) => return self.subtle_reject("TypeError", m),
                };
                let pk = match curve25519::decode_spki(kind, &der) {
                    Ok(p) => p,
                    Err(m) => return self.subtle_reject("DataError", m),
                };
                (CryptoKeyType::Public, pk.to_vec())
            }
            "pkcs8" => {
                let der = match subtle_buffer_bytes(arguments.get(1)) {
                    Ok(b) => b,
                    Err(m) => return self.subtle_reject("TypeError", m),
                };
                let (sk, pk) = match curve25519::decode_pkcs8(kind, &der) {
                    Ok(pair) => pair,
                    Err(m) => return self.subtle_reject("DataError", m),
                };
                let mut stored = Vec::with_capacity(64);
                stored.extend_from_slice(&sk);
                stored.extend_from_slice(&pk);
                (CryptoKeyType::Private, stored)
            }
            "jwk" => match parse_jwk_okp_key(kind, arguments.get(1), extractable) {
                Ok(pair) => pair,
                Err((n, m)) => return self.subtle_reject(n, m),
            },
            _ => {
                return self.subtle_reject(
                    "NotSupportedError",
                    format!("SubtleCrypto.importKey does not support format {format}"),
                );
            }
        };
        let (allowed, allow_empty): (&[&str], bool) = match (kind, key_type) {
            (curve25519::OkpKind::Ed25519, CryptoKeyType::Public) => (&["verify"], true),
            (curve25519::OkpKind::Ed25519, CryptoKeyType::Private) => (&["sign"], false),
            (curve25519::OkpKind::X25519, CryptoKeyType::Public) => (&[], true),
            (curve25519::OkpKind::X25519, CryptoKeyType::Private) => {
                (&["deriveBits", "deriveKey"], false)
            }
            _ => unreachable!(),
        };
        let usages =
            match self.subtle_key_usages_for_opt(arguments.get(4), allowed, label, allow_empty) {
                Ok(u) => u,
                Err((n, m)) => return self.subtle_reject(n, m),
            };
        let alg = match kind {
            curve25519::OkpKind::Ed25519 => CryptoKeyAlgorithm::Ed25519,
            curve25519::OkpKind::X25519 => CryptoKeyAlgorithm::X25519,
        };
        let key = self.make_crypto_key(key_type, extractable, alg, usages, key_bytes);
        Ok(Value::Promise(self.fulfilled_promise(key)))
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn subtle_import_rsa_key(
        &mut self,
        format: &str,
        alg_name: &str,
        arguments: &[Value],
        extractable: bool,
    ) -> Result<Value, ScriptError> {
        let hash = match parse_hash_prop(arguments.get(2)) {
            Ok(h) => h,
            Err((n, m)) => return self.subtle_reject(n, m),
        };
        let (key_type, mat) = match format {
            "spki" => {
                let der = match subtle_buffer_bytes(arguments.get(1)) {
                    Ok(b) => b,
                    Err(m) => return self.subtle_reject("TypeError", m),
                };
                let mat = match rsa::decode_spki(&der) {
                    Ok(m) => m,
                    Err(m) => return self.subtle_reject("DataError", m),
                };
                (CryptoKeyType::Public, mat)
            }
            "pkcs8" => {
                let der = match subtle_buffer_bytes(arguments.get(1)) {
                    Ok(b) => b,
                    Err(m) => return self.subtle_reject("TypeError", m),
                };
                let mat = match rsa::decode_pkcs8(&der) {
                    Ok(m) => m,
                    Err(m) => return self.subtle_reject("DataError", m),
                };
                (CryptoKeyType::Private, mat)
            }
            "jwk" => match parse_jwk_rsa_key(alg_name, &hash, arguments.get(1), extractable) {
                Ok(pair) => pair,
                Err((n, m)) => return self.subtle_reject(n, m),
            },
            _ => {
                return self.subtle_reject(
                    "NotSupportedError",
                    format!("{alg_name} importKey does not support format {format}"),
                );
            }
        };
        let (allowed, allow_empty): (&[&str], bool) = match (alg_name, key_type) {
            ("RSA-PSS", CryptoKeyType::Public) => (&["verify"], true),
            ("RSA-PSS", CryptoKeyType::Private) => (&["sign"], false),
            ("RSA-OAEP", CryptoKeyType::Public) => (&["encrypt", "wrapKey"], true),
            ("RSA-OAEP", CryptoKeyType::Private) => (&["decrypt", "unwrapKey"], false),
            _ => unreachable!(),
        };
        let usages = match self.subtle_key_usages_for_opt(
            arguments.get(4),
            allowed,
            alg_name,
            allow_empty,
        ) {
            Ok(u) => u,
            Err((n, m)) => return self.subtle_reject(n, m),
        };
        let modulus_length = mat.modulus_bits() as u32;
        let public_exponent = mat.e.clone();
        let alg = if alg_name == "RSA-PSS" {
            CryptoKeyAlgorithm::RsaPss {
                modulus_length,
                public_exponent,
                hash,
            }
        } else {
            CryptoKeyAlgorithm::RsaOaep {
                modulus_length,
                public_exponent,
                hash,
            }
        };
        let key = self.make_crypto_key(key_type, extractable, alg, usages, mat.encode_internal());
        Ok(Value::Promise(self.fulfilled_promise(key)))
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn subtle_call_export_key(&mut self, arguments: &[Value]) -> Result<Value, ScriptError> {
        let format = arguments
            .first()
            .map(Value::string_value)
            .unwrap_or_default();
        if !matches!(format.as_str(), "raw" | "jwk" | "spki" | "pkcs8") {
            return self.subtle_reject(
                "NotSupportedError",
                format!("SubtleCrypto.exportKey does not support format {format}"),
            );
        }
        let Some(Value::Object(key_obj)) = arguments.get(1).map(Value::resolve) else {
            return self.subtle_reject(
                "TypeError",
                "SubtleCrypto.exportKey requires a CryptoKey".to_string(),
            );
        };
        let Some((key_type, extractable, algorithm, usages, bytes)) =
            self.crypto_keys.get(&key_obj.id()).map(|data| {
                (
                    data.key_type,
                    data.extractable,
                    data.algorithm.clone(),
                    data.usages.clone(),
                    data.bytes.clone(),
                )
            })
        else {
            return self.subtle_reject(
                "TypeError",
                "SubtleCrypto.exportKey requires a CryptoKey".to_string(),
            );
        };
        if !extractable {
            return self.subtle_reject("InvalidAccessError", "key is not extractable".to_string());
        }
        let exported = match format.as_str() {
            "raw" => match (&algorithm, key_type) {
                (CryptoKeyAlgorithm::RsaPss { .. } | CryptoKeyAlgorithm::RsaOaep { .. }, _) => {
                    return self.subtle_reject(
                        "NotSupportedError",
                        format!("{} keys cannot be exported in raw format", algorithm.name()),
                    );
                }
                (_, CryptoKeyType::Secret | CryptoKeyType::Public) => {
                    Value::Bytes(Rc::new(RefCell::new(bytes.into())))
                }
                (_, CryptoKeyType::Private) => {
                    return self.subtle_reject(
                        "InvalidAccessError",
                        "private keys cannot be exported in raw format".to_string(),
                    );
                }
            },
            "spki" => {
                if key_type != CryptoKeyType::Public {
                    return self.subtle_reject(
                        "InvalidAccessError",
                        "spki export requires a public key".to_string(),
                    );
                }
                let der = match &algorithm {
                    CryptoKeyAlgorithm::Ecdsa { named_curve }
                    | CryptoKeyAlgorithm::Ecdh { named_curve }
                        if *named_curve == "P-384" && bytes.len() == 97 =>
                    {
                        let mut pt = [0u8; 97];
                        pt.copy_from_slice(&bytes);
                        p384::encode_spki(&pt)
                    }
                    CryptoKeyAlgorithm::Ecdsa { .. } | CryptoKeyAlgorithm::Ecdh { .. }
                        if bytes.len() == 65 =>
                    {
                        let mut pt = [0u8; 65];
                        pt.copy_from_slice(&bytes);
                        p256::encode_spki(&pt)
                    }
                    CryptoKeyAlgorithm::Ed25519 if bytes.len() == 32 => {
                        let mut pk = [0u8; 32];
                        pk.copy_from_slice(&bytes);
                        curve25519::encode_spki(curve25519::OkpKind::Ed25519, &pk)
                    }
                    CryptoKeyAlgorithm::X25519 if bytes.len() == 32 => {
                        let mut pk = [0u8; 32];
                        pk.copy_from_slice(&bytes);
                        curve25519::encode_spki(curve25519::OkpKind::X25519, &pk)
                    }
                    CryptoKeyAlgorithm::RsaPss { .. } | CryptoKeyAlgorithm::RsaOaep { .. } => {
                        let mat = match rsa::RsaKeyMaterial::decode_internal(&bytes) {
                            Ok(m) => m,
                            Err(m) => return self.subtle_reject("OperationError", m),
                        };
                        rsa::encode_spki(&mat)
                    }
                    _ => {
                        return self.subtle_reject(
                            "InvalidAccessError",
                            "spki export requires an asymmetric public key".to_string(),
                        );
                    }
                };
                Value::Bytes(Rc::new(RefCell::new(der.into())))
            }
            "pkcs8" => {
                if key_type != CryptoKeyType::Private {
                    return self.subtle_reject(
                        "InvalidAccessError",
                        "pkcs8 export requires a private key".to_string(),
                    );
                }
                let der = match &algorithm {
                    CryptoKeyAlgorithm::Ecdsa { named_curve }
                    | CryptoKeyAlgorithm::Ecdh { named_curve }
                        if *named_curve == "P-384" && bytes.len() == 145 =>
                    {
                        let mut d = [0u8; 48];
                        let mut pt = [0u8; 97];
                        d.copy_from_slice(&bytes[..48]);
                        pt.copy_from_slice(&bytes[48..145]);
                        p384::encode_pkcs8(&d, &pt)
                    }
                    CryptoKeyAlgorithm::Ecdsa { .. } | CryptoKeyAlgorithm::Ecdh { .. }
                        if bytes.len() == 97 =>
                    {
                        let mut d = [0u8; 32];
                        let mut pt = [0u8; 65];
                        d.copy_from_slice(&bytes[..32]);
                        pt.copy_from_slice(&bytes[32..97]);
                        p256::encode_pkcs8(&d, &pt)
                    }
                    CryptoKeyAlgorithm::Ed25519 if bytes.len() == 64 => {
                        let mut sk = [0u8; 32];
                        sk.copy_from_slice(&bytes[..32]);
                        curve25519::encode_pkcs8(curve25519::OkpKind::Ed25519, &sk)
                    }
                    CryptoKeyAlgorithm::X25519 if bytes.len() == 64 => {
                        let mut sk = [0u8; 32];
                        sk.copy_from_slice(&bytes[..32]);
                        curve25519::encode_pkcs8(curve25519::OkpKind::X25519, &sk)
                    }
                    CryptoKeyAlgorithm::RsaPss { .. } | CryptoKeyAlgorithm::RsaOaep { .. } => {
                        let mat = match rsa::RsaKeyMaterial::decode_internal(&bytes) {
                            Ok(m) => m,
                            Err(m) => return self.subtle_reject("OperationError", m),
                        };
                        match rsa::encode_pkcs8(&mat) {
                            Ok(d) => d,
                            Err(m) => return self.subtle_reject("OperationError", m),
                        }
                    }
                    _ => {
                        return self.subtle_reject(
                            "InvalidAccessError",
                            "pkcs8 export requires an asymmetric private key".to_string(),
                        );
                    }
                };
                Value::Bytes(Rc::new(RefCell::new(der.into())))
            }
            "jwk" => match self.subtle_export_jwk(key_type, &algorithm, usages, &bytes) {
                Ok(v) => v,
                Err((n, m)) => return self.subtle_reject(n, m),
            },
            _ => unreachable!(),
        };
        Ok(Value::Promise(self.fulfilled_promise(exported)))
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn subtle_export_jwk(
        &self,
        key_type: CryptoKeyType,
        algorithm: &CryptoKeyAlgorithm,
        usages: Vec<String>,
        bytes: &[u8],
    ) -> Result<Value, SubtleErr> {
        let key_ops = Self::new_array(
            usages
                .into_iter()
                .map(|u| Value::String(u.into()))
                .collect(),
        );
        match algorithm {
            CryptoKeyAlgorithm::Hmac { hash } => {
                let alg = subtle_jwk_hmac_alg(hash);
                let k = subtle_base64url_encode(bytes);
                Ok(self.object_from_entries(vec![
                    ("kty".to_string(), Value::String("oct".into())),
                    ("k".to_string(), Value::String(k.into())),
                    ("alg".to_string(), Value::String(alg.into())),
                    ("ext".to_string(), Value::Bool(true)),
                    ("key_ops".to_string(), key_ops),
                ]))
            }
            CryptoKeyAlgorithm::AesGcm { length_bits }
            | CryptoKeyAlgorithm::AesCbc { length_bits }
            | CryptoKeyAlgorithm::AesCtr { length_bits } => {
                let alg = aes_jwk_alg(algorithm.name(), *length_bits);
                let k = subtle_base64url_encode(bytes);
                Ok(self.object_from_entries(vec![
                    ("kty".to_string(), Value::String("oct".into())),
                    ("k".to_string(), Value::String(k.into())),
                    ("alg".to_string(), Value::String(alg.into())),
                    ("ext".to_string(), Value::Bool(true)),
                    ("key_ops".to_string(), key_ops),
                ]))
            }
            CryptoKeyAlgorithm::Ecdsa { named_curve }
            | CryptoKeyAlgorithm::Ecdh { named_curve } => {
                let coord_len = if *named_curve == "P-384" { 48 } else { 32 };
                let pub_len = 1 + 2 * coord_len;
                let pub_slice = if key_type == CryptoKeyType::Private {
                    &bytes[coord_len..coord_len + pub_len]
                } else {
                    &bytes[..pub_len]
                };
                let x = subtle_base64url_encode(&pub_slice[1..1 + coord_len]);
                let y = subtle_base64url_encode(&pub_slice[1 + coord_len..pub_len]);
                let mut entries = vec![
                    ("kty".to_string(), Value::String("EC".into())),
                    ("crv".to_string(), Value::String((*named_curve).into())),
                    ("x".to_string(), Value::String(x.into())),
                    ("y".to_string(), Value::String(y.into())),
                    ("ext".to_string(), Value::Bool(true)),
                    ("key_ops".to_string(), key_ops),
                ];
                if key_type == CryptoKeyType::Private {
                    let d = subtle_base64url_encode(&bytes[..coord_len]);
                    entries.push(("d".to_string(), Value::String(d.into())));
                }
                Ok(self.object_from_entries(entries))
            }
            CryptoKeyAlgorithm::Ed25519 | CryptoKeyAlgorithm::X25519 => {
                let crv = algorithm.name();
                let pub_slice = if key_type == CryptoKeyType::Private {
                    &bytes[32..64]
                } else {
                    &bytes[..32]
                };
                let x = subtle_base64url_encode(pub_slice);
                let mut entries = vec![
                    ("kty".to_string(), Value::String("OKP".into())),
                    ("crv".to_string(), Value::String(crv.into())),
                    ("x".to_string(), Value::String(x.into())),
                    ("ext".to_string(), Value::Bool(true)),
                    ("key_ops".to_string(), key_ops),
                ];
                if key_type == CryptoKeyType::Private {
                    let d = subtle_base64url_encode(&bytes[..32]);
                    entries.push(("d".to_string(), Value::String(d.into())));
                }
                Ok(self.object_from_entries(entries))
            }
            CryptoKeyAlgorithm::RsaPss { hash, .. } | CryptoKeyAlgorithm::RsaOaep { hash, .. } => {
                let mat = rsa::RsaKeyMaterial::decode_internal(bytes)
                    .map_err(|m| ("OperationError", m))?;
                let alg = rsa_jwk_alg(algorithm.name(), hash)?;
                let mut entries = vec![
                    ("kty".to_string(), Value::String("RSA".into())),
                    ("alg".to_string(), Value::String(alg.into())),
                    (
                        "n".to_string(),
                        Value::String(subtle_base64url_encode(&mat.n).into()),
                    ),
                    (
                        "e".to_string(),
                        Value::String(subtle_base64url_encode(&mat.e).into()),
                    ),
                    ("ext".to_string(), Value::Bool(true)),
                    ("key_ops".to_string(), key_ops),
                ];
                if key_type == CryptoKeyType::Private {
                    for (name, field) in [
                        ("d", &mat.d),
                        ("p", &mat.p),
                        ("q", &mat.q),
                        ("dp", &mat.dp),
                        ("dq", &mat.dq),
                        ("qi", &mat.qi),
                    ] {
                        if let Some(val) = field {
                            entries.push((
                                name.to_string(),
                                Value::String(subtle_base64url_encode(val).into()),
                            ));
                        }
                    }
                }
                Ok(self.object_from_entries(entries))
            }
            CryptoKeyAlgorithm::Hkdf | CryptoKeyAlgorithm::Pbkdf2 => Err((
                "NotSupportedError",
                format!("{} keys cannot be exported", algorithm.name()),
            )),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn subtle_call_generate_key(&mut self, arguments: &[Value]) -> Result<Value, ScriptError> {
        let alg_name = match subtle_algorithm_name(arguments.first()) {
            Ok(name) => name,
            Err(err) => return self.subtle_reject("TypeError", err.message),
        };
        let extractable = arguments.get(1).is_some_and(Value::truthy);
        match alg_name.as_str() {
            "HMAC" => {
                let hash = match subtle_hmac_hash(arguments.first()) {
                    Ok(h) => h,
                    Err((n, m)) => return self.subtle_reject(n, m),
                };
                let usages =
                    match self.subtle_key_usages_for(arguments.get(2), &["sign", "verify"], "HMAC")
                    {
                        Ok(u) => u,
                        Err((n, m)) => return self.subtle_reject(n, m),
                    };
                let block_len = subtle_hash_block_size(&hash).unwrap_or(64);
                let mut key_bytes = vec![0u8; block_len];
                if let Err(err) = fill_random(&mut key_bytes) {
                    return self.subtle_reject("OperationError", err.to_string());
                }
                let key = self.make_crypto_key(
                    CryptoKeyType::Secret,
                    extractable,
                    CryptoKeyAlgorithm::Hmac { hash },
                    usages,
                    key_bytes,
                );
                Ok(Value::Promise(self.fulfilled_promise(key)))
            }
            "AES-GCM" | "AES-CBC" | "AES-CTR" => {
                let length_bits = match parse_aes_gcm_length(arguments.first()) {
                    Ok(l) => l,
                    Err((n, m)) => return self.subtle_reject(n, m),
                };
                let usages = match self.subtle_key_usages_for(
                    arguments.get(2),
                    &["encrypt", "decrypt", "wrapKey", "unwrapKey"],
                    &alg_name,
                ) {
                    Ok(u) => u,
                    Err((n, m)) => return self.subtle_reject(n, m),
                };
                let mut key_bytes = vec![0u8; usize::from(length_bits / 8)];
                if let Err(err) = fill_random(&mut key_bytes) {
                    return self.subtle_reject("OperationError", err.to_string());
                }
                let alg = match alg_name.as_str() {
                    "AES-GCM" => CryptoKeyAlgorithm::AesGcm { length_bits },
                    "AES-CBC" => CryptoKeyAlgorithm::AesCbc { length_bits },
                    _ => CryptoKeyAlgorithm::AesCtr { length_bits },
                };
                let key = self.make_crypto_key(
                    CryptoKeyType::Secret,
                    extractable,
                    alg,
                    usages,
                    key_bytes,
                );
                Ok(Value::Promise(self.fulfilled_promise(key)))
            }
            "ECDSA" | "ECDH" => {
                let named_curve = match parse_named_curve(arguments.first()) {
                    Ok(c) => c,
                    Err((n, m)) => return self.subtle_reject(n, m),
                };
                let allowed: &[&str] = if alg_name == "ECDSA" {
                    &["sign", "verify"]
                } else {
                    &["deriveBits", "deriveKey"]
                };
                let usages = match self.subtle_key_usages_for(arguments.get(2), allowed, &alg_name)
                {
                    Ok(u) => u,
                    Err((n, m)) => return self.subtle_reject(n, m),
                };
                let (pub_usages, priv_usages): (Vec<String>, Vec<String>) = if alg_name == "ECDSA" {
                    (
                        usages.iter().filter(|u| *u == "verify").cloned().collect(),
                        usages.iter().filter(|u| *u == "sign").cloned().collect(),
                    )
                } else {
                    (Vec::new(), usages)
                };
                if priv_usages.is_empty() {
                    return self.subtle_reject(
                        "SyntaxError",
                        format!("{alg_name} private key usages cannot be empty"),
                    );
                }
                let (pub_stored, priv_stored) = if named_curve == "P-384" {
                    let (d, pub_pt) = match p384::generate_keypair() {
                        Ok(pair) => pair,
                        Err(m) => return self.subtle_reject("OperationError", m),
                    };
                    let mut priv_buf = Vec::with_capacity(145);
                    priv_buf.extend_from_slice(&d);
                    priv_buf.extend_from_slice(&pub_pt);
                    (pub_pt.to_vec(), priv_buf)
                } else {
                    let (d, pub_pt) = match p256::generate_keypair() {
                        Ok(pair) => pair,
                        Err(m) => return self.subtle_reject("OperationError", m),
                    };
                    let mut priv_buf = Vec::with_capacity(97);
                    priv_buf.extend_from_slice(&d);
                    priv_buf.extend_from_slice(&pub_pt);
                    (pub_pt.to_vec(), priv_buf)
                };
                let alg = if alg_name == "ECDSA" {
                    CryptoKeyAlgorithm::Ecdsa { named_curve }
                } else {
                    CryptoKeyAlgorithm::Ecdh { named_curve }
                };
                let public_key = self.make_crypto_key(
                    CryptoKeyType::Public,
                    true,
                    alg.clone(),
                    pub_usages,
                    pub_stored,
                );
                let private_key = self.make_crypto_key(
                    CryptoKeyType::Private,
                    extractable,
                    alg,
                    priv_usages,
                    priv_stored,
                );
                let pair = self.object_from_entries(vec![
                    ("publicKey".to_string(), public_key),
                    ("privateKey".to_string(), private_key),
                ]);
                Ok(Value::Promise(self.fulfilled_promise(pair)))
            }
            "ED25519" | "X25519" => {
                self.subtle_generate_okp_keypair(&alg_name, arguments, extractable)
            }
            "RSA-PSS" | "RSA-OAEP" => {
                self.subtle_generate_rsa_keypair(&alg_name, arguments, extractable)
            }
            _ => self.subtle_reject(
                "NotSupportedError",
                format!("SubtleCrypto.generateKey does not support algorithm {alg_name}"),
            ),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn subtle_generate_okp_keypair(
        &mut self,
        alg_name: &str,
        arguments: &[Value],
        extractable: bool,
    ) -> Result<Value, ScriptError> {
        let is_ed = alg_name == "ED25519";
        let label = if is_ed { "Ed25519" } else { "X25519" };
        let allowed: &[&str] = if is_ed {
            &["sign", "verify"]
        } else {
            &["deriveBits", "deriveKey"]
        };
        let usages = match self.subtle_key_usages_for(arguments.get(2), allowed, label) {
            Ok(u) => u,
            Err((n, m)) => return self.subtle_reject(n, m),
        };
        let (pub_usages, priv_usages): (Vec<String>, Vec<String>) = if is_ed {
            (
                usages.iter().filter(|u| *u == "verify").cloned().collect(),
                usages.iter().filter(|u| *u == "sign").cloned().collect(),
            )
        } else {
            (Vec::new(), usages)
        };
        if priv_usages.is_empty() {
            return self.subtle_reject(
                "SyntaxError",
                format!("{label} private key usages cannot be empty"),
            );
        }
        let (sk, pk) = match if is_ed {
            curve25519::ed25519_generate_keypair()
        } else {
            curve25519::x25519_generate_keypair()
        } {
            Ok(pair) => pair,
            Err(m) => return self.subtle_reject("OperationError", m),
        };
        let mut priv_stored = Vec::with_capacity(64);
        priv_stored.extend_from_slice(&sk);
        priv_stored.extend_from_slice(&pk);
        let alg = if is_ed {
            CryptoKeyAlgorithm::Ed25519
        } else {
            CryptoKeyAlgorithm::X25519
        };
        let public_key = self.make_crypto_key(
            CryptoKeyType::Public,
            true,
            alg.clone(),
            pub_usages,
            pk.to_vec(),
        );
        let private_key = self.make_crypto_key(
            CryptoKeyType::Private,
            extractable,
            alg,
            priv_usages,
            priv_stored,
        );
        let pair = self.object_from_entries(vec![
            ("publicKey".to_string(), public_key),
            ("privateKey".to_string(), private_key),
        ]);
        Ok(Value::Promise(self.fulfilled_promise(pair)))
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn subtle_generate_rsa_keypair(
        &mut self,
        alg_name: &str,
        arguments: &[Value],
        extractable: bool,
    ) -> Result<Value, ScriptError> {
        let (modulus_length, public_exponent, hash) =
            match parse_rsa_keygen_params(arguments.first()) {
                Ok(p) => p,
                Err((n, m)) => return self.subtle_reject(n, m),
            };
        let allowed: &[&str] = if alg_name == "RSA-PSS" {
            &["sign", "verify"]
        } else {
            &["encrypt", "decrypt", "wrapKey", "unwrapKey"]
        };
        let usages = match self.subtle_key_usages_for(arguments.get(2), allowed, alg_name) {
            Ok(u) => u,
            Err((n, m)) => return self.subtle_reject(n, m),
        };
        let (pub_usages, priv_usages): (Vec<String>, Vec<String>) = if alg_name == "RSA-PSS" {
            (
                usages.iter().filter(|u| *u == "verify").cloned().collect(),
                usages.iter().filter(|u| *u == "sign").cloned().collect(),
            )
        } else {
            (
                usages
                    .iter()
                    .filter(|u| *u == "encrypt" || *u == "wrapKey")
                    .cloned()
                    .collect(),
                usages
                    .iter()
                    .filter(|u| *u == "decrypt" || *u == "unwrapKey")
                    .cloned()
                    .collect(),
            )
        };
        if priv_usages.is_empty() {
            return self.subtle_reject(
                "SyntaxError",
                format!("{alg_name} private key usages cannot be empty"),
            );
        }
        let mat = match rsa::generate_keypair(modulus_length as usize, &public_exponent) {
            Ok(m) => m,
            Err(m) => return self.subtle_reject("OperationError", m),
        };
        let alg = if alg_name == "RSA-PSS" {
            CryptoKeyAlgorithm::RsaPss {
                modulus_length: mat.modulus_bits() as u32,
                public_exponent: mat.e.clone(),
                hash,
            }
        } else {
            CryptoKeyAlgorithm::RsaOaep {
                modulus_length: mat.modulus_bits() as u32,
                public_exponent: mat.e.clone(),
                hash,
            }
        };
        let public_key = self.make_crypto_key(
            CryptoKeyType::Public,
            true,
            alg.clone(),
            pub_usages,
            mat.public_only().encode_internal(),
        );
        let private_key = self.make_crypto_key(
            CryptoKeyType::Private,
            extractable,
            alg,
            priv_usages,
            mat.encode_internal(),
        );
        let pair = self.object_from_entries(vec![
            ("publicKey".to_string(), public_key),
            ("privateKey".to_string(), private_key),
        ]);
        Ok(Value::Promise(self.fulfilled_promise(pair)))
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn subtle_call_sign(&mut self, arguments: &[Value]) -> Result<Value, ScriptError> {
        let alg = match subtle_algorithm_name(arguments.first()) {
            Ok(name) => name,
            Err(error) => return self.subtle_reject("TypeError", error.message),
        };
        if !matches!(alg.as_str(), "HMAC" | "ECDSA" | "ED25519" | "RSA-PSS") {
            return self.subtle_reject(
                "NotSupportedError",
                format!("SubtleCrypto.sign does not support algorithm {alg}"),
            );
        }
        let Some(Value::Object(key_obj)) = arguments.get(1).map(Value::resolve) else {
            return self.subtle_reject(
                "TypeError",
                "SubtleCrypto.sign requires a CryptoKey".to_string(),
            );
        };
        let Some((key_type, key_alg, key_bytes, can_sign)) =
            self.crypto_keys.get(&key_obj.id()).map(|k| {
                (
                    k.key_type,
                    k.algorithm.clone(),
                    k.bytes.clone(),
                    k.usages.iter().any(|u| u == "sign"),
                )
            })
        else {
            return self.subtle_reject(
                "TypeError",
                "SubtleCrypto.sign requires a CryptoKey".to_string(),
            );
        };
        if !can_sign {
            return self.subtle_reject(
                "InvalidAccessError",
                "key does not allow sign usage".to_string(),
            );
        }
        let data = match subtle_buffer_bytes(arguments.get(2)) {
            Ok(bytes) => bytes,
            Err(msg) => return self.subtle_reject("TypeError", msg),
        };
        match alg.as_str() {
            "HMAC" => {
                let CryptoKeyAlgorithm::Hmac { hash } = key_alg else {
                    return self.subtle_reject(
                        "InvalidAccessError",
                        "key algorithm does not match HMAC".to_string(),
                    );
                };
                match subtle_hmac(&hash, &key_bytes, &data) {
                    Ok(mac) => Ok(Value::Promise(
                        self.fulfilled_promise(Value::Bytes(Rc::new(RefCell::new(mac.into())))),
                    )),
                    Err(msg) => self.subtle_reject("NotSupportedError", msg),
                }
            }
            "ECDSA" => {
                let CryptoKeyAlgorithm::Ecdsa { named_curve } = &key_alg else {
                    return self.subtle_reject(
                        "InvalidAccessError",
                        "ECDSA sign requires an ECDSA private key".to_string(),
                    );
                };
                let coord_len = if *named_curve == "P-384" { 48 } else { 32 };
                if key_type != CryptoKeyType::Private || key_bytes.len() < coord_len {
                    return self.subtle_reject(
                        "InvalidAccessError",
                        "ECDSA sign requires an ECDSA private key".to_string(),
                    );
                }
                let hash = match parse_hash_prop(arguments.first()) {
                    Ok(h) => h,
                    Err((n, m)) => return self.subtle_reject(n, m),
                };
                let digest = match subtle_digest(&hash, &data) {
                    Ok(d) => d,
                    Err(m) => return self.subtle_reject("NotSupportedError", m),
                };
                let sig_res = if *named_curve == "P-384" {
                    let mut d = [0u8; 48];
                    d.copy_from_slice(&key_bytes[..48]);
                    p384::ecdsa_sign(&d, &hash, &digest)
                } else {
                    let mut d = [0u8; 32];
                    d.copy_from_slice(&key_bytes[..32]);
                    p256::ecdsa_sign(&d, &hash, &digest).map(|s| s.to_vec())
                };
                match sig_res {
                    Ok(sig) => Ok(Value::Promise(self.fulfilled_promise(Value::Bytes(
                        Rc::new(RefCell::new(sig.to_vec().into())),
                    )))),
                    Err(m) => self.subtle_reject("OperationError", m),
                }
            }
            "ED25519" => {
                if key_type != CryptoKeyType::Private
                    || !matches!(key_alg, CryptoKeyAlgorithm::Ed25519)
                    || key_bytes.len() != 64
                {
                    return self.subtle_reject(
                        "InvalidAccessError",
                        "Ed25519 sign requires an Ed25519 private key".to_string(),
                    );
                }
                let mut seed = [0u8; 32];
                seed.copy_from_slice(&key_bytes[..32]);
                let sig = curve25519::ed25519_sign(&seed, &data);
                Ok(Value::Promise(self.fulfilled_promise(Value::Bytes(
                    Rc::new(RefCell::new(sig.to_vec().into())),
                ))))
            }
            "RSA-PSS" => {
                let CryptoKeyAlgorithm::RsaPss { hash, .. } = key_alg else {
                    return self.subtle_reject(
                        "InvalidAccessError",
                        "RSA-PSS sign requires an RSA-PSS private key".to_string(),
                    );
                };
                if key_type != CryptoKeyType::Private {
                    return self.subtle_reject(
                        "InvalidAccessError",
                        "RSA-PSS sign requires an RSA-PSS private key".to_string(),
                    );
                }
                let salt_len = match parse_rsa_pss_salt_length(arguments.first()) {
                    Ok(s) => s,
                    Err((n, m)) => return self.subtle_reject(n, m),
                };
                let mat = match rsa::RsaKeyMaterial::decode_internal(&key_bytes) {
                    Ok(m) => m,
                    Err(m) => return self.subtle_reject("OperationError", m),
                };
                match rsa::pss_sign_with_salt(&mat, &hash, salt_len, &data, None) {
                    Ok(sig) => Ok(Value::Promise(
                        self.fulfilled_promise(Value::Bytes(Rc::new(RefCell::new(sig.into())))),
                    )),
                    Err(m) => self.subtle_reject("OperationError", m),
                }
            }
            _ => unreachable!(),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn subtle_call_verify(&mut self, arguments: &[Value]) -> Result<Value, ScriptError> {
        let alg = match subtle_algorithm_name(arguments.first()) {
            Ok(name) => name,
            Err(error) => return self.subtle_reject("TypeError", error.message),
        };
        if !matches!(alg.as_str(), "HMAC" | "ECDSA" | "ED25519" | "RSA-PSS") {
            return self.subtle_reject(
                "NotSupportedError",
                format!("SubtleCrypto.verify does not support algorithm {alg}"),
            );
        }
        let Some(Value::Object(key_obj)) = arguments.get(1).map(Value::resolve) else {
            return self.subtle_reject(
                "TypeError",
                "SubtleCrypto.verify requires a CryptoKey".to_string(),
            );
        };
        let Some((key_type, key_alg, key_bytes, can_verify)) =
            self.crypto_keys.get(&key_obj.id()).map(|k| {
                (
                    k.key_type,
                    k.algorithm.clone(),
                    k.bytes.clone(),
                    k.usages.iter().any(|u| u == "verify"),
                )
            })
        else {
            return self.subtle_reject(
                "TypeError",
                "SubtleCrypto.verify requires a CryptoKey".to_string(),
            );
        };
        if !can_verify {
            return self.subtle_reject(
                "InvalidAccessError",
                "key does not allow verify usage".to_string(),
            );
        }
        let signature = match subtle_buffer_bytes(arguments.get(2)) {
            Ok(bytes) => bytes,
            Err(msg) => return self.subtle_reject("TypeError", msg),
        };
        let data = match subtle_buffer_bytes(arguments.get(3)) {
            Ok(bytes) => bytes,
            Err(msg) => return self.subtle_reject("TypeError", msg),
        };
        match alg.as_str() {
            "HMAC" => {
                let CryptoKeyAlgorithm::Hmac { hash } = key_alg else {
                    return self.subtle_reject(
                        "InvalidAccessError",
                        "key algorithm does not match HMAC".to_string(),
                    );
                };
                match subtle_hmac(&hash, &key_bytes, &data) {
                    Ok(expected) => Ok(Value::Promise(
                        self.fulfilled_promise(Value::Bool(ct_eq(&signature, &expected))),
                    )),
                    Err(msg) => self.subtle_reject("NotSupportedError", msg),
                }
            }
            "ECDSA" => {
                let CryptoKeyAlgorithm::Ecdsa { named_curve } = &key_alg else {
                    return self.subtle_reject(
                        "InvalidAccessError",
                        "ECDSA verify requires an ECDSA public key".to_string(),
                    );
                };
                let expected_pub = if *named_curve == "P-384" { 97 } else { 65 };
                if key_type != CryptoKeyType::Public || key_bytes.len() != expected_pub {
                    return self.subtle_reject(
                        "InvalidAccessError",
                        "ECDSA verify requires an ECDSA public key".to_string(),
                    );
                }
                let hash = match parse_hash_prop(arguments.first()) {
                    Ok(h) => h,
                    Err((n, m)) => return self.subtle_reject(n, m),
                };
                let digest = match subtle_digest(&hash, &data) {
                    Ok(d) => d,
                    Err(m) => return self.subtle_reject("NotSupportedError", m),
                };
                let ok = if *named_curve == "P-384" {
                    let mut pt = [0u8; 97];
                    pt.copy_from_slice(&key_bytes);
                    p384::ecdsa_verify(&pt, &digest, &signature)
                } else {
                    let mut pt = [0u8; 65];
                    pt.copy_from_slice(&key_bytes);
                    p256::ecdsa_verify(&pt, &digest, &signature)
                };
                Ok(Value::Promise(self.fulfilled_promise(Value::Bool(ok))))
            }
            "ED25519" => {
                if key_type != CryptoKeyType::Public
                    || !matches!(key_alg, CryptoKeyAlgorithm::Ed25519)
                    || key_bytes.len() != 32
                {
                    return self.subtle_reject(
                        "InvalidAccessError",
                        "Ed25519 verify requires an Ed25519 public key".to_string(),
                    );
                }
                let mut pk = [0u8; 32];
                pk.copy_from_slice(&key_bytes);
                let ok = curve25519::ed25519_verify(&pk, &data, &signature);
                Ok(Value::Promise(self.fulfilled_promise(Value::Bool(ok))))
            }
            "RSA-PSS" => {
                let CryptoKeyAlgorithm::RsaPss { hash, .. } = key_alg else {
                    return self.subtle_reject(
                        "InvalidAccessError",
                        "RSA-PSS verify requires an RSA-PSS public key".to_string(),
                    );
                };
                if key_type != CryptoKeyType::Public {
                    return self.subtle_reject(
                        "InvalidAccessError",
                        "RSA-PSS verify requires an RSA-PSS public key".to_string(),
                    );
                }
                let salt_len = match parse_rsa_pss_salt_length(arguments.first()) {
                    Ok(s) => s,
                    Err((n, m)) => return self.subtle_reject(n, m),
                };
                let mat = match rsa::RsaKeyMaterial::decode_internal(&key_bytes) {
                    Ok(m) => m,
                    Err(m) => return self.subtle_reject("OperationError", m),
                };
                let ok = rsa::pss_verify(&mat, &hash, salt_len, &data, &signature);
                Ok(Value::Promise(self.fulfilled_promise(Value::Bool(ok))))
            }
            _ => unreachable!(),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn subtle_call_encrypt_decrypt(
        &mut self,
        arguments: &[Value],
        encrypt: bool,
    ) -> Result<Value, ScriptError> {
        let op = if encrypt { "encrypt" } else { "decrypt" };
        let alg = match subtle_algorithm_name(arguments.first()) {
            Ok(name) => name,
            Err(error) => return self.subtle_reject("TypeError", error.message),
        };
        if !matches!(alg.as_str(), "AES-GCM" | "AES-CBC" | "AES-CTR" | "RSA-OAEP") {
            return self.subtle_reject(
                "NotSupportedError",
                format!("SubtleCrypto.{op} does not support algorithm {alg}"),
            );
        }
        let Some(Value::Object(key_obj)) = arguments.get(1).map(Value::resolve) else {
            return self.subtle_reject(
                "TypeError",
                format!("SubtleCrypto.{op} requires a CryptoKey"),
            );
        };
        let Some((key_type, key_alg, key_bytes, allowed)) =
            self.crypto_keys.get(&key_obj.id()).map(|k| {
                (
                    k.key_type,
                    k.algorithm.clone(),
                    k.bytes.clone(),
                    k.usages.iter().any(|u| u == op),
                )
            })
        else {
            return self.subtle_reject(
                "TypeError",
                format!("SubtleCrypto.{op} requires a CryptoKey"),
            );
        };
        if key_alg.name() != alg {
            return self.subtle_reject(
                "InvalidAccessError",
                format!("key algorithm does not match {alg}"),
            );
        }
        if !allowed {
            return self.subtle_reject(
                "InvalidAccessError",
                format!("key does not allow {op} usage"),
            );
        }
        let data = match subtle_buffer_bytes(arguments.get(2)) {
            Ok(b) => b,
            Err(m) => return self.subtle_reject("TypeError", m),
        };
        let res = match alg.as_str() {
            "AES-GCM" => {
                let (iv, aad, tag_bits) = match parse_aes_gcm_params(arguments.first()) {
                    Ok(p) => p,
                    Err((n, m)) => return self.subtle_reject(n, m),
                };
                if encrypt {
                    aes_gcm_encrypt(&key_bytes, &iv, &aad, &data, tag_bits)
                } else {
                    aes_gcm_decrypt(&key_bytes, &iv, &aad, &data, tag_bits)
                }
            }
            "AES-CBC" => {
                let iv = match parse_aes_cbc_params(arguments.first()) {
                    Ok(iv) => iv,
                    Err((n, m)) => return self.subtle_reject(n, m),
                };
                if encrypt {
                    aes_cbc_encrypt(&key_bytes, &iv, &data)
                } else {
                    aes_cbc_decrypt(&key_bytes, &iv, &data)
                }
            }
            "AES-CTR" => {
                let (counter, len_bits) = match parse_aes_ctr_params(arguments.first()) {
                    Ok(p) => p,
                    Err((n, m)) => return self.subtle_reject(n, m),
                };
                aes_ctr_crypt(&key_bytes, &counter, len_bits, &data)
            }
            "RSA-OAEP" => {
                let CryptoKeyAlgorithm::RsaOaep { hash, .. } = key_alg else {
                    return self.subtle_reject(
                        "InvalidAccessError",
                        "key algorithm does not match RSA-OAEP".to_string(),
                    );
                };
                let expected_type = if encrypt {
                    CryptoKeyType::Public
                } else {
                    CryptoKeyType::Private
                };
                if key_type != expected_type {
                    return self.subtle_reject(
                        "InvalidAccessError",
                        format!("RSA-OAEP {op} requires a {} key", expected_type.as_str()),
                    );
                }
                let label = match parse_rsa_oaep_label(arguments.first()) {
                    Ok(l) => l,
                    Err((n, m)) => return self.subtle_reject(n, m),
                };
                let mat = match rsa::RsaKeyMaterial::decode_internal(&key_bytes) {
                    Ok(m) => m,
                    Err(m) => return self.subtle_reject("OperationError", m),
                };
                if encrypt {
                    rsa::oaep_encrypt_with_seed(&mat, &hash, &label, &data, None)
                        .map_err(|m| ("OperationError", m))
                } else {
                    rsa::oaep_decrypt(&mat, &hash, &label, &data).map_err(|m| ("OperationError", m))
                }
            }
            _ => unreachable!(),
        };
        match res {
            Ok(out) => Ok(Value::Promise(
                self.fulfilled_promise(Value::Bytes(Rc::new(RefCell::new(out.into())))),
            )),
            Err((n, m)) => self.subtle_reject(n, m),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn subtle_run_kdf(
        &self,
        alg_val: Option<&Value>,
        key_val: Option<&Value>,
        required_usage: &str,
        out_bits: Option<usize>,
    ) -> Result<Vec<u8>, (&'static str, String)> {
        let alg = subtle_algorithm_name(alg_val).map_err(|e| ("TypeError", e.message))?;
        let Some(Value::Object(key_obj)) = key_val.map(Value::resolve) else {
            return Err(("TypeError", "baseKey must be a CryptoKey".to_string()));
        };
        let Some(key) = self.crypto_keys.get(&key_obj.id()) else {
            return Err(("TypeError", "baseKey must be a CryptoKey".to_string()));
        };
        if !key.usages.iter().any(|u| u == required_usage) {
            return Err((
                "InvalidAccessError",
                format!("key does not allow {required_usage} usage"),
            ));
        }
        if alg == "ECDH" || alg == "X25519" {
            let is_x25519 = alg == "X25519";
            let (expected_pub_len, max_bits, ec_curve) = if is_x25519 {
                let valid_priv = key.key_type == CryptoKeyType::Private
                    && matches!(key.algorithm, CryptoKeyAlgorithm::X25519)
                    && key.bytes.len() == 64;
                if !valid_priv {
                    return Err((
                        "InvalidAccessError",
                        format!("{alg} derivation requires a matching private baseKey"),
                    ));
                }
                (32usize, 256usize, "")
            } else {
                let CryptoKeyAlgorithm::Ecdh { named_curve } = key.algorithm else {
                    return Err((
                        "InvalidAccessError",
                        format!("{alg} derivation requires a matching private baseKey"),
                    ));
                };
                let coord_len = if named_curve == "P-384" { 48 } else { 32 };
                if key.key_type != CryptoKeyType::Private || key.bytes.len() < coord_len {
                    return Err((
                        "InvalidAccessError",
                        format!("{alg} derivation requires a matching private baseKey"),
                    ));
                }
                (1 + 2 * coord_len, coord_len * 8, named_curve)
            };
            let Some(Value::Object(params_obj)) = alg_val.map(Value::resolve) else {
                return Err(("TypeError", format!("{alg} params must be an object")));
            };
            let peer_val = params_obj.borrow().get("public").cloned();
            let Some(Value::Object(peer_obj)) = peer_val.as_ref().map(Value::resolve) else {
                return Err((
                    "TypeError",
                    format!("{alg} params.public must be a CryptoKey"),
                ));
            };
            let Some(peer_key) = self.crypto_keys.get(&peer_obj.id()) else {
                return Err((
                    "TypeError",
                    format!("{alg} params.public must be a CryptoKey"),
                ));
            };
            if peer_key.key_type != CryptoKeyType::Public
                || peer_key.algorithm != key.algorithm
                || peer_key.bytes.len() != expected_pub_len
            {
                return Err((
                    "InvalidAccessError",
                    format!("{alg} public key must be a matching {alg} public key"),
                ));
            }
            let bits = out_bits.unwrap_or(max_bits);
            if bits > max_bits {
                return Err((
                    "OperationError",
                    format!("{alg} derived bit length exceeds {max_bits} bits"),
                ));
            }
            let secret: Vec<u8> = if is_x25519 {
                let mut sk = [0u8; 32];
                let mut pk = [0u8; 32];
                sk.copy_from_slice(&key.bytes[..32]);
                pk.copy_from_slice(&peer_key.bytes);
                curve25519::x25519_shared_secret(&sk, &pk)
                    .map_err(|m| ("OperationError", m))?
                    .to_vec()
            } else if ec_curve == "P-384" {
                let mut d = [0u8; 48];
                let mut pt = [0u8; 97];
                d.copy_from_slice(&key.bytes[..48]);
                pt.copy_from_slice(&peer_key.bytes);
                p384::ecdh_shared_secret(&d, &pt)
                    .map_err(|m| ("OperationError", m))?
                    .to_vec()
            } else {
                let mut d = [0u8; 32];
                let mut pt = [0u8; 65];
                d.copy_from_slice(&key.bytes[..32]);
                pt.copy_from_slice(&peer_key.bytes);
                p256::ecdh_shared_secret(&d, &pt)
                    .map_err(|m| ("OperationError", m))?
                    .to_vec()
            };
            if bits == 0 {
                return Ok(Vec::new());
            }
            let byte_len = bits.div_ceil(8);
            let mut out = secret[..byte_len].to_vec();
            let rem = bits % 8;
            if rem != 0
                && let Some(last) = out.last_mut()
            {
                *last &= !((1u8 << (8 - rem)) - 1);
            }
            return Ok(out);
        }
        let Some(bits) = out_bits else {
            return Err((
                "OperationError",
                "deriveBits requires an explicit bit length".to_string(),
            ));
        };
        if !bits.is_multiple_of(8) {
            return Err((
                "OperationError",
                "derived bit length must be a multiple of 8".to_string(),
            ));
        }
        let out_bytes = bits / 8;
        match alg.as_str() {
            "HKDF" => {
                if key.algorithm != CryptoKeyAlgorithm::Hkdf {
                    return Err((
                        "InvalidAccessError",
                        "key algorithm does not match HKDF".to_string(),
                    ));
                }
                let hash = parse_hash_prop(alg_val)?;
                let Some(Value::Object(obj)) = alg_val.map(Value::resolve) else {
                    return Err(("TypeError", "HKDF params must be an object".to_string()));
                };
                let (salt_v, info_v) = {
                    let b = obj.borrow();
                    (b.get("salt").cloned(), b.get("info").cloned())
                };
                let salt = subtle_buffer_bytes(salt_v.as_ref()).map_err(|m| ("TypeError", m))?;
                let info = subtle_buffer_bytes(info_v.as_ref()).map_err(|m| ("TypeError", m))?;
                hkdf_derive(&hash, &key.bytes, &salt, &info, out_bytes)
            }
            "PBKDF2" => {
                if key.algorithm != CryptoKeyAlgorithm::Pbkdf2 {
                    return Err((
                        "InvalidAccessError",
                        "key algorithm does not match PBKDF2".to_string(),
                    ));
                }
                let hash = parse_hash_prop(alg_val)?;
                let Some(Value::Object(obj)) = alg_val.map(Value::resolve) else {
                    return Err(("TypeError", "PBKDF2 params must be an object".to_string()));
                };
                let (salt_v, iter_v) = {
                    let b = obj.borrow();
                    (b.get("salt").cloned(), b.get("iterations").cloned())
                };
                let salt = subtle_buffer_bytes(salt_v.as_ref()).map_err(|m| ("TypeError", m))?;
                let iter_f = iter_v.and_then(|v| v.number().ok()).ok_or_else(|| {
                    (
                        "TypeError",
                        "PBKDF2 iterations must be a number".to_string(),
                    )
                })?;
                if !iter_f.is_finite() || iter_f < 1.0 || iter_f > f64::from(u32::MAX) {
                    return Err((
                        "OperationError",
                        "PBKDF2 iterations must be a positive integer".to_string(),
                    ));
                }
                pbkdf2_derive(&hash, &key.bytes, &salt, iter_f.trunc() as u32, out_bytes)
            }
            _ => Err((
                "NotSupportedError",
                format!("SubtleCrypto does not support derivation algorithm {alg}"),
            )),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn subtle_call_derive_bits(&mut self, arguments: &[Value]) -> Result<Value, ScriptError> {
        let len_val = arguments.get(2).cloned().unwrap_or(Value::Undefined);
        let bits = match len_val {
            Value::Null | Value::Undefined => None,
            v => match self.coerce_number(v) {
                Ok(n) if n.is_finite() && n >= 0.0 && n <= (MAX_DERIVE_BYTES * 8) as f64 => {
                    Some(n.trunc() as usize)
                }
                _ => {
                    return self.subtle_reject(
                        "OperationError",
                        "deriveBits length is out of range".to_string(),
                    );
                }
            },
        };
        match self.subtle_run_kdf(arguments.first(), arguments.get(1), "deriveBits", bits) {
            Ok(bytes) => Ok(Value::Promise(
                self.fulfilled_promise(Value::Bytes(Rc::new(RefCell::new(bytes.into())))),
            )),
            Err((n, m)) => self.subtle_reject(n, m),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn subtle_call_derive_key(&mut self, arguments: &[Value]) -> Result<Value, ScriptError> {
        let derived_alg = match subtle_algorithm_name(arguments.get(2)) {
            Ok(name) => name,
            Err(err) => return self.subtle_reject("TypeError", err.message),
        };
        let extractable = arguments.get(3).is_some_and(Value::truthy);
        let (target_alg, bits, usages) = match derived_alg.as_str() {
            "AES-GCM" | "AES-CBC" | "AES-CTR" => {
                let len = match parse_aes_gcm_length(arguments.get(2)) {
                    Ok(l) => l,
                    Err((n, m)) => return self.subtle_reject(n, m),
                };
                let usages = match self.subtle_key_usages_for(
                    arguments.get(4),
                    &["encrypt", "decrypt", "wrapKey", "unwrapKey"],
                    &derived_alg,
                ) {
                    Ok(u) => u,
                    Err((n, m)) => return self.subtle_reject(n, m),
                };
                let alg = match derived_alg.as_str() {
                    "AES-GCM" => CryptoKeyAlgorithm::AesGcm { length_bits: len },
                    "AES-CBC" => CryptoKeyAlgorithm::AesCbc { length_bits: len },
                    _ => CryptoKeyAlgorithm::AesCtr { length_bits: len },
                };
                (alg, Some(usize::from(len)), usages)
            }
            "HMAC" => {
                let hash = match subtle_hmac_hash(arguments.get(2)) {
                    Ok(h) => h,
                    Err((n, m)) => return self.subtle_reject(n, m),
                };
                let default_bits = subtle_hash_block_size(&hash).unwrap_or(64) * 8;
                let explicit_bits = match arguments.get(2).map(Value::resolve) {
                    Some(Value::Object(obj)) => obj
                        .borrow()
                        .get("length")
                        .and_then(|v| v.number().ok())
                        .filter(|n| n.is_finite() && *n > 0.0)
                        .map(|n| n.trunc() as usize),
                    _ => None,
                };
                let bits = explicit_bits.unwrap_or(default_bits);
                let usages =
                    match self.subtle_key_usages_for(arguments.get(4), &["sign", "verify"], "HMAC")
                    {
                        Ok(u) => u,
                        Err((n, m)) => return self.subtle_reject(n, m),
                    };
                (CryptoKeyAlgorithm::Hmac { hash }, Some(bits), usages)
            }
            "HKDF" | "PBKDF2" => {
                if extractable {
                    return self.subtle_reject(
                        "SyntaxError",
                        format!("{derived_alg} keys must not be extractable"),
                    );
                }
                let usages = match self.subtle_key_usages_for(
                    arguments.get(4),
                    &["deriveBits", "deriveKey"],
                    &derived_alg,
                ) {
                    Ok(u) => u,
                    Err((n, m)) => return self.subtle_reject(n, m),
                };
                let alg = if derived_alg == "HKDF" {
                    CryptoKeyAlgorithm::Hkdf
                } else {
                    CryptoKeyAlgorithm::Pbkdf2
                };
                (alg, None, usages)
            }
            _ => {
                return self.subtle_reject(
                    "NotSupportedError",
                    format!("deriveKey does not support derived algorithm {derived_alg}"),
                );
            }
        };
        let derived =
            match self.subtle_run_kdf(arguments.first(), arguments.get(1), "deriveKey", bits) {
                Ok(b) => b,
                Err((n, m)) => return self.subtle_reject(n, m),
            };
        let key = self.make_crypto_key(
            CryptoKeyType::Secret,
            extractable,
            target_alg,
            usages,
            derived,
        );
        Ok(Value::Promise(self.fulfilled_promise(key)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn aes_cbc_and_ctr_match_nist_sp_800_38a_vectors() {
        // nist sp 800-38a f.2.1 cbc-aes128
        let k128 = hex("2b7e151628aed2a6abf7158809cf4f3c");
        let iv = hex("000102030405060708090a0b0c0d0e0f");
        let pt = hex("6bc1bee22e409f96e93d7e117393172a\
             ae2d8a571e03ac9c9eb76fac45af8e51\
             30c81c46a35ce411e5fbc1191a0a52ef\
             f69f2445df4f9b17ad2b417be66c3710");
        let expected_cbc = hex("7649abac8119b246cee98e9b12e9197d\
             5086cb9b507219ee95db113a917678b2\
             73bed6b8e3c1743b7116e69e22229516\
             3ff1caa1681fac09120eca307586e1a7");
        let ct = aes_cbc_encrypt(&k128, &iv, &pt).unwrap();
        assert_eq!(&ct[..64], &expected_cbc[..]);
        assert_eq!(ct.len(), 80);
        assert_eq!(aes_cbc_decrypt(&k128, &iv, &ct).unwrap(), pt);

        // corrupted pkcs7 padding must fail with operation error
        let mut bad_ct = ct.clone();
        bad_ct[79] ^= 1;
        assert_eq!(
            aes_cbc_decrypt(&k128, &iv, &bad_ct).unwrap_err().0,
            "OperationError"
        );

        // nist sp 800-38a f.5.5 ctr-aes256
        let k256 = hex("603deb1015ca71be2b73aef0857d77811f352c073b6108d72d9810a30914dff4");
        let ctr = hex("f0f1f2f3f4f5f6f7f8f9fafbfcfdfeff");
        let expected_ctr = hex("601ec313775789a5b7a7f504bbf3d228\
             f443e3ca4d62b59aca84e990cacaf5c5\
             2b0930daa23de94ce87017ba2d84988d\
             dfc9c58db67aada613c2dd08457941a6");
        let ct_ctr = aes_ctr_crypt(&k256, &ctr, 64, &pt).unwrap();
        assert_eq!(ct_ctr, expected_ctr);
        assert_eq!(aes_ctr_crypt(&k256, &ctr, 64, &ct_ctr).unwrap(), pt);
    }
}
