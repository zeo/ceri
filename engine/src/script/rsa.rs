// pure-rust rsa (rfc 8017): biguint montgomery arithmetic, rsa-pss, rsa-oaep, keygen, spki/pkcs8 der

use std::cmp::Ordering;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct BigUint {
    // little-endian base 2^64 limbs with no trailing zeros
    limbs: Vec<u64>,
}

impl BigUint {
    fn zero() -> Self {
        Self { limbs: Vec::new() }
    }

    fn one() -> Self {
        Self { limbs: vec![1] }
    }

    fn from_u64(v: u64) -> Self {
        if v == 0 {
            Self::zero()
        } else {
            Self { limbs: vec![v] }
        }
    }

    fn trim(&mut self) {
        while self.limbs.last() == Some(&0) {
            self.limbs.pop();
        }
    }

    pub(super) fn from_be_bytes(bytes: &[u8]) -> Self {
        let start = bytes.iter().position(|&b| b != 0).unwrap_or(bytes.len());
        let sig = &bytes[start..];
        if sig.is_empty() {
            return Self::zero();
        }
        let n_limbs = sig.len().div_ceil(8);
        let mut limbs = Vec::with_capacity(n_limbs);
        let mut end = sig.len();
        while end > 0 {
            let chunk_start = end.saturating_sub(8);
            let mut val = 0u64;
            for &b in &sig[chunk_start..end] {
                val = (val << 8) | u64::from(b);
            }
            limbs.push(val);
            end = chunk_start;
        }
        let mut out = Self { limbs };
        out.trim();
        out
    }

    pub(super) fn to_be_bytes(&self) -> Vec<u8> {
        if self.limbs.is_empty() {
            return vec![0];
        }
        let mut out = Vec::with_capacity(self.limbs.len() * 8);
        for (i, &w) in self.limbs.iter().rev().enumerate() {
            let be = w.to_be_bytes();
            if i == 0 {
                let first = be.iter().position(|&b| b != 0).unwrap_or(7);
                out.extend_from_slice(&be[first..]);
            } else {
                out.extend_from_slice(&be);
            }
        }
        out
    }

    pub(super) fn to_be_bytes_padded(&self, len: usize) -> Result<Vec<u8>, String> {
        let raw = self.to_be_bytes();
        if raw.len() > len {
            if raw.len() == 1 && raw[0] == 0 && len == 0 {
                return Ok(Vec::new());
            }
            return Err("RSA integer exceeds target byte length".to_string());
        }
        let mut out = vec![0u8; len];
        out[len - raw.len()..].copy_from_slice(&raw);
        Ok(out)
    }

    fn is_zero(&self) -> bool {
        self.limbs.is_empty()
    }

    fn is_one(&self) -> bool {
        self.limbs.len() == 1 && self.limbs[0] == 1
    }

    fn is_odd(&self) -> bool {
        self.limbs.first().is_some_and(|&w| (w & 1) == 1)
    }

    pub(super) fn bit_len(&self) -> usize {
        let Some(&top) = self.limbs.last() else {
            return 0;
        };
        (self.limbs.len() - 1) * 64 + (64 - top.leading_zeros() as usize)
    }

    fn bit(&self, idx: usize) -> bool {
        let word = idx / 64;
        if word >= self.limbs.len() {
            return false;
        }
        ((self.limbs[word] >> (idx % 64)) & 1) != 0
    }

    fn cmp_mag(&self, other: &Self) -> Ordering {
        if self.limbs.len() != other.limbs.len() {
            return self.limbs.len().cmp(&other.limbs.len());
        }
        for (&a, &b) in self.limbs.iter().rev().zip(other.limbs.iter().rev()) {
            if a != b {
                return a.cmp(&b);
            }
        }
        Ordering::Equal
    }

    fn add(&self, other: &Self) -> Self {
        let max_len = self.limbs.len().max(other.limbs.len());
        let mut out = Vec::with_capacity(max_len + 1);
        let mut carry = 0u128;
        for i in 0..max_len {
            let a = u128::from(*self.limbs.get(i).unwrap_or(&0));
            let b = u128::from(*other.limbs.get(i).unwrap_or(&0));
            let s = a + b + carry;
            out.push(s as u64);
            carry = s >> 64;
        }
        if carry != 0 {
            out.push(carry as u64);
        }
        Self { limbs: out }
    }

    fn sub(&self, other: &Self) -> Self {
        let mut out = Vec::with_capacity(self.limbs.len());
        let mut borrow = 0u128;
        for (i, &limb) in self.limbs.iter().enumerate() {
            let a = u128::from(limb);
            let b = u128::from(*other.limbs.get(i).unwrap_or(&0)) + borrow;
            if a >= b {
                out.push((a - b) as u64);
                borrow = 0;
            } else {
                out.push(((1u128 << 64) + a - b) as u64);
                borrow = 1;
            }
        }
        let mut res = Self { limbs: out };
        res.trim();
        res
    }

    fn mul(&self, other: &Self) -> Self {
        if self.is_zero() || other.is_zero() {
            return Self::zero();
        }
        let mut out = vec![0u64; self.limbs.len() + other.limbs.len()];
        for (i, &a) in self.limbs.iter().enumerate() {
            let mut carry = 0u128;
            let a128 = u128::from(a);
            for (j, &b) in other.limbs.iter().enumerate() {
                let acc = u128::from(out[i + j]) + a128 * u128::from(b) + carry;
                out[i + j] = acc as u64;
                carry = acc >> 64;
            }
            out[i + other.limbs.len()] = carry as u64;
        }
        let mut res = Self { limbs: out };
        res.trim();
        res
    }

    fn rem_u64(&self, d: u64) -> u64 {
        let d128 = u128::from(d);
        let mut rem = 0u128;
        for &w in self.limbs.iter().rev() {
            rem = ((rem << 64) | u128::from(w)) % d128;
        }
        rem as u64
    }

    fn shr1(&mut self) {
        let mut carry = 0u64;
        for w in self.limbs.iter_mut().rev() {
            let next = *w << 63;
            *w = (*w >> 1) | carry;
            carry = next;
        }
        self.trim();
    }

    fn shl1(&mut self) {
        let mut carry = 0u64;
        for w in &mut self.limbs {
            let next = *w >> 63;
            *w = (*w << 1) | carry;
            carry = next;
        }
        if carry != 0 {
            self.limbs.push(carry);
        }
    }

