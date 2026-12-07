// pure-rust webcrypto subtlecrypto: digest, hmac, aes-gcm (nist sp 800-38d), hkdf (rfc 5869), pbkdf2 (rfc 2898)

use super::*;

const MAX_DERIVE_BYTES: usize = 16 * 1024 * 1024;
const MAX_AES_GCM_PLAINTEXT: usize = 64 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum CryptoKeyAlgorithm {
    Hmac { hash: String },
    AesGcm { length_bits: u16 },
    Hkdf,
    Pbkdf2,
}

impl CryptoKeyAlgorithm {
    fn name(&self) -> &'static str {
        match self {
            Self::Hmac { .. } => "HMAC",
            Self::AesGcm { .. } => "AES-GCM",
            Self::Hkdf => "HKDF",
            Self::Pbkdf2 => "PBKDF2",
        }
    }
}

pub(super) struct CryptoKeyData {
    pub(super) extractable: bool,
    pub(super) algorithm: CryptoKeyAlgorithm,
    pub(super) usages: Vec<String>,
    pub(super) bytes: Vec<u8>,
}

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

fn aes_gcm_jwk_alg(bits: u16) -> &'static str {
    match bits {
        128 => "A128GCM",
        192 => "A192GCM",
        256 => "A256GCM",
        _ => "A256GCM",
    }
}

