// pure-rust nist p-256 (secp256r1) arithmetic, ecdsa (rfc 6979), ecdh, and spki/pkcs8 der

use std::cmp::Ordering;

type U256 = [u64; 4];

const P: U256 = [
    0xffff_ffff_ffff_ffff,
    0x0000_0000_ffff_ffff,
    0x0000_0000_0000_0000,
    0xffff_ffff_0000_0001,
];

const P_MINUS_2: U256 = [
    0xffff_ffff_ffff_fffd,
    0x0000_0000_ffff_ffff,
    0x0000_0000_0000_0000,
    0xffff_ffff_0000_0001,
];

// (p + 1) / 4 for square roots mod p since p == 3 mod 4
const P_PLUS_1_DIV_4: U256 = [
    0x0000_0000_0000_0000,
    0x0000_0000_4000_0000,
    0x4000_0000_0000_0000,
    0x3fff_ffff_c000_0000,
];

const N: U256 = [
    0xf3b9_cac2_fc63_2551,
    0xbce6_faad_a717_9e84,
    0xffff_ffff_ffff_ffff,
    0xffff_ffff_0000_0000,
];

const N_MINUS_2: U256 = [
    0xf3b9_cac2_fc63_254f,
    0xbce6_faad_a717_9e84,
    0xffff_ffff_ffff_ffff,
    0xffff_ffff_0000_0000,
];

const B: U256 = [
    0x3bce_3c3e_27d2_604b,
    0x651d_06b0_cc53_b0f6,
    0xb3eb_bd55_7698_86bc,
    0x5ac6_35d8_aa3a_93e7,
];

const GX: U256 = [
    0xf4a1_3945_d898_c296,
    0x7703_7d81_2deb_33a0,
    0xf8bc_e6e5_63a4_40f2,
    0x6b17_d1f2_e12c_4247,
];

const GY: U256 = [
    0xcbb6_4068_37bf_51f5,
    0x2bce_3357_6b31_5ece,
    0x8ee7_eb4a_7c0f_9e16,
    0x4fe3_42e2_fe1a_7f9b,
];

const ZERO: U256 = [0, 0, 0, 0];
const ONE: U256 = [1, 0, 0, 0];

const fn mont_inv64(m0: u64) -> u64 {
    let mut x = 1u64;
    let mut i = 0;
    while i < 6 {
        x = x.wrapping_mul(2u64.wrapping_sub(m0.wrapping_mul(x)));
        i += 1;
    }
    x.wrapping_neg()
}

const fn cmp_const(a: U256, b: U256) -> i8 {
    let mut i = 4;
    while i > 0 {
        i -= 1;
        if a[i] < b[i] {
            return -1;
        }
        if a[i] > b[i] {
            return 1;
        }
    }
    0
}

const fn add_raw(a: U256, b: U256) -> (U256, u64) {
    let mut out = [0u64; 4];
    let mut carry = 0u128;
    let mut i = 0;
    while i < 4 {
        let s = (a[i] as u128) + (b[i] as u128) + carry;
        out[i] = s as u64;
        carry = s >> 64;
        i += 1;
    }
    (out, carry as u64)
}

const fn sub_raw(a: U256, b: U256) -> (U256, u64) {
    let mut out = [0u64; 4];
    let mut borrow = 0u64;
    let mut i = 0;
    while i < 4 {
        let (d1, b1) = a[i].overflowing_sub(b[i]);
        let (d2, b2) = d1.overflowing_sub(borrow);
        out[i] = d2;
        borrow = (b1 as u64) + (b2 as u64);
        i += 1;
    }
    (out, borrow)
}

const fn add_mod_const(a: U256, b: U256, m: U256) -> U256 {
    let (s, c) = add_raw(a, b);
    if c != 0 || cmp_const(s, m) >= 0 {
        sub_raw(s, m).0
    } else {
        s
    }
}

const fn mont_r(m: U256) -> U256 {
    // 2^256 - m fits in u256 because the top bit of both p and n is set
    sub_raw(ZERO, m).0
}

const fn mont_r2(m: U256) -> U256 {
    let mut acc = mont_r(m);
    let mut i = 0;
    while i < 256 {
        acc = add_mod_const(acc, acc, m);
        i += 1;
    }
    acc
}

const P_INV: u64 = mont_inv64(P[0]);
const N_INV: u64 = mont_inv64(N[0]);
const P_R: U256 = mont_r(P);
const P_R2: U256 = mont_r2(P);
const N_R: U256 = mont_r(N);
const N_R2: U256 = mont_r2(N);

