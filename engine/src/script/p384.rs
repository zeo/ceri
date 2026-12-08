// pure-rust nist p-384 (secp384r1) arithmetic, ecdsa (rfc 6979), ecdh, and spki/pkcs8 der

type U384 = [u64; 6];

const P: U384 = [
    0x0000_0000_ffff_ffff,
    0xffff_ffff_0000_0000,
    0xffff_ffff_ffff_fffe,
    0xffff_ffff_ffff_ffff,
    0xffff_ffff_ffff_ffff,
    0xffff_ffff_ffff_ffff,
];
const N: U384 = [
    0xecec_196a_ccc5_2973,
    0x581a_0db2_48b0_a77a,
    0xc763_4d81_f437_2ddf,
    0xffff_ffff_ffff_ffff,
    0xffff_ffff_ffff_ffff,
    0xffff_ffff_ffff_ffff,
];
const B: U384 = [
    0x2a85_c8ed_d3ec_2aef,
    0xc656_398d_8a2e_d19d,
    0x0314_088f_5013_875a,
    0x181d_9c6e_fe81_4112,
    0x988e_056b_e3f8_2d19,
    0xb331_2fa7_e23e_e7e4,
];
const GX: U384 = [
    0x3a54_5e38_7276_0ab7,
    0x5502_f25d_bf55_296c,
    0x59f7_41e0_8254_2a38,
    0x6e1d_3b62_8ba7_9b98,
    0x8eb1_c71e_f320_ad74,
    0xaa87_ca22_be8b_0537,
];
const GY: U384 = [
    0x7a43_1d7c_90ea_0e5f,
    0x0a60_b1ce_1d7e_819d,
    0xe9da_3113_b5f0_b8c0,
    0xf8f4_1dbd_289a_147c,
    0x5d9e_98bf_9292_dc29,
    0x3617_de4a_9626_2c6f,
];

const P_R2: U384 = [
    0xffff_fffe_0000_0001,
    0x0000_0002_0000_0000,
    0xffff_fffe_0000_0000,
    0x0000_0002_0000_0000,
    0x0000_0000_0000_0001,
    0x0000_0000_0000_0000,
];
const P_ONE: U384 = [
    0xffff_ffff_0000_0001,
    0x0000_0000_ffff_ffff,
    0x0000_0000_0000_0001,
    0x0000_0000_0000_0000,
    0x0000_0000_0000_0000,
    0x0000_0000_0000_0000,
];
const N_R2: U384 = [
    0x2d31_9b24_19b4_09a9,
    0xff3d_81e5_df1a_a419,
    0xbc3e_483a_fcb8_2947,
    0xd40d_4917_4aab_1cc5,
    0x3fb0_5b7a_2826_6895,
    0x0c84_ee01_2b39_bf21,
];
const N_ONE: U384 = [
    0x1313_e695_333a_d68d,
    0xa7e5_f24d_b74f_5885,
    0x389c_b27e_0bc8_d220,
    0x0000_0000_0000_0000,
    0x0000_0000_0000_0000,
    0x0000_0000_0000_0000,
];
const P_INV: u64 = 0x1_0000_0001;
const N_INV: u64 = 0x6ed4_6089_e88f_dc45;

const P_MINUS_2: U384 = [P[0] - 2, P[1], P[2], P[3], P[4], P[5]];
const N_MINUS_2: U384 = [N[0] - 2, N[1], N[2], N[3], N[4], N[5]];
const P_PLUS_1_DIV_4: U384 = [
    0x0000_0000_4000_0000,
    0xbfff_ffff_c000_0000,
    0xffff_ffff_ffff_ffff,
    0xffff_ffff_ffff_ffff,
    0xffff_ffff_ffff_ffff,
    0x3fff_ffff_ffff_ffff,
];

const ZERO: U384 = [0; 6];
const ONE: U384 = [1, 0, 0, 0, 0, 0];

const OID_EC_PUBLIC_KEY: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01];
const OID_SECP384R1: &[u8] = &[0x2b, 0x81, 0x04, 0x00, 0x22];

#[inline]
fn is_zero(a: &U384) -> bool {
    (a[0] | a[1] | a[2] | a[3] | a[4] | a[5]) == 0
}

#[inline]
fn ct_eq(a: &U384, b: &U384) -> bool {
    ((a[0] ^ b[0]) | (a[1] ^ b[1]) | (a[2] ^ b[2]) | (a[3] ^ b[3]) | (a[4] ^ b[4]) | (a[5] ^ b[5]))
        == 0
}

#[inline]
fn ct_select_limbs(a: &U384, b: &U384, pick_b: bool) -> U384 {
    let mask = (pick_b as u64).wrapping_neg();
    let inv = !mask;
    [
        (a[0] & inv) | (b[0] & mask),
        (a[1] & inv) | (b[1] & mask),
        (a[2] & inv) | (b[2] & mask),
        (a[3] & inv) | (b[3] & mask),
        (a[4] & inv) | (b[4] & mask),
        (a[5] & inv) | (b[5] & mask),
    ]
}

