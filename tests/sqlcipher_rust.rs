#![cfg(feature = "encryption")]

//! End-to-end SQLCipher 4.20 + `crates/sqlcipher-rust` wire-format KAT, cross-interop,
//! tamper-detection, and `#22`/`#23` (`copy_encrypted` + `footnote-recovery-v1`) tests.

use aes::Aes256;
use aes::cipher::{BlockModeDecrypt, BlockModeEncrypt, KeyIvInit, consts::U16, inout::InOutBuf};
use core::num::NonZeroU32;
use footnote_memory::recovery;
use footnote_search::store;
use ring::{hmac, pbkdf2};
use rusqlite::Connection;

const PAGE_SIZE: usize = 4096;
const SALT_SIZE: usize = 16;
const IV_SIZE: usize = 16;
const HMAC_SIZE: usize = 64;
const RESERVE_SIZE: usize = IV_SIZE + HMAC_SIZE; // 80 bytes for SQLCipher v4 default
const HMAC_SALT_MASK: u8 = 0x3a;

fn derive_v4_hmac_key(enc_key: &[u8; 32], salt: &[u8; SALT_SIZE]) -> [u8; 32] {
    let mut hmac_salt = [0u8; SALT_SIZE];
    for (dst, &src) in hmac_salt.iter_mut().zip(salt.iter()) {
        *dst = src ^ HMAC_SALT_MASK;
    }
    let mut hmac_key = [0u8; 32];
    pbkdf2::derive(
        pbkdf2::PBKDF2_HMAC_SHA512,
        NonZeroU32::new(2).unwrap(),
        &hmac_salt,
        enc_key,
        &mut hmac_key,
    );
    hmac_key
}

fn compute_v4_page_hmac(
    hmac_key: &[u8; 32],
    page_data_and_iv: &[u8],
    pgno: u32,
) -> [u8; HMAC_SIZE] {
    let key = hmac::Key::new(hmac::HMAC_SHA512, hmac_key);
    let mut ctx = hmac::Context::with_key(&key);
    ctx.update(page_data_and_iv);
    ctx.update(&pgno.to_le_bytes());
    let tag = ctx.sign();
    let mut out = [0u8; HMAC_SIZE];
    out.copy_from_slice(tag.as_ref());
    out
}

#[test]
fn sqlcipher_uses_pure_rust_provider_with_expected_v4_metadata() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("provider.db");
    let key = [0x33u8; 32];
    let c = store::open_encrypted(&path, true, &key).unwrap();

    let provider: String = c
        .pragma_query_value(None, "cipher_provider", |r| r.get(0))
        .unwrap();
    assert_eq!(provider, "footnote-rust-crypto");

    let version: String = c
        .pragma_query_value(None, "cipher_version", |r| r.get(0))
        .unwrap();
    assert!(
        version.starts_with("4.20."),
        "unexpected SQLCipher version: {version}"
    );

    let cipher: String = c.pragma_query_value(None, "cipher", |r| r.get(0)).unwrap();
    assert_eq!(cipher, "aes-256-cbc");

    let fips: String = c
        .pragma_query_value(None, "cipher_fips_status", |r| r.get(0))
        .unwrap();
    assert_eq!(fips, "0");

    let provider_version: String = c
        .pragma_query_value(None, "cipher_provider_version", |r| r.get(0))
        .unwrap();
    assert!(!provider_version.is_empty());

    let add_rc: String = c
        .query_row(
            "PRAGMA cipher_add_random = \"x'0102030405060708'\"",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(add_rc, "0");
}