    fn set_bit(&mut self, idx: usize) {
        let word = idx / 64;
        if word >= self.limbs.len() {
            self.limbs.resize(word + 1, 0);
        }
        self.limbs[word] |= 1u64 << (idx % 64);
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn div_rem(&self, divisor: &Self) -> (Self, Self) {
        assert!(!divisor.is_zero(), "division by zero");
        match self.cmp_mag(divisor) {
            Ordering::Less => return (Self::zero(), self.clone()),
            Ordering::Equal => return (Self::one(), Self::zero()),
            Ordering::Greater => {}
        }
        let mut q = Self::zero();
        let mut r = Self::zero();
        let bits = self.bit_len();
        for i in (0..bits).rev() {
            r.shl1();
            if self.bit(i) {
                if r.limbs.is_empty() {
                    r.limbs.push(1);
                } else {
                    r.limbs[0] |= 1;
                }
            }
            if r.cmp_mag(divisor) != Ordering::Less {
                r = r.sub(divisor);
                q.set_bit(i);
            }
        }
        q.trim();
        r.trim();
        (q, r)
    }

    fn rem(&self, modulus: &Self) -> Self {
        self.div_rem(modulus).1
    }
}

fn mont_inv64(m0: u64) -> u64 {
    let mut x = 1u64;
    for _ in 0..6 {
        x = x.wrapping_mul(2u64.wrapping_sub(m0.wrapping_mul(x)));
    }
    x.wrapping_neg()
}

struct MontCtx {
    m: Vec<u64>,
    k: usize,
    m0_inv: u64,
    r_mod: Vec<u64>,
    r2_mod: Vec<u64>,
}

impl MontCtx {
    fn new(modulus: &BigUint) -> Self {
        let k = modulus.limbs.len();
        let m = modulus.limbs.clone();
        let m0_inv = mont_inv64(m[0]);
        // compute r = 2^(64*k) mod m and r^2 mod m by repeated doubling
        let mut cur = vec![0u64; k];
        cur[0] = 1;
        let double_mod = |val: &mut [u64], m: &[u64]| {
            let mut carry = 0u64;
            for slot in val.iter_mut() {
                let next = *slot >> 63;
                *slot = (*slot << 1) | carry;
                carry = next;
            }
            let ge = carry != 0 || {
                let mut res = true;
                for i in (0..m.len()).rev() {
                    if val[i] != m[i] {
                        res = val[i] > m[i];
                        break;
                    }
                }
                res
            };
            if ge {
                let mut borrow = 0u128;
                for i in 0..m.len() {
                    let a = u128::from(val[i]);
                    let b = u128::from(m[i]) + borrow;
                    if a >= b {
                        val[i] = (a - b) as u64;
                        borrow = 0;
                    } else {
                        val[i] = ((1u128 << 64) + a - b) as u64;
                        borrow = 1;
                    }
                }
            }
        };
        for _ in 0..(k * 64) {
            double_mod(&mut cur, &m);
        }
        let r_mod = cur.clone();
        for _ in 0..(k * 64) {
            double_mod(&mut cur, &m);
        }
        Self {
            m,
            k,
            m0_inv,
            r_mod,
            r2_mod: cur,
        }
    }