#[inline]
fn add_raw(a: &U384, b: &U384) -> (U384, u64) {
    let mut out = [0u64; 6];
    let mut carry = 0u128;
    for i in 0..6 {
        let sum = (a[i] as u128) + (b[i] as u128) + carry;
        out[i] = sum as u64;
        carry = sum >> 64;
    }
    (out, carry as u64)
}

#[inline]
fn sub_raw(a: &U384, b: &U384) -> (U384, u64) {
    let mut out = [0u64; 6];
    let mut borrow = 0i128;
    for i in 0..6 {
        let diff = (a[i] as i128) - (b[i] as i128) - borrow;
        if diff < 0 {
            out[i] = (diff + (1i128 << 64)) as u64;
            borrow = 1;
        } else {
            out[i] = diff as u64;
            borrow = 0;
        }
    }
    (out, borrow as u64)
}

#[inline]
fn ct_lt(a: &U384, b: &U384) -> bool {
    sub_raw(a, b).1 != 0
}

#[inline]
fn add_mod(a: &U384, b: &U384, m: &U384) -> U384 {
    let (sum, carry) = add_raw(a, b);
    let (sub, borrow) = sub_raw(&sum, m);
    ct_select_limbs(&sum, &sub, (carry | (borrow ^ 1)) != 0)
}

#[inline]
fn sub_mod(a: &U384, b: &U384, m: &U384) -> U384 {
    let (diff, borrow) = sub_raw(a, b);
    let (added, _) = add_raw(&diff, m);
    ct_select_limbs(&diff, &added, borrow != 0)
}

#[cfg_attr(debug_assertions, inline(never))]
fn mont_mul(a: &U384, b: &U384, m: &U384, inv_neg: u64) -> U384 {
    let mut t = [0u64; 7];
    let mut c2 = 0u64;
    for &ai in a {
        let mut c = 0u128;
        for j in 0..6 {
            let sum = (t[j] as u128) + (ai as u128) * (b[j] as u128) + c;
            t[j] = sum as u64;
            c = sum >> 64;
        }
        let sum6 = (t[6] as u128) + c + (c2 as u128);
        t[6] = sum6 as u64;
        c2 = (sum6 >> 64) as u64;

        let k = t[0].wrapping_mul(inv_neg);
        let mut c = ((t[0] as u128) + (k as u128) * (m[0] as u128)) >> 64;
        for j in 1..6 {
            let sum = (t[j] as u128) + (k as u128) * (m[j] as u128) + c;
            t[j - 1] = sum as u64;
            c = sum >> 64;
        }
        let sum6 = (t[6] as u128) + c;
        t[5] = sum6 as u64;
        let sum7 = (c2 as u128) + (sum6 >> 64);
        t[6] = sum7 as u64;
        c2 = (sum7 >> 64) as u64;
    }
    let res = [t[0], t[1], t[2], t[3], t[4], t[5]];
    let (sub, borrow) = sub_raw(&res, m);
    ct_select_limbs(&res, &sub, (t[6] | (borrow ^ 1)) != 0)
}

#[inline]
fn fp_add(a: &U384, b: &U384) -> U384 {
    add_mod(a, b, &P)
}

#[inline]
fn fp_sub(a: &U384, b: &U384) -> U384 {
    sub_mod(a, b, &P)
}

#[inline]
fn fp_mul(a: &U384, b: &U384) -> U384 {
    mont_mul(a, b, &P, P_INV)
}

#[inline]
fn fp_sqr(a: &U384) -> U384 {
    mont_mul(a, a, &P, P_INV)
}

#[inline]
fn fp_mul3(a: &U384) -> U384 {
    fp_add(&fp_add(a, a), a)
}

#[inline]
fn fp_mul4(a: &U384) -> U384 {
    let a2 = fp_add(a, a);
    fp_add(&a2, &a2)
}

#[inline]
fn fp_mul8(a: &U384) -> U384 {
    let a4 = fp_mul4(a);
    fp_add(&a4, &a4)
}

#[inline]
fn to_mont_p(a: &U384) -> U384 {
    fp_mul(a, &P_R2)
}

#[inline]
fn from_mont_p(a: &U384) -> U384 {
    fp_mul(a, &ONE)
}

#[cfg_attr(debug_assertions, inline(never))]
fn fp_pow(base: &U384, exp: &U384) -> U384 {
    let mut acc = P_ONE;
    for limb in exp.iter().rev() {
        for bit in (0..64).rev() {
            acc = fp_sqr(&acc);
            let prod = fp_mul(&acc, base);
            let set = ((limb >> bit) & 1) != 0;
            acc = ct_select_limbs(&acc, &prod, set);
        }
    }
    acc
}

fn fp_inv(a: &U384) -> U384 {
    fp_pow(a, &P_MINUS_2)
}

fn fp_sqrt(a: &U384) -> (U384, bool) {
    let root = fp_pow(a, &P_PLUS_1_DIV_4);
    let ok = ct_eq(&fp_sqr(&root), a);
    (root, ok)
}

#[inline]
fn fn_add(a: &U384, b: &U384) -> U384 {
    add_mod(a, b, &N)
}

