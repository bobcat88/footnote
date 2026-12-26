// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Johan P. Part of Footnote, https://gitlab.com/johanproust/footnote. footnote-canary: sqlcipher-05fcb07c3163fbae
// Keep it secret. Keep it safe.

//! Pure-Rust SQLCipher 4 cryptographic provider (`SQLCIPHER_CRYPTO_CUSTOM`).
//!
//! Implements SQLCipher's 17-field `sqlcipher_provider` vtable (ADR 0003) using:
//! - `ring 0.17` for HMAC-SHA1/SHA256/SHA512 and PBKDF2-HMAC-SHA1/SHA256/SHA512
//! - RustCrypto `aes 0.9` (`zeroize` feature, hardware AES-NI / ARMv8 Crypto / constant-time
//!   `fixslice` fallback) + `cbc 0.2` (`zeroize` feature) for no-padding AES-256-CBC
//! - `getrandom 0.4` for OS CSPRNG entropy
//!
//! Every `extern "C"` callback validates all pointers and lengths, avoids aliasing UB even when
//! `in == out` or buffers overlap, zeroizes sensitive key/IV temporaries on drop, and catches any
//! unexpected Rust panic at the FFI boundary.

use aes::cipher::{
    BlockModeDecrypt, BlockModeEncrypt, InnerIvInit, KeyInit, consts::U16, inout::InOutBuf,
};
use aes::{Aes256Dec, Aes256Enc};
use core::ffi::{CStr, c_char, c_int, c_void};
use core::num::NonZeroU32;
use core::ptr;
use core::slice;
use ring::{hmac, pbkdf2};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Mutex;
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

/// SQLite success return code (`SQLITE_OK`).
pub const SQLITE_OK: c_int = 0;
/// SQLite generic error return code (`SQLITE_ERROR`).
pub const SQLITE_ERROR: c_int = 1;

/// SQLCipher cipher mode: decrypt (`SQLCIPHER_DECRYPT`).
pub const SQLCIPHER_DECRYPT: c_int = 0;
/// SQLCipher cipher mode: encrypt (`SQLCIPHER_ENCRYPT`).
pub const SQLCIPHER_ENCRYPT: c_int = 1;

/// SQLCipher HMAC algorithm ids.
pub const SQLCIPHER_HMAC_SHA1: c_int = 0;
pub const SQLCIPHER_HMAC_SHA256: c_int = 1;
pub const SQLCIPHER_HMAC_SHA512: c_int = 2;

/// SQLCipher PBKDF2 algorithm ids.
pub const SQLCIPHER_PBKDF2_HMAC_SHA1: c_int = 0;
pub const SQLCIPHER_PBKDF2_HMAC_SHA256: c_int = 1;
pub const SQLCIPHER_PBKDF2_HMAC_SHA512: c_int = 2;

const AES256_KEY_SZ: usize = 32;
const AES_IV_SZ: usize = 16;
const AES_BLOCK_SZ: usize = 16;
const STACK_KDF_MAX_SZ: usize = 64;

const PROVIDER_NAME: &CStr = c"footnote-rust-crypto";
const CIPHER_NAME: &CStr = c"aes-256-cbc";
const PROVIDER_VERSION: &[u8] = concat!(env!("CARGO_PKG_VERSION"), "\0").as_bytes();

/// Exact C ABI layout of `struct sqlcipher_provider` in SQLCipher 4.22.0 (`sqlcipher.h`).
#[repr(C)]
pub struct SqlcipherProvider {
    pub init: Option<unsafe extern "C" fn() -> c_int>,
    pub shutdown: Option<unsafe extern "C" fn()>,
    pub get_provider_name: Option<unsafe extern "C" fn(ctx: *mut c_void) -> *const c_char>,
    pub add_random: Option<
        unsafe extern "C" fn(ctx: *mut c_void, buffer: *const c_void, length: c_int) -> c_int,
    >,
    pub random:
        Option<unsafe extern "C" fn(ctx: *mut c_void, buffer: *mut c_void, length: c_int) -> c_int>,
    pub hmac: Option<
        unsafe extern "C" fn(
            ctx: *mut c_void,
            algorithm: c_int,
            hmac_key: *const u8,
            key_sz: c_int,
            in_buf: *const u8,
            in_sz: c_int,
            in2_buf: *const u8,
            in2_sz: c_int,
            out: *mut u8,
        ) -> c_int,
    >,
    pub kdf: Option<
        unsafe extern "C" fn(
            ctx: *mut c_void,
            algorithm: c_int,
            pass: *const u8,
            pass_sz: c_int,
            salt: *const u8,
            salt_sz: c_int,
            workfactor: c_int,
            key_sz: c_int,
            key: *mut u8,
        ) -> c_int,
    >,
    pub cipher: Option<
        unsafe extern "C" fn(
            ctx: *mut c_void,
            mode: c_int,
            key: *const u8,
            key_sz: c_int,
            iv: *const u8,
            in_buf: *const u8,
            in_sz: c_int,
            out: *mut u8,
        ) -> c_int,
    >,
    pub get_cipher: Option<unsafe extern "C" fn(ctx: *mut c_void) -> *const c_char>,
    pub get_key_sz: Option<unsafe extern "C" fn(ctx: *mut c_void) -> c_int>,
    pub get_iv_sz: Option<unsafe extern "C" fn(ctx: *mut c_void) -> c_int>,
    pub get_block_sz: Option<unsafe extern "C" fn(ctx: *mut c_void) -> c_int>,
    pub get_hmac_sz: Option<unsafe extern "C" fn(ctx: *mut c_void, algorithm: c_int) -> c_int>,
    pub ctx_init: Option<unsafe extern "C" fn(ctx: *mut *mut c_void) -> c_int>,
    pub ctx_free: Option<unsafe extern "C" fn(ctx: *mut *mut c_void) -> c_int>,
    pub fips_status: Option<unsafe extern "C" fn(ctx: *mut c_void) -> c_int>,
    pub get_provider_version: Option<unsafe extern "C" fn(ctx: *mut c_void) -> *const c_char>,
    pub next: *mut SqlcipherProvider,
}

#[inline]
fn ffi_guard(f: impl FnOnce() -> c_int) -> c_int {
    catch_unwind(AssertUnwindSafe(f)).unwrap_or(SQLITE_ERROR)
}

#[inline]
unsafe fn slice_from_raw_checked<'a>(ptr: *const u8, len: c_int) -> Option<&'a [u8]> {
    let len = usize::try_from(len).ok()?;
    if len == 0 {
        return Some(&[]);
    }
    if ptr.is_null() {
        return None;
    }
    // SAFETY: caller guarantees `ptr` is non-null and valid for `len` readable bytes.
    Some(unsafe { slice::from_raw_parts(ptr, len) })
}

#[inline]
unsafe fn slice_from_raw_mut_checked<'a>(ptr: *mut u8, len: c_int) -> Option<&'a mut [u8]> {
    let len = usize::try_from(len).ok()?;
    if len == 0 {
        return Some(&mut []);
    }
    if ptr.is_null() {
        return None;
    }
    // SAFETY: caller guarantees `ptr` is non-null and valid for `len` writable, non-aliased bytes.
    Some(unsafe { slice::from_raw_parts_mut(ptr, len) })
}

/// SQLCipher `SQLCIPHER_CRYPTO_CUSTOM` entrypoint (`-DSQLCIPHER_CRYPTO_CUSTOM=footnote_rust_crypto_setup`).
///
/// # Safety
/// `p` must either be null (in which case `SQLITE_ERROR` is returned) or point to a valid,
/// writable `SqlcipherProvider` struct allocated by SQLCipher.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn footnote_rust_crypto_setup(p: *mut SqlcipherProvider) -> c_int {
    ffi_guard(|| {
        if p.is_null() {
            return SQLITE_ERROR;
        }
        // SAFETY: `p` is non-null and SQLCipher guarantees it points to a writable struct.
        unsafe {
            ptr::write(
                p,
                SqlcipherProvider {
                    init: None,
                    shutdown: None,
                    get_provider_name: Some(provider_get_name),
                    add_random: Some(provider_add_random),
                    random: Some(provider_random),
                    hmac: Some(provider_hmac),
                    kdf: Some(provider_kdf),
                    cipher: Some(provider_cipher),
                    get_cipher: Some(provider_get_cipher),
                    get_key_sz: Some(provider_get_key_sz),
                    get_iv_sz: Some(provider_get_iv_sz),
                    get_block_sz: Some(provider_get_block_sz),
                    get_hmac_sz: Some(provider_get_hmac_sz),
                    ctx_init: Some(provider_ctx_init),
                    ctx_free: Some(provider_ctx_free),
                    fips_status: Some(provider_fips_status),
                    get_provider_version: Some(provider_get_version),
                    next: ptr::null_mut(),
                },
            );
        }
        SQLITE_OK
    })
}

