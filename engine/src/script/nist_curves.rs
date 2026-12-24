// nist p-256, p-384 and p-521 arithmetic, ecdsa (rfc 6979), ecdh and spki/pkcs8 der

const OID_EC_PUBLIC_KEY: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01];

const fn limbs<const L: usize>(hex: &str) -> [u64; L] {
    let hex = hex.as_bytes();
    let mut out = [0u64; L];
    let mut index = 0;
    while index < hex.len() {
        let digit = hex[hex.len() - 1 - index];
        let value = match digit {
            b'0'..=b'9' => digit - b'0',
            b'a'..=b'f' => digit - b'a' + 10,
            _ => panic!("curve constants are lowercase hex"),
        };
        out[index / 16] |= (value as u64) << (index % 16 * 4);
        index += 1;
    }
    out
}

const fn is_zero<const L: usize>(a: &[u64; L]) -> bool {
    let mut bits = 0;
    let mut i = 0;
    while i < L {
        bits |= a[i];
        i += 1;
    }
    bits == 0
}

fn ct_eq<const L: usize>(a: &[u64; L], b: &[u64; L]) -> bool {
    a.iter().zip(b).fold(0, |bits, (a, b)| bits | (a ^ b)) == 0
}

const fn select<const L: usize>(a: &[u64; L], b: &[u64; L], pick_b: bool) -> [u64; L] {
    let mask = (pick_b as u64).wrapping_neg();
    let mut out = [0; L];
    let mut i = 0;
    while i < L {
        out[i] = (a[i] & !mask) | (b[i] & mask);
        i += 1;
    }
    out
}

const fn add_raw<const L: usize>(a: &[u64; L], b: &[u64; L]) -> ([u64; L], u64) {
    let mut out = [0; L];
    let mut carry = 0u128;
    let mut i = 0;
    while i < L {
        let sum = a[i] as u128 + b[i] as u128 + carry;
        out[i] = sum as u64;
        carry = sum >> 64;
        i += 1;
    }
    (out, carry as u64)
}

const fn sub_raw<const L: usize>(a: &[u64; L], b: &[u64; L]) -> ([u64; L], u64) {
    let mut out = [0; L];
    let mut borrow = 0u64;
    let mut i = 0;
    while i < L {
        let diff = (a[i] as u128)
            .wrapping_sub(b[i] as u128)
            .wrapping_sub(borrow as u128);
        out[i] = diff as u64;
        borrow = (diff >> 64) as u64 & 1;
        i += 1;
    }
    (out, borrow)
}

fn less<const L: usize>(a: &[u64; L], b: &[u64; L]) -> bool {
    sub_raw(a, b).1 != 0
}

const fn small<const L: usize>(value: u64) -> [u64; L] {
    let mut out = [0; L];
    out[0] = value;
    out
}

fn from_be_bytes<const L: usize>(bytes: &[u8]) -> [u64; L] {
    let mut out = [0; L];
    for (index, byte) in bytes.iter().rev().enumerate() {
        out[index / 8] |= u64::from(*byte) << (index % 8 * 8);
    }
    out
}

fn to_be_bytes<const L: usize>(a: &[u64; L], length: usize) -> Vec<u8> {
    (0..length)
        .rev()
        .map(|index| (a[index / 8] >> (index % 8 * 8)) as u8)
        .collect()
}

// montgomery arithmetic modulo an odd prime
struct Field<const L: usize> {
    modulus: [u64; L],
    inverse: u64,
    one: [u64; L],
    r2: [u64; L],
}

impl<const L: usize> Field<L> {
    const fn new(modulus: [u64; L]) -> Self {
        let mut inverse = 1u64;
        let mut round = 0;
        while round < 6 {
            inverse = inverse.wrapping_mul(2u64.wrapping_sub(modulus[0].wrapping_mul(inverse)));
            round += 1;
        }
        let mut power = small(1);
        let mut one = power;
        let mut bit = 0;
        while bit < 128 * L {
            if bit == 64 * L {
                one = power;
            }
            power = add_mod(&power, &power, &modulus);
            bit += 1;
        }
        Self {
            modulus,
            inverse: inverse.wrapping_neg(),
            one,
            r2: power,
        }
    }

    fn add(&self, a: &[u64; L], b: &[u64; L]) -> [u64; L] {
        add_mod(a, b, &self.modulus)
    }