const _: () = {
    assert!(P[0].wrapping_mul(P_INV) == u64::MAX);
    assert!(N[0].wrapping_mul(N_INV) == u64::MAX);
};

fn is_zero(a: U256) -> bool {
    (a[0] | a[1] | a[2] | a[3]) == 0
}

fn cmp_u256(a: U256, b: U256) -> Ordering {
    match cmp_const(a, b) {
        -1 => Ordering::Less,
        1 => Ordering::Greater,
        _ => Ordering::Equal,
    }
}

fn from_be_bytes(bytes: &[u8; 32]) -> U256 {
    [
        u64::from_be_bytes([
            bytes[24], bytes[25], bytes[26], bytes[27], bytes[28], bytes[29], bytes[30], bytes[31],
        ]),
        u64::from_be_bytes([
            bytes[16], bytes[17], bytes[18], bytes[19], bytes[20], bytes[21], bytes[22], bytes[23],
        ]),
        u64::from_be_bytes([
            bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15],
        ]),
        u64::from_be_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ]),
    ]
}

fn to_be_bytes(a: U256) -> [u8; 32] {
    let mut out = [0u8; 32];
    out[0..8].copy_from_slice(&a[3].to_be_bytes());
    out[8..16].copy_from_slice(&a[2].to_be_bytes());
    out[16..24].copy_from_slice(&a[1].to_be_bytes());
    out[24..32].copy_from_slice(&a[0].to_be_bytes());
    out
}

fn bit_at(a: U256, idx: usize) -> u64 {
    (a[idx >> 6] >> (idx & 63)) & 1
}

fn add_mod(a: U256, b: U256, m: U256) -> U256 {
    let (s, c) = add_raw(a, b);
    if c != 0 || cmp_u256(s, m) != Ordering::Less {
        sub_raw(s, m).0
    } else {
        s
    }
}

fn sub_mod(a: U256, b: U256, m: U256) -> U256 {
    let (d, borrow) = sub_raw(a, b);
    if borrow != 0 { add_raw(d, m).0 } else { d }
}

fn mont_mul(a: U256, b: U256, m: U256, m_inv: u64) -> U256 {
    let mut t = [0u64; 5];
    for &ai in &a {
        let mut carry = 0u128;
        for j in 0..4 {
            let v = u128::from(ai) * u128::from(b[j]) + u128::from(t[j]) + carry;
            t[j] = v as u64;
            carry = v >> 64;
        }
        let sum = u128::from(t[4]) + carry;
        t[4] = sum as u64;
        let t5 = (sum >> 64) as u64;

        let u = t[0].wrapping_mul(m_inv);
        let mut c = (u128::from(t[0]) + u128::from(u) * u128::from(m[0])) >> 64;
        for j in 1..4 {
            let v = u128::from(t[j]) + u128::from(u) * u128::from(m[j]) + c;
            t[j - 1] = v as u64;
            c = v >> 64;
        }
        let v = u128::from(t[4]) + c;
        t[3] = v as u64;
        t[4] = t5 + (v >> 64) as u64;
    }
    let res = [t[0], t[1], t[2], t[3]];
    if t[4] != 0 || cmp_u256(res, m) != Ordering::Less {
        sub_raw(res, m).0
    } else {
        res
    }
}

fn mont_pow(base_m: U256, exp: U256, m: U256, m_inv: u64, r_one: U256) -> U256 {
    let mut acc = r_one;
    for i in (0..256).rev() {
        acc = mont_mul(acc, acc, m, m_inv);
        if bit_at(exp, i) == 1 {
            acc = mont_mul(acc, base_m, m, m_inv);
        }
    }
    acc
}

// field element mod p stored in montgomery form
#[derive(Clone, Copy, PartialEq, Eq)]
struct Fe(U256);

impl Fe {
    const ZERO: Self = Self(ZERO);
    const ONE: Self = Self(P_R);

    fn from_u256(v: U256) -> Self {
        let reduced = if cmp_u256(v, P) != Ordering::Less {
            sub_raw(v, P).0
        } else {
            v
        };
        Self(mont_mul(reduced, P_R2, P, P_INV))
    }

    fn to_u256(self) -> U256 {
        mont_mul(self.0, ONE, P, P_INV)
    }

    fn is_zero(self) -> bool {
        is_zero(self.0)
    }

    fn add(self, rhs: Self) -> Self {
        Self(add_mod(self.0, rhs.0, P))
    }