    // cios montgomery multiplication writing a*b*r^-1 mod m into out using scratch t (len k+2)
    fn mul_into(&self, a: &[u64], b: &[u64], out: &mut [u64], t: &mut [u64]) {
        let k = self.k;
        t.fill(0);
        for &ai in a.iter().take(k) {
            let ai128 = u128::from(ai);
            let mut carry = 0u128;
            for j in 0..k {
                let sum = u128::from(t[j]) + ai128 * u128::from(b[j]) + carry;
                t[j] = sum as u64;
                carry = sum >> 64;
            }
            let sum = u128::from(t[k]) + carry;
            t[k] = sum as u64;
            t[k + 1] = (sum >> 64) as u64;

            let q = t[0].wrapping_mul(self.m0_inv);
            let q128 = u128::from(q);
            let mut mcarry = (u128::from(t[0]) + q128 * u128::from(self.m[0])) >> 64;
            for j in 1..k {
                let sum = u128::from(t[j]) + q128 * u128::from(self.m[j]) + mcarry;
                t[j - 1] = sum as u64;
                mcarry = sum >> 64;
            }
            let sum = u128::from(t[k]) + mcarry;
            t[k - 1] = sum as u64;
            t[k] = t[k + 1] + (sum >> 64) as u64;
        }
        let ge = t[k] != 0 || {
            let mut res = true;
            for i in (0..k).rev() {
                if t[i] != self.m[i] {
                    res = t[i] > self.m[i];
                    break;
                }
            }
            res
        };
        if ge {
            let mut borrow = 0u128;
            for i in 0..k {
                let lhs = u128::from(t[i]);
                let rhs = u128::from(self.m[i]) + borrow;
                if lhs >= rhs {
                    out[i] = (lhs - rhs) as u64;
                    borrow = 0;
                } else {
                    out[i] = ((1u128 << 64) + lhs - rhs) as u64;
                    borrow = 1;
                }
            }
        } else {
            out[..k].copy_from_slice(&t[..k]);
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn mod_pow(&self, base: &BigUint, exp: &BigUint) -> BigUint {
        let k = self.k;
        let reduced = if base.cmp_mag(&BigUint {
            limbs: self.m.clone(),
        }) != Ordering::Less
        {
            base.rem(&BigUint {
                limbs: self.m.clone(),
            })
        } else {
            base.clone()
        };
        let mut base_pad = vec![0u64; k];
        let copy_len = reduced.limbs.len().min(k);
        base_pad[..copy_len].copy_from_slice(&reduced.limbs[..copy_len]);

        let mut t = vec![0u64; k + 2];
        let mut base_mont = vec![0u64; k];
        self.mul_into(&base_pad, &self.r2_mod, &mut base_mont, &mut t);

        let mut acc = self.r_mod.clone();
        let mut tmp = vec![0u64; k];
        let exp_bits = exp.bit_len();
        for i in (0..exp_bits).rev() {
            self.mul_into(&acc, &acc, &mut tmp, &mut t);
            std::mem::swap(&mut acc, &mut tmp);
            if exp.bit(i) {
                self.mul_into(&acc, &base_mont, &mut tmp, &mut t);
                std::mem::swap(&mut acc, &mut tmp);
            }
        }
        let mut one = vec![0u64; k];
        one[0] = 1;
        self.mul_into(&acc, &one, &mut tmp, &mut t);
        let mut res = BigUint { limbs: tmp };
        res.trim();
        res
    }
}

fn gcd(mut a: BigUint, mut b: BigUint) -> BigUint {
    while !b.is_zero() {
        let r = a.rem(&b);
        a = b;
        b = r;
    }
    a
}

fn mod_inv(a: &BigUint, m: &BigUint) -> Option<BigUint> {
    if m.is_zero() || m.is_one() {
        return None;
    }
    let mut t = BigUint::zero();
    let mut t_neg = false;
    let mut new_t = BigUint::one();
    let mut new_t_neg = false;
    let mut r = m.clone();
    let mut new_r = a.rem(m);

    while !new_r.is_zero() {
        let (q, rem) = r.div_rem(&new_r);
        let prod = q.mul(&new_t);
        // next_t = t - q * new_t (signed magnitude)
        let (next_t, next_neg) = if t_neg == new_t_neg {
            match t.cmp_mag(&prod) {
                Ordering::Greater | Ordering::Equal => (t.sub(&prod), t_neg),
                Ordering::Less => (prod.sub(&t), !t_neg),
            }
        } else {
            (t.add(&prod), t_neg)
        };
        t = new_t;
        t_neg = new_t_neg;
        new_t = next_t;
        new_t_neg = next_neg;
        r = new_r;
        new_r = rem;
    }
    if !r.is_one() {
        return None;
    }
    if t_neg {
        let rem = t.rem(m);
        if rem.is_zero() {
            Some(BigUint::zero())
        } else {
            Some(m.sub(&rem))
        }
    } else {
        Some(t.rem(m))
    }
}

const SMALL_PRIMES: &[u64] = &[
    3, 5, 7, 11, 13, 17, 19, 23, 29, 31, 37, 41, 43, 47, 53, 59, 61, 67, 71, 73, 79, 83, 89, 97,
    101, 103, 107, 109, 113, 127, 131, 137, 139, 149, 151, 157, 163, 167, 173, 179, 181, 191, 193,
    197, 199, 211, 223, 227, 229, 233, 239, 241, 251, 257, 263, 269, 271, 277, 281, 283, 293, 307,
    311, 313, 317, 331, 337, 347, 349, 353, 359, 367, 373, 379, 383, 389, 397, 401, 409, 419, 421,
    431, 433, 439, 443, 449, 457, 461, 463, 467, 479, 487, 491, 499, 503, 509, 521, 523, 541, 547,
];

fn is_probable_prime(n: &BigUint) -> bool {
    if n.bit_len() < 3 || !n.is_odd() {
        return false;
    }
    for &p in SMALL_PRIMES {
        if n.rem_u64(p) == 0 {
            return n.limbs.len() == 1 && n.limbs[0] == p;
        }
    }
    let n_minus_1 = n.sub(&BigUint::one());
    let mut d = n_minus_1.clone();
    let mut s = 0usize;
    while !d.is_odd() {
        d.shr1();
        s += 1;
    }
    let ctx = MontCtx::new(n);
    let witnesses: &[u64] = &[2, 3, 5, 7, 11, 13, 17, 19];
    for &a_u64 in witnesses {
        let a = BigUint::from_u64(a_u64);
        let mut x = ctx.mod_pow(&a, &d);
        if x.is_one() || x == n_minus_1 {
            continue;
        }
        let mut composite = true;
        let two = BigUint::from_u64(2);
        for _ in 1..s {
            x = ctx.mod_pow(&x, &two);
            if x == n_minus_1 {
                composite = false;
                break;
            }
        }
        if composite {
            return false;
        }
    }
    true
}

#[cfg_attr(debug_assertions, inline(never))]
fn generate_prime(bits: usize, e: &BigUint) -> Result<BigUint, String> {
    let byte_len = bits.div_ceil(8);
    let mut buf = vec![0u8; byte_len];
    let top_bits = bits % 8;
    let two = BigUint::from_u64(2);
    for _ in 0..4096 {
        super::fill_random(&mut buf).map_err(|err| err.to_string())?;
        // set the top two bits so p * q always has full modulus_bits length
        if top_bits == 0 {
            buf[0] |= 0xc0;
        } else if top_bits == 1 {
            buf[0] = (buf[0] & 0x01) | 0x01;
            if byte_len > 1 {
                buf[1] |= 0x80;
            }
        } else {
            let mask = (1u8 << top_bits) - 1;
            buf[0] = (buf[0] & mask) | (0x03 << (top_bits - 2));
        }
        buf[byte_len - 1] |= 1;
        let mut candidate = BigUint::from_be_bytes(&buf);
        for _ in 0..256 {
            if candidate.bit_len() != bits {
                break;
            }
            if is_probable_prime(&candidate) {
                let pm1 = candidate.sub(&BigUint::one());
                if gcd(e.clone(), pm1).is_one() {
                    return Ok(candidate);
                }
            }
            candidate = candidate.add(&two);
        }
    }
    Err("RSA prime generation exceeded attempts".to_string())
}

#[derive(Clone, Debug)]
pub(super) struct RsaKeyMaterial {
    pub(super) n: Vec<u8>,
    pub(super) e: Vec<u8>,
    pub(super) d: Option<Vec<u8>>,
    pub(super) p: Option<Vec<u8>>,
    pub(super) q: Option<Vec<u8>>,
    pub(super) dp: Option<Vec<u8>>,
    pub(super) dq: Option<Vec<u8>>,
    pub(super) qi: Option<Vec<u8>>,
}

impl RsaKeyMaterial {
    pub(super) fn modulus_bits(&self) -> usize {
        BigUint::from_be_bytes(&self.n).bit_len()
    }

    // whether the private parts belong to the public ones
    pub(super) fn is_valid_pair(&self) -> bool {
        let number = |part: &Option<Vec<u8>>| part.as_deref().map(BigUint::from_be_bytes);
        let Some(d) = number(&self.d) else {
            return false;
        };
        let (Some(p), Some(q), Some(dp), Some(dq), Some(qi)) = (
            number(&self.p),
            number(&self.q),
            number(&self.dp),
            number(&self.dq),
            number(&self.qi),
        ) else {
            return rsa_public_op(self, &[2])
                .and_then(|value| rsa_private_op(self, &value.to_be_bytes()))
                .is_ok_and(|value| value == BigUint::from_u64(2));
        };
        let one = BigUint::one();
        let (n, e) = (
            BigUint::from_be_bytes(&self.n),
            BigUint::from_be_bytes(&self.e),
        );
        p.mul(&q) == n
            && !p.is_one()
            && !q.is_one()
            && qi.mul(&q).rem(&p).is_one()
            && [(&p, &dp), (&q, &dq)].into_iter().all(|(prime, exponent)| {
                let order = prime.sub(&one);
                d.rem(&order) == *exponent && e.mul(exponent).rem(&order).is_one()
            })
    }

    pub(super) fn public_only(&self) -> Self {
        Self {
            n: self.n.clone(),
            e: self.e.clone(),
            d: None,
            p: None,
            q: None,
            dp: None,
            dq: None,
            qi: None,
        }
    }

    pub(super) fn encode_internal(&self) -> Vec<u8> {
        let fields: [&[u8]; 8] = [
            &self.n,
            &self.e,
            self.d.as_deref().unwrap_or(&[]),
            self.p.as_deref().unwrap_or(&[]),
            self.q.as_deref().unwrap_or(&[]),
            self.dp.as_deref().unwrap_or(&[]),
            self.dq.as_deref().unwrap_or(&[]),
            self.qi.as_deref().unwrap_or(&[]),
        ];
        let total: usize = fields.iter().map(|f| 4 + f.len()).sum();
        let mut out = Vec::with_capacity(total);
        for f in fields {
            out.extend_from_slice(&(f.len() as u32).to_be_bytes());
            out.extend_from_slice(f);
        }
        out
    }

    pub(super) fn decode_internal(bytes: &[u8]) -> Result<Self, String> {
        let mut pos = 0usize;
        let mut read = || -> Result<Vec<u8>, String> {
            if pos + 4 > bytes.len() {
                return Err("truncated RSA key material".to_string());
            }
            let len = u32::from_be_bytes(bytes[pos..pos + 4].try_into().unwrap()) as usize;
            pos += 4;
            if pos + len > bytes.len() {
                return Err("truncated RSA key field".to_string());
            }
            let slice = bytes[pos..pos + len].to_vec();
            pos += len;
            Ok(slice)
        };
        let n = read()?;
        let e = read()?;
        let opt = |v: Vec<u8>| if v.is_empty() { None } else { Some(v) };
        let d = opt(read()?);
        let p = opt(read()?);
        let q = opt(read()?);
        let dp = opt(read()?);
        let dq = opt(read()?);
        let qi = opt(read()?);
        Ok(Self {
            n,
            e,
            d,
            p,
            q,
            dp,
            dq,
            qi,
        })
    }
}

fn normalize_be_unsigned(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let start = bytes.iter().position(|&b| b != 0).unwrap_or(bytes.len());
    if start == bytes.len() {
        return Err("RSA integer component must be non-zero".to_string());
    }
    Ok(bytes[start..].to_vec())
}

fn digest_info(hash: &str) -> Result<&'static [u8], String> {
    Ok(match hash {
        "SHA-1" => &[
            0x30, 0x21, 0x30, 0x09, 0x06, 0x05, 0x2b, 0x0e, 0x03, 0x02, 0x1a, 0x05, 0x00, 0x04,
            0x14,
        ],
        "SHA-256" => &[
            0x30, 0x31, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02,
            0x01, 0x05, 0x00, 0x04, 0x20,
        ],
        "SHA-384" => &[
            0x30, 0x41, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02,
            0x02, 0x05, 0x00, 0x04, 0x30,
        ],
        "SHA-512" => &[
            0x30, 0x51, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02,
            0x03, 0x05, 0x00, 0x04, 0x40,
        ],
        _ => return Err(format!("{hash} is not supported for RSASSA-PKCS1-v1_5")),
    })
}

fn pkcs1_encoded(key: &RsaKeyMaterial, hash: &str, message: &[u8]) -> Result<Vec<u8>, String> {
    let digest = super::subtle_digest(hash, message)?;
    let tail = [&[0], digest_info(hash)?, &digest].concat();
    let length = key.modulus_bits().div_ceil(8);
    if length < tail.len() + 10 {
        return Err("The RSA key is too short for the hash".to_string());
    }
    let mut encoded = vec![0xff; length - tail.len()];
    encoded[..2].copy_from_slice(&[0, 1]);
    encoded.extend(tail);
    Ok(encoded)
}

pub(super) fn pkcs1_sign(
    key: &RsaKeyMaterial,
    hash: &str,
    message: &[u8],
) -> Result<Vec<u8>, String> {
    let encoded = pkcs1_encoded(key, hash, message)?;
    rsa_private_op(key, &encoded)?.to_be_bytes_padded(encoded.len())
}

pub(super) fn pkcs1_verify(
    key: &RsaKeyMaterial,
    hash: &str,
    message: &[u8],
    signature: &[u8],
) -> bool {
    pkcs1_encoded(key, hash, message).is_ok_and(|encoded| {
        signature.len() == encoded.len()
            && rsa_public_op(key, signature)
                .and_then(|value| value.to_be_bytes_padded(encoded.len()))
                .is_ok_and(|value| value == encoded)
    })
}

pub(super) fn validate_public_components(
    n_raw: &[u8],
    e_raw: &[u8],
) -> Result<(Vec<u8>, Vec<u8>), String> {
    let n = normalize_be_unsigned(n_raw)?;
    let e = normalize_be_unsigned(e_raw)?;
    let n_big = BigUint::from_be_bytes(&n);
    let e_big = BigUint::from_be_bytes(&e);
    let bits = n_big.bit_len();
    if !(256..=4096).contains(&bits) {
        return Err(format!("RSA modulus length {bits} bits is out of range"));
    }
    if !n_big.is_odd() {
        return Err("RSA modulus must be odd".to_string());
    }
    if !e_big.is_odd() || e_big.cmp_mag(&BigUint::from_u64(3)) == Ordering::Less {
        return Err("RSA public exponent must be an odd integer >= 3".to_string());
    }
    if e_big.cmp_mag(&n_big) != Ordering::Less {
        return Err("RSA public exponent must be smaller than modulus".to_string());
    }
    Ok((n, e))
}

#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn generate_keypair(
    modulus_bits: usize,
    public_exponent: &[u8],
) -> Result<RsaKeyMaterial, String> {
    if !(512..=4096).contains(&modulus_bits) || !modulus_bits.is_multiple_of(8) {
        return Err(format!(
            "RSA modulusLength {modulus_bits} must be a multiple of 8 in 512..=4096"
        ));
    }
    let e_norm = normalize_be_unsigned(public_exponent)?;
    let e = BigUint::from_be_bytes(&e_norm);
    if !e.is_odd() || e.cmp_mag(&BigUint::from_u64(3)) == Ordering::Less || e.bit_len() > 64 {
        return Err("RSA publicExponent must be an odd integer >= 3".to_string());
    }
    let p_bits = modulus_bits / 2;
    let q_bits = modulus_bits - p_bits;
    let p = generate_prime(p_bits, &e)?;
    let mut q = generate_prime(q_bits, &e)?;
    while p == q {
        q = generate_prime(q_bits, &e)?;
    }
    let (p, q) = if p.cmp_mag(&q) == Ordering::Less {
        (q, p)
    } else {
        (p, q)
    };
    let n = p.mul(&q);
    let pm1 = p.sub(&BigUint::one());
    let qm1 = q.sub(&BigUint::one());
    let g = gcd(pm1.clone(), qm1.clone());
    let (pm1_div_g, _) = pm1.div_rem(&g);
    let lambda = pm1_div_g.mul(&qm1);
    let d = mod_inv(&e, &lambda).ok_or_else(|| "failed to invert RSA exponent".to_string())?;
    let dp = d.rem(&pm1);
    let dq = d.rem(&qm1);
    let qi = mod_inv(&q, &p).ok_or_else(|| "failed to invert CRT q".to_string())?;
    Ok(RsaKeyMaterial {
        n: n.to_be_bytes(),
        e: e.to_be_bytes(),
        d: Some(d.to_be_bytes()),
        p: Some(p.to_be_bytes()),
        q: Some(q.to_be_bytes()),
        dp: Some(dp.to_be_bytes()),
        dq: Some(dq.to_be_bytes()),
        qi: Some(qi.to_be_bytes()),
    })
}

fn rsa_public_op(key: &RsaKeyMaterial, input: &[u8]) -> Result<BigUint, String> {
    let n = BigUint::from_be_bytes(&key.n);
    let e = BigUint::from_be_bytes(&key.e);
    let x = BigUint::from_be_bytes(input);
    if x.cmp_mag(&n) != Ordering::Less {
        return Err("RSA message representative out of range".to_string());
    }
    let ctx = MontCtx::new(&n);
    Ok(ctx.mod_pow(&x, &e))
}

#[cfg_attr(debug_assertions, inline(never))]
fn rsa_private_op(key: &RsaKeyMaterial, input: &[u8]) -> Result<BigUint, String> {
    let n = BigUint::from_be_bytes(&key.n);
    let c = BigUint::from_be_bytes(input);
    if c.cmp_mag(&n) != Ordering::Less {
        return Err("RSA ciphertext representative out of range".to_string());
    }
    if let (Some(p_b), Some(q_b), Some(dp_b), Some(dq_b), Some(qi_b)) =
        (&key.p, &key.q, &key.dp, &key.dq, &key.qi)
    {
        let p = BigUint::from_be_bytes(p_b);
        let q = BigUint::from_be_bytes(q_b);
        if p.is_odd() && q.is_odd() && p.mul(&q) == n {
            let dp = BigUint::from_be_bytes(dp_b);
            let dq = BigUint::from_be_bytes(dq_b);
            let qi = BigUint::from_be_bytes(qi_b);
            let ctx_p = MontCtx::new(&p);
            let ctx_q = MontCtx::new(&q);
            let m1 = ctx_p.mod_pow(&c, &dp);
            let m2 = ctx_q.mod_pow(&c, &dq);
            let m2_mod_p = m2.rem(&p);
            let diff = if m1.cmp_mag(&m2_mod_p) != Ordering::Less {
                m1.sub(&m2_mod_p)
            } else {
                m1.add(&p).sub(&m2_mod_p)
            };
            let h = diff.mul(&qi).rem(&p);
            return Ok(m2.add(&h.mul(&q)));
        }
    }
    let d_bytes = key
        .d
        .as_deref()
        .ok_or_else(|| "RSA private key missing d".to_string())?;
    let d = BigUint::from_be_bytes(d_bytes);
    let ctx = MontCtx::new(&n);
    Ok(ctx.mod_pow(&c, &d))
}

fn mgf1(hash: &str, seed: &[u8], out_len: usize) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(out_len);
    let mut input = Vec::with_capacity(seed.len() + 4);
    let mut counter = 0u32;
    while out.len() < out_len {
        input.clear();
        input.extend_from_slice(seed);
        input.extend_from_slice(&counter.to_be_bytes());
        let block = super::subtle_digest(hash, &input)?;
        let take = (out_len - out.len()).min(block.len());
        out.extend_from_slice(&block[..take]);
        counter = counter
            .checked_add(1)
            .ok_or_else(|| "MGF1 counter overflow".to_string())?;
    }
    Ok(out)
}