unsafe extern "C" fn provider_get_name(_ctx: *mut c_void) -> *const c_char {
    PROVIDER_NAME.as_ptr()
}

unsafe extern "C" fn provider_get_version(_ctx: *mut c_void) -> *const c_char {
    PROVIDER_VERSION.as_ptr().cast::<c_char>()
}

unsafe extern "C" fn provider_get_cipher(_ctx: *mut c_void) -> *const c_char {
    CIPHER_NAME.as_ptr()
}

unsafe extern "C" fn provider_get_key_sz(_ctx: *mut c_void) -> c_int {
    AES256_KEY_SZ as c_int
}

unsafe extern "C" fn provider_get_iv_sz(_ctx: *mut c_void) -> c_int {
    AES_IV_SZ as c_int
}

unsafe extern "C" fn provider_get_block_sz(_ctx: *mut c_void) -> c_int {
    AES_BLOCK_SZ as c_int
}

unsafe extern "C" fn provider_get_hmac_sz(_ctx: *mut c_void, algorithm: c_int) -> c_int {
    match algorithm {
        SQLCIPHER_HMAC_SHA1 => 20,
        SQLCIPHER_HMAC_SHA256 => 32,
        SQLCIPHER_HMAC_SHA512 => 64,
        _ => 0,
    }
}

unsafe extern "C" fn provider_fips_status(_ctx: *mut c_void) -> c_int {
    0
}

struct ProviderCache {
    enc: Option<(Zeroizing<[u8; AES256_KEY_SZ]>, Aes256Enc)>,
    dec: Option<(Zeroizing<[u8; AES256_KEY_SZ]>, Aes256Dec)>,
    // `ring::hmac::Key` is intentionally not cached here: its internal `BlockContext`
    // is not zeroized on drop, so keeping one in `ProviderCache` would retain derived
    // HMAC key state for the lifetime of the provider context.
}

impl Drop for ProviderCache {
    fn drop(&mut self) {
        self.enc = None;
        self.dec = None;
    }
}

impl ZeroizeOnDrop for ProviderCache {}

struct ProviderContext(Mutex<ProviderCache>);

impl ProviderContext {
    fn new() -> Self {
        Self(Mutex::new(ProviderCache {
            enc: None,
            dec: None,
        }))
    }

    unsafe fn from_raw<'a>(ctx: *mut c_void) -> Option<&'a Self> {
        // SAFETY: Caller guarantees `ctx` is either null or a live pointer created by `provider_ctx_init`.
        unsafe { ctx.cast::<Self>().as_ref() }
    }
}

unsafe extern "C" fn provider_ctx_init(ctx: *mut *mut c_void) -> c_int {
    ffi_guard(|| {
        if ctx.is_null() {
            return SQLITE_ERROR;
        }
        let boxed = Box::new(ProviderContext::new());
        // SAFETY: Caller passed a valid out-pointer for the opaque provider context.
        unsafe {
            *ctx = Box::into_raw(boxed).cast::<c_void>();
        }
        SQLITE_OK
    })
}

unsafe extern "C" fn provider_ctx_free(ctx: *mut *mut c_void) -> c_int {
    ffi_guard(|| {
        if !ctx.is_null() {
            // SAFETY: Caller passed a valid out-pointer for the opaque provider context.
            let raw = unsafe {
                let p = *ctx;
                *ctx = ptr::null_mut();
                p
            };
            if !raw.is_null() {
                // SAFETY: `raw` was allocated with `Box::into_raw` in `provider_ctx_init`.
                drop(unsafe { Box::from_raw(raw.cast::<ProviderContext>()) });
            }
        }
        SQLITE_OK
    })
}

unsafe extern "C" fn provider_add_random(
    _ctx: *mut c_void,
    buffer: *const c_void,
    length: c_int,
) -> c_int {
    ffi_guard(|| {
        if length < 0 || (length > 0 && buffer.is_null()) {
            return SQLITE_ERROR;
        }
        // OS CSPRNG (`getrandom`) does not accept user-space entropy injection (matches Apple CC provider).
        SQLITE_OK
    })
}

unsafe extern "C" fn provider_random(
    _ctx: *mut c_void,
    buffer: *mut c_void,
    length: c_int,
) -> c_int {
    ffi_guard(|| {
        // SAFETY: `buffer` is caller-allocated for `length` writable bytes or rejected by `slice_from_raw_mut_checked`.
        let Some(out) = (unsafe { slice_from_raw_mut_checked(buffer.cast::<u8>(), length) }) else {
            return SQLITE_ERROR;
        };
        if out.is_empty() {
            return SQLITE_OK;
        }
        if getrandom::fill(out).is_err() {
            out.zeroize();
            return SQLITE_ERROR;
        }
        SQLITE_OK
    })
}

unsafe extern "C" fn provider_hmac(
    _ctx: *mut c_void,
    algorithm: c_int,
    hmac_key: *const u8,
    key_sz: c_int,
    in_buf: *const u8,
    in_sz: c_int,
    in2_buf: *const u8,
    in2_sz: c_int,
    out: *mut u8,
) -> c_int {
    ffi_guard(|| {
        let alg = match algorithm {
            SQLCIPHER_HMAC_SHA1 => hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY,
            SQLCIPHER_HMAC_SHA256 => hmac::HMAC_SHA256,
            SQLCIPHER_HMAC_SHA512 => hmac::HMAC_SHA512,
            _ => return SQLITE_ERROR,
        };

        if in_buf.is_null() || out.is_null() {
            return SQLITE_ERROR;
        }

        // Compute the tag completely before creating `&mut [u8]` on `out` to guarantee no aliasing UB.
        let tag = {
            // SAFETY: `hmac_key` is valid for `key_sz` readable bytes or rejected by `slice_from_raw_checked`.
            let Some(key_bytes) = (unsafe { slice_from_raw_checked(hmac_key, key_sz) }) else {
                return SQLITE_ERROR;
            };
            // SAFETY: `in_buf` is non-null and valid for `in_sz` readable bytes or rejected by `slice_from_raw_checked`.
            let Some(in1) = (unsafe { slice_from_raw_checked(in_buf, in_sz) }) else {
                return SQLITE_ERROR;
            };
            let in2 = if in2_buf.is_null() {
                if in2_sz != 0 {
                    return SQLITE_ERROR;
                }
                None
            } else {
                // SAFETY: `in2_buf` is non-null and valid for `in2_sz` readable bytes or rejected by `slice_from_raw_checked`.
                let Some(slice2) = (unsafe { slice_from_raw_checked(in2_buf, in2_sz) }) else {
                    return SQLITE_ERROR;
                };
                Some(slice2)
            };

            // Construct `ring::hmac::Key` per call instead of caching it in `ProviderCache`
            // because `ring::hmac::Key`'s internal `BlockContext` does not zeroize on drop.
            // Note: temporary HMAC key state inside `ring` itself is still not zeroized on drop.
            let key = hmac::Key::new(alg, key_bytes);
            let mut hmac_ctx = hmac::Context::with_key(&key);
            hmac_ctx.update(in1);
            if let Some(in2) = in2 {
                hmac_ctx.update(in2);
            }
            hmac_ctx.sign()
        };

        let tag_bytes = tag.as_ref();
        // SAFETY: `out` is non-null and SQLCipher allocates at least `get_hmac_sz(algorithm)` bytes.
        let out_slice = unsafe { slice::from_raw_parts_mut(out, tag_bytes.len()) };
        out_slice.copy_from_slice(tag_bytes);
        SQLITE_OK
    })
}

/// Longest key `provider_kdf` derives.
const MAX_KDF_SZ: usize = 1024;