    fn sub(self, rhs: Self) -> Self {
        Self(sub_mod(self.0, rhs.0, P))
    }

    fn double(self) -> Self {
        self.add(self)
    }

    fn mul(self, rhs: Self) -> Self {
        Self(mont_mul(self.0, rhs.0, P, P_INV))
    }

    fn square(self) -> Self {
        self.mul(self)
    }

    fn inv(self) -> Self {
        Self(mont_pow(self.0, P_MINUS_2, P, P_INV, P_R))
    }

    fn sqrt(self) -> Option<Self> {
        let root = Self(mont_pow(self.0, P_PLUS_1_DIV_4, P, P_INV, P_R));
        if root.square() == self {
            Some(root)
        } else {
            None
        }
    }
}

// scalar element mod n stored in montgomery form
#[derive(Clone, Copy, PartialEq, Eq)]
struct Sc(U256);

impl Sc {
    fn from_u256(v: U256) -> Self {
        let reduced = if cmp_u256(v, N) != Ordering::Less {
            sub_raw(v, N).0
        } else {
            v
        };
        Self(mont_mul(reduced, N_R2, N, N_INV))
    }

    fn to_u256(self) -> U256 {
        mont_mul(self.0, ONE, N, N_INV)
    }

    fn add(self, rhs: Self) -> Self {
        Self(add_mod(self.0, rhs.0, N))
    }

    fn mul(self, rhs: Self) -> Self {
        Self(mont_mul(self.0, rhs.0, N, N_INV))
    }

    fn inv(self) -> Self {
        Self(mont_pow(self.0, N_MINUS_2, N, N_INV, N_R))
    }
}

#[derive(Clone, Copy)]
struct JacobianPoint {
    x: Fe,
    y: Fe,
    z: Fe,
}

impl JacobianPoint {
    const INFINITY: Self = Self {
        x: Fe::ONE,
        y: Fe::ONE,
        z: Fe::ZERO,
    };

    fn from_affine(x: Fe, y: Fe) -> Self {
        Self { x, y, z: Fe::ONE }
    }

    fn generator() -> Self {
        Self::from_affine(Fe::from_u256(GX), Fe::from_u256(GY))
    }

    fn is_infinity(self) -> bool {
        self.z.is_zero()
    }

    fn to_affine(self) -> Option<(U256, U256)> {
        if self.is_infinity() {
            return None;
        }
        let z_inv = self.z.inv();
        let z_inv2 = z_inv.square();
        let z_inv3 = z_inv2.mul(z_inv);
        Some((self.x.mul(z_inv2).to_u256(), self.y.mul(z_inv3).to_u256()))
    }

    // jacobian doubling specialized for curve parameter a = -3
    fn double(self) -> Self {
        if self.is_infinity() || self.y.is_zero() {
            return Self::INFINITY;
        }
        let delta = self.z.square();
        let gamma = self.y.square();
        let beta = self.x.mul(gamma);
        let alpha_a = self.x.sub(delta);
        let alpha_b = self.x.add(delta);
        let prod = alpha_a.mul(alpha_b);
        let alpha = prod.double().add(prod);
        let beta4 = beta.double().double();
        let beta8 = beta4.double();
        let x3 = alpha.square().sub(beta8);
        let z3 = self.y.add(self.z).square().sub(gamma).sub(delta);
        let gamma2 = gamma.square();
        let gamma8 = gamma2.double().double().double();
        let y3 = alpha.mul(beta4.sub(x3)).sub(gamma8);
        Self {
            x: x3,
            y: y3,
            z: z3,
        }
    }

    fn add(self, other: Self) -> Self {
        if self.is_infinity() {
            return other;
        }
        if other.is_infinity() {
            return self;
        }
        let z1z1 = self.z.square();
        let z2z2 = other.z.square();
        let u1 = self.x.mul(z2z2);
        let u2 = other.x.mul(z1z1);
        let s1 = self.y.mul(other.z).mul(z2z2);
        let s2 = other.y.mul(self.z).mul(z1z1);
        let h = u2.sub(u1);
        let r = s2.sub(s1);
        if h.is_zero() {
            return if r.is_zero() {
                self.double()
            } else {
                Self::INFINITY
            };
        }
        let hh = h.square();
        let hhh = hh.mul(h);
        let v = u1.mul(hh);
        let x3 = r.square().sub(hhh).sub(v.double());
        let y3 = r.mul(v.sub(x3)).sub(s1.mul(hhh));
        let z3 = self.z.mul(other.z).mul(h);
        Self {
            x: x3,
            y: y3,
            z: z3,
        }
    }
}