#[inline]
fn fn_mul(a: &U384, b: &U384) -> U384 {
    mont_mul(a, b, &N, N_INV)
}

#[inline]
fn to_mont_n(a: &U384) -> U384 {
    fn_mul(a, &N_R2)
}

#[inline]
fn from_mont_n(a: &U384) -> U384 {
    fn_mul(a, &ONE)
}

#[cfg_attr(debug_assertions, inline(never))]
fn fn_inv(a: &U384) -> U384 {
    let mut acc = N_ONE;
    for limb in N_MINUS_2.iter().rev() {
        for bit in (0..64).rev() {
            acc = fn_mul(&acc, &acc);
            let prod = fn_mul(&acc, a);
            let set = ((limb >> bit) & 1) != 0;
            acc = ct_select_limbs(&acc, &prod, set);
        }
    }
    acc
}

// n > 2^383 so any 384-bit limb array requires at most one subtraction to enter [0, n - 1]
#[inline]
fn reduce_n(a: &U384) -> U384 {
    let (sub, borrow) = sub_raw(a, &N);
    ct_select_limbs(a, &sub, borrow == 0)
}

fn from_be_bytes(bytes: &[u8; 48]) -> U384 {
    let mut out = [0u64; 6];
    let (chunks, _) = bytes.as_chunks::<8>();
    for (i, chunk) in chunks.iter().rev().enumerate() {
        out[i] = u64::from_be_bytes(*chunk);
    }
    out
}

fn to_be_bytes(a: &U384) -> [u8; 48] {
    let mut out = [0u8; 48];
    for i in 0..6 {
        let be = a[5 - i].to_be_bytes();
        out[i * 8..(i + 1) * 8].copy_from_slice(&be);
    }
    out
}

#[derive(Clone, Copy)]
struct JacobianPoint {
    x: U384,
    y: U384,
    z: U384,
}

impl JacobianPoint {
    const INF: Self = Self {
        x: P_ONE,
        y: P_ONE,
        z: ZERO,
    };

    #[inline]
    fn is_inf(&self) -> bool {
        is_zero(&self.z)
    }

    #[inline]
    fn ct_select(a: &Self, b: &Self, pick_b: bool) -> Self {
        Self {
            x: ct_select_limbs(&a.x, &b.x, pick_b),
            y: ct_select_limbs(&a.y, &b.y, pick_b),
            z: ct_select_limbs(&a.z, &b.z, pick_b),
        }
    }