#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn oaep_encrypt_with_seed(
    key: &RsaKeyMaterial,
    hash: &str,
    label: &[u8],
    plaintext: &[u8],
    seed_override: Option<&[u8]>,
) -> Result<Vec<u8>, String> {
    let k = key.modulus_bits().div_ceil(8);
    let l_hash = super::subtle_digest(hash, label)?;
    let h_len = l_hash.len();
    if k < 2 * h_len + 2 || plaintext.len() > k - 2 * h_len - 2 {
        return Err("RSA-OAEP message too long for key modulus".to_string());
    }
    let db_len = k - h_len - 1;
    let mut db = vec![0u8; db_len];
    db[..h_len].copy_from_slice(&l_hash);
    let sep = db_len - plaintext.len() - 1;
    db[sep] = 0x01;
    db[sep + 1..].copy_from_slice(plaintext);

    let mut seed = vec![0u8; h_len];
    if let Some(fixed) = seed_override {
        if fixed.len() != h_len {
            return Err("RSA-OAEP seed length mismatch".to_string());
        }
        seed.copy_from_slice(fixed);
    } else {
        super::fill_random(&mut seed).map_err(|e| e.to_string())?;
    }
    let db_mask = mgf1(hash, &seed, db_len)?;
    for (dst, &m) in db.iter_mut().zip(&db_mask) {
        *dst ^= m;
    }
    let seed_mask = mgf1(hash, &db, h_len)?;
    for (dst, &m) in seed.iter_mut().zip(&seed_mask) {
        *dst ^= m;
    }
    let mut em = Vec::with_capacity(k);
    em.push(0x00);
    em.extend_from_slice(&seed);
    em.extend_from_slice(&db);

    let c = rsa_public_op(key, &em)?;
    c.to_be_bytes_padded(k)
}