fn ct_select_point(cond: u64, a: JacobianPoint, b: JacobianPoint) -> JacobianPoint {
    let mask = 0u64.wrapping_sub(cond & 1);
    let pick = |x: Fe, y: Fe| -> Fe {
        Fe([
            (x.0[0] & !mask) | (y.0[0] & mask),
            (x.0[1] & !mask) | (y.0[1] & mask),
            (x.0[2] & !mask) | (y.0[2] & mask),
            (x.0[3] & !mask) | (y.0[3] & mask),
        ])
    };
    JacobianPoint {
        x: pick(a.x, b.x),
        y: pick(a.y, b.y),
        z: pick(a.z, b.z),
    }
}

#[cfg_attr(debug_assertions, inline(never))]
fn scalar_mul(k: U256, point: JacobianPoint) -> JacobianPoint {
    // double-and-add-always keeps control flow uniform across secret scalar bits
    let mut r0 = JacobianPoint::INFINITY;
    let mut r1 = point;
    for i in (0..256).rev() {
        let bit = bit_at(k, i);
        let sum = r0.add(r1);
        let dbl0 = r0.double();
        let dbl1 = r1.double();
        r0 = ct_select_point(bit, dbl0, sum);
        r1 = ct_select_point(bit, sum, dbl1);
    }
    r0
}

fn is_valid_scalar(d: U256) -> bool {
    !is_zero(d) && cmp_u256(d, N) == Ordering::Less
}

fn is_on_curve(x: U256, y: U256) -> bool {
    if cmp_u256(x, P) != Ordering::Less || cmp_u256(y, P) != Ordering::Less {
        return false;
    }
    let fx = Fe::from_u256(x);
    let fy = Fe::from_u256(y);
    let three_x = fx.double().add(fx);
    let rhs = fx.square().mul(fx).sub(three_x).add(Fe::from_u256(B));
    fy.square() == rhs
}

fn encode_uncompressed(x: U256, y: U256) -> [u8; 65] {
    let mut out = [0u8; 65];
    out[0] = 0x04;
    out[1..33].copy_from_slice(&to_be_bytes(x));
    out[33..65].copy_from_slice(&to_be_bytes(y));
    out
}

#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn decode_public_point(bytes: &[u8]) -> Result<[u8; 65], String> {
    match bytes.len() {
        65 if bytes[0] == 0x04 => {
            let mut xb = [0u8; 32];
            let mut yb = [0u8; 32];
            xb.copy_from_slice(&bytes[1..33]);
            yb.copy_from_slice(&bytes[33..65]);
            let x = from_be_bytes(&xb);
            let y = from_be_bytes(&yb);
            if !is_on_curve(x, y) {
                return Err("P-256 public key point is not on curve".to_string());
            }
            Ok(encode_uncompressed(x, y))
        }
        33 if bytes[0] == 0x02 || bytes[0] == 0x03 => {
            let mut xb = [0u8; 32];
            xb.copy_from_slice(&bytes[1..33]);
            let x = from_be_bytes(&xb);
            if cmp_u256(x, P) != Ordering::Less {
                return Err("P-256 x coordinate out of field range".to_string());
            }
            let fx = Fe::from_u256(x);
            let three_x = fx.double().add(fx);
            let rhs = fx.square().mul(fx).sub(three_x).add(Fe::from_u256(B));
            let Some(root) = rhs.sqrt() else {
                return Err("P-256 compressed point is not on curve".to_string());
            };
            let mut y = root.to_u256();
            let want_odd = bytes[0] == 0x03;
            if ((y[0] & 1) == 1) != want_odd {
                y = sub_mod(ZERO, y, P);
            }
            Ok(encode_uncompressed(x, y))
        }
        _ => Err("P-256 public key must be 65-byte uncompressed or 33-byte compressed SEC1".into()),
    }
}

#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn public_from_private(d_bytes: &[u8; 32]) -> Result<[u8; 65], String> {
    let d = from_be_bytes(d_bytes);
    if !is_valid_scalar(d) {
        return Err("P-256 private scalar must be in [1, n - 1]".to_string());
    }
    let Some((x, y)) = scalar_mul(d, JacobianPoint::generator()).to_affine() else {
        return Err("P-256 public key derivation produced infinity".to_string());
    };
    Ok(encode_uncompressed(x, y))
}