    fn generator() -> Self {
        Self {
            x: to_mont_p(&GX),
            y: to_mont_p(&GY),
            z: P_ONE,
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn double(&self) -> Self {
        let delta = fp_sqr(&self.z);
        let gamma = fp_sqr(&self.y);
        let beta = fp_mul(&self.x, &gamma);
        let x_minus_d = fp_sub(&self.x, &delta);
        let x_plus_d = fp_add(&self.x, &delta);
        let alpha = fp_mul3(&fp_mul(&x_minus_d, &x_plus_d));
        let beta4 = fp_mul4(&beta);
        let beta8 = fp_add(&beta4, &beta4);
        let x3 = fp_sub(&fp_sqr(&alpha), &beta8);
        let z3 = fp_sub(&fp_sub(&fp_sqr(&fp_add(&self.y, &self.z)), &gamma), &delta);
        let gamma2 = fp_sqr(&gamma);
        let gamma8 = fp_mul8(&gamma2);
        let y3 = fp_sub(&fp_mul(&alpha, &fp_sub(&beta4, &x3)), &gamma8);
        let out = Self {
            x: x3,
            y: y3,
            z: z3,
        };
        let inf = self.is_inf() | is_zero(&self.y);
        Self::ct_select(&out, &Self::INF, inf)
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn add(&self, other: &Self) -> Self {
        let z1z1 = fp_sqr(&self.z);
        let z2z2 = fp_sqr(&other.z);
        let u1 = fp_mul(&self.x, &z2z2);
        let u2 = fp_mul(&other.x, &z1z1);
        let s1 = fp_mul(&self.y, &fp_mul(&other.z, &z2z2));
        let s2 = fp_mul(&other.y, &fp_mul(&self.z, &z1z1));
        let h = fp_sub(&u2, &u1);
        let s_diff = fp_sub(&s2, &s1);
        let i = fp_sqr(&fp_add(&h, &h));
        let j = fp_mul(&h, &i);
        let r = fp_add(&s_diff, &s_diff);
        let v = fp_mul(&u1, &i);
        let x3 = fp_sub(&fp_sub(&fp_sqr(&r), &j), &fp_add(&v, &v));
        let y3 = fp_sub(
            &fp_mul(&r, &fp_sub(&v, &x3)),
            &fp_mul(&fp_add(&s1, &s1), &j),
        );
        let z3 = fp_mul(
            &fp_sub(&fp_sub(&fp_sqr(&fp_add(&self.z, &other.z)), &z1z1), &z2z2),
            &h,
        );
        let sum = Self {
            x: x3,
            y: y3,
            z: z3,
        };

        let dbl = self.double();
        let h_zero = is_zero(&h);
        let s_zero = is_zero(&s_diff);
        let same = h_zero & s_zero;
        let opp = h_zero & !s_zero;

        let mut out = Self::ct_select(&sum, &dbl, same);
        out = Self::ct_select(&out, &Self::INF, opp);
        out = Self::ct_select(&out, other, self.is_inf());
        Self::ct_select(&out, self, other.is_inf())
    }

    fn into_affine(self) -> Option<(U384, U384)> {
        if self.is_inf() {
            return None;
        }
        let z_inv = fp_inv(&self.z);
        let z_inv2 = fp_sqr(&z_inv);
        let z_inv3 = fp_mul(&z_inv2, &z_inv);
        let x = from_mont_p(&fp_mul(&self.x, &z_inv2));
        let y = from_mont_p(&fp_mul(&self.y, &z_inv3));
        Some((x, y))
    }

    fn into_affine_x(self) -> Option<U384> {
        if self.is_inf() {
            return None;
        }
        let z_inv = fp_inv(&self.z);
        let z_inv2 = fp_sqr(&z_inv);
        Some(from_mont_p(&fp_mul(&self.x, &z_inv2)))
    }
}

#[cfg_attr(debug_assertions, inline(never))]
fn scalar_mul_ct(point: &JacobianPoint, scalar: &[u8; 48]) -> JacobianPoint {
    let mut table = [JacobianPoint::INF; 16];
    table[1] = *point;
    for i in 2..16 {
        table[i] = if i % 2 == 0 {
            table[i / 2].double()
        } else {
            table[i - 1].add(point)
        };
    }

    let mut acc = JacobianPoint::INF;
    for &byte in scalar {
        for shift in [4u8, 0u8] {
            acc = acc.double().double().double().double();
            let nibble = ((byte >> shift) & 0x0f) as usize;
            let mut chosen = JacobianPoint::INF;
            for (idx, entry) in table.iter().enumerate() {
                chosen = JacobianPoint::ct_select(&chosen, entry, idx == nibble);
            }
            acc = acc.add(&chosen);
        }
    }
    acc
}

fn on_curve(x_mont: &U384, y_mont: &U384) -> bool {
    let lhs = fp_sqr(y_mont);
    let x2 = fp_sqr(x_mont);
    let x3 = fp_mul(&x2, x_mont);
    let three_x = fp_mul3(x_mont);
    let b_mont = to_mont_p(&B);
    let rhs = fp_add(&fp_sub(&x3, &three_x), &b_mont);
    ct_eq(&lhs, &rhs)
}

fn encode_uncompressed(x: &U384, y: &U384) -> [u8; 97] {
    let mut out = [0u8; 97];
    out[0] = 0x04;
    out[1..49].copy_from_slice(&to_be_bytes(x));
    out[49..97].copy_from_slice(&to_be_bytes(y));
    out
}

fn validate_scalar(d_bytes: &[u8; 48]) -> Result<U384, String> {
    let d = from_be_bytes(d_bytes);
    if is_zero(&d) || !ct_lt(&d, &N) {
        return Err("P-384 private scalar out of range [1, n-1]".to_string());
    }
    Ok(d)
}

#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn decode_public_point(bytes: &[u8]) -> Result<[u8; 97], String> {
    match bytes.len() {
        97 if bytes[0] == 0x04 => {
            let x = from_be_bytes(bytes[1..49].try_into().expect("48-byte x"));
            let y = from_be_bytes(bytes[49..97].try_into().expect("48-byte y"));
            if !ct_lt(&x, &P) || !ct_lt(&y, &P) {
                return Err("P-384 point coordinate >= p".to_string());
            }
            let xm = to_mont_p(&x);
            let ym = to_mont_p(&y);
            if !on_curve(&xm, &ym) {
                return Err("P-384 public point is not on secp384r1".to_string());
            }
            let mut out = [0u8; 97];
            out.copy_from_slice(bytes);
            Ok(out)
        }
        49 if bytes[0] == 0x02 || bytes[0] == 0x03 => {
            let x = from_be_bytes(bytes[1..49].try_into().expect("48-byte x"));
            if !ct_lt(&x, &P) {
                return Err("P-384 compressed point x >= p".to_string());
            }
            let xm = to_mont_p(&x);
            let x2 = fp_sqr(&xm);
            let x3 = fp_mul(&x2, &xm);
            let rhs = fp_add(&fp_sub(&x3, &fp_mul3(&xm)), &to_mont_p(&B));
            let (ym_cand, ok) = fp_sqrt(&rhs);
            if !ok {
                return Err("P-384 compressed point has no y on secp384r1".to_string());
            }
            let mut y = from_mont_p(&ym_cand);
            let want_odd = bytes[0] == 0x03;
            if (y[0] & 1 == 1) != want_odd {
                y = sub_raw(&P, &y).0;
            }
            Ok(encode_uncompressed(&x, &y))
        }
        _ => Err(format!(
            "P-384 public key must be 97-byte uncompressed or 49-byte compressed SEC1, got {} bytes",
            bytes.len()
        )),
    }
}

#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn public_from_private(d_bytes: &[u8; 48]) -> Result<[u8; 97], String> {
    validate_scalar(d_bytes)?;
    let pt = scalar_mul_ct(&JacobianPoint::generator(), d_bytes);
    let (x, y) = pt
        .into_affine()
        .ok_or_else(|| "P-384 scalar produced point at infinity".to_string())?;
    Ok(encode_uncompressed(&x, &y))
}

#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn generate_keypair() -> Result<([u8; 48], [u8; 97]), String> {
    let mut d_bytes = [0u8; 48];
    for _ in 0..64 {
        super::fill_random(&mut d_bytes).map_err(|e| e.to_string())?;
        let d = from_be_bytes(&d_bytes);
        if !is_zero(&d) && ct_lt(&d, &N) {
            let pub_pt = public_from_private(&d_bytes)?;
            return Ok((d_bytes, pub_pt));
        }
    }
    Err("failed to generate valid P-384 private scalar".to_string())
}

