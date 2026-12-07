// pure-rust curve25519: rfc 8032 ed25519, rfc 7748 x25519, and rfc 8410 spki/pkcs8 der

use std::sync::OnceLock;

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

    fn mul_small(self, k: u64) -> Self {
        let mask = u128::from(MASK51);
        let k = u128::from(k);
        let t0 = u128::from(self.0[0]) * k;
        let t1 = u128::from(self.0[1]) * k + (t0 >> 51);
        let t2 = u128::from(self.0[2]) * k + (t1 >> 51);
        let t3 = u128::from(self.0[3]) * k + (t2 >> 51);
        let t4 = u128::from(self.0[4]) * k + (t3 >> 51);
        let r0 = (t0 & mask) + (t4 >> 51) * 19;
        let r1 = (t1 & mask) + (r0 >> 51);
        Self::carry_reduce([
            (r0 & mask) as u64,
            r1 as u64,
            (t2 & mask) as u64,
            (t3 & mask) as u64,
            (t4 & mask) as u64,
        ])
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

fn cswap(swap: u64, a: &mut Fe, b: &mut Fe) {
    let mask = 0u64.wrapping_sub(swap & 1);
    for i in 0..5 {
        let diff = (a.0[i] ^ b.0[i]) & mask;
        a.0[i] ^= diff;
        b.0[i] ^= diff;
    }
}

fn sha512(parts: &[&[u8]]) -> [u8; 64] {
    let total: usize = parts.iter().map(|p| p.len()).sum();
    let mut buf = Vec::with_capacity(total);
    for p in parts {
        buf.extend_from_slice(p);
    }
    let digest = super::subtle_digest("SHA-512", &buf).expect("SHA-512 is built in");
    let mut out = [0u8; 64];
    out.copy_from_slice(&digest);
    out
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

struct Ed25519Constants {
    d: Fe,
    d2: Fe,
    sqrt_m1: Fe,
    base: ExtPoint,
}

fn ed_constants() -> &'static Ed25519Constants {
    static CONSTS: OnceLock<Ed25519Constants> = OnceLock::new();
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
        by_bytes[31] &= 0x7f;
        let base = decode_point_with(&by_bytes, d, sqrt_m1).expect("rfc 8032 base point");
        Ed25519Constants {
            d,
            d2,
            sqrt_m1,
            base,
        }
    })
}

fn is_canonical_field_le(bytes: &[u8; 32]) -> bool {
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
        return Err("non-canonical Ed25519 point encoding".to_string());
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
            return Err("invalid Ed25519 curve point".to_string());
        }
    }
    if x.is_zero() {
        if x_sign == 1 {
            return Err("non-canonical negative zero x coordinate in Ed25519 point".to_string());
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

pub(super) fn validate_ed25519_public(bytes: &[u8]) -> Result<[u8; 32], String> {
    if bytes.len() != 32 {
        return Err(format!(
            "Ed25519 public key must be 32 bytes, got {}",
            bytes.len()
        ));
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(bytes);
    let c = ed_constants();
    let _ = decode_point_with(&out, c.d, c.sqrt_m1)?;
    Ok(out)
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

#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn ed25519_public_key(seed: &[u8; 32]) -> [u8; 32] {
    let h = sha512(&[seed]);
    let a = clamp_scalar(h[0..32].try_into().unwrap());
    let c = ed_constants();
    c.base.scalar_mul(&a, c.d2).encode()
}

#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn ed25519_generate_keypair() -> Result<([u8; 32], [u8; 32]), String> {
    let mut seed = [0u8; 32];
    super::fill_random(&mut seed).map_err(|e| e.to_string())?;
    let pub_key = ed25519_public_key(&seed);
    Ok((seed, pub_key))
}

#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn ed25519_sign(seed: &[u8; 32], message: &[u8]) -> [u8; 64] {
    let h = sha512(&[seed]);
    let a = clamp_scalar(h[0..32].try_into().unwrap());
    let prefix = &h[32..64];
    let c = ed_constants();
    let pub_key = c.base.scalar_mul(&a, c.d2).encode();

    let r = scalar_reduce_le(&sha512(&[prefix, message]));
    let r_enc = c.base.scalar_mul(&r, c.d2).encode();

    let k = scalar_reduce_le(&sha512(&[&r_enc, &pub_key, message]));
    let s = scalar_mul_add_mod_l(&k, &a, &r);

    let mut sig = [0u8; 64];
    sig[0..32].copy_from_slice(&r_enc);
    sig[32..64].copy_from_slice(&s);
    sig
}

#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn ed25519_verify(public_key: &[u8; 32], message: &[u8], signature: &[u8]) -> bool {
    if signature.len() != 64 {
        return false;
    }
    let r_bytes: [u8; 32] = signature[0..32].try_into().unwrap();
    let s_bytes: [u8; 32] = signature[32..64].try_into().unwrap();
    if !scalar_is_canonical(&s_bytes) {
        return false;
    }
    let c = ed_constants();
    let Ok(a_pt) = decode_point_with(public_key, c.d, c.sqrt_m1) else {
        return false;
    };
    let Ok(r_pt) = decode_point_with(&r_bytes, c.d, c.sqrt_m1) else {
        return false;
    };
    let k = scalar_reduce_le(&sha512(&[&r_bytes, public_key, message]));
    let lhs = c.base.scalar_mul(&s_bytes, c.d2);
    let rhs = r_pt.add(a_pt.scalar_mul(&k, c.d2), c.d2);
    lhs.encode() == rhs.encode()
}

