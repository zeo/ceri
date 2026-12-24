// the key objects of web crypto and the operations crypto.subtle runs on them

use std::rc::Rc;

use super::curve25519::{self, OkpKind};
use super::nist_curves::NamedCurve;
use super::object::{JsObject, ObjectClass, new_object};
use super::rsa::{self, RsaKeyMaterial};
use super::subtle::{
    aes_cbc_decrypt, aes_cbc_encrypt, aes_ctr_crypt, aes_gcm_decrypt, aes_gcm_encrypt,
    aes_kw_unwrap, aes_kw_wrap, ct_eq, hkdf_derive, pbkdf2_derive,
};
use super::{
    Builtin, ScriptError, ScriptRuntime, StorageReader, StorageWriter, Value, dom_exception,
    fill_random, heap, operations, subtle_base64url_decode, subtle_base64url_encode,
    subtle_buffer_bytes, subtle_digest, subtle_hash_block_size, subtle_hmac, typed,
};

const ENCRYPT: u8 = 1;
const DECRYPT: u8 = 1 << 1;
const SIGN: u8 = 1 << 2;
const VERIFY: u8 = 1 << 3;
const DERIVE_KEY: u8 = 1 << 4;
const DERIVE_BITS: u8 = 1 << 5;
const WRAP: u8 = 1 << 6;
const UNWRAP: u8 = 1 << 7;
const DERIVE: u8 = DERIVE_KEY | DERIVE_BITS;

const USAGES: [&str; 8] = [
    "encrypt",
    "decrypt",
    "sign",
    "verify",
    "deriveKey",
    "deriveBits",
    "wrapKey",
    "unwrapKey",
];

const HASHES: [&str; 4] = ["SHA-1", "SHA-256", "SHA-384", "SHA-512"];