#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn oaep_decrypt(
    key: &RsaKeyMaterial,
    hash: &str,
    label: &[u8],
    ciphertext: &[u8],
) -> Result<Vec<u8>, String> {
    let k = key.modulus_bits().div_ceil(8);
    let l_hash = super::subtle_digest(hash, label)?;
    let h_len = l_hash.len();
    if ciphertext.len() != k || k < 2 * h_len + 2 {
        return Err("RSA-OAEP decryption error".to_string());
    }
    let m = rsa_private_op(key, ciphertext)?;
    let em = m.to_be_bytes_padded(k)?;
    let y = em[0];
    let masked_seed = &em[1..1 + h_len];
    let masked_db = &em[1 + h_len..];
    let seed_mask = mgf1(hash, masked_db, h_len)?;
    let mut seed = vec![0u8; h_len];
    for i in 0..h_len {
        seed[i] = masked_seed[i] ^ seed_mask[i];
    }
    let db_mask = mgf1(hash, &seed, masked_db.len())?;
    let mut db = vec![0u8; masked_db.len()];
    for i in 0..masked_db.len() {
        db[i] = masked_db[i] ^ db_mask[i];
    }
    // constant-time check of leading zero, label hash, and 0x00* || 0x01 delimiter
    let mut bad = u8::from(y != 0);
    for i in 0..h_len {
        bad |= db[i] ^ l_hash[i];
    }
    let mut looking = 1u8;
    let mut sep_idx = 0usize;
    let mut found_one = 0u8;
    for (idx, &byte) in db.iter().enumerate().skip(h_len) {
        let is_zero = u8::from(byte == 0x00);
        let is_one = u8::from(byte == 0x01);
        let hit = looking & is_one;
        sep_idx |= idx & 0usize.wrapping_sub(usize::from(hit));
        found_one |= hit;
        bad |= looking & !is_zero & !is_one;
        looking &= !is_one;
    }
    if bad != 0 || found_one == 0 {
        return Err("RSA-OAEP decryption error".to_string());
    }
    Ok(db[sep_idx + 1..].to_vec())
}