    fn sub(&self, a: &[u64; L], b: &[u64; L]) -> [u64; L] {
        let (diff, borrow) = sub_raw(a, b);
        let (added, _) = add_raw(&diff, &self.modulus);
        select(&diff, &added, borrow != 0)
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn mul(&self, a: &[u64; L], b: &[u64; L]) -> [u64; L] {
        let m = &self.modulus;
        let mut t = [0u64; L];
        let mut high = 0u64;
        for &ai in a {
            let mut carry = 0u128;
            for j in 0..L {
                let sum = t[j] as u128 + ai as u128 * b[j] as u128 + carry;
                t[j] = sum as u64;
                carry = sum >> 64;
            }
            let top = high as u128 + carry;
            let k = t[0].wrapping_mul(self.inverse);
            let mut carry = (t[0] as u128 + k as u128 * m[0] as u128) >> 64;
            for j in 1..L {
                let sum = t[j] as u128 + k as u128 * m[j] as u128 + carry;
                t[j - 1] = sum as u64;
                carry = sum >> 64;
            }
            let top = top + carry;
            t[L - 1] = top as u64;
            high = (top >> 64) as u64;
        }
        let (reduced, borrow) = sub_raw(&t, m);
        select(&t, &reduced, (high | (borrow ^ 1)) != 0)
    }

    fn sqr(&self, a: &[u64; L]) -> [u64; L] {
        self.mul(a, a)
    }

    fn enter(&self, a: &[u64; L]) -> [u64; L] {
        self.mul(a, &self.r2)
    }

    fn leave(&self, a: &[u64; L]) -> [u64; L] {
        self.mul(a, &small(1))
    }

    fn pow(&self, base: &[u64; L], exponent: &[u64; L]) -> [u64; L] {
        let mut out = self.one;
        for limb in exponent.iter().rev() {
            for bit in (0..64).rev() {
                out = self.sqr(&out);
                out = select(&out, &self.mul(&out, base), (limb >> bit) & 1 != 0);
            }
        }
        out
    }

    fn invert(&self, a: &[u64; L]) -> [u64; L] {
        self.pow(a, &sub_raw(&self.modulus, &small(2)).0)
    }

    // every modulus here is 3 mod 4
    fn sqrt(&self, a: &[u64; L]) -> Option<[u64; L]> {
        let quarter = std::array::from_fn(|i| {
            let above = self.modulus.get(i + 1).copied().unwrap_or(0);
            (self.modulus[i] >> 2) | (above << 62)
        });
        let root = self.pow(a, &add_raw(&quarter, &small(1)).0);
        ct_eq(&self.sqr(&root), a).then_some(root)
    }
}

const fn add_mod<const L: usize>(a: &[u64; L], b: &[u64; L], m: &[u64; L]) -> [u64; L] {
    let (sum, carry) = add_raw(a, b);
    let (reduced, borrow) = sub_raw(&sum, m);
    select(&sum, &reduced, (carry | (borrow ^ 1)) != 0)
}

#[derive(Clone, Copy)]
struct Point<const L: usize> {
    x: [u64; L],
    y: [u64; L],
    z: [u64; L],
}

impl<const L: usize> Point<L> {
    fn is_infinity(&self) -> bool {
        is_zero(&self.z)
    }

    fn select(a: &Self, b: &Self, pick_b: bool) -> Self {
        Self {
            x: select(&a.x, &b.x, pick_b),
            y: select(&a.y, &b.y, pick_b),
            z: select(&a.z, &b.z, pick_b),
        }
    }
}

struct Curve<const L: usize> {
    p: Field<L>,
    n: Field<L>,
    b: [u64; L],
    generator: ([u64; L], [u64; L]),
    bits: usize,
    oid: &'static [u8],
}

static P256: Curve<4> = Curve {
    p: Field::new(limbs(
        "ffffffff00000001000000000000000000000000ffffffffffffffffffffffff",
    )),
    n: Field::new(limbs(
        "ffffffff00000000ffffffffffffffffbce6faada7179e84f3b9cac2fc632551",
    )),
    b: limbs("5ac635d8aa3a93e7b3ebbd55769886bc651d06b0cc53b0f63bce3c3e27d2604b"),
    generator: (
        limbs("6b17d1f2e12c4247f8bce6e563a440f277037d812deb33a0f4a13945d898c296"),
        limbs("4fe342e2fe1a7f9b8ee7eb4a7c0f9e162bce33576b315ececbb6406837bf51f5"),
    ),
    bits: 256,
    oid: &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07],
};

static P384: Curve<6> = Curve {
    p: Field::new(limbs(concat!(
        "fffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffe",
        "ffffffff0000000000000000ffffffff",
    ))),
    n: Field::new(limbs(concat!(
        "ffffffffffffffffffffffffffffffffffffffffffffffffc7634d81f4372ddf",
        "581a0db248b0a77aecec196accc52973",
    ))),
    b: limbs(concat!(
        "b3312fa7e23ee7e4988e056be3f82d19181d9c6efe8141120314088f5013875a",
        "c656398d8a2ed19d2a85c8edd3ec2aef",
    )),
    generator: (
        limbs(concat!(
            "aa87ca22be8b05378eb1c71ef320ad746e1d3b628ba79b9859f741e082542a38",
            "5502f25dbf55296c3a545e3872760ab7",
        )),
        limbs(concat!(
            "3617de4a96262c6f5d9e98bf9292dc29f8f41dbd289a147ce9da3113b5f0b8c0",
            "0a60b1ce1d7e819d7a431d7c90ea0e5f",
        )),
    ),
    bits: 384,
    oid: &[0x2b, 0x81, 0x04, 0x00, 0x22],
};