const MAX_KEY_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Algorithm {
    RsaSsa,
    RsaPss,
    RsaOaep,
    Ecdsa,
    Ecdh,
    Ed25519,
    X25519,
    AesCtr,
    AesCbc,
    AesGcm,
    AesKw,
    Hmac,
    Hkdf,
    Pbkdf2,
    Digest(&'static str),
}

const SIGNING: &[&str] = &["generateKey", "importKey", "exportKey", "sign", "verify"];
const AGREEING: &[&str] = &[
    "generateKey",
    "importKey",
    "exportKey",
    "deriveBits",
    "deriveKey",
];
const STRETCHING: &[&str] = &["importKey", "deriveBits", "deriveKey"];
const CIPHER: &[&str] = &[
    "generateKey",
    "importKey",
    "exportKey",
    "encrypt",
    "decrypt",
    "wrapKey",
    "unwrapKey",
];
const WRAPPING: &[&str] = &[
    "generateKey",
    "importKey",
    "exportKey",
    "wrapKey",
    "unwrapKey",
];
const HASHING: &[&str] = &["digest"];

type Entry = (&'static str, Algorithm, &'static [&'static str]);

static ALGORITHMS: [Entry; 18] = [
    ("RSASSA-PKCS1-v1_5", Algorithm::RsaSsa, SIGNING),
    ("RSA-PSS", Algorithm::RsaPss, SIGNING),
    ("RSA-OAEP", Algorithm::RsaOaep, CIPHER),
    ("ECDSA", Algorithm::Ecdsa, SIGNING),
    ("ECDH", Algorithm::Ecdh, AGREEING),
    ("Ed25519", Algorithm::Ed25519, SIGNING),
    ("X25519", Algorithm::X25519, AGREEING),
    ("AES-CTR", Algorithm::AesCtr, CIPHER),
    ("AES-CBC", Algorithm::AesCbc, CIPHER),
    ("AES-GCM", Algorithm::AesGcm, CIPHER),
    ("AES-KW", Algorithm::AesKw, WRAPPING),
    ("HMAC", Algorithm::Hmac, SIGNING),
    ("HKDF", Algorithm::Hkdf, STRETCHING),
    ("PBKDF2", Algorithm::Pbkdf2, STRETCHING),
    ("SHA-1", Algorithm::Digest(HASHES[0]), HASHING),
    ("SHA-256", Algorithm::Digest(HASHES[1]), HASHING),
    ("SHA-384", Algorithm::Digest(HASHES[2]), HASHING),
    ("SHA-512", Algorithm::Digest(HASHES[3]), HASHING),
];

impl Algorithm {
    fn name(self) -> &'static str {
        ALGORITHMS
            .iter()
            .find(|entry| entry.1 == self)
            .map_or("", |entry| entry.0)
    }

    // what a public key and a private or secret key may be used for
    fn allowed_usages(self) -> (u8, u8) {
        match self {
            Self::RsaSsa | Self::RsaPss | Self::Ecdsa | Self::Ed25519 => (VERIFY, SIGN),
            Self::RsaOaep => (ENCRYPT | WRAP, DECRYPT | UNWRAP),
            Self::Ecdh | Self::X25519 => (0, DERIVE),
            Self::AesCtr | Self::AesCbc | Self::AesGcm => (0, ENCRYPT | DECRYPT | WRAP | UNWRAP),
            Self::AesKw => (0, WRAP | UNWRAP),
            Self::Hmac => (0, SIGN | VERIFY),
            Self::Hkdf | Self::Pbkdf2 => (0, DERIVE),
            Self::Digest(_) => (0, 0),
        }
    }

    fn is_rsa(self) -> bool {
        matches!(self, Self::RsaSsa | Self::RsaPss | Self::RsaOaep)
    }

    fn is_aes(self) -> bool {
        matches!(
            self,
            Self::AesCtr | Self::AesCbc | Self::AesGcm | Self::AesKw
        )
    }

    fn is_curve(self) -> bool {
        matches!(self, Self::Ecdsa | Self::Ecdh)
    }

    fn okp(self) -> Option<OkpKind> {
        match self {
            Self::Ed25519 => Some(OkpKind::Ed25519),
            Self::X25519 => Some(OkpKind::X25519),
            _ => None,
        }
    }

    fn has_secret_keys(self) -> bool {
        !self.is_rsa() && !self.is_curve() && self.okp().is_none()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeyKind {
    Secret,
    Public,
    Private,
}

// curve keys hold the private part followed by the public one, rsa keys their numbers in order
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct KeyData {
    kind: KeyKind,
    algorithm: Algorithm,
    hash: Option<&'static str>,
    curve: Option<NamedCurve>,
    bits: u32,
    extractable: bool,
    usages: u8,
    bytes: Vec<u8>,
}

pub(super) struct CryptoKey {
    data: KeyData,
    algorithm: Value,
    usages: Value,
}

impl CryptoKey {
    pub(super) fn data(&self) -> &KeyData {
        &self.data
    }

    pub(super) fn trace(&self, tracer: &mut heap::Tracer) {
        tracer.trace_value(&self.algorithm);
        tracer.trace_value(&self.usages);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Format {
    Raw,
    Spki,
    Pkcs8,
    Jwk,
}

enum Source {
    Bytes(Vec<u8>),
    Jwk(Value),
}

// an algorithm argument, read member by member as an operation needs it
struct Params {
    operation: &'static str,
    algorithm: Algorithm,
    dictionary: &'static str,
    value: Value,
}

fn text(value: &str) -> Value {
    Value::String(value.into())
}

fn buffer(bytes: Vec<u8>) -> Value {
    Value::Bytes(Rc::new(std::cell::RefCell::new(bytes.into())))
}

fn prefix(operation: &str) -> String {
    format!("Failed to execute '{operation}' on 'SubtleCrypto': ")
}

fn usage_names(usages: u8) -> impl Iterator<Item = &'static str> {
    (0..8)
        .filter(move |bit| usages & (1 << bit) != 0)
        .map(|bit| USAGES[bit])
}

fn clear_unused_bits(bytes: &mut [u8], bits: usize) {
    if let Some(last) = bytes.last_mut()
        && !bits.is_multiple_of(8)
    {
        *last &= 0xffu8 << (8 - bits % 8);
    }
}

fn random(length: usize) -> Result<Vec<u8>, String> {
    let mut bytes = vec![0; length];
    fill_random(&mut bytes).map_err(|error| error.to_string())?;
    Ok(bytes)
}

fn key_of(value: Option<&Value>) -> Option<Rc<CryptoKey>> {
    match value?.resolve() {
        Value::Object(object) => match &object.borrow().class {
            ObjectClass::CryptoKey(key) => Some(key.clone()),
            _ => None,
        },
        _ => None,
    }
}

impl KeyData {
    pub(super) fn into_value(self) -> Value {
        let mut members = vec![("name", text(self.algorithm.name()))];
        if let Some(hash) = self.hash {
            let hash = operations::plain_object([("name".to_string(), text(hash))]);
            members.push(("hash", hash));
        }
        if self.algorithm.is_rsa()
            && let Ok(key) = RsaKeyMaterial::decode_internal(&self.bytes)
        {
            let length = key.e.len();
            let exponent = Rc::new(std::cell::RefCell::new(key.e.into()));
            members.push(("modulusLength", Value::Number(f64::from(self.bits))));
            members.push((
                "publicExponent",
                typed::new_typed(typed::ElementKind::Uint8, exponent, 0, length),
            ));
        }
        if let Some(curve) = self.curve {
            members.push(("namedCurve", text(curve.name())));
        }
        if self.algorithm.is_aes() || self.algorithm == Algorithm::Hmac {
            members.push(("length", Value::Number(f64::from(self.bits))));
        }
        let members = members
            .into_iter()
            .map(|(name, value)| (name.to_string(), value));
        let key = CryptoKey {
            algorithm: operations::plain_object(members),
            usages: ScriptRuntime::new_array(usage_names(self.usages).map(text).collect()),
            data: self,
        };
        Value::Object(new_object(JsObject::with_class(ObjectClass::CryptoKey(
            Rc::new(key),
        ))))
    }

    // the private part and the public one
    fn halves(&self) -> (&[u8], &[u8]) {
        let private = match (self.kind, self.curve) {
            (KeyKind::Private, Some(curve)) => curve.bytes(),
            (KeyKind::Private, None) => 32,
            _ => 0,
        };
        self.bytes.split_at(private.min(self.bytes.len()))
    }

    fn rsa(&self) -> Result<RsaKeyMaterial, String> {
        RsaKeyMaterial::decode_internal(&self.bytes)
    }

    // a stored key comes back from disk, so its parts have to fit each other again
    fn is_consistent(&self) -> bool {
        let private = self.kind == KeyKind::Private;
        let secret = self.kind == KeyKind::Secret;
        let length = self.bytes.len();
        let hashed = self.algorithm.is_rsa() || self.algorithm == Algorithm::Hmac;
        if secret != self.algorithm.has_secret_keys()
            || hashed != self.hash.is_some()
            || self.algorithm.is_curve() != self.curve.is_some()
        {
            return false;
        }
        if let Some(curve) = self.curve {
            return length == 1 + curve.bytes() * if private { 3 } else { 2 };
        }
        match self.algorithm {
            Algorithm::Ed25519 | Algorithm::X25519 => length == if private { 64 } else { 32 },
            Algorithm::Hmac => length > 0 && length == (self.bits as usize).div_ceil(8),
            Algorithm::Hkdf | Algorithm::Pbkdf2 => true,
            Algorithm::Digest(_) => false,
            algorithm if algorithm.is_aes() => {
                matches!(length, 16 | 24 | 32) && self.bits as usize == length * 8
            }
            _ => self.rsa().is_ok_and(|key| {
                key.d.is_some() == private && key.modulus_bits() == self.bits as usize
            }),
        }
    }

    pub(super) fn write_clone(&self, writer: &mut StorageWriter) -> std::io::Result<()> {
        writer.write_string(self.algorithm.name(), 32, "key algorithm")?;
        writer.write_u8(self.kind as u8);
        writer.write_string(self.hash.unwrap_or(""), 32, "key hash")?;
        writer.write_string(
            self.curve.map_or("", NamedCurve::name),
            32,
            "key curve name",
        )?;
        writer.write_u32(self.bits);
        writer.write_bool(self.extractable);
        writer.write_u8(self.usages);
        writer.write_bytes(&self.bytes, MAX_KEY_BYTES, "key material")
    }

    pub(super) fn read_clone(reader: &mut StorageReader<'_>) -> std::io::Result<Self> {
        let invalid = || std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid stored key");
        let name = reader.read_string(32, "key algorithm")?;
        let algorithm = ALGORITHMS.iter().find(|entry| entry.0 == name);
        let kind = match reader.read_u8()? {
            0 => KeyKind::Secret,
            1 => KeyKind::Public,
            2 => KeyKind::Private,
            _ => return Err(invalid()),
        };
        let hash = reader.read_string(32, "key hash")?;
        let curve = reader.read_string(32, "key curve name")?;
        let key = Self {
            kind,
            algorithm: algorithm.ok_or_else(invalid)?.1,
            hash: HASHES.into_iter().find(|name| *name == hash),
            curve: NamedCurve::parse(&curve),
            bits: reader.read_u32()?,
            extractable: reader.read_bool()?,
            usages: reader.read_u8()?,
            bytes: reader.read_bytes(MAX_KEY_BYTES, "key material")?,
        };
        if key.is_consistent() {
            Ok(key)
        } else {
            Err(invalid())
        }
    }

    // the alg member a json web key of this kind carries, where one is defined
    fn jwk_algorithm(&self) -> Option<String> {
        let digits = self.hash.map_or("", |hash| &hash[4..]);
        Some(match self.algorithm {
            Algorithm::Hmac => format!("HS{digits}"),
            Algorithm::RsaSsa => format!("RS{digits}"),
            Algorithm::RsaPss => format!("PS{digits}"),
            Algorithm::RsaOaep if digits == "1" => "RSA-OAEP".into(),
            Algorithm::RsaOaep => format!("RSA-OAEP-{digits}"),
            Algorithm::Ed25519 => "Ed25519".into(),
            algorithm if algorithm.is_aes() => format!("A{}{}", self.bits, &algorithm.name()[4..]),
            _ => return None,
        })
    }

    // compact json with its members in alphabetical order, the form wrapKey encrypts
    fn jwk_text(&self) -> Result<String, String> {
        let quoted = |text: &str| format!("\"{text}\"");
        let number = |bytes: &[u8]| quoted(&subtle_base64url_encode(bytes));
        let operations = usage_names(self.usages).map(quoted).collect::<Vec<_>>();
        let mut members = vec![
            ("ext", self.extractable.to_string()),
            ("key_ops", format!("[{}]", operations.join(","))),
        ];
        if let Some(algorithm) = self.jwk_algorithm() {
            members.push(("alg", quoted(&algorithm)));
        }
        if self.algorithm.is_rsa() {
            let key = self.rsa()?;
            members.push(("kty", quoted("RSA")));
            members.push(("n", number(&key.n)));
            members.push(("e", number(&key.e)));
            for (name, part) in [
                ("d", &key.d),
                ("p", &key.p),
                ("q", &key.q),
                ("dp", &key.dp),
                ("dq", &key.dq),
                ("qi", &key.qi),
            ] {
                if let Some(part) = part {
                    members.push((name, number(part)));
                }
            }
        } else if self.kind == KeyKind::Secret {
            members.push(("kty", quoted("oct")));
            members.push(("k", number(&self.bytes)));
        } else {
            let (private, public) = self.halves();
            if let Some(curve) = self.curve {
                members.push(("kty", quoted("EC")));
                members.push(("crv", quoted(curve.name())));
                members.push(("x", number(&public[1..=curve.bytes()])));
                members.push(("y", number(&public[1 + curve.bytes()..])));
            } else {
                members.push(("kty", quoted("OKP")));
                members.push(("crv", quoted(self.algorithm.name())));
                members.push(("x", number(public)));
            }
            if !private.is_empty() {
                members.push(("d", number(private)));
            }
        }
        members.sort_by_key(|member| member.0);
        let members = members
            .iter()
            .map(|(name, value)| format!("\"{name}\":{value}"))
            .collect::<Vec<_>>();
        Ok(format!("{{{}}}", members.join(",")))
    }
}

impl ScriptRuntime {
    pub(super) fn crypto_key_member(
        &mut self,
        member: &str,
        this: &Value,
    ) -> Result<Value, ScriptError> {
        let Some(key) = key_of(Some(this)) else {
            return Err(self.type_error("Illegal invocation"));
        };
        Ok(match member {
            "type" => text(match key.data.kind {
                KeyKind::Secret => "secret",
                KeyKind::Public => "public",
                KeyKind::Private => "private",
            }),
            "extractable" => Value::Bool(key.data.extractable),
            "algorithm" => key.algorithm.clone(),
            _ => key.usages.clone(),
        })
    }

    pub(super) fn call_builtin_subtle(
        &mut self,
        builtin: Builtin,
        arguments: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        let (operation, needed) = match builtin {
            Builtin::SubtleDigest => ("digest", 2),
            Builtin::SubtleImportKey => ("importKey", 5),
            Builtin::SubtleExportKey => ("exportKey", 2),
            Builtin::SubtleGenerateKey => ("generateKey", 3),
            Builtin::SubtleSign => ("sign", 3),
            Builtin::SubtleVerify => ("verify", 4),
            Builtin::SubtleEncrypt => ("encrypt", 3),
            Builtin::SubtleDecrypt => ("decrypt", 3),
            Builtin::SubtleDeriveBits => ("deriveBits", 2),
            Builtin::SubtleDeriveKey => ("deriveKey", 5),
            Builtin::SubtleWrapKey => ("wrapKey", 4),
            _ => ("unwrapKey", 7),
        };
        // getters on the arguments run page code, which must not collect the later ones
        let roots = self.temp_roots.len();
        self.temp_roots.extend(arguments.iter().cloned());
        let outcome = if arguments.len() < needed {
            Err(self.type_error(format!(
                "{}{needed} arguments required, but only {} present.",
                prefix(operation),
                arguments.len()
            )))
        } else {
            self.subtle_operation(operation, &arguments)
        };
        self.temp_roots.truncate(roots);
        Ok(Value::Promise(match outcome {
            Ok(value) => self.fulfilled_promise(value),
            Err(error) => {
                let reason = self.take_thrown(error);
                self.rejected_promise_value(reason)
            }
        }))
    }

    fn subtle_operation(
        &mut self,
        operation: &'static str,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        match operation {
            "digest" => {
                let data = self.subtle_data(operation, &arguments[1])?;
                let params = self.subtle_params(operation, operation, &arguments[0])?;
                let digest = subtle_digest(params.algorithm.name(), &data);
                self.or_operation_error(digest).map(buffer)
            }
            "generateKey" => {
                let usages = self.subtle_usages(operation, &arguments[2])?;
                let params = self.subtle_params(operation, operation, &arguments[0])?;
                self.generate_key(&params, arguments[1].truthy(), usages)
            }
            "importKey" => {
                let format = self.subtle_format(operation, &arguments[0])?;
                let usages = self.subtle_usages(operation, &arguments[4])?;
                let source = self.import_source(format, &arguments[1])?;
                let params = self.subtle_params(operation, operation, &arguments[2])?;
                self.import_key(format, source, &params, arguments[3].truthy(), usages)
                    .map(KeyData::into_value)
            }
            "exportKey" => {
                let format = self.subtle_format(operation, &arguments[0])?;
                let key = self.subtle_key(operation, arguments, 1)?;
                if !key.data.extractable {
                    let message = format!("{}key is not extractable", prefix(operation));
                    return Err(self.crypto_error("InvalidAccessError", message));
                }
                let bytes = self.export_key(format, &key.data)?;
                if format != Format::Jwk {
                    return Ok(buffer(bytes));
                }
                self.parse_json_str(&String::from_utf8_lossy(&bytes))
            }
            "sign" => {
                let data = self.subtle_data(operation, &arguments[2])?;
                let params = self.subtle_params(operation, operation, &arguments[0])?;
                let key = self.usable_key(&params, arguments, 1, SIGN)?;
                self.sign_with_key(&params, &key.data, &data).map(buffer)
            }
            "verify" => {
                let signature = self.subtle_data(operation, &arguments[2])?;
                let data = self.subtle_data(operation, &arguments[3])?;
                let params = self.subtle_params(operation, operation, &arguments[0])?;
                let key = self.usable_key(&params, arguments, 1, VERIFY)?;
                self.verify_with_key(&params, &key.data, &data, &signature)
                    .map(Value::Bool)
            }
            "encrypt" | "decrypt" => {
                let data = self.subtle_data(operation, &arguments[2])?;
                let params = self.subtle_params(operation, operation, &arguments[0])?;
                let encrypts = operation == "encrypt";
                let usage = if encrypts { ENCRYPT } else { DECRYPT };
                let key = self.usable_key(&params, arguments, 1, usage)?;
                self.cipher(&params, &key.data, &data, encrypts).map(buffer)
            }
            "deriveBits" => {
                let params = self.subtle_params(operation, operation, &arguments[0])?;
                let length = match arguments.get(2) {
                    None | Some(Value::Undefined | Value::Null) => None,
                    Some(length) => Some(self.coerce_uint32(length.clone())?),
                };
                let key = self.usable_key(&params, arguments, 1, DERIVE_BITS)?;
                self.derive_bits(&params, &key.data, length).map(buffer)
            }
            "deriveKey" => {
                let usages = self.subtle_usages(operation, &arguments[4])?;
                let params = self.subtle_params(operation, operation, &arguments[0])?;
                let target = self.subtle_params(operation, "importKey", &arguments[2])?;
                let key = self.usable_key(&params, arguments, 1, DERIVE_KEY)?;
                let length = self.derived_length(&target)?;
                let bytes = self.derive_bits(&params, &key.data, length)?;
                self.import_key(
                    Format::Raw,
                    Source::Bytes(bytes),
                    &target,
                    arguments[3].truthy(),
                    usages,
                )
                .map(KeyData::into_value)
            }
            "wrapKey" => {
                let format = self.subtle_format(operation, &arguments[0])?;
                let key = self.subtle_key(operation, arguments, 1)?;
                self.subtle_key(operation, arguments, 2)?;
                let params = self.subtle_params(operation, operation, &arguments[3])?;
                let wrapping = self.usable_key(&params, arguments, 2, WRAP)?;
                if !key.data.extractable {
                    return Err(self.crypto_error("InvalidAccessError", "key is not extractable"));
                }
                let bytes = self.export_key(format, &key.data)?;
                self.cipher(&params, &wrapping.data, &bytes, true)
                    .map(buffer)
            }
            _ => {
                let format = self.subtle_format(operation, &arguments[0])?;
                let usages = self.subtle_usages(operation, &arguments[6])?;
                let wrapped = self.subtle_data(operation, &arguments[1])?;
                let params = self.subtle_params(operation, operation, &arguments[3])?;
                let target = self.subtle_params(operation, "importKey", &arguments[4])?;
                let key = self.usable_key(&params, arguments, 2, UNWRAP)?;
                let bytes = self.cipher(&params, &key.data, &wrapped, false)?;
                let source = if format == Format::Jwk {
                    let parsed = String::from_utf8(bytes)
                        .ok()
                        .and_then(|json| self.parse_json_str(&json).ok());
                    match parsed {
                        Some(jwk @ Value::Object(_)) => {
                            self.temp_roots.push(jwk.clone());
                            Source::Jwk(jwk)
                        }
                        _ => {
                            self.pending_exception = None;
                            return Err(self.data_error("The wrapped data is not a JSON Web Key"));
                        }
                    }
                } else {
                    Source::Bytes(bytes)
                };
                self.import_key(format, source, &target, arguments[5].truthy(), usages)
                    .map(KeyData::into_value)
            }
        }
    }

    fn crypto_error(&mut self, name: &str, message: impl AsRef<str>) -> ScriptError {
        self.throw_value(dom_exception(name, message.as_ref()))
    }

    fn data_error(&mut self, message: impl AsRef<str>) -> ScriptError {
        self.crypto_error("DataError", message)
    }

    fn or_operation_error<T>(&mut self, outcome: Result<T, String>) -> Result<T, ScriptError> {
        outcome.map_err(|message| self.crypto_error("OperationError", message))
    }

    // a failed decryption says nothing about why, so it cannot be used as an oracle
    fn or_silent_error<T, E>(&mut self, outcome: Result<T, E>) -> Result<T, ScriptError> {
        outcome.map_err(|_| self.crypto_error("OperationError", ""))
    }

    fn unsupported_operation(
        &mut self,
        operation: &str,
        needed: &str,
        algorithm: &str,
    ) -> ScriptError {
        let message = format!(
            "{}{algorithm}: Unsupported operation: {needed}",
            prefix(operation)
        );
        self.crypto_error("NotSupportedError", message)
    }

    fn subtle_data(&mut self, operation: &str, value: &Value) -> Result<Vec<u8>, ScriptError> {
        subtle_buffer_bytes(Some(value))
            .map_err(|message| self.type_error(format!("{}{message}", prefix(operation))))
    }

    fn subtle_format(&mut self, operation: &str, value: &Value) -> Result<Format, ScriptError> {
        let name = self.coerce_string(value.clone())?;
        Ok(match name.as_str() {
            "raw" => Format::Raw,
            "spki" => Format::Spki,
            "pkcs8" => Format::Pkcs8,
            "jwk" => Format::Jwk,
            _ => {
                let message = format!("{}Invalid keyFormat argument: {name}", prefix(operation));
                return Err(self.type_error(message));
            }
        })
    }

    fn subtle_usages(&mut self, operation: &str, value: &Value) -> Result<u8, ScriptError> {
        let mut usages = 0;
        let names = self.iterate_to_vec(value.clone())?;
        self.temp_roots.extend(names.iter().cloned());
        for name in names {
            let name = self.coerce_string(name)?;
            let Some(bit) = USAGES.iter().position(|usage| *usage == name) else {
                let message = format!("{}Invalid keyUsages argument", prefix(operation));
                return Err(self.type_error(message));
            };
            usages |= 1 << bit;
        }
        Ok(usages)
    }

    fn subtle_key(
        &mut self,
        operation: &str,
        arguments: &[Value],
        index: usize,
    ) -> Result<Rc<CryptoKey>, ScriptError> {
        key_of(arguments.get(index)).ok_or_else(|| {
            self.type_error(format!(
                "{}parameter {} is not of type 'CryptoKey'.",
                prefix(operation),
                index + 1
            ))
        })
    }

    fn usable_key(
        &mut self,
        params: &Params,
        arguments: &[Value],
        index: usize,
        usage: u8,
    ) -> Result<Rc<CryptoKey>, ScriptError> {
        let key = self.subtle_key(params.operation, arguments, index)?;
        let refusal = if key.data.algorithm != params.algorithm {
            "key.algorithm does not match that of operation"
        } else if key.data.usages & usage == 0 {
            "key.usages does not permit this operation"
        } else {
            return Ok(key);
        };
        Err(self.crypto_error("InvalidAccessError", refusal))
    }

    // `needed` is the operation the algorithm must support, which differs for a nested algorithm
    fn subtle_params(
        &mut self,
        operation: &'static str,
        needed: &'static str,
        value: &Value,
    ) -> Result<Params, ScriptError> {
        let ((name, algorithm, supported), value) =
            self.algorithm_identifier(operation, "", value)?;
        if !supported.contains(&needed) {
            return Err(self.unsupported_operation(operation, needed, name));
        }
        let generates = needed == "generateKey";
        let imports = needed == "importKey";
        let dictionary = match algorithm {
            _ if algorithm.is_rsa() && generates => "RsaHashedKeyGenParams",
            _ if algorithm.is_rsa() && imports => "RsaHashedImportParams",
            _ if algorithm.is_aes() && generates => "AesKeyGenParams",
            _ if algorithm.is_aes() && imports => "AesDerivedKeyParams",
            Algorithm::Hmac if generates => "HmacKeyGenParams",
            Algorithm::Hmac => "HmacImportParams",
            _ if algorithm.is_curve() && generates => "EcKeyGenParams",
            _ if algorithm.is_curve() && imports => "EcKeyImportParams",
            Algorithm::Ecdsa => "EcdsaParams",
            Algorithm::Ecdh | Algorithm::X25519 => "EcdhKeyDeriveParams",
            Algorithm::RsaPss => "RsaPssParams",
            Algorithm::RsaOaep => "RsaOaepParams",
            Algorithm::AesCbc => "AesCbcParams",
            Algorithm::AesCtr => "AesCtrParams",
            Algorithm::AesGcm => "AeadParams",
            Algorithm::Hkdf => "HkdfParams",
            Algorithm::Pbkdf2 => "Pbkdf2Params",
            _ => "Algorithm",
        };
        Ok(Params {
            operation,
            algorithm,
            dictionary,
            value,
        })
    }

    fn algorithm_identifier(
        &mut self,
        operation: &str,
        context: &str,
        value: &Value,
    ) -> Result<(Entry, Value), ScriptError> {
        let (name, value) = if operations::is_primitive(value) {
            let name = self.coerce_string(value.clone())?;
            let object = operations::plain_object([("name".to_string(), text(&name))]);
            (name, object)
        } else {
            match self.get_property(value, "name")? {
                Value::Undefined => {
                    return Err(self.type_error(format!(
                        "{}{context}Algorithm: name: Missing or not a string",
                        prefix(operation)
                    )));
                }
                name => (self.coerce_string(name)?, value.clone()),
            }
        };
        match ALGORITHMS
            .iter()
            .find(|entry| entry.0.eq_ignore_ascii_case(&name))
        {
            Some(entry) => {
                self.temp_roots.push(value.clone());
                Ok((*entry, value))
            }
            None => {
                let message = format!("{}{context}Algorithm: Unrecognized name", prefix(operation));
                Err(self.crypto_error("NotSupportedError", message))
            }
        }
    }

    fn param_message(params: &Params, member: &str, message: &str) -> String {
        format!(
            "{}{}: {member}: {message}",
            prefix(params.operation),
            params.dictionary
        )
    }

    fn param(&mut self, params: &Params, member: &str) -> Result<Option<Value>, ScriptError> {
        let value = self.get_property(&params.value, member)?;
        Ok((!matches!(value, Value::Undefined)).then_some(value))
    }

    fn missing(&mut self, params: &Params, member: &str) -> ScriptError {
        self.type_error(Self::param_message(
            params,
            member,
            "Missing required property",
        ))
    }

    fn param_bytes(
        &mut self,
        params: &Params,
        member: &str,
    ) -> Result<Option<Vec<u8>>, ScriptError> {
        let Some(value) = self.param(params, member)? else {
            return Ok(None);
        };
        subtle_buffer_bytes(Some(&value))
            .map(Some)
            .map_err(|_| self.type_error(Self::param_message(params, member, "Not a BufferSource")))
    }

    fn required_bytes(&mut self, params: &Params, member: &str) -> Result<Vec<u8>, ScriptError> {
        match self.param_bytes(params, member)? {
            Some(bytes) => Ok(bytes),
            None => Err(self.missing(params, member)),
        }
    }

    fn param_integer(
        &mut self,
        params: &Params,
        member: &str,
        limit: u32,
    ) -> Result<Option<u32>, ScriptError> {
        let Some(value) = self.param(params, member)? else {
            return Ok(None);
        };
        let number = self.coerce_number(value)?;
        let message = if !number.is_finite() {
            "Is not a number"
        } else if !(0.0..=f64::from(limit)).contains(&number.trunc()) {
            "Outside of numeric range"
        } else {
            return Ok(Some(number.trunc() as u32));
        };
        Err(self.type_error(Self::param_message(params, member, message)))
    }

    fn required_integer(
        &mut self,
        params: &Params,
        member: &str,
        limit: u32,
    ) -> Result<u32, ScriptError> {
        match self.param_integer(params, member, limit)? {
            Some(number) => Ok(number),
            None => Err(self.missing(params, member)),
        }
    }

    fn param_hash(&mut self, params: &Params) -> Result<&'static str, ScriptError> {
        let Some(value) = self.param(params, "hash")? else {
            return Err(self.type_error(Self::param_message(
                params,
                "hash",
                "Missing or not an AlgorithmIdentifier",
            )));
        };
        let context = format!("{}: hash: ", params.dictionary);
        match self.algorithm_identifier(params.operation, &context, &value)? {
            ((_, Algorithm::Digest(hash), _), _) => Ok(hash),
            ((name, ..), _) => {
                let message = format!(
                    "{}{context}{name}: Unsupported operation: digest",
                    prefix(params.operation)
                );
                Err(self.crypto_error("NotSupportedError", message))
            }
        }
    }

    fn param_curve(&mut self, params: &Params) -> Result<NamedCurve, ScriptError> {
        let Some(name) = self.param(params, "namedCurve")? else {
            let message = Self::param_message(params, "namedCurve", "Missing or not a string");
            return Err(self.type_error(message));
        };
        let name = self.coerce_string(name)?;
        NamedCurve::parse(&name).ok_or_else(|| {
            let message = format!(
                "{}{}: Unrecognized namedCurve",
                prefix(params.operation),
                params.dictionary
            );
            self.crypto_error("NotSupportedError", message)
        })
    }

    fn check_usages(
        &mut self,
        algorithm: Algorithm,
        kind: Option<KeyKind>,
        usages: u8,
    ) -> Result<(), ScriptError> {
        let (public, private) = algorithm.allowed_usages();
        let allowed = match kind {
            Some(KeyKind::Public) => public,
            Some(_) => private,
            None => public | private,
        };
        if usages & !allowed == 0 {
            return Ok(());
        }
        Err(self.crypto_error(
            "SyntaxError",
            "Cannot create a key using the specified key usages.",
        ))
    }

    fn check_not_empty(&mut self, usages: u8) -> Result<(), ScriptError> {
        if usages != 0 {
            return Ok(());
        }
        Err(self.crypto_error("SyntaxError", "Usages cannot be empty when creating a key."))
    }

    fn generate_key(
        &mut self,
        params: &Params,
        extractable: bool,
        usages: u8,
    ) -> Result<Value, ScriptError> {
        let algorithm = params.algorithm;
        let mut key = KeyData {
            kind: KeyKind::Secret,
            algorithm,
            hash: None,
            curve: None,
            bits: 0,
            extractable,
            usages,
            bytes: Vec::new(),
        };
        if algorithm.has_secret_keys() {
            if algorithm == Algorithm::Hmac {
                key.hash = Some(self.param_hash(params)?);
            }
            key.bits = match self.param_integer(params, "length", u32::MAX)? {
                Some(bits) => bits,
                None if algorithm.is_aes() => return Err(self.missing(params, "length")),
                None => key.hash.and_then(subtle_hash_block_size).unwrap_or(0) as u32 * 8,
            };
            self.check_usages(algorithm, None, usages)?;
            self.check_secret_length(algorithm, key.bits)?;
            self.check_not_empty(usages)?;
            let bytes = random((key.bits as usize).div_ceil(8));
            key.bytes = self.or_operation_error(bytes)?;
            clear_unused_bits(&mut key.bytes, key.bits as usize);
            return Ok(key.into_value());
        }
        let private_usages = usages & algorithm.allowed_usages().1;
        let pair = if algorithm.is_rsa() {
            let bits = self.required_integer(params, "modulusLength", u32::MAX)?;
            let exponent = self.required_bytes(params, "publicExponent")?;
            key.hash = Some(self.param_hash(params)?);
            key.bits = bits;
            self.check_usages(algorithm, None, usages)?;
            if !(512..=4096).contains(&bits) || !bits.is_multiple_of(8) {
                return Err(self.crypto_error(
                    "OperationError",
                    "The modulus length must be a multiple of 8 bits between 512 and 4096",
                ));
            }
            self.check_not_empty(private_usages)?;
            rsa::generate_keypair(bits as usize, &exponent)
                .map(|key| (key.encode_internal(), key.public_only().encode_internal()))
        } else {
            if algorithm.is_curve() {
                key.curve = Some(self.param_curve(params)?);
            }
            self.check_usages(algorithm, None, usages)?;
            self.check_not_empty(private_usages)?;
            let pair = match (algorithm.okp(), key.curve) {
                (Some(OkpKind::Ed25519), _) => curve25519::ed25519_generate_keypair()
                    .map(|(private, public)| (private.to_vec(), public.to_vec())),
                (Some(OkpKind::X25519), _) => curve25519::x25519_generate_keypair()
                    .map(|(private, public)| (private.to_vec(), public.to_vec())),
                (None, Some(curve)) => curve.generate(),
                (None, None) => Err("the algorithm has no key pairs".into()),
            };
            pair.map(|(private, public)| ([private, public.clone()].concat(), public))
        };
        let (private, public) = self.or_operation_error(pair)?;
        let public = KeyData {
            kind: KeyKind::Public,
            extractable: true,
            usages: usages & algorithm.allowed_usages().0,
            bytes: public,
            ..key.clone()
        };
        let private = KeyData {
            kind: KeyKind::Private,
            usages: private_usages,
            bytes: private,
            ..key
        };
        Ok(operations::plain_object([
            ("publicKey".to_string(), public.into_value()),
            ("privateKey".to_string(), private.into_value()),
        ]))
    }

    fn check_secret_length(&mut self, algorithm: Algorithm, bits: u32) -> Result<(), ScriptError> {
        let message = if algorithm.is_aes() && !matches!(bits, 128 | 192 | 256) {
            "AES key length must be 128, 192 or 256 bits"
        } else if algorithm == Algorithm::Hmac && bits == 0 {
            "HMAC key length must not be zero"
        } else if bits as usize > MAX_KEY_BYTES * 8 {
            "The key length is too large"
        } else {
            return Ok(());
        };
        Err(self.crypto_error("OperationError", message))
    }

    // how many bits deriveKey asks for, none meaning whatever the derivation gives
    fn derived_length(&mut self, target: &Params) -> Result<Option<u32>, ScriptError> {
        let algorithm = target.algorithm;
        let bits = if algorithm.is_aes() {
            self.required_integer(target, "length", u32::from(u16::MAX))?
        } else if algorithm == Algorithm::Hmac {
            match self.param_integer(target, "length", u32::MAX)? {
                Some(bits) => bits,
                None => {
                    let hash = self.param_hash(target)?;
                    subtle_hash_block_size(hash).unwrap_or(0) as u32 * 8
                }
            }
        } else if matches!(algorithm, Algorithm::Hkdf | Algorithm::Pbkdf2) {
            return Ok(None);
        } else {
            return Err(self.unsupported_operation(
                target.operation,
                "get key length",
                algorithm.name(),
            ));
        };
        self.check_secret_length(algorithm, bits)?;
        Ok(Some(bits))
    }

    fn import_source(&mut self, format: Format, value: &Value) -> Result<Source, ScriptError> {
        let operation = "importKey";
        let bytes = subtle_buffer_bytes(Some(value));
        let message = match (format, bytes) {
            (Format::Jwk, Err(_)) if !operations::is_primitive(value) => {
                return Ok(Source::Jwk(value.clone()));
            }
            (Format::Jwk, Ok(_)) => "Key data must be an object for JWK import",
            (_, Ok(bytes)) => return Ok(Source::Bytes(bytes)),
            _ if operations::is_primitive(value) => {
                "The provided value is not of type '(ArrayBuffer or ArrayBufferView or JsonWebKey)'."
            }
            _ => "Key data must be a BufferSource for non-JWK formats",
        };
        Err(self.type_error(format!("{}{message}", prefix(operation))))
    }

    fn import_key(
        &mut self,
        format: Format,
        source: Source,
        params: &Params,
        extractable: bool,
        usages: u8,
    ) -> Result<KeyData, ScriptError> {
        let algorithm = params.algorithm;
        let hash = if algorithm.is_rsa() || algorithm == Algorithm::Hmac {
            Some(self.param_hash(params)?)
        } else {
            None
        };
        let curve = if algorithm.is_curve() {
            Some(self.param_curve(params)?)
        } else {
            None
        };
        let stretches = matches!(algorithm, Algorithm::Hkdf | Algorithm::Pbkdf2);
        let secret = algorithm.has_secret_keys();
        let supported = match format {
            Format::Raw => !algorithm.is_rsa(),
            Format::Jwk => !stretches,
            Format::Spki | Format::Pkcs8 => !secret,
        };
        if !supported {
            return Err(self.crypto_error(
                "NotSupportedError",
                "Unsupported import key format for algorithm",
            ));
        }
        let kind = match &source {
            _ if secret => KeyKind::Secret,
            Source::Jwk(jwk) => match self.get_property(jwk, "d")? {
                Value::Undefined => KeyKind::Public,
                _ => KeyKind::Private,
            },
            Source::Bytes(_) if format == Format::Pkcs8 => KeyKind::Private,
            Source::Bytes(_) => KeyKind::Public,
        };
        self.check_usages(algorithm, Some(kind), usages)?;
        if stretches && extractable {
            return Err(self.crypto_error("SyntaxError", "KDF keys must set extractable=false"));
        }
        let mut key = KeyData {
            kind,
            algorithm,
            hash,
            curve,
            bits: 0,
            extractable,
            usages,
            bytes: Vec::new(),
        };
        let jwk = match source {
            Source::Bytes(bytes) => {
                key.bytes = self.import_bytes(format, &key, bytes)?;
                None
            }
            Source::Jwk(jwk) => {
                key.bytes = self.import_jwk(&key, &jwk)?;
                Some(jwk)
            }
        };
        if key.bytes.len() > MAX_KEY_BYTES {
            return Err(self.data_error("The key data is too large"));
        }
        key.bits = match key.rsa() {
            Ok(material) if algorithm.is_rsa() => material.modulus_bits() as u32,
            _ => key.bytes.len() as u32 * 8,
        };
        if algorithm.is_aes() && !matches!(key.bits, 128 | 192 | 256) {
            return Err(self.data_error("AES key data must be 128, 192 or 256 bits"));
        }
        if algorithm == Algorithm::Hmac {
            if key.bits == 0 {
                return Err(self.data_error("HMAC key data must not be empty"));
            }
            if let Some(length) = self.param_integer(params, "length", u32::MAX)? {
                if length == 0 || length > key.bits || length + 7 < key.bits {
                    return Err(self.data_error("The key data does not have the given length"));
                }
                key.bits = length;
                clear_unused_bits(&mut key.bytes, length as usize);
            }
        }
        if let Some(jwk) = jwk {
            self.check_jwk(&key, &jwk)?;
        }
        if kind != KeyKind::Public {
            self.check_not_empty(usages)?;
        }
        Ok(key)
    }

    fn import_bytes(
        &mut self,
        format: Format,
        key: &KeyData,
        bytes: Vec<u8>,
    ) -> Result<Vec<u8>, ScriptError> {
        if key.kind == KeyKind::Secret {
            return Ok(bytes);
        }
        let decoded = if let Some(curve) = key.curve {
            match format {
                Format::Raw => curve.public_point(&bytes),
                Format::Spki => curve.decode_spki(&bytes),
                _ => curve
                    .decode_pkcs8(&bytes)
                    .map(|(private, public)| [private, public].concat()),
            }
        } else if let Some(okp) = key.algorithm.okp() {
            match format {
                Format::Raw if bytes.len() == 32 => Ok(bytes),
                Format::Raw => Err("the key is not 32 bytes long".into()),
                Format::Spki => curve25519::decode_spki(okp, &bytes).map(|key| key.to_vec()),
                _ => curve25519::decode_pkcs8(okp, &bytes)
                    .map(|(private, public)| [private, public].concat()),
            }
        } else if format == Format::Spki {
            rsa::decode_spki(&bytes).map(|key| key.encode_internal())
        } else {
            rsa::decode_pkcs8(&bytes).and_then(|key| {
                if key.is_valid_pair() {
                    Ok(key.encode_internal())
                } else {
                    Err("the parts of the key do not match".into())
                }
            })
        };
        decoded.map_err(|_| self.data_error(""))
    }

    fn jwk_text_member(&mut self, jwk: &Value, name: &str) -> Result<Option<String>, ScriptError> {
        match self.get_property(jwk, name)? {
            Value::Undefined => Ok(None),
            value => self.coerce_string(value).map(Some),
        }
    }

    fn jwk_number(&mut self, jwk: &Value, name: &str) -> Result<Option<Vec<u8>>, ScriptError> {
        let Some(encoded) = self.jwk_text_member(jwk, name)? else {
            return Ok(None);
        };
        let plain = encoded
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'));
        match subtle_base64url_decode(&encoded) {
            Some(bytes) if plain && encoded.len() % 4 != 1 => Ok(Some(bytes)),
            _ => Err(self.data_error(format!(
                "The JWK member \"{name}\" could not be base64url decoded or contained padding"
            ))),
        }
    }

    fn required_number(
        &mut self,
        jwk: &Value,
        name: &str,
        length: Option<usize>,
    ) -> Result<Vec<u8>, ScriptError> {
        let Some(bytes) = self.jwk_number(jwk, name)? else {
            return Err(self.data_error(format!("The required JWK member \"{name}\" was missing")));
        };
        match length {
            Some(length) if length != bytes.len() => Err(self.data_error(format!(
                "The JWK's \"{name}\" member defines an octet string of length {} bytes but should be {length}",
                bytes.len()
            ))),
            _ => Ok(bytes),
        }
    }

    fn import_jwk(&mut self, key: &KeyData, jwk: &Value) -> Result<Vec<u8>, ScriptError> {
        let expected = match key.algorithm {
            algorithm if algorithm.is_rsa() => "RSA",
            algorithm if algorithm.is_curve() => "EC",
            _ if key.kind == KeyKind::Secret => "oct",
            _ => "OKP",
        };
        match self.jwk_text_member(jwk, "kty")? {
            Some(kind) if kind == expected => {}
            Some(_) => {
                let message = format!("The JWK \"kty\" member was not \"{expected}\"");
                return Err(self.data_error(message));
            }
            None => return Err(self.data_error("The required JWK member \"kty\" was missing")),
        }
        if expected == "oct" {
            return self.required_number(jwk, "k", None);
        }
        if expected == "RSA" {
            return self.import_rsa_jwk(jwk);
        }
        let private = key.kind == KeyKind::Private;
        let curve_name = key.curve.map_or(key.algorithm.name(), NamedCurve::name);
        if self.jwk_text_member(jwk, "crv")?.as_deref() != Some(curve_name) {
            return Err(self.data_error(
                "The JWK \"crv\" member was inconsistent with that specified by the Web Crypto call",
            ));
        }
        let length = key.curve.map_or(32, NamedCurve::bytes);
        let mut public = self.required_number(jwk, "x", Some(length))?;
        if let Some(curve) = key.curve {
            public.insert(0, 4);
            public.extend(self.required_number(jwk, "y", Some(length))?);
            public = curve
                .public_point(&public)
                .map_err(|_| self.data_error(""))?;
        }
        if !private {
            return Ok(public);
        }
        let private = self.required_number(jwk, "d", Some(length))?;
        let derived = match (key.curve, <&[u8; 32]>::try_from(private.as_slice())) {
            (Some(curve), _) => curve.public_from_private(&private).ok(),
            (None, Ok(seed)) if key.algorithm == Algorithm::Ed25519 => {
                Some(curve25519::ed25519_public_key(seed).to_vec())
            }
            (None, Ok(scalar)) => Some(curve25519::x25519_public_key(scalar).to_vec()),
            (None, Err(_)) => None,
        };
        if derived.as_ref() != Some(&public) {
            return Err(self.data_error(""));
        }
        Ok([private, public].concat())
    }

    fn import_rsa_jwk(&mut self, jwk: &Value) -> Result<Vec<u8>, ScriptError> {
        let modulus = self.required_number(jwk, "n", None)?;
        let exponent = self.required_number(jwk, "e", None)?;
        let (n, e) = rsa::validate_public_components(&modulus, &exponent)
            .map_err(|message| self.data_error(message))?;
        let mut key = RsaKeyMaterial {
            n,
            e,
            d: self.jwk_number(jwk, "d")?,
            p: None,
            q: None,
            dp: None,
            dq: None,
            qi: None,
        };
        if key.d.is_some() {
            if !matches!(self.get_property(jwk, "oth")?, Value::Undefined) {
                return Err(self.data_error("RSA keys of more than two primes are not supported"));
            }
            key.p = self.jwk_number(jwk, "p")?;
            key.q = self.jwk_number(jwk, "q")?;
            key.dp = self.jwk_number(jwk, "dp")?;
            key.dq = self.jwk_number(jwk, "dq")?;
            key.qi = self.jwk_number(jwk, "qi")?;
            let parts = [&key.p, &key.q, &key.dp, &key.dq, &key.qi];
            let given = parts.iter().filter(|part| part.is_some()).count();
            if given != 0 && given != parts.len() {
                return Err(self.data_error("The JWK gives only some of p, q, dp, dq and qi"));
            }
            if !key.is_valid_pair() {
                return Err(self.data_error(""));
            }
        }
        Ok(key.encode_internal())
    }

    fn check_jwk(&mut self, key: &KeyData, jwk: &Value) -> Result<(), ScriptError> {
        let inconsistent = |name: &str| {
            format!(
                "The JWK \"{name}\" member was inconsistent with that specified by the Web Crypto call"
            )
        };
        let ext = self.get_property(jwk, "ext")?;
        if key.extractable && !matches!(ext, Value::Undefined) && !ext.truthy() {
            return Err(self.data_error(
                "The \"ext\" member of the JWK dictionary is inconsistent what that specified by the Web Crypto call",
            ));
        }
        let signs = key.algorithm == Algorithm::Ecdsa;
        if let Some(algorithm) = self.jwk_text_member(jwk, "alg")?
            && let Some(expected) = match key.curve {
                Some(NamedCurve::P256) if signs => Some("ES256".into()),
                Some(NamedCurve::P384) if signs => Some("ES384".into()),
                Some(NamedCurve::P521) if signs => Some("ES512".into()),
                _ => key.jwk_algorithm(),
            }
            && algorithm != expected
            && !(key.algorithm == Algorithm::Ed25519 && algorithm == "EdDSA")
        {
            return Err(self.data_error(inconsistent("alg")));
        }
        let mut named = [("use", None), ("key_ops", None)];
        if let Some(purpose) = self.jwk_text_member(jwk, "use")? {
            named[0].1 = Some(match purpose.as_str() {
                "sig" => SIGN | VERIFY,
                "enc" => !(SIGN | VERIFY),
                _ => return Err(self.data_error("The JWK \"use\" member could not be parsed")),
            });
        }
        let operations = self.get_property(jwk, "key_ops")?;
        if !matches!(operations, Value::Undefined) {
            let mut allowed = 0;
            for name in self.iterate_to_vec(operations)? {
                let name = self.coerce_string(name)?;
                if let Some(bit) = USAGES.iter().position(|usage| *usage == name) {
                    if allowed & (1 << bit) != 0 {
                        return Err(self.data_error(
                            "The \"key_ops\" member of the JWK dictionary contains duplicate usages.",
                        ));
                    }
                    allowed |= 1 << bit;
                }
            }
            named[1].1 = Some(allowed);
        }
        for (name, allowed) in named {
            if allowed.is_some_and(|allowed| key.usages & !allowed != 0) {
                return Err(self.data_error(format!(
                    "{}. The JWK usage must be a superset of those requested",
                    inconsistent(name)
                )));
            }
        }
        Ok(())
    }

    fn export_key(&mut self, format: Format, key: &KeyData) -> Result<Vec<u8>, ScriptError> {
        let wanted = match format {
            Format::Raw if key.algorithm.is_rsa() => None,
            Format::Jwk => Some(key.kind),
            Format::Raw if key.kind == KeyKind::Secret => Some(KeyKind::Secret),
            Format::Spki | Format::Pkcs8 if key.kind == KeyKind::Secret => None,
            Format::Pkcs8 => Some(KeyKind::Private),
            Format::Raw | Format::Spki => Some(KeyKind::Public),
        };
        let Some(wanted) = wanted else {
            return Err(self.crypto_error(
                "NotSupportedError",
                "Unsupported export key format for algorithm",
            ));
        };
        if wanted != key.kind {
            return Err(
                self.crypto_error("InvalidAccessError", "The key is not of the expected type")
            );
        }
        let (private, public) = key.halves();
        let exported = match format {
            Format::Raw => Ok(key.bytes.clone()),
            Format::Jwk => key.jwk_text().map(String::into_bytes),
            _ if key.algorithm.is_rsa() => key.rsa().and_then(|key| match format {
                Format::Spki => Ok(rsa::encode_spki(&key)),
                _ => rsa::encode_pkcs8(&key),
            }),
            _ => match (key.curve, key.algorithm.okp()) {
                (Some(curve), _) if format == Format::Spki => Ok(curve.encode_spki(public)),
                (Some(curve), _) => Ok(curve.encode_pkcs8(private, public)),
                (None, Some(okp)) => {
                    let part = if format == Format::Spki {
                        public
                    } else {
                        private
                    };
                    <&[u8; 32]>::try_from(part)
                        .map_err(|error| error.to_string())
                        .map(|part| match format {
                            Format::Spki => curve25519::encode_spki(okp, part),
                            _ => curve25519::encode_pkcs8(okp, part),
                        })
                }
                (None, None) => Err("the key has no such form".into()),
            },
        };
        self.or_operation_error(exported)
    }

    fn sign_with_key(
        &mut self,
        params: &Params,
        key: &KeyData,
        data: &[u8],
    ) -> Result<Vec<u8>, ScriptError> {
        let hash = key.hash.unwrap_or_default();
        let signature = match params.algorithm {
            Algorithm::Hmac => subtle_hmac(hash, &key.bytes, data),
            Algorithm::Ecdsa => {
                let hash = self.param_hash(params)?;
                let curve = key.curve.unwrap_or(NamedCurve::P256);
                subtle_digest(hash, data)
                    .and_then(|digest| curve.sign(key.halves().0, hash, &digest))
            }
            Algorithm::RsaPss => {
                let salt = self.required_integer(params, "saltLength", u32::MAX)? as usize;
                key.rsa()
                    .and_then(|key| rsa::pss_sign_with_salt(&key, hash, salt, data, None))
            }
            Algorithm::RsaSsa => key.rsa().and_then(|key| rsa::pkcs1_sign(&key, hash, data)),
            _ => <&[u8; 32]>::try_from(key.halves().0)
                .map(|seed| curve25519::ed25519_sign(seed, data).to_vec())
                .map_err(|error| error.to_string()),
        };
        self.or_operation_error(signature)
    }

    fn verify_with_key(
        &mut self,
        params: &Params,
        key: &KeyData,
        data: &[u8],
        signature: &[u8],
    ) -> Result<bool, ScriptError> {
        let hash = key.hash.unwrap_or_default();
        let verdict = match params.algorithm {
            Algorithm::Hmac => {
                subtle_hmac(hash, &key.bytes, data).map(|expected| ct_eq(&expected, signature))
            }
            Algorithm::Ecdsa => {
                let hash = self.param_hash(params)?;
                let curve = key.curve.unwrap_or(NamedCurve::P256);
                subtle_digest(hash, data).map(|digest| curve.verify(&key.bytes, &digest, signature))
            }
            Algorithm::RsaPss => {
                let salt = self.required_integer(params, "saltLength", u32::MAX)? as usize;
                key.rsa()
                    .map(|key| rsa::pss_verify(&key, hash, salt, data, signature))
            }
            Algorithm::RsaSsa => key
                .rsa()
                .map(|key| rsa::pkcs1_verify(&key, hash, data, signature)),
            _ => <&[u8; 32]>::try_from(key.bytes.as_slice())
                .map(|public| curve25519::ed25519_verify(public, data, signature))
                .map_err(|error| error.to_string()),
        };
        self.or_operation_error(verdict)
    }

    fn cipher(
        &mut self,
        params: &Params,
        key: &KeyData,
        data: &[u8],
        encrypts: bool,
    ) -> Result<Vec<u8>, ScriptError> {
        let secret = &key.bytes;
        match params.algorithm {
            Algorithm::AesGcm => {
                let iv = self.required_bytes(params, "iv")?;
                let associated = self.param_bytes(params, "additionalData")?;
                let associated = associated.unwrap_or_default();
                let tag = self.param_integer(params, "tagLength", 255)?.unwrap_or(128);
                if !matches!(tag, 32 | 64 | 96 | 104 | 112 | 120 | 128) {
                    return Err(self.crypto_error(
                        "OperationError",
                        "The tag length is invalid: Must be 32, 64, 96, 104, 112, 120, or 128 bits",
                    ));
                }
                if !encrypts {
                    let plain = aes_gcm_decrypt(secret, &iv, &associated, data, tag);
                    return self.or_silent_error(plain);
                }
                let sealed = aes_gcm_encrypt(secret, &iv, &associated, data, tag);
                sealed.map_err(|(name, message)| self.crypto_error(name, message))
            }
            Algorithm::AesCbc => {
                let iv = self.required_bytes(params, "iv")?;
                self.check_block(&iv, "iv")?;
                if !encrypts {
                    let plain = aes_cbc_decrypt(secret, &iv, data);
                    return self.or_silent_error(plain);
                }
                aes_cbc_encrypt(secret, &iv, data)
                    .map_err(|(name, message)| self.crypto_error(name, message))
            }
            Algorithm::AesCtr => {
                let counter = self.required_bytes(params, "counter")?;
                let length = self.required_integer(params, "length", 255)?;
                self.check_block(&counter, "counter")?;
                if !(1..=128).contains(&length) {
                    return Err(self.crypto_error(
                        "OperationError",
                        "The \"length\" member must be >= 1 and <= 128",
                    ));
                }
                aes_ctr_crypt(secret, &counter, length, data)
                    .map_err(|(name, message)| self.crypto_error(name, message))
            }
            Algorithm::AesKw => {
                if data.len() < if encrypts { 16 } else { 24 } {
                    return Err(
                        self.crypto_error("OperationError", "The provided data is too small")
                    );
                }
                if !data.len().is_multiple_of(8) {
                    return Err(self.data_error(
                        "The AES-KW input data length is invalid: not a multiple of 8 bytes",
                    ));
                }
                let output = if encrypts {
                    aes_kw_wrap(secret, data)
                } else {
                    aes_kw_unwrap(secret, data)
                };
                self.or_silent_error(output.ok_or(()))
            }
            _ => {
                let label = self.param_bytes(params, "label")?.unwrap_or_default();
                let hash = key.hash.unwrap_or_default();
                let output = key.rsa().and_then(|key| {
                    if encrypts {
                        rsa::oaep_encrypt_with_seed(&key, hash, &label, data, None)
                    } else {
                        rsa::oaep_decrypt(&key, hash, &label, data)
                    }
                });
                self.or_silent_error(output)
            }
        }
    }

    fn check_block(&mut self, bytes: &[u8], name: &str) -> Result<(), ScriptError> {
        if bytes.len() == 16 {
            return Ok(());
        }
        let message = format!("The \"{name}\" has an unexpected length -- must be 16 bytes");
        Err(self.crypto_error("OperationError", message))
    }

    fn derive_bits(
        &mut self,
        params: &Params,
        key: &KeyData,
        length: Option<u32>,
    ) -> Result<Vec<u8>, ScriptError> {
        let name = params.algorithm.name();
        if matches!(params.algorithm, Algorithm::Ecdh | Algorithm::X25519) {
            let secret = self.agreed_secret(params, key)?;
            let Some(bits) = length.map(|bits| bits as usize) else {
                return Ok(secret);
            };
            if bits > secret.len() * 8 {
                return Err(self.crypto_error(
                    "OperationError",
                    format!(
                        "Length specified for {name} key derivation is too large. Maximum allowed is {} bits",
                        secret.len() * 8
                    ),
                ));
            }
            let mut derived = secret[..bits.div_ceil(8)].to_vec();
            clear_unused_bits(&mut derived, bits);
            return Ok(derived);
        }
        let hash = self.param_hash(params)?;
        let salt = self.required_bytes(params, "salt")?;
        let expands = params.algorithm == Algorithm::Hkdf;
        let info = if expands {
            self.required_bytes(params, "info")?
        } else {
            Vec::new()
        };
        let iterations = if expands {
            1
        } else {
            self.required_integer(params, "iterations", u32::MAX)?
        };
        let refusal = match length {
            None => format!("No length was specified for the {name} Derive Bits operation."),
            Some(bits) if !bits.is_multiple_of(8) => {
                format!("Length for {name} key derivation must be a multiple of 8 bits.")
            }
            _ if iterations == 0 => "PBKDF2 requires iterations > 0".into(),
            Some(bits) => {
                let bytes = bits as usize / 8;
                let derived = if expands {
                    hkdf_derive(hash, &key.bytes, &salt, &info, bytes)
                } else {
                    pbkdf2_derive(hash, &key.bytes, &salt, iterations, bytes)
                };
                return derived.map_err(|(name, message)| self.crypto_error(name, message));
            }
        };
        Err(self.crypto_error("OperationError", refusal))
    }

    fn agreed_secret(&mut self, params: &Params, key: &KeyData) -> Result<Vec<u8>, ScriptError> {
        let name = params.algorithm.name();
        let Some(value) = self.param(params, "public")? else {
            return Err(self.missing(params, "public"));
        };
        let Some(peer) = key_of(Some(&value)) else {
            let message = Self::param_message(params, "public", "Must be a CryptoKey");
            return Err(self.type_error(message));
        };
        let peer = &peer.data;
        let refusal = if peer.kind != KeyKind::Public
            || (key.curve.is_some() && peer.curve.is_none())
        {
            format!("The public parameter for {name} key derivation is not a public EC key")
        } else if peer.algorithm != key.algorithm {
            format!("The public parameter for {name} key derivation must be for {name}")
        } else if peer.curve != key.curve {
            format!("The public parameter for {name} key derivation is for a different named curve")
        } else {
            let secret = match key.curve {
                Some(curve) => curve.agree(key.halves().0, &peer.bytes),
                None => match (
                    <&[u8; 32]>::try_from(key.halves().0),
                    <&[u8; 32]>::try_from(peer.bytes.as_slice()),
                ) {
                    (Ok(private), Ok(public)) => curve25519::x25519_shared_secret(private, public)
                        .map(|secret| secret.to_vec()),
                    _ => Err("the keys are not 32 bytes long".into()),
                },
            };
            return self.or_operation_error(secret);
        };
        Err(self.crypto_error("InvalidAccessError", refusal))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settled(source: &str) -> Vec<String> {
        let document = crate::dom::Document::parse("<p>x</p>").unwrap();
        let mut runtime = ScriptRuntime::new(Rc::new(std::cell::RefCell::new(document)));
        runtime
            .execute(&format!(
                r#"
                const s = crypto.subtle;
                const hex = (data) => Array.from(new Uint8Array(data), (b) => b.toString(16).padStart(2, "0")).join("");
                const bytes = (text) => Uint8Array.from(text.match(/../g) || [], (b) => parseInt(b, 16));
                const failure = (work) => work().then(() => "none", (e) => `${{e.name}}: ${{e.message}}`);
                (async () => {{ {source} }})().catch((e) => console.log("failed", e.name, e.message));
                "#
            ))
            .unwrap();
        runtime.logs().to_vec()
    }

    #[test]
    fn keys_are_instances_of_an_interface_scripts_cannot_construct() {
        assert_eq!(
            settled(
                r#"
                const key = await s.generateKey({ name: "hmac", hash: "sha-256" }, false, ["verify", "sign", "sign"]);
                console.log(key instanceof CryptoKey, String(key), key.type, key.extractable, key.usages.join(), JSON.stringify(key.algorithm));
                console.log(Object.keys(key).length, key.algorithm === key.algorithm, key.usages === key.usages);
                try { new CryptoKey(); } catch (e) { console.log(e.name, e.message); }
                try { CryptoKey.prototype.type; } catch (e) { console.log(e.name, e.message); }
                console.log(await failure(() => s.exportKey("raw", key)));
                console.log(await failure(() => s.generateKey({ name: "HMAC", hash: "SHA-1" }, true, [])));
                key.usages.push("encrypt"); key.algorithm.name = "AES-GCM";
                console.log((await s.sign("HMAC", key, new Uint8Array(1))).byteLength);
                "#
            ),
            [
                r#"true [object CryptoKey] secret false sign,verify {"name":"HMAC","hash":{"name":"SHA-256"},"length":512}"#,
                "0 true true",
                "TypeError Failed to construct 'CryptoKey': Illegal constructor",
                "TypeError Illegal invocation",
                "InvalidAccessError: Failed to execute 'exportKey' on 'SubtleCrypto': key is not extractable",
                "SyntaxError: Usages cannot be empty when creating a key.",
                "32",
            ]
        );
    }

    #[test]
    fn keys_wrap_and_unwrap_in_every_format() {
        assert_eq!(
            settled(
                r#"
                const usages = ["wrapKey", "unwrapKey"];
                const kek = await s.importKey("raw", bytes("000102030405060708090a0b0c0d0e0f"), "AES-KW", false, usages);
                const data = await s.importKey("raw", bytes("00112233445566778899aabbccddeeff"), "AES-CBC", true, ["encrypt"]);
                const wrapped = await s.wrapKey("raw", data, kek, "AES-KW");
                console.log(hex(wrapped));
                const back = await s.unwrapKey("raw", wrapped, kek, "AES-KW", "AES-GCM", true, ["decrypt"]);
                console.log(back.algorithm.name, back.usages.join(), hex(await s.exportKey("raw", back)));
                const broken = new Uint8Array(wrapped); broken[3] ^= 1;
                console.log(await failure(() => s.unwrapKey("raw", broken, kek, "AES-KW", "AES-GCM", true, ["decrypt"])));
                const gcm = await s.generateKey({ name: "AES-GCM", length: 256 }, false, usages);
                const how = { name: "AES-GCM", iv: new Uint8Array(12) };
                const pair = await s.generateKey({ name: "ECDSA", namedCurve: "P-521" }, true, ["sign", "verify"]);
                for (const format of ["jwk", "pkcs8"]) {
                    const sealed = await s.wrapKey(format, pair.privateKey, gcm, how);
                    const key = await s.unwrapKey(format, sealed, gcm, how, { name: "ECDSA", namedCurve: "P-521" }, false, ["sign"]);
                    const signature = await s.sign({ name: "ECDSA", hash: "SHA-512" }, key, new Uint8Array(9));
                    console.log(format, key.type, signature.byteLength, await s.verify({ name: "ECDSA", hash: "SHA-512" }, pair.publicKey, signature, new Uint8Array(9)));
                }
                const sealed = await s.wrapKey("spki", pair.publicKey, gcm, how);
                console.log((await s.unwrapKey("spki", sealed, gcm, how, { name: "ECDSA", namedCurve: "P-521" }, true, ["verify"])).type);
                console.log(await failure(() => s.wrapKey("raw", kek, kek, "AES-KW")));
                console.log(await failure(() => s.encrypt(how, gcm, new Uint8Array(1))));
                "#
            ),
            [
                "1fa68b0a8112b447aef34bd8fb5a7b829d3e862371d2cfe5",
                "AES-GCM decrypt 00112233445566778899aabbccddeeff",
                "OperationError: ",
                "jwk private 132 true",
                "pkcs8 private 132 true",
                "public",
                "InvalidAccessError: key is not extractable",
                "InvalidAccessError: key.usages does not permit this operation",
            ]
        );
    }

    #[test]
    fn json_web_keys_are_checked_against_the_call() {
        assert_eq!(
            settled(
                r#"
                const jwk = { kty: "oct", k: "AAECAwQFBgcICQoLDA0ODw", alg: "A128GCM", ext: false, key_ops: ["encrypt"], use: "enc" };
                const read = (change, extractable = false, usages = ["encrypt"]) => failure(() => s.importKey("jwk", { ...jwk, ...change }, "AES-GCM", extractable, usages));
                console.log(await read({}));
                console.log(await read({}, true));
                console.log(await read({ alg: "A256GCM" }));
                console.log(await read({ use: "sig" }));
                console.log(await read({}, false, ["decrypt"]));
                console.log(await read({ kty: "RSA" }));
                console.log(await read({ k: undefined }));
                "#
            ),
            [
                "none",
                r#"DataError: The "ext" member of the JWK dictionary is inconsistent what that specified by the Web Crypto call"#,
                r#"DataError: The JWK "alg" member was inconsistent with that specified by the Web Crypto call"#,
                r#"DataError: The JWK "use" member was inconsistent with that specified by the Web Crypto call. The JWK usage must be a superset of those requested"#,
                r#"DataError: The JWK "key_ops" member was inconsistent with that specified by the Web Crypto call. The JWK usage must be a superset of those requested"#,
                r#"DataError: The JWK "kty" member was not "oct""#,
                r#"DataError: The required JWK member "k" was missing"#,
            ]
        );
    }

    #[test]
    fn keys_clone_without_becoming_extractable() {
        assert_eq!(
            settled(
                r#"
                const pair = await s.generateKey({ name: "RSASSA-PKCS1-v1_5", hash: "SHA-256", modulusLength: 1024, publicExponent: new Uint8Array([1, 0, 1]) }, false, ["sign", "verify"]);
                const copy = structuredClone(pair);
                console.log(copy.privateKey !== pair.privateKey, copy.privateKey instanceof CryptoKey, copy.privateKey.extractable, copy.privateKey.usages.join());
                const signature = await s.sign("RSASSA-PKCS1-v1_5", copy.privateKey, new Uint8Array(3));
                console.log(await s.verify("RSASSA-PKCS1-v1_5", pair.publicKey, signature, new Uint8Array(3)));
                console.log(await s.verify("RSASSA-PKCS1-v1_5", pair.publicKey, signature, new Uint8Array(4)));
                console.log(await failure(() => s.exportKey("pkcs8", copy.privateKey)));
                "#
            ),
            [
                "true true false sign",
                "true",
                "false",
                "InvalidAccessError: Failed to execute 'exportKey' on 'SubtleCrypto': key is not extractable",
            ]
        );
    }

    #[test]
    fn stored_keys_with_parts_that_do_not_fit_are_refused() {
        let key = KeyData {
            kind: KeyKind::Secret,
            algorithm: Algorithm::AesGcm,
            hash: None,
            curve: None,
            bits: 128,
            extractable: false,
            usages: 1,
            bytes: vec![7; 16],
        };
        assert!(key.is_consistent());
        let short = KeyData {
            bytes: vec![7; 15],
            ..key.clone()
        };
        let hashed = KeyData {
            hash: Some("SHA-1"),
            ..key.clone()
        };
        let public = KeyData {
            kind: KeyKind::Public,
            ..key.clone()
        };
        let curve = KeyData {
            algorithm: Algorithm::Ecdsa,
            ..key
        };
        for broken in [short, hashed, public, curve] {
            assert!(!broken.is_consistent());
        }
    }
}