unsafe extern "C" fn provider_kdf(
    _ctx: *mut c_void,
    algorithm: c_int,
    pass: *const u8,
    pass_sz: c_int,
    salt: *const u8,
    salt_sz: c_int,
    workfactor: c_int,
    key_sz: c_int,
    key: *mut u8,
) -> c_int {
    ffi_guard(|| {
        let alg = match algorithm {
            SQLCIPHER_PBKDF2_HMAC_SHA1 => pbkdf2::PBKDF2_HMAC_SHA1,
            SQLCIPHER_PBKDF2_HMAC_SHA256 => pbkdf2::PBKDF2_HMAC_SHA256,
            SQLCIPHER_PBKDF2_HMAC_SHA512 => pbkdf2::PBKDF2_HMAC_SHA512,
            _ => return SQLITE_ERROR,
        };

        let Ok(iter_u32) = u32::try_from(workfactor) else {
            return SQLITE_ERROR;
        };
        let Some(iterations) = NonZeroU32::new(iter_u32) else {
            return SQLITE_ERROR;
        };
        let Ok(out_len) = usize::try_from(key_sz) else {
            return SQLITE_ERROR;
        };
        // Bound the heap fallback below: SQLCipher asks for 32 bytes, so a huge `key_sz` is a bug or an attack.
        if out_len == 0 || out_len > MAX_KDF_SZ || key.is_null() {
            return SQLITE_ERROR;
        }

        // Derive into a zeroizing local buffer first so input borrows end before writing `key`.
        if out_len <= STACK_KDF_MAX_SZ {
            let mut derived = Zeroizing::new([0u8; STACK_KDF_MAX_SZ]);
            {
                // SAFETY: `pass` is valid for `pass_sz` readable bytes or rejected by `slice_from_raw_checked`.
                let Some(pass_bytes) = (unsafe { slice_from_raw_checked(pass, pass_sz) }) else {
                    return SQLITE_ERROR;
                };
                // SAFETY: `salt` is valid for `salt_sz` readable bytes or rejected by `slice_from_raw_checked`.
                let Some(salt_bytes) = (unsafe { slice_from_raw_checked(salt, salt_sz) }) else {
                    return SQLITE_ERROR;
                };
                pbkdf2::derive(
                    alg,
                    iterations,
                    salt_bytes,
                    pass_bytes,
                    &mut derived[..out_len],
                );
            }
            // SAFETY: `key` is non-null and caller allocates `key_sz` writable bytes.
            let out_slice = unsafe { slice::from_raw_parts_mut(key, out_len) };
            out_slice.copy_from_slice(&derived[..out_len]);
        } else {
            let mut derived = Zeroizing::new(vec![0u8; out_len]);
            {
                // SAFETY: `pass` is valid for `pass_sz` readable bytes or rejected by `slice_from_raw_checked`.
                let Some(pass_bytes) = (unsafe { slice_from_raw_checked(pass, pass_sz) }) else {
                    return SQLITE_ERROR;
                };
                // SAFETY: `salt` is valid for `salt_sz` readable bytes or rejected by `slice_from_raw_checked`.
                let Some(salt_bytes) = (unsafe { slice_from_raw_checked(salt, salt_sz) }) else {
                    return SQLITE_ERROR;
                };
                pbkdf2::derive(alg, iterations, salt_bytes, pass_bytes, &mut derived);
            }
            // SAFETY: `key` is non-null and caller allocates `key_sz` writable bytes.
            let out_slice = unsafe { slice::from_raw_parts_mut(key, out_len) };
            out_slice.copy_from_slice(&derived);
        }

        SQLITE_OK
    })
}

/// Compare AES keys without stopping at the first differing byte.
// ring marks the module deprecated (internal, to be removed) but still ships it; a ring upgrade that drops it fails the build.
#[allow(deprecated)]
fn same_key(a: &[u8; AES256_KEY_SZ], b: &[u8; AES256_KEY_SZ]) -> bool {
    ring::constant_time::verify_slices_are_equal(a, b).is_ok()
}