// rfc 6979 section 2.3.2 bits2int followed by reduction mod n for secp384r1 (qlen = 384)
fn digest_to_scalar_mod_n(digest: &[u8]) -> U384 {
    let mut buf = [0u8; 48];
    if digest.len() >= 48 {
        buf.copy_from_slice(&digest[..48]);
    } else {
        buf[48 - digest.len()..].copy_from_slice(digest);
    }
    reduce_n(&from_be_bytes(&buf))
}

#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn ecdsa_sign(
    d_bytes: &[u8; 48],
    hash_alg: &str,
    digest: &[u8],
) -> Result<Vec<u8>, String> {
    let d = validate_scalar(d_bytes)?;
    let (hmac_hash, hlen) = match hash_alg {
        "SHA-1" => ("SHA-1", 20usize),
        "SHA-256" => ("SHA-256", 32usize),
        "SHA-384" => ("SHA-384", 48usize),
        "SHA-512" => ("SHA-512", 64usize),
        other => return Err(format!("unsupported ECDSA hash '{other}'")),
    };
    let h1 = digest_to_scalar_mod_n(digest);
    let h1_bytes = to_be_bytes(&h1);
    let d_mont = to_mont_n(&d);
    let h1_mont = to_mont_n(&h1);

    let mut k_hmac = vec![0x00u8; hlen];
    let mut v = vec![0x01u8; hlen];
    let mut msg = Vec::with_capacity(hlen + 1 + 96);
    msg.extend_from_slice(&v);
    msg.push(0x00);
    msg.extend_from_slice(d_bytes);
    msg.extend_from_slice(&h1_bytes);
    k_hmac = super::subtle_hmac(hmac_hash, &k_hmac, &msg)?;
    v = super::subtle_hmac(hmac_hash, &k_hmac, &v)?;

    msg.clear();
    msg.extend_from_slice(&v);
    msg.push(0x01);
    msg.extend_from_slice(d_bytes);
    msg.extend_from_slice(&h1_bytes);
    k_hmac = super::subtle_hmac(hmac_hash, &k_hmac, &msg)?;
    v = super::subtle_hmac(hmac_hash, &k_hmac, &v)?;

    let g = JacobianPoint::generator();
    for _ in 0..1000 {
        let mut t = Vec::with_capacity(64);
        while t.len() < 48 {
            v = super::subtle_hmac(hmac_hash, &k_hmac, &v)?;
            t.extend_from_slice(&v);
        }
        let k_bytes: [u8; 48] = t[..48].try_into().expect("48-byte k");
        let k = from_be_bytes(&k_bytes);
        if !is_zero(&k)
            && ct_lt(&k, &N)
            && let Some(rx) = scalar_mul_ct(&g, &k_bytes).into_affine_x()
        {
            let r = reduce_n(&rx);
            if !is_zero(&r) {
                let k_inv = fn_inv(&to_mont_n(&k));
                let r_mont = to_mont_n(&r);
                let s_mont = fn_mul(&k_inv, &fn_add(&h1_mont, &fn_mul(&r_mont, &d_mont)));
                let s = from_mont_n(&s_mont);
                if !is_zero(&s) {
                    let mut sig = Vec::with_capacity(96);
                    sig.extend_from_slice(&to_be_bytes(&r));
                    sig.extend_from_slice(&to_be_bytes(&s));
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
    Err("ECDSA signing failed to find valid nonce".to_string())
}

#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn ecdsa_verify(pub_bytes: &[u8; 97], digest: &[u8], sig: &[u8]) -> bool {
    if sig.len() != 96 {
        return false;
    }
    let r = from_be_bytes(sig[0..48].try_into().expect("48-byte r"));
    let s = from_be_bytes(sig[48..96].try_into().expect("48-byte s"));
    if is_zero(&r) || !ct_lt(&r, &N) || is_zero(&s) || !ct_lt(&s, &N) {
        return false;
    }
    let Ok(canonical) = decode_public_point(pub_bytes) else {
        return false;
    };
    let qx = from_be_bytes(canonical[1..49].try_into().expect("48-byte qx"));
    let qy = from_be_bytes(canonical[49..97].try_into().expect("48-byte qy"));
    let q = JacobianPoint {
        x: to_mont_p(&qx),
        y: to_mont_p(&qy),
        z: P_ONE,
    };

    let e = digest_to_scalar_mod_n(digest);
    let w = fn_inv(&to_mont_n(&s));
    let u1 = to_be_bytes(&from_mont_n(&fn_mul(&to_mont_n(&e), &w)));
    let u2 = to_be_bytes(&from_mont_n(&fn_mul(&to_mont_n(&r), &w)));

    let p1 = scalar_mul_ct(&JacobianPoint::generator(), &u1);
    let p2 = scalar_mul_ct(&q, &u2);
    let sum = p1.add(&p2);
    let Some(vx) = sum.into_affine_x() else {
        return false;
    };
    let v = reduce_n(&vx);
    ct_eq(&v, &r)
}

#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn ecdh_shared_secret(
    d_bytes: &[u8; 48],
    pub_bytes: &[u8; 97],
) -> Result<[u8; 48], String> {
    validate_scalar(d_bytes)?;
    let canonical = decode_public_point(pub_bytes)?;
    let qx = from_be_bytes(canonical[1..49].try_into().expect("48-byte qx"));
    let qy = from_be_bytes(canonical[49..97].try_into().expect("48-byte qy"));
    let q = JacobianPoint {
        x: to_mont_p(&qx),
        y: to_mont_p(&qy),
        z: P_ONE,
    };
    let Some(shared_x) = scalar_mul_ct(&q, d_bytes).into_affine_x() else {
        return Err("ECDH shared point is at infinity".to_string());
    };
    Ok(to_be_bytes(&shared_x))
}

fn write_der_len(out: &mut Vec<u8>, len: usize) {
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
}

fn push_tlv(out: &mut Vec<u8>, tag: u8, payload: &[u8]) {
    out.push(tag);
    write_der_len(out, payload.len());
    out.extend_from_slice(payload);
}

fn read_tlv(data: &[u8], expected_tag: u8) -> Result<(&[u8], &[u8]), String> {
    let (&tag, rest) = data
        .split_first()
        .ok_or_else(|| "unexpected end of DER input".to_string())?;
    if tag != expected_tag {
        return Err(format!(
            "expected DER tag 0x{expected_tag:02x}, got 0x{tag:02x}"
        ));
    }
    let (&len_byte, after_len_byte) = rest
        .split_first()
        .ok_or_else(|| "truncated DER length".to_string())?;
    let (len, body_start) = if len_byte < 0x80 {
        (len_byte as usize, after_len_byte)
    } else {
        let count = (len_byte & 0x7f) as usize;
        if count == 0 || count > 2 || after_len_byte.len() < count {
            return Err("invalid DER length encoding".to_string());
        }
        let mut val = 0usize;
        for &b in &after_len_byte[..count] {
            val = (val << 8) | (b as usize);
        }
        // reject non-canonical multi-byte DER lengths per x.690
        if val < 0x80 || (count == 2 && after_len_byte[0] == 0) {
            return Err("non-canonical DER length".to_string());
        }
        (val, &after_len_byte[count..])
    };
    if body_start.len() < len {
        return Err("truncated DER value".to_string());
    }
    Ok((&body_start[..len], &body_start[len..]))
}

fn expect_ec_p384_alg_id(alg_bytes: &[u8]) -> Result<(), String> {
    let (oid1, rest) = read_tlv(alg_bytes, 0x06)?;
    if oid1 != OID_EC_PUBLIC_KEY {
        return Err("DER AlgorithmIdentifier is not id-ecPublicKey".to_string());
    }
    let (oid2, trail) = read_tlv(rest, 0x06)?;
    if oid2 != OID_SECP384R1 || !trail.is_empty() {
        return Err("DER namedCurve OID is not secp384r1".to_string());
    }
    Ok(())
}

#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn encode_spki(pub_bytes: &[u8; 97]) -> Vec<u8> {
    let mut alg = Vec::with_capacity(18);
    push_tlv(&mut alg, 0x06, OID_EC_PUBLIC_KEY);
    push_tlv(&mut alg, 0x06, OID_SECP384R1);

    let mut bit_str = Vec::with_capacity(98);
    bit_str.push(0x00);
    bit_str.extend_from_slice(pub_bytes);

    let mut body = Vec::with_capacity(118);
    push_tlv(&mut body, 0x30, &alg);
    push_tlv(&mut body, 0x03, &bit_str);

    let mut out = Vec::with_capacity(120);
    push_tlv(&mut out, 0x30, &body);
    out
}

#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn decode_spki(der: &[u8]) -> Result<[u8; 97], String> {
    let (seq, trail) = read_tlv(der, 0x30)?;
    if !trail.is_empty() {
        return Err("trailing bytes after SPKI SEQUENCE".to_string());
    }
    let (alg_bytes, rest) = read_tlv(seq, 0x30)?;
    expect_ec_p384_alg_id(alg_bytes)?;
    let (bit_str, rest) = read_tlv(rest, 0x03)?;
    if !rest.is_empty() || bit_str.is_empty() || bit_str[0] != 0x00 {
        return Err("invalid SPKI subjectPublicKey BIT STRING".to_string());
    }
    decode_public_point(&bit_str[1..])
}