#[test]
fn sqlcipher_v4_wire_format_byte_exact_kat_both_directions() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("kat.db");
    let key1 = [0x5au8; 32];
    let sentinel = "sentinel-pure-rust-sqlcipher-v4-kat";

    {
        let c = store::open_encrypted(&path, true, &key1).unwrap();
        c.execute(
            "INSERT INTO sources (root,path,sha256,revision,status,extractor) \
             VALUES ('', ?1, 'deadbeef', 1, 'indexed', 'memory')",
            [sentinel],
        )
        .unwrap();
    }

    let raw = std::fs::read(&path).unwrap();
    assert!(raw.len() >= PAGE_SIZE * 2);
    assert_eq!(raw.len() % PAGE_SIZE, 0);
    assert!(!raw.starts_with(b"SQLite format 3\0"));
    assert!(
        !raw.windows(sentinel.len())
            .any(|w| w == sentinel.as_bytes()),
        "plaintext leaked into encrypted database"
    );

    // Direction 1: Independently verify every page's SQLCipher v4 HMAC-SHA512 and AES-256-CBC decryption.
    let salt1: [u8; SALT_SIZE] = raw[..SALT_SIZE].try_into().unwrap();
    let hmac_key1 = derive_v4_hmac_key(&key1, &salt1);
    let page_count = raw.len() / PAGE_SIZE;

    let mut decrypted_pages = Vec::with_capacity(page_count);
    for idx in 0..page_count {
        let pgno = (idx + 1) as u32;
        let page = &raw[idx * PAGE_SIZE..(idx + 1) * PAGE_SIZE];
        let start = if pgno == 1 { SALT_SIZE } else { 0 };
        let ct_end = PAGE_SIZE - RESERVE_SIZE;
        let iv_end = ct_end + IV_SIZE;

        let expected_mac = compute_v4_page_hmac(&hmac_key1, &page[start..iv_end], pgno);
        assert_eq!(
            &page[iv_end..PAGE_SIZE],
            &expected_mac,
            "SQLCipher v4 HMAC mismatch on page {pgno}"
        );

        let mut pt = page[start..ct_end].to_vec();
        let iv: &[u8; IV_SIZE] = page[ct_end..iv_end].try_into().unwrap();
        let (blocks, rem) = InOutBuf::from(pt.as_mut_slice()).into_chunks::<U16>();
        assert!(rem.is_empty());
        let mut dec = cbc::Decryptor::<Aes256>::new((&key1).into(), iv.into());
        dec.decrypt_blocks_inout(blocks);

        if pgno == 1 {
            // Bytes 16..100 of SQLite header appear at offset 0..84 of decrypted page 1.
            let header_page_sz = u16::from_be_bytes([pt[0], pt[1]]) as usize;
            assert_eq!(header_page_sz, PAGE_SIZE);
            assert_eq!(pt[4] as usize, RESERVE_SIZE);
            let user_version = i32::from_be_bytes([pt[44], pt[45], pt[46], pt[47]]) as i64;
            assert_eq!(user_version, store::SCHEMA);
        }

        decrypted_pages.push(pt);
    }

    // Direction 2: Independently construct a fresh SQLCipher v4 database from those plaintext pages
    // using a different key, fixed salt, and fixed per-page IVs, and verify `crates/sqlcipher-rust` reads it.
    let key2 = [0xa5u8; 32];
    let salt2 = [0xdeu8; SALT_SIZE];
    let hmac_key2 = derive_v4_hmac_key(&key2, &salt2);
    let mut constructed = Vec::with_capacity(raw.len());

    for (idx, pt) in decrypted_pages.iter().enumerate() {
        let pgno = (idx + 1) as u32;
        let mut page = vec![0u8; PAGE_SIZE];
        let start = if pgno == 1 {
            page[..SALT_SIZE].copy_from_slice(&salt2);
            SALT_SIZE
        } else {
            0
        };
        let ct_end = PAGE_SIZE - RESERVE_SIZE;
        let iv_end = ct_end + IV_SIZE;

        let mut iv = [0u8; IV_SIZE];
        iv[..4].copy_from_slice(&pgno.to_be_bytes());
        for (i, byte) in iv[4..].iter_mut().enumerate() {
            *byte = 0x40u8.wrapping_add(i as u8);
        }
        page[ct_end..iv_end].copy_from_slice(&iv);

        let mut ct = pt.clone();
        let (blocks, rem) = InOutBuf::from(ct.as_mut_slice()).into_chunks::<U16>();
        assert!(rem.is_empty());
        let mut enc = cbc::Encryptor::<Aes256>::new((&key2).into(), (&iv).into());
        enc.encrypt_blocks_inout(blocks);
        page[start..ct_end].copy_from_slice(&ct);

        let mac = compute_v4_page_hmac(&hmac_key2, &page[start..iv_end], pgno);
        page[iv_end..PAGE_SIZE].copy_from_slice(&mac);
        constructed.extend_from_slice(&page);
    }

    let constructed_path = dir.path().join("constructed-v4.db");
    std::fs::write(&constructed_path, &constructed).unwrap();

    let c = store::open_encrypted(&constructed_path, false, &key2).unwrap();
    let count: i64 = c
        .query_row(
            "SELECT count(*) FROM sources WHERE path = ?1",
            [sentinel],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(count, 1);
    let integrity: String = c
        .pragma_query_value(None, "integrity_check", |r| r.get(0))
        .unwrap();
    assert_eq!(integrity, "ok");
}