#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn pss_sign_with_salt(
    key: &RsaKeyMaterial,
    hash: &str,
    salt_len: usize,
    message: &[u8],
    salt_override: Option<&[u8]>,
) -> Result<Vec<u8>, String> {
    let mod_bits = key.modulus_bits();
    let k = mod_bits.div_ceil(8);
    let em_bits = mod_bits.saturating_sub(1);
    let em_len = em_bits.div_ceil(8);
    let m_hash = super::subtle_digest(hash, message)?;
    let h_len = m_hash.len();
    if em_len < h_len + salt_len + 2 {
        return Err("RSA-PSS saltLength too large for key modulus".to_string());
    }
    let mut salt = vec![0u8; salt_len];
    if let Some(fixed) = salt_override {
        if fixed.len() != salt_len {
            return Err("RSA-PSS salt length mismatch".to_string());
        }
        salt.copy_from_slice(fixed);
    } else if salt_len > 0 {
        super::fill_random(&mut salt).map_err(|e| e.to_string())?;
    }
    let mut m_prime = Vec::with_capacity(8 + h_len + salt_len);
    m_prime.extend_from_slice(&[0u8; 8]);
    m_prime.extend_from_slice(&m_hash);
    m_prime.extend_from_slice(&salt);
    let h = super::subtle_digest(hash, &m_prime)?;

    let db_len = em_len - h_len - 1;
    let mut db = vec![0u8; db_len];
    db[db_len - salt_len - 1] = 0x01;
    db[db_len - salt_len..].copy_from_slice(&salt);

    let db_mask = mgf1(hash, &h, db_len)?;
    for (dst, &m) in db.iter_mut().zip(&db_mask) {
        *dst ^= m;
    }
    let unused_bits = 8 * em_len - em_bits;
    if unused_bits > 0 {
        db[0] &= 0xffu8 >> unused_bits;
    }
    let mut em = Vec::with_capacity(em_len);
    em.extend_from_slice(&db);
    em.extend_from_slice(&h);
    em.push(0xbc);

    let s = rsa_private_op(key, &em)?;
    s.to_be_bytes_padded(k)
}

#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn pss_verify(
    key: &RsaKeyMaterial,
    hash: &str,
    salt_len: usize,
    message: &[u8],
    signature: &[u8],
) -> bool {
    let mod_bits = key.modulus_bits();
    let k = mod_bits.div_ceil(8);
    if signature.len() != k {
        return false;
    }
    let em_bits = mod_bits.saturating_sub(1);
    let em_len = em_bits.div_ceil(8);
    let Ok(m_hash) = super::subtle_digest(hash, message) else {
        return false;
    };
    let h_len = m_hash.len();
    if em_len < h_len + salt_len + 2 {
        return false;
    }
    let Ok(em_int) = rsa_public_op(key, signature) else {
        return false;
    };
    let Ok(em_full) = em_int.to_be_bytes_padded(k) else {
        return false;
    };
    if em_len < k && em_full[..k - em_len].iter().any(|&b| b != 0) {
        return false;
    }
    let em = &em_full[k - em_len..];
    if em[em_len - 1] != 0xbc {
        return false;
    }
    let db_len = em_len - h_len - 1;
    let masked_db = &em[..db_len];
    let h = &em[db_len..db_len + h_len];
    let unused_bits = 8 * em_len - em_bits;
    if unused_bits > 0 && (masked_db[0] & !(0xffu8 >> unused_bits)) != 0 {
        return false;
    }
    let Ok(db_mask) = mgf1(hash, h, db_len) else {
        return false;
    };
    let mut db = vec![0u8; db_len];
    for i in 0..db_len {
        db[i] = masked_db[i] ^ db_mask[i];
    }
    if unused_bits > 0 {
        db[0] &= 0xffu8 >> unused_bits;
    }
    let pad_len = db_len - salt_len - 1;
    if db[..pad_len].iter().any(|&b| b != 0) || db[pad_len] != 0x01 {
        return false;
    }
    let salt = &db[pad_len + 1..];
    let mut m_prime = Vec::with_capacity(8 + h_len + salt_len);
    m_prime.extend_from_slice(&[0u8; 8]);
    m_prime.extend_from_slice(&m_hash);
    m_prime.extend_from_slice(salt);
    let Ok(h_prime) = super::subtle_digest(hash, &m_prime) else {
        return false;
    };
    h.len() == h_prime.len()
        && h.iter()
            .zip(&h_prime)
            .fold(0u8, |acc, (&a, &b)| acc | (a ^ b))
            == 0
}

// oid 1.2.840.113549.1.1.1 (rsaEncryption)
const OID_RSA_ENCRYPTION: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01];

fn der_push_tlv(out: &mut Vec<u8>, tag: u8, body: &[u8]) {
    out.push(tag);
    let len = body.len();
    if len < 0x80 {
        out.push(len as u8);
    } else if len <= 0xff {
        out.push(0x81);
        out.push(len as u8);
    } else if len <= 0xffff {
        out.push(0x82);
        out.push((len >> 8) as u8);
        out.push(len as u8);
    } else {
        out.push(0x83);
        out.push((len >> 16) as u8);
        out.push((len >> 8) as u8);
        out.push(len as u8);
    }
    out.extend_from_slice(body);
}

fn der_push_uint(out: &mut Vec<u8>, bytes: &[u8]) {
    let start = bytes.iter().position(|&b| b != 0).unwrap_or(bytes.len());
    let sig = &bytes[start..];
    if sig.is_empty() {
        der_push_tlv(out, 0x02, &[0x00]);
    } else if (sig[0] & 0x80) != 0 {
        let mut body = Vec::with_capacity(sig.len() + 1);
        body.push(0x00);
        body.extend_from_slice(sig);
        der_push_tlv(out, 0x02, &body);
    } else {
        der_push_tlv(out, 0x02, sig);
    }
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
    } else if first == 0x83 {
        if input.len() < 5 {
            return Err("truncated DER length".to_string());
        }
        let l =
            (usize::from(input[2]) << 16) | (usize::from(input[3]) << 8) | usize::from(input[4]);
        if l <= 0xffff {
            return Err("non-canonical DER length".to_string());
        }
        (l, 5usize)
    } else {
        return Err("unsupported DER length encoding".to_string());
    };
    let end = hdr_len
        .checked_add(len)
        .filter(|&e| e <= input.len())
        .ok_or_else(|| "DER length exceeds buffer".to_string())?;
    Ok((&input[hdr_len..end], &input[end..]))
}

fn der_read_uint(input: &[u8]) -> Result<(Vec<u8>, &[u8]), String> {
    let (body, rest) = der_read_tlv(input, 0x02)?;
    if body.is_empty() || (body[0] & 0x80) != 0 {
        return Err("DER INTEGER must be non-negative".to_string());
    }
    if body.len() > 1 && body[0] == 0x00 && (body[1] & 0x80) == 0 {
        return Err("non-canonical DER INTEGER leading zero".to_string());
    }
    let slice = if body.len() > 1 && body[0] == 0x00 {
        &body[1..]
    } else {
        body
    };
    Ok((slice.to_vec(), rest))
}

fn der_rsa_alg_id() -> Vec<u8> {
    let mut body = Vec::with_capacity(16);
    der_push_tlv(&mut body, 0x06, OID_RSA_ENCRYPTION);
    der_push_tlv(&mut body, 0x05, &[]);
    let mut seq = Vec::with_capacity(20);
    der_push_tlv(&mut seq, 0x30, &body);
    seq
}