fn jwk_aes_gcm_bytes(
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
            format!("AES-GCM JWK kty must be oct, got {kty}"),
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
        return Err(("DataError", "AES-GCM JWK requires k".to_string()));
    };
    let bytes = subtle_base64url_decode(&k_val.string_value()).ok_or_else(|| {
        (
            "DataError",
            "AES-GCM JWK k is not valid base64url".to_string(),
        )
    })?;
    if !matches!(bytes.len(), 16 | 24 | 32) {
        return Err((
            "DataError",
            format!("AES-GCM key length {} bits is invalid", bytes.len() * 8),
        ));
    }
    if let Some(alg_val) = obj.get("alg") {
        let alg = alg_val.string_value();
        let expected = aes_gcm_jwk_alg((bytes.len() * 8) as u16);
        if alg != expected {
            return Err((
                "DataError",
                format!("AES-GCM JWK alg {alg} does not match {expected}"),
            ));
        }
    }
    Ok(bytes)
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

    fn subtle_key_usages_for(
        &mut self,
        value: Option<&Value>,
        allowed: &[&str],
        alg_label: &str,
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
        if usages.is_empty() {
            return Err(("SyntaxError", "key usages cannot be empty".to_string()));
        }
        Ok(usages)
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn make_crypto_key(
        &mut self,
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
            CryptoKeyAlgorithm::AesGcm { length_bits } => plain_object(vec![
                ("name".to_string(), Value::String("AES-GCM".into())),
                ("length".to_string(), Value::Number(f64::from(*length_bits))),
            ]),
            CryptoKeyAlgorithm::Hkdf => {
                plain_object(vec![("name".to_string(), Value::String("HKDF".into()))])
            }
            CryptoKeyAlgorithm::Pbkdf2 => {
                plain_object(vec![("name".to_string(), Value::String("PBKDF2".into()))])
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
            borrowed.insert("type".to_string(), Value::String("secret".into()));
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
                    extractable,
                    CryptoKeyAlgorithm::Hmac { hash },
                    usages,
                    key_bytes,
                );
                Ok(Value::Promise(self.fulfilled_promise(key)))
            }
            "AES-GCM" => {
                let usages = match self.subtle_key_usages_for(
                    arguments.get(4),
                    &["encrypt", "decrypt", "wrapKey", "unwrapKey"],
                    "AES-GCM",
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
                                format!("AES-GCM key length {} bits is invalid", b.len() * 8),
                            );
                        }
                        b
                    }
                    "jwk" => match jwk_aes_gcm_bytes(arguments.get(1), extractable) {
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
                let key = self.make_crypto_key(
                    extractable,
                    CryptoKeyAlgorithm::AesGcm { length_bits },
                    usages,
                    key_bytes,
                );
                Ok(Value::Promise(self.fulfilled_promise(key)))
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
                let key = self.make_crypto_key(false, alg, usages, key_bytes);
                Ok(Value::Promise(self.fulfilled_promise(key)))
            }
            _ => self.subtle_reject(
                "NotSupportedError",
                format!("SubtleCrypto.importKey does not support algorithm {alg_name}"),
            ),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn subtle_call_export_key(&mut self, arguments: &[Value]) -> Result<Value, ScriptError> {
        let format = arguments
            .first()
            .map(Value::string_value)
            .unwrap_or_default();
        if format != "raw" && format != "jwk" {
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
        let Some((extractable, algorithm, usages, bytes)) =
            self.crypto_keys.get(&key_obj.id()).map(|data| {
                (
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
        let exported = if format == "raw" {
            Value::Bytes(Rc::new(RefCell::new(bytes.into())))
        } else {
            let alg = match &algorithm {
                CryptoKeyAlgorithm::Hmac { hash } => subtle_jwk_hmac_alg(hash),
                CryptoKeyAlgorithm::AesGcm { length_bits } => aes_gcm_jwk_alg(*length_bits),
                CryptoKeyAlgorithm::Hkdf | CryptoKeyAlgorithm::Pbkdf2 => {
                    return self.subtle_reject(
                        "NotSupportedError",
                        format!("{} keys cannot be exported", algorithm.name()),
                    );
                }
            };
            let k = subtle_base64url_encode(&bytes);
            let key_ops = Self::new_array(
                usages
                    .into_iter()
                    .map(|u| Value::String(u.into()))
                    .collect(),
            );
            self.object_from_entries(vec![
                ("kty".to_string(), Value::String("oct".into())),
                ("k".to_string(), Value::String(k.into())),
                ("alg".to_string(), Value::String(alg.into())),
                ("ext".to_string(), Value::Bool(true)),
                ("key_ops".to_string(), key_ops),
            ])
        };
        Ok(Value::Promise(self.fulfilled_promise(exported)))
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
                    extractable,
                    CryptoKeyAlgorithm::Hmac { hash },
                    usages,
                    key_bytes,
                );
                Ok(Value::Promise(self.fulfilled_promise(key)))
            }
            "AES-GCM" => {
                let length_bits = match parse_aes_gcm_length(arguments.first()) {
                    Ok(l) => l,
                    Err((n, m)) => return self.subtle_reject(n, m),
                };
                let usages = match self.subtle_key_usages_for(
                    arguments.get(2),
                    &["encrypt", "decrypt", "wrapKey", "unwrapKey"],
                    "AES-GCM",
                ) {
                    Ok(u) => u,
                    Err((n, m)) => return self.subtle_reject(n, m),
                };
                let mut key_bytes = vec![0u8; usize::from(length_bits / 8)];
                if let Err(err) = fill_random(&mut key_bytes) {
                    return self.subtle_reject("OperationError", err.to_string());
                }
                let key = self.make_crypto_key(
                    extractable,
                    CryptoKeyAlgorithm::AesGcm { length_bits },
                    usages,
                    key_bytes,
                );
                Ok(Value::Promise(self.fulfilled_promise(key)))
            }
            _ => self.subtle_reject(
                "NotSupportedError",
                format!("SubtleCrypto.generateKey does not support algorithm {alg_name}"),
            ),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn subtle_call_sign(&mut self, arguments: &[Value]) -> Result<Value, ScriptError> {
        let alg = match subtle_algorithm_name(arguments.first()) {
            Ok(name) => name,
            Err(error) => return self.subtle_reject("TypeError", error.message),
        };
        if alg != "HMAC" {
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
        let Some((key_alg, key_bytes, can_sign)) = self.crypto_keys.get(&key_obj.id()).map(|k| {
            (
                k.algorithm.clone(),
                k.bytes.clone(),
                k.usages.iter().any(|u| u == "sign"),
            )
        }) else {
            return self.subtle_reject(
                "TypeError",
                "SubtleCrypto.sign requires a CryptoKey".to_string(),
            );
        };
        let CryptoKeyAlgorithm::Hmac { hash } = key_alg else {
            return self.subtle_reject(
                "InvalidAccessError",
                "key algorithm does not match HMAC".to_string(),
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
        match subtle_hmac(&hash, &key_bytes, &data) {
            Ok(mac) => Ok(Value::Promise(
                self.fulfilled_promise(Value::Bytes(Rc::new(RefCell::new(mac.into())))),
            )),
            Err(msg) => self.subtle_reject("NotSupportedError", msg),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn subtle_call_verify(&mut self, arguments: &[Value]) -> Result<Value, ScriptError> {
        let alg = match subtle_algorithm_name(arguments.first()) {
            Ok(name) => name,
            Err(error) => return self.subtle_reject("TypeError", error.message),
        };
        if alg != "HMAC" {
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
        let Some((key_alg, key_bytes, can_verify)) = self.crypto_keys.get(&key_obj.id()).map(|k| {
            (
                k.algorithm.clone(),
                k.bytes.clone(),
                k.usages.iter().any(|u| u == "verify"),
            )
        }) else {
            return self.subtle_reject(
                "TypeError",
                "SubtleCrypto.verify requires a CryptoKey".to_string(),
            );
        };
        let CryptoKeyAlgorithm::Hmac { hash } = key_alg else {
            return self.subtle_reject(
                "InvalidAccessError",
                "key algorithm does not match HMAC".to_string(),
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
        match subtle_hmac(&hash, &key_bytes, &data) {
            Ok(expected) => Ok(Value::Promise(
                self.fulfilled_promise(Value::Bool(ct_eq(&signature, &expected))),
            )),
            Err(msg) => self.subtle_reject("NotSupportedError", msg),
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
        if alg != "AES-GCM" {
            return self.subtle_reject(
                "NotSupportedError",
                format!("SubtleCrypto.{op} does not support algorithm {alg}"),
            );
        }
        let (iv, aad, tag_bits) = match parse_aes_gcm_params(arguments.first()) {
            Ok(p) => p,
            Err((n, m)) => return self.subtle_reject(n, m),
        };
        let Some(Value::Object(key_obj)) = arguments.get(1).map(Value::resolve) else {
            return self.subtle_reject(
                "TypeError",
                format!("SubtleCrypto.{op} requires a CryptoKey"),
            );
        };
        let Some((key_alg, key_bytes, allowed)) = self.crypto_keys.get(&key_obj.id()).map(|k| {
            (
                k.algorithm.clone(),
                k.bytes.clone(),
                k.usages.iter().any(|u| u == op),
            )
        }) else {
            return self.subtle_reject(
                "TypeError",
                format!("SubtleCrypto.{op} requires a CryptoKey"),
            );
        };
        if !matches!(key_alg, CryptoKeyAlgorithm::AesGcm { .. }) {
            return self.subtle_reject(
                "InvalidAccessError",
                "key algorithm does not match AES-GCM".to_string(),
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
        let res = if encrypt {
            aes_gcm_encrypt(&key_bytes, &iv, &aad, &data, tag_bits)
        } else {
            aes_gcm_decrypt(&key_bytes, &iv, &aad, &data, tag_bits)
        };
        match res {
            Ok(out) => Ok(Value::Promise(
                self.fulfilled_promise(Value::Bytes(Rc::new(RefCell::new(out.into())))),
            )),
            Err((n, m)) => self.subtle_reject(n, m),
        }
    }

    fn subtle_run_kdf(
        &self,
        alg_val: Option<&Value>,
        key_val: Option<&Value>,
        required_usage: &str,
        out_bits: usize,
    ) -> Result<Vec<u8>, (&'static str, String)> {
        if !out_bits.is_multiple_of(8) {
            return Err((
                "OperationError",
                "derived bit length must be a multiple of 8".to_string(),
            ));
        }
        let out_bytes = out_bits / 8;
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
            Value::Null | Value::Undefined => {
                return self.subtle_reject(
                    "OperationError",
                    "deriveBits requires an explicit bit length".to_string(),
                );
            }
            v => match self.coerce_number(v) {
                Ok(n) if n.is_finite() && n >= 0.0 && n <= (MAX_DERIVE_BYTES * 8) as f64 => {
                    n.trunc() as usize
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
            "AES-GCM" => {
                let len = match parse_aes_gcm_length(arguments.get(2)) {
                    Ok(l) => l,
                    Err((n, m)) => return self.subtle_reject(n, m),
                };
                let usages = match self.subtle_key_usages_for(
                    arguments.get(4),
                    &["encrypt", "decrypt", "wrapKey", "unwrapKey"],
                    "AES-GCM",
                ) {
                    Ok(u) => u,
                    Err((n, m)) => return self.subtle_reject(n, m),
                };
                (
                    CryptoKeyAlgorithm::AesGcm { length_bits: len },
                    usize::from(len),
                    usages,
                )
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
                (CryptoKeyAlgorithm::Hmac { hash }, bits, usages)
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
        let key = self.make_crypto_key(extractable, target_alg, usages, derived);
        Ok(Value::Promise(self.fulfilled_promise(key)))
    }
}