#[test]
fn sqlcipher_v4_tamper_detection_rejects_modified_salt_ciphertext_iv_and_hmac() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("valid.db");
    let key = [0x77u8; 32];
    {
        let c = store::open_encrypted(&path, true, &key).unwrap();
        let pad = "p".repeat(512);
        let tx = c.unchecked_transaction().unwrap();
        for i in 0..64 {
            tx.execute(
                "INSERT INTO sources (root,path,sha256,revision,status,extractor) \
                 VALUES (?1, ?2, 'hash', 1, 'indexed', 'memory')",
                [pad.as_str(), &format!("memory:tamper-{i}")],
            )
            .unwrap();
        }
        tx.commit().unwrap();
        let page_count: i64 = c
            .pragma_query_value(None, "page_count", |r| r.get(0))
            .unwrap();
        let freelist_count: i64 = c
            .pragma_query_value(None, "freelist_count", |r| r.get(0))
            .unwrap();
        assert!(
            page_count >= 3,
            "expected at least 3 pages, got {page_count}"
        );
        assert_eq!(freelist_count, 0, "expected no freelist pages");
    }

    let original = std::fs::read(&path).unwrap();
    assert!(
        original.len() >= PAGE_SIZE * 3 && original.len().is_multiple_of(PAGE_SIZE),
        "unexpected database length: {}",
        original.len()
    );
    let page1_flip_offsets = [
        ("salt", 0usize),
        ("ciphertext", 64usize),
        ("iv", PAGE_SIZE - RESERVE_SIZE + 4),
        ("hmac", PAGE_SIZE - 8),
    ];

    for (label, offset) in page1_flip_offsets {
        let mut tampered = original.clone();
        tampered[offset] ^= 0x01;
        let tampered_path = dir.path().join(format!("tampered-{label}.db"));
        std::fs::write(&tampered_path, &tampered).unwrap();
        assert!(
            store::open_encrypted(&tampered_path, false, &key).is_err(),
            "tampered {label} byte at offset {offset} was not rejected"
        );
    }

    // Verify non-header page tampering (page 2 ciphertext/HMAC) and cross-page swap (page 2 <-> page 3).
    // SQLCipher fails HMAC verification and returns SQLITE_CORRUPT (error 11), which `PRAGMA integrity_check`
    // reports either as an error or as a non-"ok" diagnostic string.
    let open_and_verify = |p: &std::path::Path| -> anyhow::Result<String> {
        let c = store::open_encrypted(p, false, &key)?;
        Ok(c.pragma_query_value(None, "integrity_check", |r| r.get(0))?)
    };
    assert_eq!(open_and_verify(&path).unwrap(), "ok");

    for (label, offset) in [
        ("page2-ciphertext", PAGE_SIZE + 64),
        ("page2-hmac", PAGE_SIZE * 2 - 8),
    ] {
        let mut tampered = original.clone();
        tampered[offset] ^= 0x01;
        let tampered_path = dir.path().join(format!("tampered-{label}.db"));
        std::fs::write(&tampered_path, &tampered).unwrap();
        let res = open_and_verify(&tampered_path);
        assert!(
            !matches!(res.as_deref(), Ok("ok")),
            "tampered {label} byte at offset {offset} was not rejected: {res:?}"
        );
    }

    let mut swapped = original.clone();
    let (p2, p3_and_rest) = swapped[PAGE_SIZE..].split_at_mut(PAGE_SIZE);
    p2.swap_with_slice(&mut p3_and_rest[..PAGE_SIZE]);
    assert_ne!(swapped, original, "page 2 and page 3 must differ");
    let swapped_path = dir.path().join("swapped-page2-page3.db");
    std::fs::write(&swapped_path, &swapped).unwrap();
    let res = open_and_verify(&swapped_path);
    assert!(
        !matches!(res.as_deref(), Ok("ok")),
        "swapped page 2 and page 3 were not rejected: {res:?}"
    );
}