#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn generate_keypair() -> Result<([u8; 32], [u8; 65]), String> {
    for _ in 0..64 {
        let mut d_bytes = [0u8; 32];
        super::fill_random(&mut d_bytes).map_err(|e| e.to_string())?;
        let d = from_be_bytes(&d_bytes);
        if is_valid_scalar(d) {
            let pub_bytes = public_from_private(&d_bytes)?;
            return Ok((d_bytes, pub_bytes));
        }
    }
    Err("P-256 key generation exceeded retry limit".to_string())
}

fn digest_to_scalar_int(digest: &[u8]) -> U256 {
    let mut buf = [0u8; 32];
    if digest.len() >= 32 {
        buf.copy_from_slice(&digest[..32]);
    } else {
        buf[32 - digest.len()..].copy_from_slice(digest);
    }
    from_be_bytes(&buf)
}

fn reduce_mod_n(v: U256) -> U256 {
    if cmp_u256(v, N) != Ordering::Less {
        sub_raw(v, N).0
    } else {
        v
    }
}

#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn ecdsa_sign(
    d_bytes: &[u8; 32],
    hash_alg: &str,
    digest: &[u8],
) -> Result<[u8; 64], String> {
    let d_u = from_be_bytes(d_bytes);
    if !is_valid_scalar(d_u) {
        return Err("invalid P-256 private scalar".to_string());
    }
    let z_u = digest_to_scalar_int(digest);
    let z_mod_n = reduce_mod_n(z_u);
    let bx_h1 = to_be_bytes(z_mod_n);
    let hlen = digest.len().max(20);
    let hmac_hash = match hash_alg {
        "SHA-1" | "SHA-256" | "SHA-384" | "SHA-512" => hash_alg,
        _ => "SHA-256",
    };

    // rfc 6979 deterministic nonce generation
    let mut v = vec![0x01u8; hlen];
    let mut k_hmac = vec![0x00u8; hlen];

    let mut msg = Vec::with_capacity(hlen + 1 + 64);
    msg.extend_from_slice(&v);
    msg.push(0x00);
    msg.extend_from_slice(d_bytes);
    msg.extend_from_slice(&bx_h1);
    k_hmac = super::subtle_hmac(hmac_hash, &k_hmac, &msg)?;
    v = super::subtle_hmac(hmac_hash, &k_hmac, &v)?;

    msg.clear();
    msg.extend_from_slice(&v);
    msg.push(0x01);
    msg.extend_from_slice(d_bytes);
    msg.extend_from_slice(&bx_h1);
    k_hmac = super::subtle_hmac(hmac_hash, &k_hmac, &msg)?;
    v = super::subtle_hmac(hmac_hash, &k_hmac, &v)?;

    let d_sc = Sc::from_u256(d_u);
    let z_sc = Sc::from_u256(z_mod_n);
    let base_g = JacobianPoint::generator();

    for _ in 0..128 {
        let mut t = Vec::with_capacity(hlen.max(32));
        while t.len() < 32 {
            v = super::subtle_hmac(hmac_hash, &k_hmac, &v)?;
            t.extend_from_slice(&v);
        }
        let mut kb = [0u8; 32];
        kb.copy_from_slice(&t[..32]);
        let k_u = from_be_bytes(&kb);
        if is_valid_scalar(k_u)
            && let Some((rx, _)) = scalar_mul(k_u, base_g).to_affine()
        {
            let r_u = reduce_mod_n(rx);
            if !is_zero(r_u) {
                let k_inv = Sc::from_u256(k_u).inv();
                let r_sc = Sc::from_u256(r_u);
                let s_sc = k_inv.mul(z_sc.add(r_sc.mul(d_sc)));
                let s_u = s_sc.to_u256();
                if !is_zero(s_u) {
                    let mut sig = [0u8; 64];
                    sig[..32].copy_from_slice(&to_be_bytes(r_u));
                    sig[32..].copy_from_slice(&to_be_bytes(s_u));
                    return Ok(sig);
                }
            }
        }
        msg.clear();
        msg.extend_from_slice(&v);
        msg.push(0x00);
        k_hmac = super::subtle_hmac(hmac_hash, &k_hmac, &msg)?;
        v = super::subtle_hmac(hmac_hash, &k_hmac, &v)?;
    }
    Err("ECDSA nonce generation failed".to_string())
}