fn validate_rsa_alg_id(alg_body: &[u8]) -> Result<(), String> {
    let (oid, rest) = der_read_tlv(alg_body, 0x06)?;
    if oid != OID_RSA_ENCRYPTION {
        return Err("DER AlgorithmIdentifier is not rsaEncryption".to_string());
    }
    if !rest.is_empty() {
        let (null_body, tail) = der_read_tlv(rest, 0x05)?;
        if !null_body.is_empty() || !tail.is_empty() {
            return Err("invalid RSA AlgorithmIdentifier parameters".to_string());
        }
    }
    Ok(())
}

#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn encode_spki(key: &RsaKeyMaterial) -> Vec<u8> {
    let mut pkcs1_body = Vec::with_capacity(key.n.len() + key.e.len() + 16);
    der_push_uint(&mut pkcs1_body, &key.n);
    der_push_uint(&mut pkcs1_body, &key.e);
    let mut pkcs1 = Vec::with_capacity(pkcs1_body.len() + 4);
    der_push_tlv(&mut pkcs1, 0x30, &pkcs1_body);

    let mut bits = Vec::with_capacity(pkcs1.len() + 1);
    bits.push(0x00);
    bits.extend_from_slice(&pkcs1);

    let mut body = der_rsa_alg_id();
    der_push_tlv(&mut body, 0x03, &bits);
    let mut out = Vec::with_capacity(body.len() + 4);
    der_push_tlv(&mut out, 0x30, &body);
    out
}

#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn decode_spki(der: &[u8]) -> Result<RsaKeyMaterial, String> {
    let (seq, trailing) = der_read_tlv(der, 0x30)?;
    if !trailing.is_empty() {
        return Err("trailing bytes after RSA SPKI SEQUENCE".to_string());
    }
    let (alg_body, rest) = der_read_tlv(seq, 0x30)?;
    validate_rsa_alg_id(alg_body)?;
    let (bits, tail) = der_read_tlv(rest, 0x03)?;
    if !tail.is_empty() || bits.is_empty() || bits[0] != 0x00 {
        return Err("invalid RSA SPKI BIT STRING".to_string());
    }
    let (pkcs1, pkcs1_tail) = der_read_tlv(&bits[1..], 0x30)?;
    if !pkcs1_tail.is_empty() {
        return Err("trailing bytes after RSAPublicKey".to_string());
    }
    let (n_raw, rest) = der_read_uint(pkcs1)?;
    let (e_raw, end) = der_read_uint(rest)?;
    if !end.is_empty() {
        return Err("trailing bytes inside RSAPublicKey".to_string());
    }
    let (n, e) = validate_public_components(&n_raw, &e_raw)?;
    Ok(RsaKeyMaterial {
        n,
        e,
        d: None,
        p: None,
        q: None,
        dp: None,
        dq: None,
        qi: None,
    })
}

#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn encode_pkcs8(key: &RsaKeyMaterial) -> Result<Vec<u8>, String> {
    let (Some(d), Some(p), Some(q), Some(dp), Some(dq), Some(qi)) =
        (&key.d, &key.p, &key.q, &key.dp, &key.dq, &key.qi)
    else {
        return Err("RSA PKCS#8 export requires full CRT private key".to_string());
    };
    let mut pkcs1_body = Vec::with_capacity(key.n.len() * 5);
    der_push_tlv(&mut pkcs1_body, 0x02, &[0x00]);
    der_push_uint(&mut pkcs1_body, &key.n);
    der_push_uint(&mut pkcs1_body, &key.e);
    der_push_uint(&mut pkcs1_body, d);
    der_push_uint(&mut pkcs1_body, p);
    der_push_uint(&mut pkcs1_body, q);
    der_push_uint(&mut pkcs1_body, dp);
    der_push_uint(&mut pkcs1_body, dq);
    der_push_uint(&mut pkcs1_body, qi);

    let mut pkcs1 = Vec::with_capacity(pkcs1_body.len() + 4);
    der_push_tlv(&mut pkcs1, 0x30, &pkcs1_body);

    let mut body = Vec::with_capacity(pkcs1.len() + 32);
    der_push_tlv(&mut body, 0x02, &[0x00]);
    body.extend_from_slice(&der_rsa_alg_id());
    der_push_tlv(&mut body, 0x04, &pkcs1);

    let mut out = Vec::with_capacity(body.len() + 4);
    der_push_tlv(&mut out, 0x30, &body);
    Ok(out)
}