#[test]
fn sqlcipher_passphrase_kdf_algorithms_hmac_modes_and_rekey() {
    let dir = tempfile::tempdir().unwrap();

    // Default v4 passphrase KDF (256,000 iterations of PBKDF2-HMAC-SHA512) + PRAGMA rekey.
    let v4_pass = dir.path().join("v4-passphrase.db");
    {
        let c = Connection::open(&v4_pass).unwrap();
        c.execute_batch(
            "PRAGMA key = 'correct horse battery staple';
             CREATE TABLE kv(k TEXT PRIMARY KEY, v TEXT NOT NULL);
             INSERT INTO kv VALUES ('a', 'one');",
        )
        .unwrap();
    }
    {
        let c = Connection::open(&v4_pass).unwrap();
        c.execute_batch("PRAGMA key = 'wrong passphrase';").unwrap();
        assert!(
            c.query_row("SELECT v FROM kv WHERE k = 'a'", [], |r| r
                .get::<_, String>(0))
                .is_err()
        );
    }
    {
        let c = Connection::open(&v4_pass).unwrap();
        c.execute_batch("PRAGMA key = 'correct horse battery staple';")
            .unwrap();
        let v: String = c
            .query_row("SELECT v FROM kv WHERE k = 'a'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(v, "one");
        c.execute_batch("PRAGMA rekey = 'rotated-passphrase';")
            .unwrap();
    }
    {
        let c = Connection::open(&v4_pass).unwrap();
        c.execute_batch("PRAGMA key = 'correct horse battery staple';")
            .unwrap();
        assert!(
            c.query_row("SELECT v FROM kv WHERE k = 'a'", [], |r| r
                .get::<_, String>(0))
                .is_err()
        );
    }
    {
        let c = Connection::open(&v4_pass).unwrap();
        c.execute_batch("PRAGMA key = 'rotated-passphrase';")
            .unwrap();
        let v: String = c
            .query_row("SELECT v FROM kv WHERE k = 'a'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(v, "one");
    }

    // Exercise SHA-1 and SHA-256 KDF + HMAC provider paths end-to-end.
    for (name, kdf_alg, hmac_alg) in [
        ("sha256", "PBKDF2_HMAC_SHA256", "HMAC_SHA256"),
        ("sha1", "PBKDF2_HMAC_SHA1", "HMAC_SHA1"),
    ] {
        let db = dir.path().join(format!("compat-{name}.db"));
        {
            let c = Connection::open(&db).unwrap();
            c.execute_batch(&format!(
                "PRAGMA key = 'compat-pass';
                 PRAGMA kdf_iter = 1000;
                 PRAGMA cipher_kdf_algorithm = {kdf_alg};
                 PRAGMA cipher_hmac_algorithm = {hmac_alg};
                 CREATE TABLE t(x TEXT);
                 INSERT INTO t VALUES ('{name}');"
            ))
            .unwrap();
        }
        {
            let c = Connection::open(&db).unwrap();
            c.execute_batch(&format!(
                "PRAGMA key = 'compat-pass';
                 PRAGMA kdf_iter = 1000;
                 PRAGMA cipher_kdf_algorithm = {kdf_alg};
                 PRAGMA cipher_hmac_algorithm = {hmac_alg};"
            ))
            .unwrap();
            let got: String = c.query_row("SELECT x FROM t", [], |r| r.get(0)).unwrap();
            assert_eq!(got, name);
        }
    }
}

#[test]
fn sqlcipher_rust_compatible_with_copy_encrypted_and_footnote_recovery_v1() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("personal.db");
    let backup = dir.path().join("personal-backup.db");
    let restored = dir.path().join("personal-restored.db");

    let key = recovery::generate().unwrap();
    let recovery_text = recovery::encode(&key);

    {
        let mut c = store::open_encrypted(&source, true, &key).unwrap();
        let mode: String = c
            .query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode, "wal");
        let item = serde_json::json!([{
            "text": "Pure-Rust SQLCipher preserves WAL copy_encrypted and recovery-v1",
            "kind": "fact",
            "scope": "global",
            "observed_at": "2026-11-25",
            "tags": ["sqlcipher-rust", "recovery"]
        }]);
        footnote_memory::remember(&mut c, &item, &[], "cli").unwrap();
        assert!(!dir.path().join("personal.db.tantivy").exists());
    }

    store::copy_encrypted(&source, &backup, &key).unwrap();
    let decoded_key = recovery::decode(&recovery_text).unwrap();
    assert_eq!(&*decoded_key, &*key);
    store::copy_encrypted(&backup, &restored, &decoded_key).unwrap();

    let c = store::open_encrypted(&restored, false, &decoded_key).unwrap();
    let provider: String = c
        .pragma_query_value(None, "cipher_provider", |r| r.get(0))
        .unwrap();
    assert_eq!(provider, "footnote-rust-crypto");

    let recalled =
        footnote_memory::recall(&c, "copy_encrypted recovery-v1", None, 10, &[], &[]).unwrap();
    let memories = recalled["memories"].as_array().unwrap();
    assert_eq!(memories.len(), 1);
    assert_eq!(
        memories[0]["text"],
        "Pure-Rust SQLCipher preserves WAL copy_encrypted and recovery-v1"
    );
    assert!(!dir.path().join("personal-restored.db.tantivy").exists());
}