unsafe extern "C" fn provider_cipher(
    ctx: *mut c_void,
    mode: c_int,
    key: *const u8,
    key_sz: c_int,
    iv: *const u8,
    in_buf: *const u8,
    in_sz: c_int,
    out: *mut u8,
) -> c_int {
    ffi_guard(|| {
        if key.is_null() || key_sz != AES256_KEY_SZ as c_int || iv.is_null() {
            return SQLITE_ERROR;
        }
        let Ok(len) = usize::try_from(in_sz) else {
            return SQLITE_ERROR;
        };
        if !len.is_multiple_of(AES_BLOCK_SZ) {
            return SQLITE_ERROR;
        }
        if mode != SQLCIPHER_ENCRYPT && mode != SQLCIPHER_DECRYPT {
            return SQLITE_ERROR;
        }
        if len == 0 {
            return SQLITE_OK;
        }
        if in_buf.is_null() || out.is_null() {
            return SQLITE_ERROR;
        }

        // Copy key and IV into stack-zeroizing buffers before mutating `out` so aliasing is impossible.
        let mut key_copy = Zeroizing::new([0u8; AES256_KEY_SZ]);
        let mut iv_copy = Zeroizing::new([0u8; AES_IV_SZ]);
        // SAFETY: `key` has `AES256_KEY_SZ` readable bytes and `iv` has `AES_IV_SZ` readable bytes.
        unsafe {
            ptr::copy_nonoverlapping(key, key_copy.as_mut_ptr(), AES256_KEY_SZ);
            ptr::copy_nonoverlapping(iv, iv_copy.as_mut_ptr(), AES_IV_SZ);
        }

        let in_addr = in_buf as usize;
        let out_addr = out as usize;
        let disjoint = matches!(
            (in_addr.checked_add(len), out_addr.checked_add(len)),
            (Some(in_end), Some(out_end)) if in_end <= out_addr || out_end <= in_addr
        );

        let blocks = if disjoint {
            // SAFETY: `in_buf` and `out` are non-null, valid for `len` bytes, and their byte ranges are disjoint.
            let (in_slice, out_slice) = unsafe {
                (
                    slice::from_raw_parts(in_buf, len),
                    slice::from_raw_parts_mut(out, len),
                )
            };
            let Ok(inout) = InOutBuf::new(in_slice, out_slice) else {
                return SQLITE_ERROR;
            };
            let (blocks, remainder) = inout.into_chunks::<U16>();
            debug_assert!(remainder.is_empty());
            blocks
        } else {
            if in_buf != out.cast_const() {
                // SAFETY: `in_buf` and `out` are valid for `len` bytes; `ptr::copy` handles overlap.
                unsafe {
                    ptr::copy(in_buf, out, len);
                }
            }
            // SAFETY: `out` is non-null, valid for `len` bytes, and no other Rust references alias it.
            let out_slice = unsafe { slice::from_raw_parts_mut(out, len) };
            let (blocks, remainder) = InOutBuf::from(out_slice).into_chunks::<U16>();
            debug_assert!(remainder.is_empty());
            blocks
        };

        // SAFETY: `ctx` is either null or a live `ProviderContext` pointer allocated by `ctx_init`.
        let provider_ctx = unsafe { ProviderContext::from_raw(ctx) };
        if mode == SQLCIPHER_ENCRYPT {
            let cipher = if let Some(provider_ctx) = provider_ctx {
                let mut cache = provider_ctx.0.lock().unwrap_or_else(|e| e.into_inner());
                if let Some((cached_key, cached_cipher)) = &cache.enc
                    && same_key(cached_key, &key_copy)
                {
                    cached_cipher.clone()
                } else {
                    let cipher = Aes256Enc::new((&*key_copy).into());
                    cache.enc = Some((Zeroizing::new(*key_copy), cipher.clone()));
                    cipher
                }
            } else {
                Aes256Enc::new((&*key_copy).into())
            };
            let mut enc = cbc::Encryptor::<Aes256Enc>::inner_iv_init(cipher, (&*iv_copy).into());
            enc.encrypt_blocks_inout(blocks);
        } else {
            let cipher = if let Some(provider_ctx) = provider_ctx {
                let mut cache = provider_ctx.0.lock().unwrap_or_else(|e| e.into_inner());
                if let Some((cached_key, cached_cipher)) = &cache.dec
                    && same_key(cached_key, &key_copy)
                {
                    cached_cipher.clone()
                } else {
                    let cipher = Aes256Dec::new((&*key_copy).into());
                    cache.dec = Some((Zeroizing::new(*key_copy), cipher.clone()));
                    cipher
                }
            } else {
                Aes256Dec::new((&*key_copy).into())
            };
            let mut dec = cbc::Decryptor::<Aes256Dec>::inner_iv_init(cipher, (&*iv_copy).into());
            dec.decrypt_blocks_inout(blocks);
        }

        SQLITE_OK
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::mem::MaybeUninit;

    fn setup_provider() -> SqlcipherProvider {
        let mut slot = MaybeUninit::<SqlcipherProvider>::uninit();
        // SAFETY: test passes valid provider pointers and buffer sizes.
        let rc = unsafe { footnote_rust_crypto_setup(slot.as_mut_ptr()) };
        assert_eq!(rc, SQLITE_OK);
        // SAFETY: test passes valid provider pointers and buffer sizes.
        unsafe { slot.assume_init() }
    }

    fn hex_decode(hex: &str) -> Vec<u8> {
        let cleaned: String = hex.chars().filter(|c| !c.is_whitespace()).collect();
        assert_eq!(cleaned.len() % 2, 0);
        (0..cleaned.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&cleaned[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn provider_setup_and_metadata_match_sqlcipher_v4_defaults() {
        // SAFETY: test passes valid provider pointers and buffer sizes.
        assert_eq!(
            unsafe { footnote_rust_crypto_setup(ptr::null_mut()) },
            SQLITE_ERROR
        );

        let p = setup_provider();
        assert!(p.init.is_none());
        assert!(p.shutdown.is_none());
        assert!(p.next.is_null());

        let mut ctx: *mut c_void = ptr::null_mut();
        // SAFETY: test passes valid provider pointers and buffer sizes.
        assert_eq!(unsafe { (p.ctx_init.unwrap())(&mut ctx) }, SQLITE_OK);
        assert!(!ctx.is_null());
        // SAFETY: test passes valid provider pointers and buffer sizes.
        assert_eq!(
            unsafe { (p.ctx_init.unwrap())(ptr::null_mut()) },
            SQLITE_ERROR
        );

        // SAFETY: test passes valid provider pointers and buffer sizes.
        let name = unsafe { CStr::from_ptr((p.get_provider_name.unwrap())(ctx)) };
        assert_eq!(name.to_str().unwrap(), "footnote-rust-crypto");

        // SAFETY: test passes valid provider pointers and buffer sizes.
        let version = unsafe { CStr::from_ptr((p.get_provider_version.unwrap())(ctx)) };
        assert_eq!(version.to_str().unwrap(), env!("CARGO_PKG_VERSION"));

        // SAFETY: test passes valid provider pointers and buffer sizes.
        let cipher = unsafe { CStr::from_ptr((p.get_cipher.unwrap())(ctx)) };
        assert_eq!(cipher.to_str().unwrap(), "aes-256-cbc");

        // SAFETY: test passes valid provider pointers and buffer sizes.
        assert_eq!(unsafe { (p.get_key_sz.unwrap())(ctx) }, 32);
        // SAFETY: test passes valid provider pointers and buffer sizes.
        assert_eq!(unsafe { (p.get_iv_sz.unwrap())(ctx) }, 16);
        // SAFETY: test passes valid provider pointers and buffer sizes.
        assert_eq!(unsafe { (p.get_block_sz.unwrap())(ctx) }, 16);
        // SAFETY: test passes valid provider pointers and buffer sizes.
        assert_eq!(
            unsafe { (p.get_hmac_sz.unwrap())(ctx, SQLCIPHER_HMAC_SHA1) },
            20
        );
        // SAFETY: test passes valid provider pointers and buffer sizes.
        assert_eq!(
            unsafe { (p.get_hmac_sz.unwrap())(ctx, SQLCIPHER_HMAC_SHA256) },
            32
        );
        // SAFETY: test passes valid provider pointers and buffer sizes.
        assert_eq!(
            unsafe { (p.get_hmac_sz.unwrap())(ctx, SQLCIPHER_HMAC_SHA512) },
            64
        );
        // SAFETY: test passes valid provider pointers and buffer sizes.
        assert_eq!(unsafe { (p.get_hmac_sz.unwrap())(ctx, 99) }, 0);
        // SAFETY: test passes valid provider pointers and buffer sizes.
        assert_eq!(unsafe { (p.fips_status.unwrap())(ctx) }, 0);

        // SAFETY: test passes valid provider pointers and buffer sizes.
        assert_eq!(unsafe { (p.ctx_free.unwrap())(&mut ctx) }, SQLITE_OK);
        // SAFETY: test passes valid provider pointers and buffer sizes.
        assert_eq!(unsafe { (p.ctx_free.unwrap())(ptr::null_mut()) }, SQLITE_OK);
    }

    #[test]
    fn nist_sp800_38a_aes_256_cbc_kat() {
        // NIST SP 800-38A Appendix F.2.5 (CBC-AES256.Encrypt) and F.2.6 (CBC-AES256.Decrypt).
        let p = setup_provider();
        let cipher_fn = p.cipher.unwrap();

        let key = hex_decode("603deb1015ca71be2b73aef0857d77811f352c073b6108d72d9810a30914dff4");
        let iv = hex_decode("000102030405060708090a0b0c0d0e0f");
        let plaintext = hex_decode(
            "6bc1bee22e409f96e93d7e117393172a\
             ae2d8a571e03ac9c9eb76fac45af8e51\
             30c81c46a35ce411e5fbc1191a0a52ef\
             f69f2445df4f9b17ad2b417be66c3710",
        );
        let expected_ct = hex_decode(
            "f58c4c04d6e5f1ba779eabfb5f7bfbd6\
             9cfc4e967edb808d679f777bc6702c7d\
             39f23369a9d9bacfa530e26304231461\
             b2eb05e2c39be9fcda6c19078c6a9d1b",
        );

        let mut ct = vec![0u8; plaintext.len()];
        // SAFETY: test passes valid provider pointers and buffer sizes.
        let rc = unsafe {
            cipher_fn(
                ptr::null_mut(),
                SQLCIPHER_ENCRYPT,
                key.as_ptr(),
                key.len() as c_int,
                iv.as_ptr(),
                plaintext.as_ptr(),
                plaintext.len() as c_int,
                ct.as_mut_ptr(),
            )
        };
        assert_eq!(rc, SQLITE_OK);
        assert_eq!(ct, expected_ct);

        let mut pt = vec![0u8; ct.len()];
        // SAFETY: test passes valid provider pointers and buffer sizes.
        let rc = unsafe {
            cipher_fn(
                ptr::null_mut(),
                SQLCIPHER_DECRYPT,
                key.as_ptr(),
                key.len() as c_int,
                iv.as_ptr(),
                ct.as_ptr(),
                ct.len() as c_int,
                pt.as_mut_ptr(),
            )
        };
        assert_eq!(rc, SQLITE_OK);
        assert_eq!(pt, plaintext);

        // In-place (in == out) encryption and decryption must produce byte-identical output.
        let mut inplace = plaintext.clone();
        // SAFETY: test passes valid provider pointers and buffer sizes.
        let rc = unsafe {
            cipher_fn(
                ptr::null_mut(),
                SQLCIPHER_ENCRYPT,
                key.as_ptr(),
                key.len() as c_int,
                iv.as_ptr(),
                inplace.as_ptr(),
                inplace.len() as c_int,
                inplace.as_mut_ptr(),
            )
        };
        assert_eq!(rc, SQLITE_OK);
        assert_eq!(inplace, expected_ct);

        // SAFETY: test passes valid provider pointers and buffer sizes.
        let rc = unsafe {
            cipher_fn(
                ptr::null_mut(),
                SQLCIPHER_DECRYPT,
                key.as_ptr(),
                key.len() as c_int,
                iv.as_ptr(),
                inplace.as_ptr(),
                inplace.len() as c_int,
                inplace.as_mut_ptr(),
            )
        };
        assert_eq!(rc, SQLITE_OK);
        assert_eq!(inplace, plaintext);

        // Partially overlapping input/output buffers must also succeed cleanly.
        let mut overlap = vec![0u8; plaintext.len() + 16];
        overlap[..plaintext.len()].copy_from_slice(&plaintext);
        // SAFETY: test passes valid provider pointers and buffer sizes.
        let rc = unsafe {
            cipher_fn(
                ptr::null_mut(),
                SQLCIPHER_ENCRYPT,
                key.as_ptr(),
                key.len() as c_int,
                iv.as_ptr(),
                overlap.as_ptr(),
                plaintext.len() as c_int,
                overlap[16..].as_mut_ptr(),
            )
        };
        assert_eq!(rc, SQLITE_OK);
        assert_eq!(&overlap[16..], expected_ct.as_slice());
    }

    #[test]
    fn rfc_hmac_sha1_sha256_sha512_kats_and_split_input() {
        // RFC 2202 test case 2 (SHA-1) & RFC 4231 test case 2 (SHA-256 / SHA-512).
        let p = setup_provider();
        let hmac_fn = p.hmac.unwrap();
        let key = b"Jefe";
        let data = b"what do ya want for nothing?";

        let cases: &[(c_int, &str)] = &[
            (
                SQLCIPHER_HMAC_SHA1,
                "effcdf6ae5eb2fa2d27416d5f184df9c259a7c79",
            ),
            (
                SQLCIPHER_HMAC_SHA256,
                "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843",
            ),
            (
                SQLCIPHER_HMAC_SHA512,
                "164b7a7bfcf819e2e395fbe73b56e0a387bd64222e831fd610270cd7ea250554\
                 9758bf75c05a994a6d034f65f8f0e6fdcaeab1a34d4a6b4b636e070a38bce737",
            ),
        ];

        for &(alg, expected_hex) in cases {
            let expected = hex_decode(expected_hex);
            let mut out = vec![0u8; expected.len()];
            // SAFETY: test passes valid provider pointers and buffer sizes.
            let rc = unsafe {
                hmac_fn(
                    ptr::null_mut(),
                    alg,
                    key.as_ptr(),
                    key.len() as c_int,
                    data.as_ptr(),
                    data.len() as c_int,
                    ptr::null(),
                    0,
                    out.as_mut_ptr(),
                )
            };
            assert_eq!(rc, SQLITE_OK);
            assert_eq!(out, expected);

            // Split input across `in` + `in2` (mirrors SQLCipher page + 4-byte LE pgno MAC).
            let mut split_out = vec![0u8; expected.len()];
            // SAFETY: test passes valid provider pointers and buffer sizes.
            let rc = unsafe {
                hmac_fn(
                    ptr::null_mut(),
                    alg,
                    key.as_ptr(),
                    key.len() as c_int,
                    data[..11].as_ptr(),
                    11,
                    data[11..].as_ptr(),
                    (data.len() - 11) as c_int,
                    split_out.as_mut_ptr(),
                )
            };
            assert_eq!(rc, SQLITE_OK);
            assert_eq!(split_out, expected);
        }
    }

    #[test]
    fn rfc_pbkdf2_sha1_sha256_sha512_kats() {
        let p = setup_provider();
        let kdf_fn = p.kdf.unwrap();

        // RFC 6070 PBKDF2-HMAC-SHA1 (pass="password", salt="salt", c=2, dkLen=20)
        let mut dk = [0u8; 20];
        // SAFETY: test passes valid provider pointers and buffer sizes.
        assert_eq!(
            unsafe {
                kdf_fn(
                    ptr::null_mut(),
                    SQLCIPHER_PBKDF2_HMAC_SHA1,
                    b"password".as_ptr(),
                    8,
                    b"salt".as_ptr(),
                    4,
                    2,
                    20,
                    dk.as_mut_ptr(),
                )
            },
            SQLITE_OK
        );
        assert_eq!(
            dk.as_slice(),
            hex_decode("ea6c014dc72d6f8ccd1ed92ace1d41f0d8de8957").as_slice()
        );

        // RFC 7914 / standard PBKDF2-HMAC-SHA256 (pass="password", salt="salt", c=2, dkLen=32)
        let mut dk32 = [0u8; 32];
        // SAFETY: test passes valid provider pointers and buffer sizes.
        assert_eq!(
            unsafe {
                kdf_fn(
                    ptr::null_mut(),
                    SQLCIPHER_PBKDF2_HMAC_SHA256,
                    b"password".as_ptr(),
                    8,
                    b"salt".as_ptr(),
                    4,
                    2,
                    32,
                    dk32.as_mut_ptr(),
                )
            },
            SQLITE_OK
        );
        assert_eq!(
            dk32.as_slice(),
            hex_decode("ae4d0c95af6b46d32d0adff928f06dd02a303f8ef3c251dfd6e2d85a95474c43")
                .as_slice()
        );

        // PBKDF2-HMAC-SHA512 (pass="password", salt="salt", c=2, dkLen=64)
        let mut dk64 = [0u8; 64];
        // SAFETY: test passes valid provider pointers and buffer sizes.
        assert_eq!(
            unsafe {
                kdf_fn(
                    ptr::null_mut(),
                    SQLCIPHER_PBKDF2_HMAC_SHA512,
                    b"password".as_ptr(),
                    8,
                    b"salt".as_ptr(),
                    4,
                    2,
                    64,
                    dk64.as_mut_ptr(),
                )
            },
            SQLITE_OK
        );
        assert_eq!(
            dk64.as_slice(),
            hex_decode(
                "e1d9c16aa681708a45f5c7c4e215ceb66e011a2e9f0040713f18aefdb866d53c\
                 f76cab2868a39b9f7840edce4fef5a82be67335c77a6068e04112754f27ccf4e"
            )
            .as_slice()
        );

        // Heap fallback path (> 64 bytes) must also work cleanly.
        let mut dk80 = [0u8; 80];
        // SAFETY: test passes valid provider pointers and buffer sizes.
        assert_eq!(
            unsafe {
                kdf_fn(
                    ptr::null_mut(),
                    SQLCIPHER_PBKDF2_HMAC_SHA512,
                    b"password".as_ptr(),
                    8,
                    b"salt".as_ptr(),
                    4,
                    2,
                    80,
                    dk80.as_mut_ptr(),
                )
            },
            SQLITE_OK
        );
        assert_eq!(&dk80[..64], &dk64);
    }

    #[test]
    fn kdf_rejects_a_derived_key_longer_than_the_cap() {
        let kdf_fn = setup_provider().kdf.unwrap();
        let derive = |out: &mut [u8]| {
            // SAFETY: test passes valid buffers and `out.len()` writable bytes.
            unsafe {
                kdf_fn(
                    ptr::null_mut(),
                    SQLCIPHER_PBKDF2_HMAC_SHA512,
                    b"password".as_ptr(),
                    8,
                    b"salt".as_ptr(),
                    4,
                    1,
                    out.len() as c_int,
                    out.as_mut_ptr(),
                )
            }
        };
        assert_eq!(derive(&mut [0u8; 1024]), SQLITE_OK);
        let mut too_long = [0u8; 1025];
        assert_eq!(derive(&mut too_long), SQLITE_ERROR);
        assert_eq!(too_long, [0u8; 1025], "a rejected request writes nothing");
    }

    #[test]
    fn csprng_and_add_random_behave_safely() {
        let p = setup_provider();
        let rand_fn = p.random.unwrap();
        let add_fn = p.add_random.unwrap();

        let mut a = [0u8; 32];
        let mut b = [0u8; 32];
        // SAFETY: test passes valid provider pointers and buffer sizes.
        assert_eq!(
            unsafe { rand_fn(ptr::null_mut(), a.as_mut_ptr().cast(), 32) },
            SQLITE_OK
        );
        // SAFETY: test passes valid provider pointers and buffer sizes.
        assert_eq!(
            unsafe { rand_fn(ptr::null_mut(), b.as_mut_ptr().cast(), 32) },
            SQLITE_OK
        );
        assert_ne!(a, [0u8; 32]);
        assert_ne!(a, b);
        // SAFETY: test passes valid provider pointers and buffer sizes.
        assert_eq!(
            unsafe { rand_fn(ptr::null_mut(), ptr::null_mut(), 0) },
            SQLITE_OK
        );

        // SAFETY: test passes valid provider pointers and buffer sizes.
        assert_eq!(
            unsafe { add_fn(ptr::null_mut(), a.as_ptr().cast(), 32) },
            SQLITE_OK
        );
        // SAFETY: test passes valid provider pointers and buffer sizes.
        assert_eq!(
            unsafe { add_fn(ptr::null_mut(), ptr::null(), 0) },
            SQLITE_OK
        );
    }

    #[test]
    fn invalid_ffi_arguments_return_sqlite_error_without_panicking() {
        let p = setup_provider();
        let key = [0x11u8; 32];
        let iv = [0x22u8; 16];
        let mut buf = [0u8; 64];

        // SAFETY: test passes valid provider pointers and buffer sizes.
        // random / add_random
        assert_eq!(
            unsafe { (p.random.unwrap())(ptr::null_mut(), ptr::null_mut(), 16) },
            SQLITE_ERROR
        );
        // SAFETY: test passes valid provider pointers and buffer sizes.
        assert_eq!(
            unsafe { (p.random.unwrap())(ptr::null_mut(), buf.as_mut_ptr().cast(), -1) },
            SQLITE_ERROR
        );
        // SAFETY: test passes valid provider pointers and buffer sizes.
        assert_eq!(
            unsafe { (p.add_random.unwrap())(ptr::null_mut(), ptr::null(), 8) },
            SQLITE_ERROR
        );
        // SAFETY: test passes valid provider pointers and buffer sizes.
        assert_eq!(
            unsafe { (p.add_random.unwrap())(ptr::null_mut(), buf.as_ptr().cast(), -1) },
            SQLITE_ERROR
        );

        // SAFETY: test passes valid provider pointers and buffer sizes.
        // hmac
        assert_eq!(
            unsafe {
                (p.hmac.unwrap())(
                    ptr::null_mut(),
                    99,
                    key.as_ptr(),
                    32,
                    buf.as_ptr(),
                    16,
                    ptr::null(),
                    0,
                    buf.as_mut_ptr(),
                )
            },
            SQLITE_ERROR
        );
        // SAFETY: test passes valid provider pointers and buffer sizes.
        assert_eq!(
            unsafe {
                (p.hmac.unwrap())(
                    ptr::null_mut(),
                    SQLCIPHER_HMAC_SHA512,
                    key.as_ptr(),
                    32,
                    ptr::null(),
                    0,
                    ptr::null(),
                    0,
                    buf.as_mut_ptr(),
                )
            },
            SQLITE_ERROR
        );
        // SAFETY: test passes valid provider pointers and buffer sizes.
        assert_eq!(
            unsafe {
                (p.hmac.unwrap())(
                    ptr::null_mut(),
                    SQLCIPHER_HMAC_SHA512,
                    key.as_ptr(),
                    32,
                    buf.as_ptr(),
                    16,
                    ptr::null(),
                    4,
                    buf.as_mut_ptr(),
                )
            },
            SQLITE_ERROR
        );
        // SAFETY: test passes valid provider pointers and buffer sizes.
        assert_eq!(
            unsafe {
                (p.hmac.unwrap())(
                    ptr::null_mut(),
                    SQLCIPHER_HMAC_SHA512,
                    key.as_ptr(),
                    -1,
                    buf.as_ptr(),
                    16,
                    ptr::null(),
                    0,
                    buf.as_mut_ptr(),
                )
            },
            SQLITE_ERROR
        );
        // SAFETY: test passes valid provider pointers and buffer sizes.
        assert_eq!(
            unsafe {
                (p.hmac.unwrap())(
                    ptr::null_mut(),
                    SQLCIPHER_HMAC_SHA512,
                    key.as_ptr(),
                    32,
                    buf.as_ptr(),
                    16,
                    ptr::null(),
                    0,
                    ptr::null_mut(),
                )
            },
            SQLITE_ERROR
        );

        // SAFETY: test passes valid provider pointers and buffer sizes.
        // kdf
        assert_eq!(
            unsafe {
                (p.kdf.unwrap())(
                    ptr::null_mut(),
                    99,
                    key.as_ptr(),
                    32,
                    iv.as_ptr(),
                    16,
                    2,
                    32,
                    buf.as_mut_ptr(),
                )
            },
            SQLITE_ERROR
        );
        // SAFETY: test passes valid provider pointers and buffer sizes.
        assert_eq!(
            unsafe {
                (p.kdf.unwrap())(
                    ptr::null_mut(),
                    SQLCIPHER_PBKDF2_HMAC_SHA512,
                    key.as_ptr(),
                    32,
                    iv.as_ptr(),
                    16,
                    0,
                    32,
                    buf.as_mut_ptr(),
                )
            },
            SQLITE_ERROR
        );
        // SAFETY: test passes valid provider pointers and buffer sizes.
        assert_eq!(
            unsafe {
                (p.kdf.unwrap())(
                    ptr::null_mut(),
                    SQLCIPHER_PBKDF2_HMAC_SHA512,
                    key.as_ptr(),
                    32,
                    iv.as_ptr(),
                    16,
                    -5,
                    32,
                    buf.as_mut_ptr(),
                )
            },
            SQLITE_ERROR
        );
        // SAFETY: test passes valid provider pointers and buffer sizes.
        assert_eq!(
            unsafe {
                (p.kdf.unwrap())(
                    ptr::null_mut(),
                    SQLCIPHER_PBKDF2_HMAC_SHA512,
                    key.as_ptr(),
                    32,
                    iv.as_ptr(),
                    16,
                    2,
                    0,
                    buf.as_mut_ptr(),
                )
            },
            SQLITE_ERROR
        );
        // SAFETY: test passes valid provider pointers and buffer sizes.
        assert_eq!(
            unsafe {
                (p.kdf.unwrap())(
                    ptr::null_mut(),
                    SQLCIPHER_PBKDF2_HMAC_SHA512,
                    key.as_ptr(),
                    32,
                    iv.as_ptr(),
                    16,
                    2,
                    32,
                    ptr::null_mut(),
                )
            },
            SQLITE_ERROR
        );

        // SAFETY: test passes valid provider pointers and buffer sizes.
        // cipher
        assert_eq!(
            unsafe {
                (p.cipher.unwrap())(
                    ptr::null_mut(),
                    2,
                    key.as_ptr(),
                    32,
                    iv.as_ptr(),
                    buf.as_ptr(),
                    16,
                    buf.as_mut_ptr(),
                )
            },
            SQLITE_ERROR
        );
        // SAFETY: test passes valid provider pointers and buffer sizes.
        assert_eq!(
            unsafe {
                (p.cipher.unwrap())(
                    ptr::null_mut(),
                    SQLCIPHER_ENCRYPT,
                    key.as_ptr(),
                    16,
                    iv.as_ptr(),
                    buf.as_ptr(),
                    16,
                    buf.as_mut_ptr(),
                )
            },
            SQLITE_ERROR
        );
        // SAFETY: test passes valid provider pointers and buffer sizes.
        assert_eq!(
            unsafe {
                (p.cipher.unwrap())(
                    ptr::null_mut(),
                    SQLCIPHER_ENCRYPT,
                    key.as_ptr(),
                    32,
                    iv.as_ptr(),
                    buf.as_ptr(),
                    15,
                    buf.as_mut_ptr(),
                )
            },
            SQLITE_ERROR
        );
        // SAFETY: test passes valid provider pointers and buffer sizes.
        assert_eq!(
            unsafe {
                (p.cipher.unwrap())(
                    ptr::null_mut(),
                    SQLCIPHER_ENCRYPT,
                    key.as_ptr(),
                    32,
                    iv.as_ptr(),
                    buf.as_ptr(),
                    -16,
                    buf.as_mut_ptr(),
                )
            },
            SQLITE_ERROR
        );
        // SAFETY: test passes valid provider pointers and buffer sizes.
        assert_eq!(
            unsafe {
                (p.cipher.unwrap())(
                    ptr::null_mut(),
                    SQLCIPHER_ENCRYPT,
                    ptr::null(),
                    32,
                    iv.as_ptr(),
                    buf.as_ptr(),
                    16,
                    buf.as_mut_ptr(),
                )
            },
            SQLITE_ERROR
        );
        // SAFETY: test passes valid provider pointers and buffer sizes.
        assert_eq!(
            unsafe {
                (p.cipher.unwrap())(
                    ptr::null_mut(),
                    SQLCIPHER_ENCRYPT,
                    key.as_ptr(),
                    32,
                    ptr::null(),
                    buf.as_ptr(),
                    16,
                    buf.as_mut_ptr(),
                )
            },
            SQLITE_ERROR
        );
        // SAFETY: test passes valid provider pointers and buffer sizes.
        assert_eq!(
            unsafe {
                (p.cipher.unwrap())(
                    ptr::null_mut(),
                    SQLCIPHER_ENCRYPT,
                    key.as_ptr(),
                    32,
                    iv.as_ptr(),
                    ptr::null(),
                    16,
                    buf.as_mut_ptr(),
                )
            },
            SQLITE_ERROR
        );
        // SAFETY: test passes valid provider pointers and buffer sizes.
        assert_eq!(
            unsafe {
                (p.cipher.unwrap())(
                    ptr::null_mut(),
                    SQLCIPHER_ENCRYPT,
                    key.as_ptr(),
                    32,
                    iv.as_ptr(),
                    buf.as_ptr(),
                    16,
                    ptr::null_mut(),
                )
            },
            SQLITE_ERROR
        );
        // SAFETY: test passes valid provider pointers and buffer sizes.
        // Zero-length cipher call is a valid no-op.
        assert_eq!(
            unsafe {
                (p.cipher.unwrap())(
                    ptr::null_mut(),
                    SQLCIPHER_ENCRYPT,
                    key.as_ptr(),
                    32,
                    iv.as_ptr(),
                    ptr::null(),
                    0,
                    ptr::null_mut(),
                )
            },
            SQLITE_OK
        );
    }

    #[test]
    fn ffi_guard_converts_panics_into_sqlite_error() {
        let rc = ffi_guard(|| panic!("simulated panic inside FFI boundary"));
        assert_eq!(rc, SQLITE_ERROR);
    }

    #[test]
    fn cipher_types_implement_zeroize_on_drop_and_buffers_zeroize() {
        fn assert_zeroize_on_drop<T: zeroize::ZeroizeOnDrop>() {}
        assert_zeroize_on_drop::<aes::Aes256>();
        assert_zeroize_on_drop::<cbc::Encryptor<aes::Aes256>>();
        assert_zeroize_on_drop::<cbc::Decryptor<aes::Aes256>>();

        // Verify explicit buffer zeroization overwrites every byte.
        let mut sensitive = [0xA5u8; 64];
        sensitive.zeroize();
        assert_eq!(sensitive, [0u8; 64]);
    }

    #[test]
    fn cached_ctx_matches_null_ctx_across_modes_and_buffer_layouts() {
        let p = setup_provider();
        let mut ctx: *mut c_void = ptr::null_mut();
        // SAFETY: test passes valid provider pointers and buffer sizes.
        assert_eq!(unsafe { (p.ctx_init.unwrap())(&mut ctx) }, SQLITE_OK);
        assert!(!ctx.is_null());

        let key = [0x11u8; AES256_KEY_SZ];
        let iv = [0x22u8; AES_IV_SZ];
        let hmac_key = [0x33u8; 32];
        let plain: Vec<u8> = (0..128).map(|i| (i * 7 + 3) as u8).collect();

        // Disjoint encrypt/decrypt with cached ctx vs null ctx.
        let mut expected_ct = vec![0u8; plain.len()];
        let mut cached_ct = vec![0u8; plain.len()];
        // SAFETY: test passes valid provider pointers and buffer sizes.
        assert_eq!(
            unsafe {
                (p.cipher.unwrap())(
                    ptr::null_mut(),
                    SQLCIPHER_ENCRYPT,
                    key.as_ptr(),
                    AES256_KEY_SZ as c_int,
                    iv.as_ptr(),
                    plain.as_ptr(),
                    plain.len() as c_int,
                    expected_ct.as_mut_ptr(),
                )
            },
            SQLITE_OK
        );
        // SAFETY: test passes valid provider pointers and buffer sizes.
        assert_eq!(
            unsafe {
                (p.cipher.unwrap())(
                    ctx,
                    SQLCIPHER_ENCRYPT,
                    key.as_ptr(),
                    AES256_KEY_SZ as c_int,
                    iv.as_ptr(),
                    plain.as_ptr(),
                    plain.len() as c_int,
                    cached_ct.as_mut_ptr(),
                )
            },
            SQLITE_OK
        );
        assert_eq!(cached_ct, expected_ct);

        let mut cached_pt = vec![0u8; plain.len()];
        // SAFETY: test passes valid provider pointers and buffer sizes.
        assert_eq!(
            unsafe {
                (p.cipher.unwrap())(
                    ctx,
                    SQLCIPHER_DECRYPT,
                    key.as_ptr(),
                    AES256_KEY_SZ as c_int,
                    iv.as_ptr(),
                    cached_ct.as_ptr(),
                    cached_ct.len() as c_int,
                    cached_pt.as_mut_ptr(),
                )
            },
            SQLITE_OK
        );
        assert_eq!(cached_pt, plain);

        // In-place (in == out).
        let mut inplace = plain.clone();
        // SAFETY: test passes valid provider pointers and buffer sizes.
        assert_eq!(
            unsafe {
                (p.cipher.unwrap())(
                    ctx,
                    SQLCIPHER_ENCRYPT,
                    key.as_ptr(),
                    AES256_KEY_SZ as c_int,
                    iv.as_ptr(),
                    inplace.as_ptr(),
                    inplace.len() as c_int,
                    inplace.as_mut_ptr(),
                )
            },
            SQLITE_OK
        );
        assert_eq!(inplace, expected_ct);

        // Overlapping forward (out > in) and backward (out < in).
        let mut overlap_fwd = vec![0u8; plain.len() + 16];
        overlap_fwd[..plain.len()].copy_from_slice(&plain);
        // SAFETY: test passes valid provider pointers and buffer sizes.
        assert_eq!(
            unsafe {
                (p.cipher.unwrap())(
                    ctx,
                    SQLCIPHER_ENCRYPT,
                    key.as_ptr(),
                    AES256_KEY_SZ as c_int,
                    iv.as_ptr(),
                    overlap_fwd.as_ptr(),
                    plain.len() as c_int,
                    overlap_fwd.as_mut_ptr().add(16),
                )
            },
            SQLITE_OK
        );
        assert_eq!(&overlap_fwd[16..], expected_ct.as_slice());

        let mut overlap_bwd = vec![0u8; plain.len() + 16];
        overlap_bwd[16..].copy_from_slice(&plain);
        // SAFETY: test passes valid provider pointers and buffer sizes.
        assert_eq!(
            unsafe {
                (p.cipher.unwrap())(
                    ctx,
                    SQLCIPHER_ENCRYPT,
                    key.as_ptr(),
                    AES256_KEY_SZ as c_int,
                    iv.as_ptr(),
                    overlap_bwd.as_ptr().add(16),
                    plain.len() as c_int,
                    overlap_bwd.as_mut_ptr(),
                )
            },
            SQLITE_OK
        );
        assert_eq!(&overlap_bwd[..plain.len()], expected_ct.as_slice());

        // HMAC with cached ctx vs null ctx.
        let mut expected_tag = [0u8; 32];
        let mut cached_tag = [0u8; 32];
        // SAFETY: test passes valid provider pointers and buffer sizes.
        assert_eq!(
            unsafe {
                (p.hmac.unwrap())(
                    ptr::null_mut(),
                    SQLCIPHER_HMAC_SHA256,
                    hmac_key.as_ptr(),
                    hmac_key.len() as c_int,
                    plain.as_ptr(),
                    64,
                    plain.as_ptr().add(64),
                    64,
                    expected_tag.as_mut_ptr(),
                )
            },
            SQLITE_OK
        );
        // SAFETY: test passes valid provider pointers and buffer sizes.
        assert_eq!(
            unsafe {
                (p.hmac.unwrap())(
                    ctx,
                    SQLCIPHER_HMAC_SHA256,
                    hmac_key.as_ptr(),
                    hmac_key.len() as c_int,
                    plain.as_ptr(),
                    64,
                    plain.as_ptr().add(64),
                    64,
                    cached_tag.as_mut_ptr(),
                )
            },
            SQLITE_OK
        );
        assert_eq!(cached_tag, expected_tag);

        // SAFETY: test passes valid provider pointers and buffer sizes.
        assert_eq!(unsafe { (p.ctx_free.unwrap())(&mut ctx) }, SQLITE_OK);
        assert!(ctx.is_null());
        // SAFETY: test passes valid provider pointers and buffer sizes.
        assert_eq!(unsafe { (p.ctx_free.unwrap())(&mut ctx) }, SQLITE_OK);
    }

    #[test]
    fn rekey_and_hmac_algorithm_switch_invalidate_cache() {
        let p = setup_provider();
        let mut ctx: *mut c_void = ptr::null_mut();
        // SAFETY: test passes valid provider pointers and buffer sizes.
        assert_eq!(unsafe { (p.ctx_init.unwrap())(&mut ctx) }, SQLITE_OK);

        let key_a = [0xAAu8; AES256_KEY_SZ];
        let key_b = [0xBBu8; AES256_KEY_SZ];
        let iv = [0x01u8; AES_IV_SZ];
        let plain = [0x55u8; 64];

        let mut out_a = [0u8; 64];
        let mut out_b = [0u8; 64];
        let mut expected_b = [0u8; 64];

        // SAFETY: test passes valid provider pointers and buffer sizes.
        assert_eq!(
            unsafe {
                (p.cipher.unwrap())(
                    ctx,
                    SQLCIPHER_ENCRYPT,
                    key_a.as_ptr(),
                    AES256_KEY_SZ as c_int,
                    iv.as_ptr(),
                    plain.as_ptr(),
                    64,
                    out_a.as_mut_ptr(),
                )
            },
            SQLITE_OK
        );
        // SAFETY: test passes valid provider pointers and buffer sizes.
        assert_eq!(
            unsafe {
                (p.cipher.unwrap())(
                    ctx,
                    SQLCIPHER_ENCRYPT,
                    key_b.as_ptr(),
                    AES256_KEY_SZ as c_int,
                    iv.as_ptr(),
                    plain.as_ptr(),
                    64,
                    out_b.as_mut_ptr(),
                )
            },
            SQLITE_OK
        );
        // SAFETY: test passes valid provider pointers and buffer sizes.
        assert_eq!(
            unsafe {
                (p.cipher.unwrap())(
                    ptr::null_mut(),
                    SQLCIPHER_ENCRYPT,
                    key_b.as_ptr(),
                    AES256_KEY_SZ as c_int,
                    iv.as_ptr(),
                    plain.as_ptr(),
                    64,
                    expected_b.as_mut_ptr(),
                )
            },
            SQLITE_OK
        );
        assert_ne!(out_a, out_b);
        assert_eq!(out_b, expected_b);

        // Switch HMAC algorithm from SHA256 to SHA512 on the same key.
        let mut tag256 = [0u8; 32];
        let mut tag512 = [0u8; 64];
        let mut expected512 = [0u8; 64];
        // SAFETY: test passes valid provider pointers and buffer sizes.
        assert_eq!(
            unsafe {
                (p.hmac.unwrap())(
                    ctx,
                    SQLCIPHER_HMAC_SHA256,
                    key_a.as_ptr(),
                    AES256_KEY_SZ as c_int,
                    plain.as_ptr(),
                    64,
                    ptr::null(),
                    0,
                    tag256.as_mut_ptr(),
                )
            },
            SQLITE_OK
        );
        // SAFETY: test passes valid provider pointers and buffer sizes.
        assert_eq!(
            unsafe {
                (p.hmac.unwrap())(
                    ctx,
                    SQLCIPHER_HMAC_SHA512,
                    key_a.as_ptr(),
                    AES256_KEY_SZ as c_int,
                    plain.as_ptr(),
                    64,
                    ptr::null(),
                    0,
                    tag512.as_mut_ptr(),
                )
            },
            SQLITE_OK
        );
        // SAFETY: test passes valid provider pointers and buffer sizes.
        assert_eq!(
            unsafe {
                (p.hmac.unwrap())(
                    ptr::null_mut(),
                    SQLCIPHER_HMAC_SHA512,
                    key_a.as_ptr(),
                    AES256_KEY_SZ as c_int,
                    plain.as_ptr(),
                    64,
                    ptr::null(),
                    0,
                    expected512.as_mut_ptr(),
                )
            },
            SQLITE_OK
        );
        assert_eq!(tag512, expected512);

        // SAFETY: test passes valid provider pointers and buffer sizes.
        assert_eq!(unsafe { (p.ctx_free.unwrap())(&mut ctx) }, SQLITE_OK);
    }

    #[test]
    fn shared_ctx_is_safe_across_concurrent_threads() {
        let p = setup_provider();
        let mut ctx: *mut c_void = ptr::null_mut();
        // SAFETY: test passes valid provider pointers and buffer sizes.
        assert_eq!(unsafe { (p.ctx_init.unwrap())(&mut ctx) }, SQLITE_OK);
        let ctx_addr = ctx as usize;

        let key = [0x42u8; AES256_KEY_SZ];
        let iv = [0x24u8; AES_IV_SZ];
        let plain = [0x7Eu8; 64];

        let mut expected_ct = [0u8; 64];
        // SAFETY: test passes valid provider pointers and buffer sizes.
        assert_eq!(
            unsafe {
                (p.cipher.unwrap())(
                    ptr::null_mut(),
                    SQLCIPHER_ENCRYPT,
                    key.as_ptr(),
                    AES256_KEY_SZ as c_int,
                    iv.as_ptr(),
                    plain.as_ptr(),
                    64,
                    expected_ct.as_mut_ptr(),
                )
            },
            SQLITE_OK
        );

        let handles: Vec<_> = (0..4)
            .map(|_| {
                std::thread::spawn(move || {
                    let p = setup_provider();
                    let ctx = ctx_addr as *mut c_void;
                    for _ in 0..32 {
                        let mut ct = [0u8; 64];
                        // SAFETY: test passes valid provider pointers and buffer sizes.
                        assert_eq!(
                            unsafe {
                                (p.cipher.unwrap())(
                                    ctx,
                                    SQLCIPHER_ENCRYPT,
                                    key.as_ptr(),
                                    AES256_KEY_SZ as c_int,
                                    iv.as_ptr(),
                                    plain.as_ptr(),
                                    64,
                                    ct.as_mut_ptr(),
                                )
                            },
                            SQLITE_OK
                        );
                        assert_eq!(ct, expected_ct);

                        let mut tag = [0u8; 32];
                        // SAFETY: test passes valid provider pointers and buffer sizes.
                        assert_eq!(
                            unsafe {
                                (p.hmac.unwrap())(
                                    ctx,
                                    SQLCIPHER_HMAC_SHA256,
                                    key.as_ptr(),
                                    AES256_KEY_SZ as c_int,
                                    ct.as_ptr(),
                                    64,
                                    ptr::null(),
                                    0,
                                    tag.as_mut_ptr(),
                                )
                            },
                            SQLITE_OK
                        );
                    }
                })
            })
            .collect();

        for h in handles {
            h.join().unwrap();
        }

        // SAFETY: test passes valid provider pointers and buffer sizes.
        assert_eq!(unsafe { (p.ctx_free.unwrap())(&mut ctx) }, SQLITE_OK);
    }

    #[test]
    fn cached_ctx_4k_page_loop_sanity() {
        let p = setup_provider();
        let mut ctx: *mut c_void = ptr::null_mut();
        // SAFETY: test passes valid provider pointers and buffer sizes.
        assert_eq!(unsafe { (p.ctx_init.unwrap())(&mut ctx) }, SQLITE_OK);

        let key = [0x99u8; AES256_KEY_SZ];
        let iv = [0x12u8; AES_IV_SZ];
        let page = vec![0x3Cu8; 4096];
        let mut out = vec![0u8; 4096];
        let mut tag = [0u8; 32];

        for _ in 0..250 {
            // SAFETY: test passes valid provider pointers and buffer sizes.
            assert_eq!(
                unsafe {
                    (p.cipher.unwrap())(
                        ctx,
                        SQLCIPHER_ENCRYPT,
                        key.as_ptr(),
                        AES256_KEY_SZ as c_int,
                        iv.as_ptr(),
                        page.as_ptr(),
                        page.len() as c_int,
                        out.as_mut_ptr(),
                    )
                },
                SQLITE_OK
            );
            // SAFETY: test passes valid provider pointers and buffer sizes.
            assert_eq!(
                unsafe {
                    (p.hmac.unwrap())(
                        ctx,
                        SQLCIPHER_HMAC_SHA256,
                        key.as_ptr(),
                        AES256_KEY_SZ as c_int,
                        out.as_ptr(),
                        out.len() as c_int,
                        iv.as_ptr(),
                        iv.len() as c_int,
                        tag.as_mut_ptr(),
                    )
                },
                SQLITE_OK
            );
        }

        // SAFETY: test passes valid provider pointers and buffer sizes.
        assert_eq!(unsafe { (p.ctx_free.unwrap())(&mut ctx) }, SQLITE_OK);
    }
}