// rfc 7748 section 5 montgomery ladder for x25519
#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn x25519_scalar_mul(scalar: &[u8; 32], u_bytes: &[u8; 32]) -> [u8; 32] {
    let k = clamp_scalar(*scalar);
    let mut u_clamped = *u_bytes;
    // rfc 7748 masks the unused top bit before reducing mod p
    u_clamped[31] &= 0x7f;
    let x1 = Fe::from_bytes_unchecked(&u_clamped);
    let mut x2 = Fe::ONE;
    let mut z2 = Fe::ZERO;
    let mut x3 = x1;
    let mut z3 = Fe::ONE;
    let mut swap = 0u64;

    for t in (0..255).rev() {
        let kt = u64::from((k[t / 8] >> (t % 8)) & 1);
        swap ^= kt;
        cswap(swap, &mut x2, &mut x3);
        cswap(swap, &mut z2, &mut z3);
        swap = kt;

        let a = x2.add(z2);
        let aa = a.square();
        let b = x2.sub(z2);
        let bb = b.square();
        let e = aa.sub(bb);
        let c = x3.add(z3);
        let d = x3.sub(z3);
        let da = d.mul(a);
        let cb = c.mul(b);
        x3 = da.add(cb).square();
        z3 = x1.mul(da.sub(cb).square());
        x2 = aa.mul(bb);
        z2 = e.mul(aa.add(e.mul_small(121_665)));
    }
    cswap(swap, &mut x2, &mut x3);
    cswap(swap, &mut z2, &mut z3);
    x2.mul(z2.invert()).to_bytes()
}

#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn x25519_public_key(private_key: &[u8; 32]) -> [u8; 32] {
    let mut base = [0u8; 32];
    base[0] = 9;
    x25519_scalar_mul(private_key, &base)
}

#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn x25519_generate_keypair() -> Result<([u8; 32], [u8; 32]), String> {
    let mut priv_key = [0u8; 32];
    super::fill_random(&mut priv_key).map_err(|e| e.to_string())?;
    let pub_key = x25519_public_key(&priv_key);
    Ok((priv_key, pub_key))
}

#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn x25519_shared_secret(
    private_key: &[u8; 32],
    peer_public: &[u8; 32],
) -> Result<[u8; 32], String> {
    let secret = x25519_scalar_mul(private_key, peer_public);
    // reject low-order peer points whose shared secret is all zeros per rfc 7748 section 6.1
    let nonzero = secret.iter().fold(0u8, |acc, &b| acc | b);
    if nonzero == 0 {
        return Err("X25519 shared secret is all zeros".to_string());
    }
    Ok(secret)
}