#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn ecdsa_verify(pub_bytes: &[u8; 65], digest: &[u8], sig: &[u8]) -> bool {
    if sig.len() != 64 || pub_bytes[0] != 0x04 {
        return false;
    }
    let mut rb = [0u8; 32];
    let mut sb = [0u8; 32];
    rb.copy_from_slice(&sig[..32]);
    sb.copy_from_slice(&sig[32..]);
    let r_u = from_be_bytes(&rb);
    let s_u = from_be_bytes(&sb);
    if !is_valid_scalar(r_u) || !is_valid_scalar(s_u) {
        return false;
    }
    let mut qxb = [0u8; 32];
    let mut qyb = [0u8; 32];
    qxb.copy_from_slice(&pub_bytes[1..33]);
    qyb.copy_from_slice(&pub_bytes[33..65]);
    let qx = from_be_bytes(&qxb);
    let qy = from_be_bytes(&qyb);
    if !is_on_curve(qx, qy) {
        return false;
    }
    let z_sc = Sc::from_u256(reduce_mod_n(digest_to_scalar_int(digest)));
    let w = Sc::from_u256(s_u).inv();
    let u1 = z_sc.mul(w).to_u256();
    let u2 = Sc::from_u256(r_u).mul(w).to_u256();
    let q_pt = JacobianPoint::from_affine(Fe::from_u256(qx), Fe::from_u256(qy));
    let pt = scalar_mul(u1, JacobianPoint::generator()).add(scalar_mul(u2, q_pt));
    let Some((x, _)) = pt.to_affine() else {
        return false;
    };
    reduce_mod_n(x) == r_u
}

#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn ecdh_shared_secret(
    d_bytes: &[u8; 32],
    peer_pub: &[u8; 65],
) -> Result<[u8; 32], String> {
    let d = from_be_bytes(d_bytes);
    if !is_valid_scalar(d) {
        return Err("invalid P-256 private scalar".to_string());
    }
    let mut qxb = [0u8; 32];
    let mut qyb = [0u8; 32];
    qxb.copy_from_slice(&peer_pub[1..33]);
    qyb.copy_from_slice(&peer_pub[33..65]);
    let qx = from_be_bytes(&qxb);
    let qy = from_be_bytes(&qyb);
    if !is_on_curve(qx, qy) {
        return Err("ECDH peer public key is not on P-256".to_string());
    }
    let peer_pt = JacobianPoint::from_affine(Fe::from_u256(qx), Fe::from_u256(qy));
    let Some((sx, _)) = scalar_mul(d, peer_pt).to_affine() else {
        return Err("ECDH shared secret produced point at infinity".to_string());
    };
    Ok(to_be_bytes(sx))
}

// oid 1.2.840.10045.2.1 (ec public key)
const OID_EC_PUBLIC_KEY: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01];
// oid 1.2.840.10045.3.1.7 (prime256v1 / secp256r1)
const OID_PRIME256V1: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07];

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

fn der_ec_alg_id() -> Vec<u8> {
    let mut alg_body = Vec::with_capacity(20);
    der_push_tlv(&mut alg_body, 0x06, OID_EC_PUBLIC_KEY);
    der_push_tlv(&mut alg_body, 0x06, OID_PRIME256V1);
    let mut alg_seq = Vec::with_capacity(24);
    der_push_tlv(&mut alg_seq, 0x30, &alg_body);
    alg_seq
}

fn validate_ec_alg_id(alg_body: &[u8]) -> Result<(), String> {
    let (oid1, rest) = der_read_tlv(alg_body, 0x06)?;
    if oid1 != OID_EC_PUBLIC_KEY {
        return Err("DER AlgorithmIdentifier is not id-ecPublicKey".to_string());
    }
    let (oid2, tail) = der_read_tlv(rest, 0x06)?;
    if oid2 != OID_PRIME256V1 || !tail.is_empty() {
        return Err("DER AlgorithmIdentifier curve is not P-256".to_string());
    }
    Ok(())
}

#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn encode_spki(pub_bytes: &[u8; 65]) -> Vec<u8> {
    let mut body = der_ec_alg_id();
    let mut bits = Vec::with_capacity(66);
    bits.push(0x00);
    bits.extend_from_slice(pub_bytes);
    der_push_tlv(&mut body, 0x03, &bits);
    let mut out = Vec::with_capacity(body.len() + 4);
    der_push_tlv(&mut out, 0x30, &body);
    out
}

