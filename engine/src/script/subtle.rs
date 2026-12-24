// the symmetric primitives of web crypto: aes, hmac, hkdf and pbkdf2

use super::*;

const MAX_DERIVE_BYTES: usize = 16 * 1024 * 1024;
const MAX_AES_GCM_PLAINTEXT: usize = 64 * 1024 * 1024;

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

pub(super) fn ct_eq(a: &[u8], b: &[u8]) -> bool {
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

const KEY_WRAP_CHECK: [u8; 8] = [0xa6; 8];

// rfc 3394; the input is whole 8 byte blocks, which the callers check
pub(super) fn aes_kw_wrap(key: &[u8], plaintext: &[u8]) -> Option<Vec<u8>> {
    let aes = AesKey::new(key)?;
    let mut output = [&KEY_WRAP_CHECK, plaintext].concat();
    let mut block = [0; 16];
    block[..8].copy_from_slice(&KEY_WRAP_CHECK);
    let mut step = 0u64;
    for _ in 0..6 {
        for part in output[8..].as_chunks_mut::<8>().0 {
            step += 1;
            block[8..].copy_from_slice(part);
            block = aes.encrypt_block(block);
            part.copy_from_slice(&block[8..]);
            for (byte, count) in block.iter_mut().zip(step.to_be_bytes()) {
                *byte ^= count;
            }
        }
    }
    output[..8].copy_from_slice(&block[..8]);
    Some(output)
}

pub(super) fn aes_kw_unwrap(key: &[u8], wrapped: &[u8]) -> Option<Vec<u8>> {
    let aes = AesKey::new(key)?;
    let (check, parts) = wrapped.split_first_chunk::<8>()?;
    let mut output = parts.to_vec();
    let mut block = [0; 16];
    block[..8].copy_from_slice(check);
    let mut step = (output.len() / 8 * 6) as u64;
    for _ in 0..6 {
        for part in output.as_chunks_mut::<8>().0.iter_mut().rev() {
            for (byte, count) in block.iter_mut().zip(step.to_be_bytes()) {
                *byte ^= count;
            }
            step -= 1;
            block[8..].copy_from_slice(part);
            block = aes.decrypt_block(block);
            part.copy_from_slice(&block[8..]);
        }
    }
    ct_eq(&block[..8], &KEY_WRAP_CHECK).then_some(output)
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

    #[test]
    fn aes_key_wrap_matches_rfc_3394_vectors() {
        let key = hex("000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f");
        let data = hex("00112233445566778899aabbccddeeff000102030405060708090a0b0c0d0e0f");
        let wrapped = [
            (16, 16, "1fa68b0a8112b447aef34bd8fb5a7b829d3e862371d2cfe5"),
            (
                32,
                32,
                "28c9f404c4b810f4cbccb35cfb87f8263f5786e2d80ed326cbc7f0e71a99f43bfb988b9b7a02dd21",
            ),
        ];
        for (key_length, length, expected) in wrapped {
            let (key, data) = (&key[..key_length], &data[..length]);
            let mut output = aes_kw_wrap(key, data).unwrap();
            assert_eq!(output, hex(expected));
            assert_eq!(aes_kw_unwrap(key, &output).unwrap(), data);
            output[9] ^= 1;
            assert_eq!(aes_kw_unwrap(key, &output), None);
        }
    }
}