#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn encode_pkcs8(d_bytes: &[u8; 48], pub_bytes: &[u8; 97]) -> Vec<u8> {
    let mut ec_priv = Vec::with_capacity(155);
    push_tlv(&mut ec_priv, 0x02, &[0x01]);
    push_tlv(&mut ec_priv, 0x04, d_bytes);

    let mut bit_str = Vec::with_capacity(98);
    bit_str.push(0x00);
    bit_str.extend_from_slice(pub_bytes);
    let mut bit_tlv = Vec::with_capacity(100);
    push_tlv(&mut bit_tlv, 0x03, &bit_str);
    push_tlv(&mut ec_priv, 0xa1, &bit_tlv);

    let mut inner_seq = Vec::with_capacity(159);
    push_tlv(&mut inner_seq, 0x30, &ec_priv);

    let mut alg = Vec::with_capacity(18);
    push_tlv(&mut alg, 0x06, OID_EC_PUBLIC_KEY);
    push_tlv(&mut alg, 0x06, OID_SECP384R1);

    let mut body = Vec::with_capacity(182);
    push_tlv(&mut body, 0x02, &[0x00]);
    push_tlv(&mut body, 0x30, &alg);
    push_tlv(&mut body, 0x04, &inner_seq);

    let mut out = Vec::with_capacity(185);
    push_tlv(&mut out, 0x30, &body);
    out
}