// rfc 8410 oids: 1.3.101.110 (x25519) and 1.3.101.112 (ed25519)
const OID_X25519: &[u8] = &[0x2b, 0x65, 0x6e];
const OID_ED25519: &[u8] = &[0x2b, 0x65, 0x70];

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum OkpKind {
    Ed25519,
    X25519,
}

impl OkpKind {
    fn oid(self) -> &'static [u8] {
        match self {
            Self::Ed25519 => OID_ED25519,
            Self::X25519 => OID_X25519,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Ed25519 => "Ed25519",
            Self::X25519 => "X25519",
        }
    }
}

fn der_push_tlv(out: &mut Vec<u8>, tag: u8, body: &[u8]) {
    out.push(tag);
    let len = body.len();
    if len < 0x80 {
        out.push(len as u8);
    } else if len <= 0xff {
        out.push(0x81);
        out.push(len as u8);
    } else {
        out.push(0x82);
        out.push((len >> 8) as u8);
        out.push(len as u8);
    }
    out.extend_from_slice(body);
}

fn der_read_tlv(input: &[u8], expected_tag: u8) -> Result<(&[u8], &[u8]), String> {
    if input.len() < 2 || input[0] != expected_tag {
        return Err(format!("expected DER tag 0x{expected_tag:02x}"));
    }
    let first = input[1];
    let (len, hdr_len) = if first < 0x80 {
        (usize::from(first), 2usize)
    } else if first == 0x81 {
        if input.len() < 3 {
            return Err("truncated DER length".to_string());
        }
        let l = usize::from(input[2]);
        if l < 0x80 {
            return Err("non-canonical DER length".to_string());
        }
        (l, 3usize)
    } else if first == 0x82 {
        if input.len() < 4 {
            return Err("truncated DER length".to_string());
        }
        let l = (usize::from(input[2]) << 8) | usize::from(input[3]);
        if l <= 0xff {
            return Err("non-canonical DER length".to_string());
        }
        (l, 4usize)
    } else {
        return Err("unsupported DER length encoding".to_string());
    };
    let end = hdr_len
        .checked_add(len)
        .filter(|&e| e <= input.len())
        .ok_or_else(|| "DER length exceeds buffer".to_string())?;
    Ok((&input[hdr_len..end], &input[end..]))
}

#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn encode_spki(kind: OkpKind, pub_bytes: &[u8; 32]) -> Vec<u8> {
    let mut alg_body = Vec::with_capacity(6);
    der_push_tlv(&mut alg_body, 0x06, kind.oid());
    let mut body = Vec::with_capacity(42);
    der_push_tlv(&mut body, 0x30, &alg_body);
    let mut bits = Vec::with_capacity(33);
    bits.push(0x00);
    bits.extend_from_slice(pub_bytes);
    der_push_tlv(&mut body, 0x03, &bits);
    let mut out = Vec::with_capacity(44);
    der_push_tlv(&mut out, 0x30, &body);
    out
}

#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn decode_spki(kind: OkpKind, der: &[u8]) -> Result<[u8; 32], String> {
    let (seq, trailing) = der_read_tlv(der, 0x30)?;
    if !trailing.is_empty() {
        return Err("trailing bytes after SPKI SEQUENCE".to_string());
    }
    let (alg_body, rest) = der_read_tlv(seq, 0x30)?;
    let (oid, alg_tail) = der_read_tlv(alg_body, 0x06)?;
    // rfc 8410 forbids parameters in ed25519/x25519 algorithm identifiers
    if oid != kind.oid() || !alg_tail.is_empty() {
        return Err(format!(
            "DER AlgorithmIdentifier does not match {}",
            kind.label()
        ));
    }
    let (bits, tail) = der_read_tlv(rest, 0x03)?;
    if !tail.is_empty() || bits.len() != 33 || bits[0] != 0x00 {
        return Err(format!(
            "invalid {} SPKI public key BIT STRING",
            kind.label()
        ));
    }
    let raw = &bits[1..];
    match kind {
        OkpKind::Ed25519 => validate_ed25519_public(raw),
        OkpKind::X25519 => {
            let mut out = [0u8; 32];
            out.copy_from_slice(raw);
            Ok(out)
        }
    }
}

