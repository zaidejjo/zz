//! `std.crypto` core natives (VM side).
//!
//! Thin adapters between [`Value`] and the shared implementation in
//! `zz_native_rt::crypto_core` (which also backs the AOT `zz_crypto_*`
//! FFI). All digests cross as lowercase hex strings; `random_bytes`
//! returns hex of `n` CSPRNG bytes (raw bytes cannot be `str` values,
//! which must be valid UTF-8).

use std::ffi::c_int;

use zz_native_rt::cabi::{cvalue_str, cvalue_to_string, CValue};
use zz_runtime::{EvalError, Interp, Span, Value};

use crate::natives::{expect_int, expect_str};

extern "C" {
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_crypto_sha256(s: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_crypto_sha256_bytes(s: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_crypto_sha512(s: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_crypto_hmac_sha256(key: CValue, msg: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_crypto_random_bytes(n: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_crypto_ct_eq(a: CValue, b: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_crypto_argon2_hash(s: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_crypto_argon2_verify(hash: CValue, pw: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_crypto_bcrypt_hash(s: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_crypto_bcrypt_verify(hash: CValue, pw: CValue, err: *mut c_int) -> CValue;
}

use zz_native_rt::crypto_asym;

fn ok_wrap(v: Value) -> Value {
    Value::Result(Box::new(Ok(v)))
}

fn err_wrap(msg: String) -> Value {
    Value::Result(Box::new(Err(Value::Str(msg.into()))))
}

fn str_pair(a: String, b: String) -> Value {
    Value::Array(std::sync::Arc::new(vec![
        Value::Str(a.into()),
        Value::Str(b.into()),
    ]))
}

pub(crate) fn crypto_sha256(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let s = expect_str(args, 0, "std.crypto.sha256")?;
    let mut err: c_int = 0;
    let cv = unsafe { zz_crypto_sha256(cvalue_str(s.as_bytes()), &mut err) };
    if err != 0 {
        return Err(EvalError::new("std.crypto.sha256: failed", _span));
    }
    Ok(Value::Str(cvalue_to_string(cv).unwrap_or_default().into()))
}

/// `crypto.sha256_bytes(bytes) -> str` — lowercase hex SHA-256 over raw
/// bytes (binary tarballs cannot round-trip through UTF-8 strings).
pub(crate) fn crypto_sha256_bytes(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    match crate::natives::arg(args, 0, "std.crypto.sha256_bytes")? {
        Value::Bytes(b) => {
            let mut err: c_int = 0;
            let cv = unsafe {
                zz_crypto_sha256_bytes(zz_native_rt::cabi::cvalue_bytes(b.as_slice()), &mut err)
            };
            if err != 0 {
                return Err(EvalError::new("std.crypto.sha256_bytes: failed", span));
            }
            Ok(Value::Str(cvalue_to_string(cv).unwrap_or_default().into()))
        }
        other => Err(EvalError::new(
            format!("std.crypto.sha256_bytes: expected bytes, found `{other}`"),
            span,
        )),
    }
}

pub(crate) fn crypto_sha512(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let s = expect_str(args, 0, "std.crypto.sha512")?;
    let mut err: c_int = 0;
    let cv = unsafe { zz_crypto_sha512(cvalue_str(s.as_bytes()), &mut err) };
    if err != 0 {
        return Err(EvalError::new("std.crypto.sha512: failed", _span));
    }
    Ok(Value::Str(cvalue_to_string(cv).unwrap_or_default().into()))
}

pub(crate) fn crypto_hmac_sha256(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let key = expect_str(args, 0, "std.crypto.hmac_sha256")?;
    let msg = expect_str(args, 1, "std.crypto.hmac_sha256")?;
    let mut err: c_int = 0;
    let cv = unsafe {
        zz_crypto_hmac_sha256(
            cvalue_str(key.as_bytes()),
            cvalue_str(msg.as_bytes()),
            &mut err,
        )
    };
    if err != 0 {
        return Err(EvalError::new("std.crypto.hmac_sha256: failed", _span));
    }
    Ok(Value::Str(cvalue_to_string(cv).unwrap_or_default().into()))
}

pub(crate) fn crypto_random_bytes(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let n = expect_int(args, 0, "std.crypto.random_bytes")?;
    if n < 0 {
        return Err(EvalError::new(
            "std.crypto.random_bytes: length must be >= 0".to_string(),
            span,
        ));
    }
    let mut err: c_int = 0;
    let cv = unsafe { zz_crypto_random_bytes(CValue::int(n), &mut err) };
    if err != 0 {
        return Err(EvalError::new("std.crypto.random_bytes: failed", span));
    }
    Ok(Value::Str(cvalue_to_string(cv).unwrap_or_default().into()))
}

pub(crate) fn crypto_ct_eq(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let a = expect_str(args, 0, "std.crypto.ct_eq")?;
    let b = expect_str(args, 1, "std.crypto.ct_eq")?;
    let mut err: c_int = 0;
    let cv =
        unsafe { zz_crypto_ct_eq(cvalue_str(a.as_bytes()), cvalue_str(b.as_bytes()), &mut err) };
    if err != 0 {
        return Err(EvalError::new("std.crypto.ct_eq: failed", _span));
    }
    Ok(Value::Bool(cv.payload != 0))
}

pub(crate) fn crypto_argon2_hash(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let pw = expect_str(args, 0, "std.crypto.argon2_hash")?;
    let mut err: c_int = 0;
    let cv = unsafe { zz_crypto_argon2_hash(cvalue_str(pw.as_bytes()), &mut err) };
    if err != 0 {
        return Err(EvalError::new("std.crypto.argon2_hash: failed", span));
    }
    Ok(Value::Str(cvalue_to_string(cv).unwrap_or_default().into()))
}

pub(crate) fn crypto_argon2_verify(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let hash = expect_str(args, 0, "std.crypto.argon2_verify")?;
    let pw = expect_str(args, 1, "std.crypto.argon2_verify")?;
    let mut err: c_int = 0;
    let cv = unsafe {
        zz_crypto_argon2_verify(
            cvalue_str(hash.as_bytes()),
            cvalue_str(pw.as_bytes()),
            &mut err,
        )
    };
    if err != 0 {
        return Err(EvalError::new("std.crypto.argon2_verify: failed", _span));
    }
    Ok(Value::Bool(cv.payload != 0))
}

pub(crate) fn crypto_bcrypt_hash(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let pw = expect_str(args, 0, "std.crypto.bcrypt_hash")?;
    let mut err: c_int = 0;
    let cv = unsafe { zz_crypto_bcrypt_hash(cvalue_str(pw.as_bytes()), &mut err) };
    if err != 0 {
        return Err(EvalError::new("std.crypto.bcrypt_hash: failed", span));
    }
    Ok(Value::Str(cvalue_to_string(cv).unwrap_or_default().into()))
}

pub(crate) fn crypto_bcrypt_verify(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let hash = expect_str(args, 0, "std.crypto.bcrypt_verify")?;
    let pw = expect_str(args, 1, "std.crypto.bcrypt_verify")?;
    let mut err: c_int = 0;
    let cv = unsafe {
        zz_crypto_bcrypt_verify(
            cvalue_str(hash.as_bytes()),
            cvalue_str(pw.as_bytes()),
            &mut err,
        )
    };
    if err != 0 {
        return Err(EvalError::new("std.crypto.bcrypt_verify: failed", _span));
    }
    Ok(Value::Bool(cv.payload != 0))
}

pub(crate) fn crypto_ed25519_keypair(
    _interp: &mut Interp,
    _args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let (sk, pk) = crypto_asym::ed25519_keypair();
    Ok(str_pair(sk, pk))
}

pub(crate) fn crypto_ed25519_sign(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let sk = expect_str(args, 0, "std.crypto.ed25519_sign")?;
    let msg = expect_str(args, 1, "std.crypto.ed25519_sign")?;
    match crypto_asym::ed25519_sign(&sk, msg.as_bytes()) {
        Ok(sig) => Ok(ok_wrap(Value::Str(sig.into()))),
        Err(e) => Ok(err_wrap(e)),
    }
}

pub(crate) fn crypto_ed25519_verify(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let pk = expect_str(args, 0, "std.crypto.ed25519_verify")?;
    let msg = expect_str(args, 1, "std.crypto.ed25519_verify")?;
    let sig = expect_str(args, 2, "std.crypto.ed25519_verify")?;
    Ok(Value::Bool(crypto_asym::ed25519_verify(
        &pk,
        msg.as_bytes(),
        &sig,
    )))
}

pub(crate) fn crypto_rsa_keypair(
    _interp: &mut Interp,
    _args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    match crypto_asym::rsa_keypair() {
        Ok((sk, pk)) => Ok(ok_wrap(str_pair(sk, pk))),
        Err(e) => Err(EvalError::new(e, span)),
    }
}

pub(crate) fn crypto_rsa_sign(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let sk = expect_str(args, 0, "std.crypto.rsa_sign")?;
    let msg = expect_str(args, 1, "std.crypto.rsa_sign")?;
    match crypto_asym::rsa_sign(&sk, msg.as_bytes()) {
        Ok(sig) => Ok(ok_wrap(Value::Str(sig.into()))),
        Err(e) => Ok(err_wrap(e)),
    }
}

pub(crate) fn crypto_rsa_verify(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let pk = expect_str(args, 0, "std.crypto.rsa_verify")?;
    let msg = expect_str(args, 1, "std.crypto.rsa_verify")?;
    let sig = expect_str(args, 2, "std.crypto.rsa_verify")?;
    Ok(Value::Bool(crypto_asym::rsa_verify(
        &pk,
        msg.as_bytes(),
        &sig,
    )))
}

pub(crate) fn crypto_jwt_encode(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let payload = expect_str(args, 0, "std.crypto.jwt_encode")?;
    let secret = expect_str(args, 1, "std.crypto.jwt_encode")?;
    Ok(Value::Str(
        crypto_asym::jwt_encode(&payload, &secret).into(),
    ))
}

pub(crate) fn crypto_jwt_decode(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let token = expect_str(args, 0, "std.crypto.jwt_decode")?;
    let secret = expect_str(args, 1, "std.crypto.jwt_decode")?;
    match crypto_asym::jwt_decode(&token, &secret) {
        Ok(p) => Ok(ok_wrap(Value::Str(p.into()))),
        Err(e) => Ok(err_wrap(e)),
    }
}

pub(crate) fn crypto_jwt_encode_ed(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let payload = expect_str(args, 0, "std.crypto.jwt_encode_ed")?;
    let sk = expect_str(args, 1, "std.crypto.jwt_encode_ed")?;
    match crypto_asym::jwt_encode_ed(&payload, &sk) {
        Ok(t) => Ok(ok_wrap(Value::Str(t.into()))),
        Err(e) => Ok(err_wrap(e)),
    }
}

pub(crate) fn crypto_jwt_decode_ed(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let token = expect_str(args, 0, "std.crypto.jwt_decode_ed")?;
    let pk = expect_str(args, 1, "std.crypto.jwt_decode_ed")?;
    match crypto_asym::jwt_decode_ed(&token, &pk) {
        Ok(p) => Ok(ok_wrap(Value::Str(p.into()))),
        Err(e) => Ok(err_wrap(e)),
    }
}