#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn decode_pkcs8(der: &[u8]) -> Result<([u8; 48], [u8; 97]), String> {
    let (seq, trail) = read_tlv(der, 0x30)?;
    if !trail.is_empty() {
        return Err("trailing bytes after PKCS8 SEQUENCE".to_string());
    }
    let (version, rest) = read_tlv(seq, 0x02)?;
    if version != [0x00] {
        return Err("PKCS8 PrivateKeyInfo version must be 0".to_string());
    }
    let (alg_bytes, rest) = read_tlv(rest, 0x30)?;
    expect_ec_p384_alg_id(alg_bytes)?;
    let (priv_oct, rest) = read_tlv(rest, 0x04)?;
    if !rest.is_empty() {
        return Err("trailing bytes in PKCS8 PrivateKeyInfo".to_string());
    }

    let (ec_seq, ec_trail) = read_tlv(priv_oct, 0x30)?;
    if !ec_trail.is_empty() {
        return Err("trailing bytes after ECPrivateKey SEQUENCE".to_string());
    }
    let (ec_ver, mut rest) = read_tlv(ec_seq, 0x02)?;
    if ec_ver != [0x01] {
        return Err("ECPrivateKey version must be 1".to_string());
    }
    let (d_slice, after_d) = read_tlv(rest, 0x04)?;
    if d_slice.len() != 48 {
        return Err(format!(
            "P-384 privateKey must be 48 bytes, got {}",
            d_slice.len()
        ));
    }
    let d_bytes: [u8; 48] = d_slice.try_into().expect("48-byte d");
    let derived_pub = public_from_private(&d_bytes)?;
    rest = after_d;

    if rest.first() == Some(&0xa0) {
        let (curve_tag, next) = read_tlv(rest, 0xa0)?;
        let (oid, oid_trail) = read_tlv(curve_tag, 0x06)?;
        if oid != OID_SECP384R1 || !oid_trail.is_empty() {
            return Err("ECPrivateKey parameters OID is not secp384r1".to_string());
        }
        rest = next;
    }
    if rest.first() == Some(&0xa1) {
        let (pub_tag, next) = read_tlv(rest, 0xa1)?;
        let (bit_str, bit_trail) = read_tlv(pub_tag, 0x03)?;
        if !bit_trail.is_empty() || bit_str.is_empty() || bit_str[0] != 0x00 {
            return Err("invalid ECPrivateKey publicKey BIT STRING".to_string());
        }
        let embedded = decode_public_point(&bit_str[1..])?;
        if embedded != derived_pub {
            return Err(
                "ECPrivateKey embedded publicKey does not match private scalar".to_string(),
            );
        }
        rest = next;
    }
    if !rest.is_empty() {
        return Err("unexpected trailing fields in ECPrivateKey".to_string());
    }
    Ok((d_bytes, derived_pub))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_hex(hex: &str) -> Vec<u8> {
        let bytes = hex.as_bytes();
        assert_eq!(bytes.len() % 2, 0);
        (0..bytes.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).expect("hex byte"))
            .collect()
    }

    #[test]
    fn rfc6979_p384_sha384_sample_and_test_vectors() {
        // rfc 6979 appendix a.2.6 p-384 sha-384
        let d: [u8; 48] = decode_hex(
            "6B9D3DAD2E1B8C1C05B19875B6659F4DE23C3B667BF297BA9AA47740787137D896D5724E4C70A825F872C9EA60D2EDF5",
        )
        .try_into()
        .unwrap();
        let expected_pub: [u8; 97] = decode_hex(
            "04\
            EC3A4E415B4E19A4568618029F427FA5DA9A8BC4AE92E02E06AAE5286B300C64DEF8F0EA9055866064A254515480BC13\
            8015D9B72D7D57244EA8EF9AC0C621896708A59367F9DFB9F54CA84B3F1C9DB1288B231C3AE0D4FE7344FD2533264720",
        )
        .try_into()
        .unwrap();
        assert_eq!(public_from_private(&d).unwrap(), expected_pub);

        let digest_sample = super::super::subtle_digest("SHA-384", b"sample").unwrap();
        let sig_sample = ecdsa_sign(&d, "SHA-384", &digest_sample).unwrap();
        let expected_sample = decode_hex(
            "94EDBB92A5ECB8AAD4736E56C691916B3F88140666CE9FA73D64C4EA95AD133C81A648152E44ACF96E36DD1E80FABE46\
            99EF4AEB15F178CEA1FE40DB2603138F130E740A19624526203B6351D0A3A94FA329C145786E679E7B82C71A38628AC8",
        );
        assert_eq!(sig_sample, expected_sample);
        assert!(ecdsa_verify(&expected_pub, &digest_sample, &sig_sample));

        let digest_test = super::super::subtle_digest("SHA-384", b"test").unwrap();
        let sig_test = ecdsa_sign(&d, "SHA-384", &digest_test).unwrap();
        let expected_test = decode_hex(
            "8203B63D3C853E8D77227FB377BCF7B7B772E97892A80F36AB775D509D7A5FEB0542A7F0812998DA8F1DD3CA3CF023DB\
            DDD0760448D42D8A43AF45AF836FCE4DE8BE06B485E9B61B827C2F13173923E06A739F040649A667BF3B828246BAA5A5",
        );
        assert_eq!(sig_test, expected_test);
        assert!(ecdsa_verify(&expected_pub, &digest_test, &sig_test));
    }

    #[test]
    fn rfc5903_p384_ecdh_and_der_roundtrips() {
        let priv_i: [u8; 48] = decode_hex(
            "099F3C7034D4A2C699884D73A375A67F7624EF7C6B3C0F160647B67414DCE655E35B538041E649EE3FAEF896783AB194",
        )
        .try_into()
        .unwrap();
        let pub_i: [u8; 97] = decode_hex(
            "04\
            667842D7D180AC2CDE6F74F37551F55755C7645C20EF73E31634FE72B4C55EE6DE3AC808ACB4BDB4C88732AEE95F41AA\
            9482ED1FC0EEB9CAFC4984625CCFC23F65032149E0E144ADA024181535A0F38EEB9FCFF3C2C947DAE69B4C634573A81C",
        )
        .try_into()
        .unwrap();
        let priv_r: [u8; 48] = decode_hex(
            "41CB0779B4BDB85D47846725FBEC3C9430FAB46CC8DC5060855CC9BDA0AA2942E0308312916B8ED2960E4BD55A7448FC",
        )
        .try_into()
        .unwrap();
        let pub_r: [u8; 97] = decode_hex(
            "04\
            E558DBEF53EECDE3D3FCCFC1AEA08A89A987475D12FD950D83CFA41732BC509D0D1AC43A0336DEF96FDA41D0774A3571\
            DCFBEC7AACF3196472169E838430367F66EEBE3C6E70C416DD5F0C68759DD1FFF83FA40142209DFF5EAAD96DB9E6386C",
        )
        .try_into()
        .unwrap();
        let expected_sec = decode_hex(
            "11187331C279962D93D604243FD592CB9D0A926F422E47187521287E7156C5C4D603135569B9E9D09CF5D4A270F59746",
        );

        assert_eq!(public_from_private(&priv_i).unwrap(), pub_i);
        assert_eq!(public_from_private(&priv_r).unwrap(), pub_r);
        assert_eq!(
            ecdh_shared_secret(&priv_i, &pub_r).unwrap().as_slice(),
            expected_sec
        );
        assert_eq!(
            ecdh_shared_secret(&priv_r, &pub_i).unwrap().as_slice(),
            expected_sec
        );

        // compressed point, spki, and pkcs8 roundtrips
        let odd_y = pub_r[96] & 1 == 1;
        let mut compressed = [0u8; 49];
        compressed[0] = if odd_y { 0x03 } else { 0x02 };
        compressed[1..49].copy_from_slice(&pub_r[1..49]);
        assert_eq!(decode_public_point(&compressed).unwrap(), pub_r);

        let spki = encode_spki(&pub_r);
        assert_eq!(decode_spki(&spki).unwrap(), pub_r);
        let pkcs8 = encode_pkcs8(&priv_r, &pub_r);
        assert_eq!(decode_pkcs8(&pkcs8).unwrap(), (priv_r, pub_r));

        // off-curve invalid point rejection
        let mut bad = pub_r;
        bad[96] ^= 1;
        assert!(decode_public_point(&bad).is_err());
    }
}