#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn encode_pkcs8(kind: OkpKind, priv_bytes: &[u8; 32]) -> Vec<u8> {
    let mut alg_body = Vec::with_capacity(6);
    der_push_tlv(&mut alg_body, 0x06, kind.oid());
    let mut inner_octets = Vec::with_capacity(34);
    der_push_tlv(&mut inner_octets, 0x04, priv_bytes);
    let mut body = Vec::with_capacity(46);
    der_push_tlv(&mut body, 0x02, &[0x00]);
    der_push_tlv(&mut body, 0x30, &alg_body);
    der_push_tlv(&mut body, 0x04, &inner_octets);
    let mut out = Vec::with_capacity(48);
    der_push_tlv(&mut out, 0x30, &body);
    out
}

#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn decode_pkcs8(kind: OkpKind, der: &[u8]) -> Result<([u8; 32], [u8; 32]), String> {
    let (seq, trailing) = der_read_tlv(der, 0x30)?;
    if !trailing.is_empty() {
        return Err("trailing bytes after PKCS#8 SEQUENCE".to_string());
    }
    let (ver, rest) = der_read_tlv(seq, 0x02)?;
    if ver != [0x00] && ver != [0x01] {
        return Err("unsupported PKCS#8 version".to_string());
    }
    let (alg_body, rest) = der_read_tlv(rest, 0x30)?;
    let (oid, alg_tail) = der_read_tlv(alg_body, 0x06)?;
    if oid != kind.oid() || !alg_tail.is_empty() {
        return Err(format!(
            "DER AlgorithmIdentifier does not match {}",
            kind.label()
        ));
    }
    let (outer_octets, mut tail) = der_read_tlv(rest, 0x04)?;
    let (key_slice, inner_tail) = der_read_tlv(outer_octets, 0x04)?;
    if !inner_tail.is_empty() || key_slice.len() != 32 {
        return Err(format!(
            "{} PKCS#8 private key must be a 32-byte OCTET STRING",
            kind.label()
        ));
    }
    let mut priv_bytes = [0u8; 32];
    priv_bytes.copy_from_slice(key_slice);
    let pub_bytes = match kind {
        OkpKind::Ed25519 => ed25519_public_key(&priv_bytes),
        OkpKind::X25519 => x25519_public_key(&priv_bytes),
    };
    if !tail.is_empty() && tail[0] == 0xa0 {
        let (_, next) = der_read_tlv(tail, 0xa0)?;
        tail = next;
    }
    if !tail.is_empty() && tail[0] == 0x81 {
        if ver != [0x01] {
            return Err("PKCS#8 v0 cannot contain publicKey field".to_string());
        }
        let (bits, next) = der_read_tlv(tail, 0x81)?;
        if bits.len() != 33 || bits[0] != 0x00 || bits[1..] != pub_bytes[..] {
            return Err(format!(
                "{} PKCS#8 embedded publicKey does not match private key",
                kind.label()
            ));
        }
        tail = next;
    }
    if !tail.is_empty() {
        return Err("unexpected trailing field in PKCS#8".to_string());
    }
    Ok((priv_bytes, pub_bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex_decode(s: &str) -> Vec<u8> {
        let b = s.as_bytes();
        assert!(b.len().is_multiple_of(2));
        (0..b.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn ed25519_matches_rfc8032_section_7_1_vectors() {
        let sk1: [u8; 32] =
            hex_decode("9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60")
                .try_into()
                .unwrap();
        let pk1: [u8; 32] =
            hex_decode("d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a")
                .try_into()
                .unwrap();
        let sig1 = hex_decode(
            "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e065224901555fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b",
        );
        assert_eq!(ed25519_public_key(&sk1), pk1);
        assert_eq!(&ed25519_sign(&sk1, b"")[..], &sig1[..]);
        assert!(ed25519_verify(&pk1, b"", &sig1));
        assert!(!ed25519_verify(&pk1, b"x", &sig1));

        let sk3: [u8; 32] =
            hex_decode("c5aa8df43f9f837bedb7442f31dcb7b166d38535076f094b85ce3a2e0b4458f7")
                .try_into()
                .unwrap();
        let pk3: [u8; 32] =
            hex_decode("fc51cd8e6218a1a38da47ed00230f0580816ed13ba3303ac5deb911548908025")
                .try_into()
                .unwrap();
        let sig3 = hex_decode(
            "6291d657deec24024827e69c3abe01a30ce548a284743a445e3680d7db5ac3ac18ff9b538d16f290ae67f760984dc6594a7c15e9716ed28dc027beceea1ec40a",
        );
        assert_eq!(ed25519_public_key(&sk3), pk3);
        assert_eq!(&ed25519_sign(&sk3, &[0xaf, 0x82])[..], &sig3[..]);
        assert!(ed25519_verify(&pk3, &[0xaf, 0x82], &sig3));

        // spki & pkcs8 roundtrip
        let spki = encode_spki(OkpKind::Ed25519, &pk1);
        assert_eq!(decode_spki(OkpKind::Ed25519, &spki).unwrap(), pk1);
        let pkcs8 = encode_pkcs8(OkpKind::Ed25519, &sk1);
        assert_eq!(decode_pkcs8(OkpKind::Ed25519, &pkcs8).unwrap(), (sk1, pk1));
    }

    #[test]
    fn x25519_matches_rfc7748_section_5_2_and_6_1_vectors() {
        // rfc 7748 section 5.2 first scalar multiplication vector
        let s1: [u8; 32] =
            hex_decode("a546e36bf0527c9d3b16154b82465edd62144c0ac1fc5a18506a2244ba449ac4")
                .try_into()
                .unwrap();
        let u1: [u8; 32] =
            hex_decode("e6db6867583030db3594c1a424b15f7c726624ec26b3353b10a903a6d0ab1c4c")
                .try_into()
                .unwrap();
        let out1: [u8; 32] =
            hex_decode("c3da55379de9c6908e94ea4df28d084f32eccf03491c71f754b4075577a28552")
                .try_into()
                .unwrap();
        assert_eq!(x25519_scalar_mul(&s1, &u1), out1);

        // rfc 7748 section 6.1 diffie-hellman vector
        let alice_priv: [u8; 32] =
            hex_decode("77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a")
                .try_into()
                .unwrap();
        let alice_pub: [u8; 32] =
            hex_decode("8520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a")
                .try_into()
                .unwrap();
        let bob_priv: [u8; 32] =
            hex_decode("5dab087e624a8a4b79e17f8b83800ee66f3bb1292618b6fd1c2f8b27ff88e0eb")
                .try_into()
                .unwrap();
        let bob_pub: [u8; 32] =
            hex_decode("de9edb7d7b7dc1b4d35b61c2ece435373f8343c85b78674dadfc7e146f882b4f")
                .try_into()
                .unwrap();
        let shared: [u8; 32] =
            hex_decode("4a5d9d5ba4ce2de1728e3bf480350f25e07e21c947d19e3376f09b3c1e161742")
                .try_into()
                .unwrap();
        assert_eq!(x25519_public_key(&alice_priv), alice_pub);
        assert_eq!(x25519_public_key(&bob_priv), bob_pub);
        assert_eq!(x25519_shared_secret(&alice_priv, &bob_pub).unwrap(), shared);
        assert_eq!(x25519_shared_secret(&bob_priv, &alice_pub).unwrap(), shared);

        // low-order all-zero point must fail
        assert!(x25519_shared_secret(&alice_priv, &[0u8; 32]).is_err());

        // spki & pkcs8 roundtrip and cross-oid rejection
        let spki = encode_spki(OkpKind::X25519, &alice_pub);
        assert_eq!(decode_spki(OkpKind::X25519, &spki).unwrap(), alice_pub);
        assert!(decode_spki(OkpKind::Ed25519, &spki).is_err());
        let pkcs8 = encode_pkcs8(OkpKind::X25519, &alice_priv);
        assert_eq!(
            decode_pkcs8(OkpKind::X25519, &pkcs8).unwrap(),
            (alice_priv, alice_pub)
        );
    }
}