#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn decode_pkcs8(der: &[u8]) -> Result<RsaKeyMaterial, String> {
    let (seq, trailing) = der_read_tlv(der, 0x30)?;
    if !trailing.is_empty() {
        return Err("trailing bytes after RSA PKCS#8 SEQUENCE".to_string());
    }
    let (ver, rest) = der_read_tlv(seq, 0x02)?;
    if ver != [0x00] {
        return Err("unsupported RSA PKCS#8 version".to_string());
    }
    let (alg_body, rest) = der_read_tlv(rest, 0x30)?;
    validate_rsa_alg_id(alg_body)?;
    let (priv_octets, _attrs) = der_read_tlv(rest, 0x04)?;
    let (pkcs1, pkcs1_tail) = der_read_tlv(priv_octets, 0x30)?;
    if !pkcs1_tail.is_empty() {
        return Err("trailing bytes after RSAPrivateKey".to_string());
    }
    let (p_ver, rest) = der_read_tlv(pkcs1, 0x02)?;
    if p_ver != [0x00] {
        return Err("unsupported RSAPrivateKey version".to_string());
    }
    let (n_raw, rest) = der_read_uint(rest)?;
    let (e_raw, rest) = der_read_uint(rest)?;
    let (d_raw, rest) = der_read_uint(rest)?;
    let (p_raw, rest) = der_read_uint(rest)?;
    let (q_raw, rest) = der_read_uint(rest)?;
    let (dp_raw, rest) = der_read_uint(rest)?;
    let (dq_raw, rest) = der_read_uint(rest)?;
    let (qi_raw, end) = der_read_uint(rest)?;
    if !end.is_empty() {
        return Err("trailing bytes inside RSAPrivateKey".to_string());
    }
    let (n, e) = validate_public_components(&n_raw, &e_raw)?;
    let p_big = BigUint::from_be_bytes(&p_raw);
    let q_big = BigUint::from_be_bytes(&q_raw);
    if p_big.mul(&q_big) != BigUint::from_be_bytes(&n) {
        return Err("RSAPrivateKey p * q does not equal n".to_string());
    }
    Ok(RsaKeyMaterial {
        n,
        e,
        d: Some(normalize_be_unsigned(&d_raw)?),
        p: Some(normalize_be_unsigned(&p_raw)?),
        q: Some(normalize_be_unsigned(&q_raw)?),
        dp: Some(normalize_be_unsigned(&dp_raw)?),
        dq: Some(normalize_be_unsigned(&dq_raw)?),
        qi: Some(normalize_be_unsigned(&qi_raw)?),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex_decode(s: &str) -> Vec<u8> {
        let clean: String = s.chars().filter(|c| !c.is_whitespace()).collect();
        let b = clean.as_bytes();
        assert!(b.len().is_multiple_of(2));
        (0..b.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&clean[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn rsa_oaep_and_pss_match_rfc_and_nist_test_vectors() {
        // pkcs#1 v2.1 (rsa-oaep sha-1 example 1.1, 1024-bit)
        let key = RsaKeyMaterial {
            n: hex_decode(
                "a8b3b284af8eb50b387034a860f146c4919f318763cd6c5598c8ae4811a1e0ab\
                 c4c7e0b082d693a5e7fced675cf4668512772c0cbc64a742c6c630f533c8cc72\
                 f62ae833c40bf25842e984bb78bdbf97c0107d55bdb662f5c4e0fab9845cb514\
                 8ef7392dd3aaff93ae1e6b667bb3d4247616d4f5ba10d4cfd226de88d39f16fb",
            ),
            e: hex_decode("010001"),
            d: Some(hex_decode(
                "53339cfdb79fc8466a655c7316aca85c55fd8f6dd898fdaf119517ef4f52e8fd\
                 8e258df93fee180fa0e4ab29693cd83b152a553d4ac4d1812b8b9fa5af0e7f55\
                 fe7304df41570926f3311f15c4d65a732c483116ee3d3d2d0af3549ad9bf7cbf\
                 b78ad884f84d5beb04724dc7369b31def37d0cf539e9cfcdd3de653729ead5d1",
            )),
            p: Some(hex_decode(
                "d32737e7267ffe1341b2d5c0d150a81b586fb3132bed2f8d5262864a9cb9f30a\
                 f38be448598d413a172efb802c21acf1c11c520c2f26a471dcad212eac7ca39d",
            )),
            q: Some(hex_decode(
                "cc8853d1d54da630fac004f471f281c7b8982d8224a490edbeb33d3e3d5cc93c\
                 4765703d1dd791642f1f116a0dd852be2419b2af72bfe9a030e860b0288b5d77",
            )),
            dp: Some(hex_decode(
                "0e12bf1718e9cef5599ba1c3882fe8046a90874eefce8f2ccc20e4f2741fb0a3\
                 3a3848aec9c9305fbecbd2d76819967d4671acc6431e4037968db37878e695c1",
            )),
            dq: Some(hex_decode(
                "95297b0f95a2fa67d00707d609dfd4fc05c89dafc2ef6d6ea55bec771ea33373\
                 4d9251e79082ecda866efef13c459e1a631386b7e354c899f5f112ca85d71583",
            )),
            qi: Some(hex_decode(
                "4f456c502493bdc0ed2ab756a3a6ed4d67352a697d4216e93212b127a63d5411\
                 ce6fa98d5dbefd73263e3728142743818166ed7dd63687dd2a8ca1d2f4fbd8e1",
            )),
        };
        let msg = hex_decode("6628194e12073db03ba94cda9ef9532397d50dba79b987004afefe34");
        let seed = hex_decode("18b776ea21069d69776a33e96bad48e1dda0a5ef");
        let expected_ct = hex_decode(
            "354fe67b4a126d5d35fe36c777791a3f7ba13def484e2d3908aff722fad468fb\
             21696de95d0be911c2d3174f8afcc201035f7b6d8e69402de5451618c21a535f\
             a9d7bfc5b8dd9fc243f8cf927db31322d6e881eaa91a996170e657a05a266426\
             d98c88003f8477c1227094a0d9fa1e8c4024309ce1ecccb5210035d47ac72e8a",
        );
        let ct = oaep_encrypt_with_seed(&key, "SHA-1", b"", &msg, Some(&seed)).unwrap();
        assert_eq!(ct, expected_ct);
        assert_eq!(oaep_decrypt(&key, "SHA-1", b"", &ct).unwrap(), msg);

        // rsa-pss sha-256 deterministic sign + verify + tamper check + der roundtrip
        let salt = [0x42u8; 32];
        let sig = pss_sign_with_salt(&key, "SHA-256", 32, b"ceri-pss-msg", Some(&salt)).unwrap();
        assert!(pss_verify(&key, "SHA-256", 32, b"ceri-pss-msg", &sig));
        assert!(!pss_verify(&key, "SHA-256", 32, b"ceri-pss-bad", &sig));
        let mut bad_sig = sig.clone();
        bad_sig[0] ^= 1;
        assert!(!pss_verify(&key, "SHA-256", 32, b"ceri-pss-msg", &bad_sig));

        let spki = encode_spki(&key);
        let dec_pub = decode_spki(&spki).unwrap();
        assert_eq!(dec_pub.n, key.n);
        assert_eq!(dec_pub.e, key.e);
        let pkcs8 = encode_pkcs8(&key).unwrap();
        let dec_priv = decode_pkcs8(&pkcs8).unwrap();
        assert_eq!(dec_priv.d, key.d);
        assert_eq!(dec_priv.qi, key.qi);

        // keygen 1024-bit roundtrip
        let generated = generate_keypair(1024, &[1, 0, 1]).unwrap();
        assert_eq!(generated.modulus_bits(), 1024);
        let ct2 =
            oaep_encrypt_with_seed(&generated, "SHA-256", b"lbl", b"hello-rsa", None).unwrap();
        assert_eq!(
            oaep_decrypt(&generated, "SHA-256", b"lbl", &ct2).unwrap(),
            b"hello-rsa"
        );
        let sig2 = pss_sign_with_salt(&generated, "SHA-256", 32, b"hello-pss", None).unwrap();
        assert!(pss_verify(&generated, "SHA-256", 32, b"hello-pss", &sig2));
    }

    #[test]
    fn mismatched_private_parts_are_refused() {
        let key = generate_keypair(1024, &[1, 0, 1]).unwrap();
        assert!(key.is_valid_pair());
        assert!(!key.public_only().is_valid_pair());
        let other = generate_keypair(1024, &[1, 0, 1]).unwrap();
        let swapped = RsaKeyMaterial {
            n: other.n.clone(),
            e: other.e.clone(),
            ..key.clone()
        };
        assert!(!swapped.is_valid_pair());
        let mut skewed = key.clone();
        skewed.dq = other.dq.clone();
        assert!(!skewed.is_valid_pair());
    }

    #[test]
    fn pkcs1_signatures_verify_only_for_their_message_hash_and_key() {
        let key = generate_keypair(1024, &[1, 0, 1]).unwrap();
        for hash in ["SHA-1", "SHA-256", "SHA-384", "SHA-512"] {
            let mut signature = pkcs1_sign(&key, hash, b"message").unwrap();
            assert_eq!(signature.len(), 128);
            assert!(pkcs1_verify(&key, hash, b"message", &signature));
            assert!(!pkcs1_verify(&key, hash, b"massage", &signature));
            let other = if hash == "SHA-1" { "SHA-256" } else { "SHA-1" };
            assert!(!pkcs1_verify(&key, other, b"message", &signature));
            signature[60] ^= 1;
            assert!(!pkcs1_verify(&key, hash, b"message", &signature));
        }
    }
}