#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn decode_spki(der: &[u8]) -> Result<[u8; 65], String> {
    let (seq, trailing) = der_read_tlv(der, 0x30)?;
    if !trailing.is_empty() {
        return Err("trailing bytes after SPKI SEQUENCE".to_string());
    }
    let (alg_body, rest) = der_read_tlv(seq, 0x30)?;
    validate_ec_alg_id(alg_body)?;
    let (bits, tail) = der_read_tlv(rest, 0x03)?;
    if !tail.is_empty() || bits.is_empty() || bits[0] != 0x00 {
        return Err("invalid SPKI subjectPublicKey BIT STRING".to_string());
    }
    decode_public_point(&bits[1..])
}

#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn encode_pkcs8(d_bytes: &[u8; 32], pub_bytes: &[u8; 65]) -> Vec<u8> {
    let mut ec_priv_body = Vec::with_capacity(110);
    der_push_tlv(&mut ec_priv_body, 0x02, &[0x01]);
    der_push_tlv(&mut ec_priv_body, 0x04, d_bytes);
    let mut pub_bits = Vec::with_capacity(66);
    pub_bits.push(0x00);
    pub_bits.extend_from_slice(pub_bytes);
    let mut bit_tlv = Vec::with_capacity(68);
    der_push_tlv(&mut bit_tlv, 0x03, &pub_bits);
    der_push_tlv(&mut ec_priv_body, 0xa1, &bit_tlv);

    let mut ec_priv_seq = Vec::with_capacity(ec_priv_body.len() + 4);
    der_push_tlv(&mut ec_priv_seq, 0x30, &ec_priv_body);

    let mut p8_body = Vec::with_capacity(ec_priv_seq.len() + 32);
    der_push_tlv(&mut p8_body, 0x02, &[0x00]);
    p8_body.extend_from_slice(&der_ec_alg_id());
    der_push_tlv(&mut p8_body, 0x04, &ec_priv_seq);

    let mut out = Vec::with_capacity(p8_body.len() + 4);
    der_push_tlv(&mut out, 0x30, &p8_body);
    out
}