static P521: Curve<9> = Curve {
    p: Field::new(limbs(concat!(
        "01ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
        "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
    ))),
    n: Field::new(limbs(concat!(
        "01fffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffa",
        "51868783bf2f966b7fcc0148f709a5d03bb5c9b8899c47aebb6fb71e91386409",
    ))),
    b: limbs(concat!(
        "0051953eb9618e1c9a1f929a21a0b68540eea2da725b99b315f3b8b489918ef109e1",
        "56193951ec7e937b1652c0bd3bb1bf073573df883d2c34f1ef451fd46b503f00",
    )),
    generator: (
        limbs(concat!(
            "00c6858e06b70404e9cd9e3ecb662395b4429c648139053fb521f828af606b4d3dba",
            "a14b5e77efe75928fe1dc127a2ffa8de3348b3c1856a429bf97e7e31c2e5bd66",
        )),
        limbs(concat!(
            "011839296a789a3bc0045c8a5fb42c7d1bd998f54449579b446817afbd17273e662c",
            "97ee72995ef42640c550b9013fad0761353c7086a272c24088be94769fd16650",
        )),
    ),
    bits: 521,
    oid: &[0x2b, 0x81, 0x04, 0x00, 0x23],
};

impl<const L: usize> Curve<L> {
    const fn bytes(&self) -> usize {
        self.bits.div_ceil(8)
    }

    fn infinity(&self) -> Point<L> {
        Point {
            x: self.p.one,
            y: self.p.one,
            z: [0; L],
        }
    }