#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn decode_pkcs8(der: &[u8]) -> Result<([u8; 32], [u8; 65]), String> {
    let (seq, trailing) = der_read_tlv(der, 0x30)?;
    if !trailing.is_empty() {
        return Err("trailing bytes after PKCS#8 SEQUENCE".to_string());
    }
    let (ver, rest) = der_read_tlv(seq, 0x02)?;
    if ver != [0x00] {
        return Err("unsupported PKCS#8 version".to_string());
    }
    let (alg_body, rest) = der_read_tlv(rest, 0x30)?;
    validate_ec_alg_id(alg_body)?;
    let (priv_octets, _attrs) = der_read_tlv(rest, 0x04)?;
    let (ec_seq, ec_tail) = der_read_tlv(priv_octets, 0x30)?;
    if !ec_tail.is_empty() {
        return Err("trailing bytes after ECPrivateKey".to_string());
    }
    let (ec_ver, rest) = der_read_tlv(ec_seq, 0x02)?;
    if ec_ver != [0x01] {
        return Err("unsupported ECPrivateKey version".to_string());
    }
    let (d_slice, mut rest) = der_read_tlv(rest, 0x04)?;
    if d_slice.len() != 32 {
        return Err(format!(
            "P-256 ECPrivateKey privateKey must be 32 bytes, got {}",
            d_slice.len()
        ));
    }
    let mut d_bytes = [0u8; 32];
    d_bytes.copy_from_slice(d_slice);
    let derived_pub = public_from_private(&d_bytes)?;
    if !rest.is_empty() && rest[0] == 0xa0 {
        let (param_body, next) = der_read_tlv(rest, 0xa0)?;
        let (curve_oid, p_tail) = der_read_tlv(param_body, 0x06)?;
        if curve_oid != OID_PRIME256V1 || !p_tail.is_empty() {
            return Err("ECPrivateKey parameters curve does not match P-256".to_string());
        }
        rest = next;
    }
    if !rest.is_empty() && rest[0] == 0xa1 {
        let (pub_ctx, next) = der_read_tlv(rest, 0xa1)?;
        let (bits, b_tail) = der_read_tlv(pub_ctx, 0x03)?;
        if !b_tail.is_empty() || bits.is_empty() || bits[0] != 0x00 {
            return Err("invalid ECPrivateKey publicKey BIT STRING".to_string());
        }
        let embedded_pub = decode_public_point(&bits[1..])?;
        if embedded_pub != derived_pub {
            return Err("ECPrivateKey publicKey does not match private scalar".to_string());
        }
        rest = next;
    }
    if !rest.is_empty() {
        return Err("unexpected trailing field in ECPrivateKey".to_string());
    }
    Ok((d_bytes, derived_pub))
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
    fn p256_curve_laws_and_rfc6979_vectors() {
        assert!(is_on_curve(GX, GY));
        let base_g = JacobianPoint::generator();
        assert!(scalar_mul(N, base_g).is_infinity());
        let (nx, ny) = scalar_mul(sub_raw(N, ONE).0, base_g).to_affine().unwrap();
        assert_eq!(nx, GX);
        assert_eq!(ny, sub_mod(ZERO, GY, P));

        // rfc 6979 appendix a.2.5 p-256 + sha-256 test vectors
        let mut d = [0u8; 32];
        d.copy_from_slice(&hex_decode(
            "c9afa9d845ba75166b5c215767b1d6934e50c3db36e89b127b8a622b120f6721",
        ));
        let pub_pt = public_from_private(&d).unwrap();
        assert_eq!(
            &pub_pt[1..33],
            &hex_decode("60fed4ba255a9d31c961eb74c6356d68c049b8923b61fa6ce669622e60f29fb6")[..]
        );
        assert_eq!(
            &pub_pt[33..65],
            &hex_decode("7903fe1008b8bc99a41ae9e95628bc64f2f1b20c2d7e9f5177a3c294d4462299")[..]
        );

        let digest_sample = super::super::subtle_digest("SHA-256", b"sample").unwrap();
        let sig_sample = ecdsa_sign(&d, "SHA-256", &digest_sample).unwrap();
        assert_eq!(
            &sig_sample[..32],
            &hex_decode("efd48b2aacb6a8fd1140dd9cd45e81d69d2c877b56aaf991c34d0ea84eaf3716")[..]
        );
        assert_eq!(
            &sig_sample[32..],
            &hex_decode("f7cb1c942d657c41d436c7a1b6e29f65f3e900dbb9aff4064dc4ab2f843acda8")[..]
        );
        assert!(ecdsa_verify(&pub_pt, &digest_sample, &sig_sample));

        let digest_test = super::super::subtle_digest("SHA-256", b"test").unwrap();
        let sig_test = ecdsa_sign(&d, "SHA-256", &digest_test).unwrap();
        assert_eq!(
            &sig_test[..32],
            &hex_decode("f1abb023518351cd71d881567b1ea663ed3efcf6c5132b354f28d3b0b7d38367")[..]
        );
        assert_eq!(
            &sig_test[32..],
            &hex_decode("019f4113742a2b14bd25926b49c649155f267e60d3814b4c0cc84250e46f0083")[..]
        );
        assert!(ecdsa_verify(&pub_pt, &digest_test, &sig_test));
        assert!(!ecdsa_verify(&pub_pt, &digest_sample, &sig_test));

        // compressed point, spki, and pkcs8 roundtrips
        let mut comp = [0u8; 33];
        comp[0] = if (pub_pt[64] & 1) == 1 { 0x03 } else { 0x02 };
        comp[1..].copy_from_slice(&pub_pt[1..33]);
        assert_eq!(decode_public_point(&comp).unwrap(), pub_pt);
        let spki = encode_spki(&pub_pt);
        assert_eq!(decode_spki(&spki).unwrap(), pub_pt);
        let pkcs8 = encode_pkcs8(&d, &pub_pt);
        assert_eq!(decode_pkcs8(&pkcs8).unwrap(), (d, pub_pt));
    }

    #[test]
    fn p256_ecdh_nist_cavp_vector() {
        // rfc 5903 section 8.1 (ecp-256 ike group 19)
        let mut di = [0u8; 32];
        di.copy_from_slice(&hex_decode(
            "c88f01f510d9ac3f70a292daa2316de544e9aab8afe84049c62a9c57862d1433",
        ));
        let mut dr = [0u8; 32];
        dr.copy_from_slice(&hex_decode(
            "c6ef9c5d78ae012a011164acb397ce2088685d8f06bf9be0b283ab46476bee53",
        ));
        let pub_i = public_from_private(&di).unwrap();
        let pub_r = public_from_private(&dr).unwrap();
        let shared_ir = ecdh_shared_secret(&di, &pub_r).unwrap();
        let shared_ri = ecdh_shared_secret(&dr, &pub_i).unwrap();
        let expected =
            hex_decode("d6840f6b42f6edafd13116e0e12565202fef8e9ece7dce03812464d04b9442de");
        assert_eq!(&shared_ir[..], &expected[..]);
        assert_eq!(&shared_ri[..], &expected[..]);
    }
}