    fn point(&self, (x, y): &([u64; L], [u64; L])) -> Point<L> {
        Point {
            x: self.p.enter(x),
            y: self.p.enter(y),
            z: self.p.one,
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn double(&self, a: &Point<L>) -> Point<L> {
        let f = &self.p;
        let delta = f.sqr(&a.z);
        let gamma = f.sqr(&a.y);
        let beta = f.mul(&a.x, &gamma);
        let slope = f.mul(&f.sub(&a.x, &delta), &f.add(&a.x, &delta));
        let alpha = f.add(&f.add(&slope, &slope), &slope);
        let beta2 = f.add(&beta, &beta);
        let beta4 = f.add(&beta2, &beta2);
        let x = f.sub(&f.sqr(&alpha), &f.add(&beta4, &beta4));
        let z = f.sub(&f.sub(&f.sqr(&f.add(&a.y, &a.z)), &gamma), &delta);
        let gamma2 = f.sqr(&f.add(&gamma, &gamma));
        let y = f.sub(&f.mul(&alpha, &f.sub(&beta4, &x)), &f.add(&gamma2, &gamma2));
        Point::select(&Point { x, y, z }, &self.infinity(), a.is_infinity())
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn add(&self, a: &Point<L>, b: &Point<L>) -> Point<L> {
        let f = &self.p;
        let z1z1 = f.sqr(&a.z);
        let z2z2 = f.sqr(&b.z);
        let u1 = f.mul(&a.x, &z2z2);
        let u2 = f.mul(&b.x, &z1z1);
        let s1 = f.mul(&a.y, &f.mul(&b.z, &z2z2));
        let s2 = f.mul(&b.y, &f.mul(&a.z, &z1z1));
        let h = f.sub(&u2, &u1);
        let rise = f.sub(&s2, &s1);
        let i = f.sqr(&f.add(&h, &h));
        let j = f.mul(&h, &i);
        let r = f.add(&rise, &rise);
        let v = f.mul(&u1, &i);
        let x = f.sub(&f.sub(&f.sqr(&r), &j), &f.add(&v, &v));
        let y = f.sub(&f.mul(&r, &f.sub(&v, &x)), &f.mul(&f.add(&s1, &s1), &j));
        let z = f.mul(&f.sub(&f.sub(&f.sqr(&f.add(&a.z, &b.z)), &z1z1), &z2z2), &h);
        let same_x = is_zero(&h);
        let same_y = is_zero(&rise);
        let mut out = Point::select(&Point { x, y, z }, &self.double(a), same_x & same_y);
        out = Point::select(&out, &self.infinity(), same_x & !same_y);
        out = Point::select(&out, b, a.is_infinity());
        Point::select(&out, a, b.is_infinity())
    }

    fn multiply(&self, point: &Point<L>, scalar: &[u64; L]) -> Point<L> {
        let mut table = [self.infinity(); 16];
        table[1] = *point;
        for i in 2..16 {
            table[i] = self.add(&table[i - 1], point);
        }
        let mut out = self.infinity();
        for limb in scalar.iter().rev() {
            for shift in (0..64).step_by(4).rev() {
                for _ in 0..4 {
                    out = self.double(&out);
                }
                let nibble = (limb >> shift) as usize & 15;
                let mut chosen = table[0];
                for (index, entry) in table.iter().enumerate() {
                    chosen = Point::select(&chosen, entry, index == nibble);
                }
                out = self.add(&out, &chosen);
            }
        }
        out
    }

    fn affine(&self, point: &Point<L>) -> Result<([u64; L], [u64; L]), String> {
        if point.is_infinity() {
            return Err("the point is at infinity".to_string());
        }
        let f = &self.p;
        let inverse = f.invert(&point.z);
        let square = f.sqr(&inverse);
        Ok((
            f.leave(&f.mul(&point.x, &square)),
            f.leave(&f.mul(&point.y, &f.mul(&square, &inverse))),
        ))
    }

    fn encode(&self, (x, y): &([u64; L], [u64; L])) -> Vec<u8> {
        let mut out = vec![4];
        out.extend(to_be_bytes(x, self.bytes()));
        out.extend(to_be_bytes(y, self.bytes()));
        out
    }

    fn decode(&self, bytes: &[u8]) -> Result<([u64; L], [u64; L]), String> {
        let invalid = || "the public point is not on the curve".to_string();
        let f = &self.p;
        let (&tag, rest) = bytes.split_first().ok_or_else(invalid)?;
        let expected = match tag {
            4 => 2 * self.bytes(),
            2 | 3 => self.bytes(),
            _ => return Err(invalid()),
        };
        if rest.len() != expected {
            return Err(invalid());
        }
        let (x, y) = rest.split_at(self.bytes());
        let (x, y) = (from_be_bytes(x), from_be_bytes(y));
        if !less(&x, &f.modulus) || !less(&y, &f.modulus) {
            return Err(invalid());
        }
        let xm = f.enter(&x);
        let three = f.add(&f.add(&f.one, &f.one), &f.one);
        let square = f.add(&f.mul(&f.sub(&f.sqr(&xm), &three), &xm), &f.enter(&self.b));
        if tag == 4 {
            return ct_eq(&f.sqr(&f.enter(&y)), &square)
                .then_some((x, y))
                .ok_or_else(invalid);
        }
        let y = f.leave(&f.sqrt(&square).ok_or_else(invalid)?);
        if y[0] & 1 == u64::from(tag & 1) {
            Ok((x, y))
        } else {
            Ok((x, sub_raw(&f.modulus, &y).0))
        }
    }

    fn scalar(&self, bytes: &[u8]) -> Result<[u64; L], String> {
        if bytes.len() != self.bytes() {
            return Err("the private key has the wrong length".to_string());
        }
        let scalar = from_be_bytes(bytes);
        if is_zero(&scalar) || !less(&scalar, &self.n.modulus) {
            return Err("the private key is out of range".to_string());
        }
        Ok(scalar)
    }

    fn public_from_private(&self, private: &[u8]) -> Result<Vec<u8>, String> {
        let scalar = self.scalar(private)?;
        let point = self.multiply(&self.point(&self.generator), &scalar);
        Ok(self.encode(&self.affine(&point)?))
    }

    fn generate(&self) -> Result<(Vec<u8>, Vec<u8>), String> {
        let mut private = vec![0; self.bytes()];
        loop {
            super::fill_random(&mut private).map_err(|error| error.to_string())?;
            private[0] &= 0xff >> (self.bytes() * 8 - self.bits);
            if self.scalar(&private).is_ok() {
                let public = self.public_from_private(&private)?;
                return Ok((private, public));
            }
        }
    }

    // rfc 6979 section 2.3.2
    fn leading_bits(&self, bytes: &[u8]) -> [u64; L] {
        if bytes.len() * 8 <= self.bits {
            return from_be_bytes(bytes);
        }
        let mut out: [u64; L] = from_be_bytes(&bytes[..self.bytes()]);
        let extra = self.bytes() * 8 - self.bits;
        if extra > 0 {
            for i in 0..L {
                let above = out.get(i + 1).copied().unwrap_or(0);
                out[i] = (out[i] >> extra) | (above << (64 - extra));
            }
        }
        out
    }

    // the value is below 2^bits, so one subtraction is enough
    fn reduce(&self, value: &[u64; L]) -> [u64; L] {
        let (reduced, borrow) = sub_raw(value, &self.n.modulus);
        select(value, &reduced, borrow == 0)
    }

    fn sign(&self, private: &[u8], hash: &str, digest: &[u8]) -> Result<Vec<u8>, String> {
        let n = &self.n;
        let scalar = self.scalar(private)?;
        let message = self.reduce(&self.leading_bits(digest));
        let mut seed = private.to_vec();
        seed.extend(to_be_bytes(&message, self.bytes()));
        let mut key = vec![0; digest.len()];
        let mut value = vec![1; digest.len()];
        for round in [0, 1] {
            let input = [&value[..], &[round], &seed].concat();
            key = super::subtle_hmac(hash, &key, &input)?;
            value = super::subtle_hmac(hash, &key, &value)?;
        }
        loop {
            let mut candidate = Vec::new();
            while candidate.len() < self.bytes() {
                value = super::subtle_hmac(hash, &key, &value)?;
                candidate.extend_from_slice(&value);
            }
            let nonce = self.leading_bits(&candidate);
            if !is_zero(&nonce) && less(&nonce, &n.modulus) {
                let point = self.multiply(&self.point(&self.generator), &nonce);
                let r = self.reduce(&self.affine(&point)?.0);
                let sum = n.add(&n.enter(&message), &n.mul(&n.enter(&r), &n.enter(&scalar)));
                let s = n.leave(&n.mul(&n.invert(&n.enter(&nonce)), &sum));
                if !is_zero(&r) && !is_zero(&s) {
                    let mut signature = to_be_bytes(&r, self.bytes());
                    signature.extend(to_be_bytes(&s, self.bytes()));
                    return Ok(signature);
                }
            }
            key = super::subtle_hmac(hash, &key, &[&value[..], &[0]].concat())?;
            value = super::subtle_hmac(hash, &key, &value)?;
        }
    }

    fn verify(&self, public: &[u8], digest: &[u8], signature: &[u8]) -> bool {
        let n = &self.n;
        if signature.len() != 2 * self.bytes() {
            return false;
        }
        let (r, s) = signature.split_at(self.bytes());
        let (Ok(r), Ok(s), Ok(public)) = (self.scalar(r), self.scalar(s), self.decode(public))
        else {
            return false;
        };
        let message = self.reduce(&self.leading_bits(digest));
        let w = n.invert(&n.enter(&s));
        let u1 = n.leave(&n.mul(&n.enter(&message), &w));
        let u2 = n.leave(&n.mul(&n.enter(&r), &w));
        let sum = self.add(
            &self.multiply(&self.point(&self.generator), &u1),
            &self.multiply(&self.point(&public), &u2),
        );
        self.affine(&sum)
            .is_ok_and(|(x, _)| ct_eq(&self.reduce(&x), &r))
    }

    fn agree(&self, private: &[u8], public: &[u8]) -> Result<Vec<u8>, String> {
        let scalar = self.scalar(private)?;
        let point = self.point(&self.decode(public)?);
        let shared = self.affine(&self.multiply(&point, &scalar))?;
        Ok(to_be_bytes(&shared.0, self.bytes()))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum NamedCurve {
    P256,
    P384,
    P521,
}

macro_rules! on_curve {
    ($named:expr, $curve:ident => $body:expr) => {
        match $named {
            NamedCurve::P256 => {
                let $curve = &P256;
                $body
            }
            NamedCurve::P384 => {
                let $curve = &P384;
                $body
            }
            NamedCurve::P521 => {
                let $curve = &P521;
                $body
            }
        }
    };
}

impl NamedCurve {
    pub(super) fn parse(name: &str) -> Option<Self> {
        [Self::P256, Self::P384, Self::P521]
            .into_iter()
            .find(|curve| curve.name() == name)
    }

    pub(super) fn name(self) -> &'static str {
        match self {
            Self::P256 => "P-256",
            Self::P384 => "P-384",
            Self::P521 => "P-521",
        }
    }

    pub(super) fn bytes(self) -> usize {
        on_curve!(self, curve => curve.bytes())
    }

    fn oid(self) -> &'static [u8] {
        on_curve!(self, curve => curve.oid)
    }

    // checks a compressed or uncompressed point and returns it uncompressed
    pub(super) fn public_point(self, bytes: &[u8]) -> Result<Vec<u8>, String> {
        on_curve!(self, curve => Ok(curve.encode(&curve.decode(bytes)?)))
    }

    pub(super) fn public_from_private(self, private: &[u8]) -> Result<Vec<u8>, String> {
        on_curve!(self, curve => curve.public_from_private(private))
    }

    pub(super) fn generate(self) -> Result<(Vec<u8>, Vec<u8>), String> {
        on_curve!(self, curve => curve.generate())
    }

    pub(super) fn sign(self, private: &[u8], hash: &str, digest: &[u8]) -> Result<Vec<u8>, String> {
        on_curve!(self, curve => curve.sign(private, hash, digest))
    }

    pub(super) fn verify(self, public: &[u8], digest: &[u8], signature: &[u8]) -> bool {
        on_curve!(self, curve => curve.verify(public, digest, signature))
    }

    pub(super) fn agree(self, private: &[u8], public: &[u8]) -> Result<Vec<u8>, String> {
        on_curve!(self, curve => curve.agree(private, public))
    }

    fn algorithm_der(self) -> Vec<u8> {
        let mut ids = tlv(0x06, OID_EC_PUBLIC_KEY);
        ids.extend(tlv(0x06, self.oid()));
        tlv(0x30, &ids)
    }

    fn take_algorithm(self, der: &[u8]) -> Result<&[u8], String> {
        der.strip_prefix(&self.algorithm_der()[..])
            .ok_or_else(|| "the key is for another algorithm or curve".to_string())
    }

    pub(super) fn encode_spki(self, public: &[u8]) -> Vec<u8> {
        let mut body = self.algorithm_der();
        body.extend(tlv(0x03, &[&[0], public].concat()));
        tlv(0x30, &body)
    }

    pub(super) fn decode_spki(self, der: &[u8]) -> Result<Vec<u8>, String> {
        let body = take_last(der, 0x30)?;
        let bits = take_last(self.take_algorithm(body)?, 0x03)?;
        self.public_point(bits.strip_prefix(&[0]).ok_or_else(malformed)?)
    }

    pub(super) fn encode_pkcs8(self, private: &[u8], public: &[u8]) -> Vec<u8> {
        let mut key = vec![0x02, 1, 1];
        key.extend(tlv(0x04, private));
        key.extend(tlv(0xa1, &tlv(0x03, &[&[0], public].concat())));
        let mut body = vec![0x02, 1, 0];
        body.extend(self.algorithm_der());
        body.extend(tlv(0x04, &tlv(0x30, &key)));
        tlv(0x30, &body)
    }

    pub(super) fn decode_pkcs8(self, der: &[u8]) -> Result<(Vec<u8>, Vec<u8>), String> {
        let body = take_last(der, 0x30)?;
        let body = body.strip_prefix(&[0x02, 1, 0]).ok_or_else(malformed)?;
        let key = take_last(take_last(self.take_algorithm(body)?, 0x04)?, 0x30)?;
        let key = key.strip_prefix(&[0x02, 1, 1]).ok_or_else(malformed)?;
        let (private, mut rest) = take(key, 0x04)?;
        let public = self.public_from_private(private)?;
        if rest.first() == Some(&0xa0) {
            let (parameters, after) = take(rest, 0xa0)?;
            if take_last(parameters, 0x06)? != self.oid() {
                return Err("the key is for another curve".to_string());
            }
            rest = after;
        }
        if !rest.is_empty() {
            let bits = take_last(take_last(rest, 0xa1)?, 0x03)?;
            let embedded = bits.strip_prefix(&[0]).ok_or_else(malformed)?;
            if self.public_point(embedded)? != public {
                return Err("the public key does not belong to the private key".to_string());
            }
        }
        Ok((private.to_vec(), public))
    }
}

fn malformed() -> String {
    "malformed DER".to_string()
}

fn tlv(tag: u8, payload: &[u8]) -> Vec<u8> {
    let length = payload.len();
    let mut out = vec![tag];
    match length {
        0..0x80 => out.push(length as u8),
        0x80..0x100 => out.extend([0x81, length as u8]),
        _ => out.extend([0x82, (length >> 8) as u8, length as u8]),
    }
    out.extend_from_slice(payload);
    out
}

fn take(der: &[u8], tag: u8) -> Result<(&[u8], &[u8]), String> {
    let (&found, rest) = der.split_first().ok_or_else(malformed)?;
    let (&first, rest) = rest.split_first().ok_or_else(malformed)?;
    let (length, rest) = match (first, rest) {
        (0..=0x7f, rest) => (first as usize, rest),
        // longer forms are refused where a shorter one fits, per x.690
        (0x81, [length @ 0x80..=0xff, rest @ ..]) => (*length as usize, rest),
        (0x82, [high @ 1..=0xff, low, rest @ ..]) => ((*high as usize) << 8 | *low as usize, rest),
        _ => return Err(malformed()),
    };
    if found != tag || rest.len() < length {
        return Err(malformed());
    }
    Ok(rest.split_at(length))
}

fn take_last(der: &[u8], tag: u8) -> Result<&[u8], String> {
    match take(der, tag)? {
        (body, []) => Ok(body),
        _ => Err(malformed()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(text: &str) -> Vec<u8> {
        (0..text.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&text[i..i + 2], 16).expect("hex byte"))
            .collect()
    }

    fn digest(hash: &str, text: &str) -> Vec<u8> {
        super::super::subtle_digest(hash, text.as_bytes()).expect("a known hash")
    }

    fn laws<const L: usize>(curve: &Curve<L>) {
        let base = curve.point(&curve.generator);
        assert!(curve.multiply(&base, &curve.n.modulus).is_infinity());
        let last = sub_raw(&curve.n.modulus, &small(1)).0;
        let (x, y) = curve
            .affine(&curve.multiply(&base, &last))
            .expect("a point");
        assert_eq!(x, curve.generator.0);
        assert_eq!(y, sub_raw(&curve.p.modulus, &curve.generator.1).0);
    }

    #[test]
    fn curves_have_their_order() {
        laws(&P256);
        laws(&P384);
        laws(&P521);
    }

    // rfc 6979 appendices a.2.5 and a.2.6
    #[test]
    fn deterministic_signatures_match_rfc6979() {
        for (curve, hash, private, public, sample, test) in [
            (
                NamedCurve::P256,
                "SHA-256",
                "c9afa9d845ba75166b5c215767b1d6934e50c3db36e89b127b8a622b120f6721",
                "0460fed4ba255a9d31c961eb74c6356d68c049b8923b61fa6ce669622e60f29fb67903fe1008b8bc99a41ae9e95628bc64f2f1b20c2d7e9f5177a3c294d4462299",
                "efd48b2aacb6a8fd1140dd9cd45e81d69d2c877b56aaf991c34d0ea84eaf3716f7cb1c942d657c41d436c7a1b6e29f65f3e900dbb9aff4064dc4ab2f843acda8",
                "f1abb023518351cd71d881567b1ea663ed3efcf6c5132b354f28d3b0b7d38367019f4113742a2b14bd25926b49c649155f267e60d3814b4c0cc84250e46f0083",
            ),
            (
                NamedCurve::P384,
                "SHA-384",
                "6b9d3dad2e1b8c1c05b19875b6659f4de23c3b667bf297ba9aa47740787137d896d5724e4c70a825f872c9ea60d2edf5",
                "04ec3a4e415b4e19a4568618029f427fa5da9a8bc4ae92e02e06aae5286b300c64def8f0ea9055866064a254515480bc138015d9b72d7d57244ea8ef9ac0c621896708a59367f9dfb9f54ca84b3f1c9db1288b231c3ae0d4fe7344fd2533264720",
                "94edbb92a5ecb8aad4736e56c691916b3f88140666ce9fa73d64c4ea95ad133c81a648152e44acf96e36dd1e80fabe4699ef4aeb15f178cea1fe40db2603138f130e740a19624526203b6351d0a3a94fa329c145786e679e7b82c71a38628ac8",
                "8203b63d3c853e8d77227fb377bcf7b7b772e97892a80f36ab775d509d7a5feb0542a7f0812998da8f1dd3ca3cf023dbddd0760448d42d8a43af45af836fce4de8be06b485e9b61b827c2f13173923e06a739f040649a667bf3b828246baa5a5",
            ),
        ] {
            let (private, public) = (hex(private), hex(public));
            assert_eq!(curve.public_from_private(&private).unwrap(), public);
            for (text, expected) in [("sample", sample), ("test", test)] {
                let digest = digest(hash, text);
                let signature = curve.sign(&private, hash, &digest).unwrap();
                assert_eq!(signature, hex(expected));
                assert!(curve.verify(&public, &digest, &signature));
            }
            assert!(!curve.verify(&public, &digest(hash, "sample"), &hex(test)));
        }
    }

    // rfc 5903 sections 8.1 and 8.2
    #[test]
    fn agreement_matches_rfc5903() {
        for (curve, one, other, expected) in [
            (
                NamedCurve::P256,
                "c88f01f510d9ac3f70a292daa2316de544e9aab8afe84049c62a9c57862d1433",
                "c6ef9c5d78ae012a011164acb397ce2088685d8f06bf9be0b283ab46476bee53",
                "d6840f6b42f6edafd13116e0e12565202fef8e9ece7dce03812464d04b9442de",
            ),
            (
                NamedCurve::P384,
                "099f3c7034d4a2c699884d73a375a67f7624ef7c6b3c0f160647b67414dce655e35b538041e649ee3faef896783ab194",
                "41cb0779b4bdb85d47846725fbec3c9430fab46cc8dc5060855cc9bda0aa2942e0308312916b8ed2960e4bd55a7448fc",
                "11187331c279962d93d604243fd592cb9d0a926f422e47187521287e7156c5c4d603135569b9e9d09cf5d4a270f59746",
            ),
        ] {
            let (one, other) = (hex(one), hex(other));
            let to_other = curve.public_from_private(&other).unwrap();
            let to_one = curve.public_from_private(&one).unwrap();
            assert_eq!(curve.agree(&one, &to_other).unwrap(), hex(expected));
            assert_eq!(curve.agree(&other, &to_one).unwrap(), hex(expected));
        }
    }

    // values made with openssl
    #[test]
    fn p521_matches_openssl() {
        let curve = NamedCurve::P521;
        let private = hex(
            "018e031ba85995d18a1a5996aa8b4d2063ae254c5302a4a3368e003112da2f25ea617023934700f242555cb8e0eb96e10b04ff49afed338ab6de96ecedbb9b93fd5a",
        );
        let public = hex(
            "04005991038d10fadb133aefe9edfc787ae55f259e056016741cca0fc06eda4092a5397598a8e8295319261d1d031520f7188e81efcac8a0d21c0f9ec0a0bb3dc38ccc008a0092c3677698f36cbe0611f11c066a2a07803bd6819765c780b240a4b5bdd423bc85da09e6fe1c5bcba074b3cdc3fadb2a1a3af8cfba74f304498315ae24ec43",
        );
        assert_eq!(curve.public_from_private(&private).unwrap(), public);
        let peer = hex(
            "0401cbf683d6d3a5a4568356581b64eff8aab6c9adefd5a20bc80dbda9660437281c1f54b1619777cd046b3be09507f882f0c774915e777a6af5831fcf3e089245e6d50181fba695cc9e26d6da25a8d78fe471c9f05f3f6be89a333b2eb56359766e0be55c4a257881246222388f891e669e6f351dba138c8057372b3532a818edb23c3931",
        );
        let secret = hex(
            "0011e9e75dff0e0c536ed03059dd4898db49844d29921801bee93d8d9a6448f18568c4c0e9ff0d44129d120e00dd1175bfff92b3d73f89248d5d5338194131aaa4a6",
        );
        assert_eq!(curve.agree(&private, &peer).unwrap(), secret);
        let signature = hex(
            "0192559992c0102c7b6c9dde9f44a89565a0f893ea155086b83cb4b605abec85c5ca270bb90acc6451bb0bc8391749097b9d33eb933dcfb9ab058cec86782778a2cb0179d2812ff8281f87de5cb2dea79e719e8785a397c3dfb3fbfc70455bf24d07bea37df20674a456e02bcba46d2f2ec36b3d340a0f8c0d1cf7a977a80a54e95169c0",
        );
        assert!(curve.verify(&public, &digest("SHA-256", "sample"), &signature));
        assert!(!curve.verify(&public, &digest("SHA-256", "test"), &signature));
        assert_eq!(
            curve.encode_spki(&public),
            hex(
                "30819b301006072a8648ce3d020106052b810400230381860004005991038d10fadb133aefe9edfc787ae55f259e056016741cca0fc06eda4092a5397598a8e8295319261d1d031520f7188e81efcac8a0d21c0f9ec0a0bb3dc38ccc008a0092c3677698f36cbe0611f11c066a2a07803bd6819765c780b240a4b5bdd423bc85da09e6fe1c5bcba074b3cdc3fadb2a1a3af8cfba74f304498315ae24ec43"
            )
        );
        assert_eq!(
            curve.encode_pkcs8(&private, &public),
            hex(
                "3081ee020100301006072a8648ce3d020106052b810400230481d63081d30201010442018e031ba85995d18a1a5996aa8b4d2063ae254c5302a4a3368e003112da2f25ea617023934700f242555cb8e0eb96e10b04ff49afed338ab6de96ecedbb9b93fd5aa181890381860004005991038d10fadb133aefe9edfc787ae55f259e056016741cca0fc06eda4092a5397598a8e8295319261d1d031520f7188e81efcac8a0d21c0f9ec0a0bb3dc38ccc008a0092c3677698f36cbe0611f11c066a2a07803bd6819765c780b240a4b5bdd423bc85da09e6fe1c5bcba074b3cdc3fadb2a1a3af8cfba74f304498315ae24ec43"
            )
        );
    }

    #[test]
    fn keys_round_trip_and_bad_points_are_refused() {
        for curve in [NamedCurve::P256, NamedCurve::P384, NamedCurve::P521] {
            let (private, public) = curve.generate().unwrap();
            let size = curve.bytes();
            assert_eq!((private.len(), public.len()), (size, 2 * size + 1));
            let digest = digest("SHA-512", "text");
            let signature = curve.sign(&private, "SHA-512", &digest).unwrap();
            assert!(curve.verify(&public, &digest, &signature));
            let mut compressed = public[..=size].to_vec();
            compressed[0] = 2 + (public[2 * size] & 1);
            assert_eq!(curve.public_point(&compressed).unwrap(), public);
            assert_eq!(
                curve.decode_spki(&curve.encode_spki(&public)).unwrap(),
                public
            );
            let pkcs8 = curve.encode_pkcs8(&private, &public);
            assert_eq!(
                curve.decode_pkcs8(&pkcs8).unwrap(),
                (private, public.clone())
            );
            let mut off = public;
            off[2 * size] ^= 1;
            assert!(curve.public_point(&off).is_err());
            assert!(curve.public_from_private(&vec![0; size]).is_err());
            assert!(!curve.verify(&compressed, &digest, &vec![0; 2 * size]));
        }
    }
}
