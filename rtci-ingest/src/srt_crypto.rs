//! Pure-Rust SRT encryption primitives (`draft-sharabayko-srt` §6).
//!
//! Implements zero-dependency, `#![forbid(unsafe_code)]`:
//! - **FIPS 197 AES-128 / AES-192 / AES-256** block encryption & decryption
//! - **RFC 3394 AES Key Wrap & Key Unwrap** (`IV = 0xA6A6A6A6A6A6A6A6`)
//! - **FIPS 180-4 SHA-1**, **RFC 2104 HMAC-SHA1**, and **RFC 2898 PBKDF2-HMAC-SHA1** (2048
//!   iterations using the last 8 bytes of the 16-byte KM salt per SRT §6.1.3)
//! - **SRT AES-CTR** payload encryption/decryption (`CTR = salt[0..14] ^ (0x0000 || seq_be32)`
//!   with 16-bit big-endian block counter)
//! - **SRT `KMREQ` / `KMRSP`** key-material handshake extension wire serialization & parsing.

use bytes::{BufMut, Bytes, BytesMut};

use crate::error::{IngestError, Result};

/// SRT PBKDF2 iteration count (`draft-sharabayko-srt` §6.1.3).
pub const SRT_PBKDF2_ITERATIONS: u32 = 2048;

/// SRT KM salt length in bytes (128 bits).
pub const SRT_KM_SALT_LEN: usize = 16;

/// SRT KM message signature (`0x2029`).
const SRT_KM_SIGNATURE: u16 = 0x2029;

/// SRT KM header fixed length in bytes before salt and wrapped SEK.
const SRT_KM_HEADER_LEN: usize = 16;

/// SRT KM cipher code for AES-CTR (`2`).
const SRT_KM_CIPHER_AES_CTR: u8 = 2;

/// SRT KM stream encapsulation for live streaming (`2`).
const SRT_KM_SE_LIVE: u8 = 2;

/// RFC 3394 default initial value (`0xA6A6A6A6A6A6A6A6`).
const AES_KW_DEFAULT_IV: u64 = 0xA6A6_A6A6_A6A6_A6A6;

/// AES key length supported by SRT encryption (`encryption_field` in SRT handshake).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SrtKeyLength {
    /// AES-128-CTR (16-byte key, handshake `encryption_field = 2`).
    Aes128 = 16,
    /// AES-192-CTR (24-byte key, handshake `encryption_field = 3`).
    Aes192 = 24,
    /// AES-256-CTR (32-byte key, handshake `encryption_field = 4`).
    Aes256 = 32,
}

impl SrtKeyLength {
    /// Returns the key length in bytes (`16`, `24`, or `32`).
    #[must_use]
    pub const fn byte_len(self) -> usize {
        self as usize
    }

    /// Returns the SRT handshake `encryption_field` value (`2`, `3`, or `4`).
    #[must_use]
    pub const fn handshake_field(self) -> u16 {
        match self {
            Self::Aes128 => 2,
            Self::Aes192 => 3,
            Self::Aes256 => 4,
        }
    }

    /// Converts an SRT handshake `encryption_field` value into [`SrtKeyLength`].
    pub const fn from_handshake_field(val: u16) -> Option<Self> {
        match val {
            2 => Some(Self::Aes128),
            3 => Some(Self::Aes192),
            4 => Some(Self::Aes256),
            _ => None,
        }
    }

    /// Converts a key byte length (`16`, `24`, `32`) into [`SrtKeyLength`].
    pub const fn from_byte_len(len: usize) -> Option<Self> {
        match len {
            16 => Some(Self::Aes128),
            24 => Some(Self::Aes192),
            32 => Some(Self::Aes256),
            _ => None,
        }
    }
}

/// Active SRT Stream Encryption Key (SEK) and 16-byte salt context for AES-128/192/256-CTR.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SrtCipherContext {
    key_len: SrtKeyLength,
    /// 2-bit key flag (`1` = even key, `2` = odd key).
    key_flag: u8,
    salt: [u8; SRT_KM_SALT_LEN],
    sek: Vec<u8>,
    aes: AesKey,
}

impl SrtCipherContext {
    /// Creates an [`SrtCipherContext`] from a raw Stream Encryption Key (`sek`) and 16-byte `salt`.
    ///
    /// `key_flag` must be `1` (even) or `2` (odd).
    pub fn new(key_flag: u8, salt: [u8; SRT_KM_SALT_LEN], sek: &[u8]) -> Result<Self> {
        let key_len = SrtKeyLength::from_byte_len(sek.len()).ok_or(IngestError::SrtCrypto {
            reason: "SRT SEK length must be 16, 24, or 32 bytes",
        })?;
        if key_flag != 1 && key_flag != 2 {
            return Err(IngestError::SrtCrypto {
                reason: "SRT key flag must be 1 (even) or 2 (odd)",
            });
        }
        let aes = AesKey::new(sek)?;
        Ok(Self {
            key_len,
            key_flag,
            salt,
            sek: sek.to_vec(),
            aes,
        })
    }

    /// Returns the cipher key length.
    #[must_use]
    pub const fn key_length(&self) -> SrtKeyLength {
        self.key_len
    }

    /// Returns the 2-bit SRT `KK` key flag (`1` = even, `2` = odd).
    #[must_use]
    pub const fn key_flag(&self) -> u8 {
        self.key_flag
    }

    /// Returns the 16-byte KM salt.
    #[must_use]
    pub const fn salt(&self) -> &[u8; SRT_KM_SALT_LEN] {
        &self.salt
    }

    /// Encrypts or decrypts an SRT data packet payload in place using AES-CTR (`draft-sharabayko-srt` §6.2).
    pub fn apply_ctr(&self, sequence_number: u32, data: &mut [u8]) {
        let mut ctr = [0u8; 16];
        // CTR[0..14] = salt[0..14]; CTR[10..14] ^= (seq & 0x7FFF_FFFF).to_be_bytes()
        ctr[..14].copy_from_slice(&self.salt[..14]);
        let seq_be = (sequence_number & 0x7FFF_FFFF).to_be_bytes();
        for i in 0..4 {
            ctr[10 + i] ^= seq_be[i];
        }

        let mut block_counter: u16 = 0;
        for chunk in data.chunks_mut(16) {
            let bc = block_counter.to_be_bytes();
            ctr[14] = bc[0];
            ctr[15] = bc[1];
            let keystream = self.aes.encrypt_block(&ctr);
            for (b, ks) in chunk.iter_mut().zip(keystream.iter()) {
                *b ^= *ks;
            }
            block_counter = block_counter.wrapping_add(1);
        }
    }

    /// Serializes an SRT `KMREQ` (or `KMRSP`) handshake extension payload carrying this context's
    /// salt and RFC 3394 wrapped SEK derived from `passphrase`.
    pub fn build_km_message(&self, passphrase: &str) -> Result<Bytes> {
        let kek = derive_srt_kek(passphrase, &self.salt, self.key_len)?;
        let wrapped = aes_key_wrap(&kek, &self.sek)?;

        let mut out = BytesMut::with_capacity(SRT_KM_HEADER_LEN + SRT_KM_SALT_LEN + wrapped.len());
        // Byte 0: S=0 | V=1 (001) | PT=2 (0010) => 0x12
        out.put_u8(0x12);
        out.put_u16(SRT_KM_SIGNATURE);
        out.put_u8(self.key_flag & 0x03);
        out.put_u32(0); // KEKI = 0 (default passphrase)
        out.put_u8(SRT_KM_CIPHER_AES_CTR);
        out.put_u8(0); // Auth = none
        out.put_u8(SRT_KM_SE_LIVE);
        out.put_u8(0); // Resv2
        out.put_u16(0); // Resv3
        out.put_u8((SRT_KM_SALT_LEN / 4) as u8);
        out.put_u8((self.key_len.byte_len() / 4) as u8);
        out.extend_from_slice(&self.salt);
        out.extend_from_slice(&wrapped);
        Ok(out.freeze())
    }

    /// Parses an SRT `KMREQ` / `KMRSP` extension payload and unwraps the SEK using `passphrase`.
    ///
    /// Fails with [`IngestError::SrtCrypto`] if the message is malformed or the passphrase does
    /// not match (RFC 3394 integrity check failure).
    pub fn from_km_message(km_bytes: &[u8], passphrase: &str) -> Result<Self> {
        if km_bytes.len() < SRT_KM_HEADER_LEN {
            return Err(IngestError::SrtCrypto {
                reason: "SRT KM message shorter than 16-byte header",
            });
        }
        let ver_pt = km_bytes[0];
        if (ver_pt & 0x7F) != 0x12 {
            return Err(IngestError::SrtCrypto {
                reason: "unsupported SRT KM version or packet type",
            });
        }
        let sig = u16::from_be_bytes([km_bytes[1], km_bytes[2]]);
        if sig != SRT_KM_SIGNATURE {
            return Err(IngestError::SrtCrypto {
                reason: "invalid SRT KM signature (expected 0x2029)",
            });
        }
        let kk = km_bytes[3] & 0x03;
        if kk == 0 {
            return Err(IngestError::SrtCrypto {
                reason: "SRT KM message specifies no encryption keys",
            });
        }
        let cipher = km_bytes[8];
        if cipher != SRT_KM_CIPHER_AES_CTR {
            return Err(IngestError::SrtCrypto {
                reason: "unsupported SRT KM cipher (expected AES-CTR = 2)",
            });
        }
        let salt_len = usize::from(km_bytes[14]) * 4;
        let key_len_bytes = usize::from(km_bytes[15]) * 4;
        if salt_len != SRT_KM_SALT_LEN {
            return Err(IngestError::SrtCrypto {
                reason: "unsupported SRT KM salt length (expected 16 bytes)",
            });
        }
        let key_len = SrtKeyLength::from_byte_len(key_len_bytes).ok_or(IngestError::SrtCrypto {
            reason: "unsupported SRT KM key length (expected 16, 24, or 32 bytes)",
        })?;
        let num_keys = if kk == 0x03 { 2 } else { 1 };
        let wrapped_len = 8 + num_keys * key_len_bytes;
        let expected_len = SRT_KM_HEADER_LEN + salt_len + wrapped_len;
        if km_bytes.len() < expected_len {
            return Err(IngestError::SrtCrypto {
                reason: "truncated SRT KM salt or wrapped key material",
            });
        }

        let mut salt = [0u8; SRT_KM_SALT_LEN];
        salt.copy_from_slice(&km_bytes[SRT_KM_HEADER_LEN..SRT_KM_HEADER_LEN + salt_len]);
        let wrapped = &km_bytes[SRT_KM_HEADER_LEN + salt_len..expected_len];

        let kek = derive_srt_kek(passphrase, &salt, key_len)?;
        let unwrapped = aes_key_unwrap(&kek, wrapped)?;
        if unwrapped.len() != num_keys * key_len_bytes {
            return Err(IngestError::SrtCrypto {
                reason: "unwrapped SRT SEK length mismatch",
            });
        }

        // If both even and odd keys were provided, use even key (flag 1) as primary.
        let key_flag = if kk == 0x02 { 2 } else { 1 };
        Self::new(key_flag, salt, &unwrapped[..key_len_bytes])
    }
}

/// Derives an SRT Key Encrypting Key (KEK) via `PBKDF2-HMAC-SHA1(passphrase, salt[8..16], 2048, key_len)`.
pub fn derive_srt_kek(
    passphrase: &str,
    salt: &[u8; SRT_KM_SALT_LEN],
    key_len: SrtKeyLength,
) -> Result<Vec<u8>> {
    if passphrase.len() < 10 || passphrase.len() > 79 {
        return Err(IngestError::SrtCrypto {
            reason: "SRT passphrase length must be between 10 and 79 bytes",
        });
    }
    Ok(pbkdf2_hmac_sha1(
        passphrase.as_bytes(),
        &salt[8..16],
        SRT_PBKDF2_ITERATIONS,
        key_len.byte_len(),
    ))
}

// ============================================================================
// RFC 3394 AES Key Wrap / Unwrap
// ============================================================================

/// Wraps `plaintext` (a multiple of 8 bytes, >= 16 bytes) using RFC 3394 AES Key Wrap.
pub fn aes_key_wrap(kek: &[u8], plaintext: &[u8]) -> Result<Vec<u8>> {
    if plaintext.len() < 16 || !plaintext.len().is_multiple_of(8) {
        return Err(IngestError::SrtCrypto {
            reason: "AES Key Wrap plaintext must be a multiple of 8 bytes and >= 16 bytes",
        });
    }
    let aes = AesKey::new(kek)?;
    let n = plaintext.len() / 8;
    let mut a = AES_KW_DEFAULT_IV;
    let mut r: Vec<[u8; 8]> = plaintext.as_chunks::<8>().0.to_vec();

    for j in 0u64..6 {
        for (i, ri) in r.iter_mut().enumerate() {
            let mut block = [0u8; 16];
            block[..8].copy_from_slice(&a.to_be_bytes());
            block[8..].copy_from_slice(ri);
            let b = aes.encrypt_block(&block);
            let t = (n as u64) * j + (i as u64) + 1;
            a = u64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]) ^ t;
            ri.copy_from_slice(&b[8..16]);
        }
    }

    let mut out = Vec::with_capacity(8 + plaintext.len());
    out.extend_from_slice(&a.to_be_bytes());
    for ri in &r {
        out.extend_from_slice(ri);
    }
    Ok(out)
}

/// Unwraps `ciphertext` using RFC 3394 AES Key Unwrap, verifying the `0xA6A6A6A6A6A6A6A6` IV.
pub fn aes_key_unwrap(kek: &[u8], ciphertext: &[u8]) -> Result<Vec<u8>> {
    if ciphertext.len() < 24 || !ciphertext.len().is_multiple_of(8) {
        return Err(IngestError::SrtCrypto {
            reason: "AES Key Unwrap ciphertext must be a multiple of 8 bytes and >= 24 bytes",
        });
    }
    let aes = AesKey::new(kek)?;
    let n = (ciphertext.len() / 8) - 1;
    let mut a = u64::from_be_bytes([
        ciphertext[0],
        ciphertext[1],
        ciphertext[2],
        ciphertext[3],
        ciphertext[4],
        ciphertext[5],
        ciphertext[6],
        ciphertext[7],
    ]);
    let mut r: Vec<[u8; 8]> = ciphertext[8..].as_chunks::<8>().0.to_vec();

    for j in (0u64..6).rev() {
        for i in (0..n).rev() {
            let t = (n as u64) * j + (i as u64) + 1;
            let mut block = [0u8; 16];
            block[..8].copy_from_slice(&(a ^ t).to_be_bytes());
            block[8..].copy_from_slice(&r[i]);
            let b = aes.decrypt_block(&block);
            a = u64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]);
            r[i].copy_from_slice(&b[8..16]);
        }
    }

    if a != AES_KW_DEFAULT_IV {
        return Err(IngestError::SrtCrypto {
            reason: "RFC 3394 AES Key Unwrap integrity check failed (wrong passphrase)",
        });
    }

    let mut out = Vec::with_capacity(n * 8);
    for ri in &r {
        out.extend_from_slice(ri);
    }
    Ok(out)
}

// ============================================================================
// Pure-Rust FIPS 197 AES-128 / AES-192 / AES-256
// ============================================================================

const SBOX: [u8; 256] = [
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

const INV_SBOX: [u8; 256] = [
    0x52, 0x09, 0x6a, 0xd5, 0x30, 0x36, 0xa5, 0x38, 0xbf, 0x40, 0xa3, 0x9e, 0x81, 0xf3, 0xd7, 0xfb,
    0x7c, 0xe3, 0x39, 0x82, 0x9b, 0x2f, 0xff, 0x87, 0x34, 0x8e, 0x43, 0x44, 0xc4, 0xde, 0xe9, 0xcb,
    0x54, 0x7b, 0x94, 0x32, 0xa6, 0xc2, 0x23, 0x3d, 0xee, 0x4c, 0x95, 0x0b, 0x42, 0xfa, 0xc3, 0x4e,
    0x08, 0x2e, 0xa1, 0x66, 0x28, 0xd9, 0x24, 0xb2, 0x76, 0x5b, 0xa2, 0x49, 0x6d, 0x8b, 0xd1, 0x25,
    0x72, 0xf8, 0xf6, 0x64, 0x86, 0x68, 0x98, 0x16, 0xd4, 0xa4, 0x5c, 0xcc, 0x5d, 0x65, 0xb6, 0x92,
    0x6c, 0x70, 0x48, 0x50, 0xfd, 0xed, 0xb9, 0xda, 0x5e, 0x15, 0x46, 0x57, 0xa7, 0x8d, 0x9d, 0x84,
    0x90, 0xd8, 0xab, 0x00, 0x8c, 0xbc, 0xd3, 0x0a, 0xf7, 0xe4, 0x58, 0x05, 0xb8, 0xb3, 0x45, 0x06,
    0xd0, 0x2c, 0x1e, 0x8f, 0xca, 0x3f, 0x0f, 0x02, 0xc1, 0xaf, 0xbd, 0x03, 0x01, 0x13, 0x8a, 0x6b,
    0x3a, 0x91, 0x11, 0x41, 0x4f, 0x67, 0xdc, 0xea, 0x97, 0xf2, 0xcf, 0xce, 0xf0, 0xb4, 0xe6, 0x73,
    0x96, 0xac, 0x74, 0x22, 0xe7, 0xad, 0x35, 0x85, 0xe2, 0xf9, 0x37, 0xe8, 0x1c, 0x75, 0xdf, 0x6e,
    0x47, 0xf1, 0x1a, 0x71, 0x1d, 0x29, 0xc5, 0x89, 0x6f, 0xb7, 0x62, 0x0e, 0xaa, 0x18, 0xbe, 0x1b,
    0xfc, 0x56, 0x3e, 0x4b, 0xc6, 0xd2, 0x79, 0x20, 0x9a, 0xdb, 0xc0, 0xfe, 0x78, 0xcd, 0x5a, 0xf4,
    0x1f, 0xdd, 0xa8, 0x33, 0x88, 0x07, 0xc7, 0x31, 0xb1, 0x12, 0x10, 0x59, 0x27, 0x80, 0xec, 0x5f,
    0x60, 0x51, 0x7f, 0xa9, 0x19, 0xb5, 0x4a, 0x0d, 0x2d, 0xe5, 0x7a, 0x9f, 0x93, 0xc9, 0x9c, 0xef,
    0xa0, 0xe0, 0x3b, 0x4d, 0xae, 0x2a, 0xf5, 0xb0, 0xc8, 0xeb, 0xbb, 0x3c, 0x83, 0x53, 0x99, 0x61,
    0x17, 0x2b, 0x04, 0x7e, 0xba, 0x77, 0xd6, 0x26, 0xe1, 0x69, 0x14, 0x63, 0x55, 0x21, 0x0c, 0x7d,
];

const RCON: [u8; 10] = [0x01, 0x02, 0x04, 0x08, 0x10, 0x20, 0x40, 0x80, 0x1B, 0x36];

#[derive(Debug, Clone, PartialEq, Eq)]
struct AesKey {
    rounds: usize,
    round_keys: [[u8; 16]; 15],
}

impl AesKey {
    fn new(key: &[u8]) -> Result<Self> {
        let (nk, nr) = match key.len() {
            16 => (4usize, 10usize),
            24 => (6usize, 12usize),
            32 => (8usize, 14usize),
            _ => {
                return Err(IngestError::SrtCrypto {
                    reason: "AES key must be 16, 24, or 32 bytes",
                });
            }
        };

        let total_words = 4 * (nr + 1);
        let mut w = [[0u8; 4]; 60];
        for i in 0..nk {
            w[i] = [key[4 * i], key[4 * i + 1], key[4 * i + 2], key[4 * i + 3]];
        }
        for i in nk..total_words {
            let mut temp = w[i - 1];
            if i % nk == 0 {
                temp = [
                    SBOX[usize::from(temp[1])] ^ RCON[(i / nk) - 1],
                    SBOX[usize::from(temp[2])],
                    SBOX[usize::from(temp[3])],
                    SBOX[usize::from(temp[0])],
                ];
            } else if nk > 6 && i % nk == 4 {
                temp = [
                    SBOX[usize::from(temp[0])],
                    SBOX[usize::from(temp[1])],
                    SBOX[usize::from(temp[2])],
                    SBOX[usize::from(temp[3])],
                ];
            }
            for b in 0..4 {
                w[i][b] = w[i - nk][b] ^ temp[b];
            }
        }

        let mut round_keys = [[0u8; 16]; 15];
        for r in 0..=nr {
            for c in 0..4 {
                round_keys[r][4 * c..4 * c + 4].copy_from_slice(&w[4 * r + c]);
            }
        }
        Ok(Self {
            rounds: nr,
            round_keys,
        })
    }

    fn encrypt_block(&self, input: &[u8; 16]) -> [u8; 16] {
        let mut state = *input;
        add_round_key(&mut state, &self.round_keys[0]);

        for rk in &self.round_keys[1..self.rounds] {
            for b in &mut state {
                *b = SBOX[usize::from(*b)];
            }
            shift_rows(&mut state);
            mix_columns(&mut state);
            add_round_key(&mut state, rk);
        }

        for b in &mut state {
            *b = SBOX[usize::from(*b)];
        }
        shift_rows(&mut state);
        add_round_key(&mut state, &self.round_keys[self.rounds]);
        state
    }

    fn decrypt_block(&self, input: &[u8; 16]) -> [u8; 16] {
        let mut state = *input;
        add_round_key(&mut state, &self.round_keys[self.rounds]);

        for r in (1..self.rounds).rev() {
            inv_shift_rows(&mut state);
            for b in &mut state {
                *b = INV_SBOX[usize::from(*b)];
            }
            add_round_key(&mut state, &self.round_keys[r]);
            inv_mix_columns(&mut state);
        }

        inv_shift_rows(&mut state);
        for b in &mut state {
            *b = INV_SBOX[usize::from(*b)];
        }
        add_round_key(&mut state, &self.round_keys[0]);
        state
    }
}

fn add_round_key(state: &mut [u8; 16], rk: &[u8; 16]) {
    for (s, k) in state.iter_mut().zip(rk.iter()) {
        *s ^= *k;
    }
}

fn shift_rows(s: &mut [u8; 16]) {
    // Row 1: shift left 1
    let t = s[1];
    s[1] = s[5];
    s[5] = s[9];
    s[9] = s[13];
    s[13] = t;
    // Row 2: shift left 2
    s.swap(2, 10);
    s.swap(6, 14);
    // Row 3: shift left 3 (right 1)
    let t = s[15];
    s[15] = s[11];
    s[11] = s[7];
    s[7] = s[3];
    s[3] = t;
}

fn inv_shift_rows(s: &mut [u8; 16]) {
    // Row 1: shift right 1
    let t = s[13];
    s[13] = s[9];
    s[9] = s[5];
    s[5] = s[1];
    s[1] = t;
    // Row 2: shift right 2
    s.swap(2, 10);
    s.swap(6, 14);
    // Row 3: shift right 3 (left 1)
    let t = s[3];
    s[3] = s[7];
    s[7] = s[11];
    s[11] = s[15];
    s[15] = t;
}

const fn xtime(x: u8) -> u8 {
    (x << 1) ^ (if (x & 0x80) != 0 { 0x1B } else { 0 })
}

const fn gmul(mut a: u8, mut b: u8) -> u8 {
    let mut p = 0u8;
    let mut i = 0;
    while i < 8 {
        if (b & 1) != 0 {
            p ^= a;
        }
        a = xtime(a);
        b >>= 1;
        i += 1;
    }
    p
}

fn mix_columns(s: &mut [u8; 16]) {
    for c in 0..4 {
        let i = c * 4;
        let (a0, a1, a2, a3) = (s[i], s[i + 1], s[i + 2], s[i + 3]);
        let t = a0 ^ a1 ^ a2 ^ a3;
        s[i] ^= t ^ xtime(a0 ^ a1);
        s[i + 1] ^= t ^ xtime(a1 ^ a2);
        s[i + 2] ^= t ^ xtime(a2 ^ a3);
        s[i + 3] ^= t ^ xtime(a3 ^ a0);
    }
}

fn inv_mix_columns(s: &mut [u8; 16]) {
    for c in 0..4 {
        let i = c * 4;
        let (a0, a1, a2, a3) = (s[i], s[i + 1], s[i + 2], s[i + 3]);
        s[i] = gmul(a0, 0x0E) ^ gmul(a1, 0x0B) ^ gmul(a2, 0x0D) ^ gmul(a3, 0x09);
        s[i + 1] = gmul(a0, 0x09) ^ gmul(a1, 0x0E) ^ gmul(a2, 0x0B) ^ gmul(a3, 0x0D);
        s[i + 2] = gmul(a0, 0x0D) ^ gmul(a1, 0x09) ^ gmul(a2, 0x0E) ^ gmul(a3, 0x0B);
        s[i + 3] = gmul(a0, 0x0B) ^ gmul(a1, 0x0D) ^ gmul(a2, 0x09) ^ gmul(a3, 0x0E);
    }
}

// ============================================================================
// Pure-Rust FIPS 180-4 SHA-1, RFC 2104 HMAC-SHA1, and RFC 2898 PBKDF2-HMAC-SHA1
// ============================================================================

fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [
        0x6745_2301,
        0xEFCD_AB89,
        0x98BA_DCFE,
        0x1032_5476,
        0xC3D2_E1F0,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity(data.len() + 72);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    let mut w = [0u32; 80];
    for chunk in padded.as_chunks::<64>().0 {
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[4 * i],
                chunk[4 * i + 1],
                chunk[4 * i + 2],
                chunk[4 * i + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }

        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }

    let mut out = [0u8; 20];
    for (i, &word) in h.iter().enumerate() {
        out[4 * i..4 * i + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

fn hmac_sha1(key: &[u8], data: &[u8]) -> [u8; 20] {
    let mut key_block = [0u8; 64];
    if key.len() > 64 {
        let digest = sha1(key);
        key_block[..20].copy_from_slice(&digest);
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }

    let mut inner = Vec::with_capacity(64 + data.len());
    for b in key_block {
        inner.push(b ^ 0x36);
    }
    inner.extend_from_slice(data);
    let inner_hash = sha1(&inner);

    let mut outer = [0u8; 64 + 20];
    for (i, b) in key_block.iter().enumerate() {
        outer[i] = b ^ 0x5C;
    }
    outer[64..].copy_from_slice(&inner_hash);
    sha1(&outer)
}

/// Computes RFC 2898 `PBKDF2-HMAC-SHA1`.
#[must_use]
pub fn pbkdf2_hmac_sha1(password: &[u8], salt: &[u8], iterations: u32, dk_len: usize) -> Vec<u8> {
    let blocks = dk_len.div_ceil(20);
    let mut out = Vec::with_capacity(blocks * 20);
    let mut salt_block = Vec::with_capacity(salt.len() + 4);
    salt_block.extend_from_slice(salt);
    salt_block.extend_from_slice(&[0u8; 4]);

    for block_idx in 1..=(blocks as u32) {
        let off = salt.len();
        salt_block[off..off + 4].copy_from_slice(&block_idx.to_be_bytes());
        let mut u = hmac_sha1(password, &salt_block);
        let mut t = u;
        for _ in 1..iterations {
            u = hmac_sha1(password, &u);
            for (tb, ub) in t.iter_mut().zip(u.iter()) {
                *tb ^= *ub;
            }
        }
        out.extend_from_slice(&t);
    }
    out.truncate(dk_len);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fips197_aes128_and_aes256_test_vectors() {
        // FIPS 197 Appendix C.1 (AES-128)
        let key128 = [
            0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d,
            0x0e, 0x0f,
        ];
        let pt = [
            0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd,
            0xee, 0xff,
        ];
        let expected128 = [
            0x69, 0xc4, 0xe0, 0xd8, 0x6a, 0x7b, 0x04, 0x30, 0xd8, 0xcd, 0xb7, 0x80, 0x70, 0xb4,
            0xc5, 0x5a,
        ];
        let aes128 = AesKey::new(&key128).unwrap();
        let ct128 = aes128.encrypt_block(&pt);
        assert_eq!(ct128, expected128);
        assert_eq!(aes128.decrypt_block(&ct128), pt);

        // FIPS 197 Appendix C.3 (AES-256)
        let key256 = [
            0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d,
            0x0e, 0x0f, 0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x1b,
            0x1c, 0x1d, 0x1e, 0x1f,
        ];
        let expected256 = [
            0x8e, 0xa2, 0xb7, 0xca, 0x51, 0x67, 0x45, 0xbf, 0xea, 0xfc, 0x49, 0x90, 0x4b, 0x49,
            0x60, 0x89,
        ];
        let aes256 = AesKey::new(&key256).unwrap();
        let ct256 = aes256.encrypt_block(&pt);
        assert_eq!(ct256, expected256);
        assert_eq!(aes256.decrypt_block(&ct256), pt);
    }

    #[test]
    fn rfc3394_aes_key_wrap_vectors() {
        // RFC 3394 §4.1: Wrap 128 bits of Key Data with a 128-bit KEK.
        let kek = [
            0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0A, 0x0B, 0x0C, 0x0D,
            0x0E, 0x0F,
        ];
        let key_data = [
            0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xAA, 0xBB, 0xCC, 0xDD,
            0xEE, 0xFF,
        ];
        let expected = [
            0x1F, 0xA6, 0x8B, 0x0A, 0x81, 0x12, 0xB4, 0x47, 0xAE, 0xF3, 0x4B, 0xD8, 0xFB, 0x5A,
            0x7B, 0x82, 0x9D, 0x3E, 0x86, 0x23, 0x71, 0xD2, 0xCF, 0xE5,
        ];
        let wrapped = aes_key_wrap(&kek, &key_data).unwrap();
        assert_eq!(wrapped.as_slice(), &expected);
        assert_eq!(
            aes_key_unwrap(&kek, &wrapped).unwrap().as_slice(),
            &key_data
        );

        // RFC 3394 §4.6: Wrap 256 bits of Key Data with a 256-bit KEK.
        let kek256 = [
            0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0A, 0x0B, 0x0C, 0x0D,
            0x0E, 0x0F, 0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1A, 0x1B,
            0x1C, 0x1D, 0x1E, 0x1F,
        ];
        let kd256 = [
            0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xAA, 0xBB, 0xCC, 0xDD,
            0xEE, 0xFF, 0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0A, 0x0B,
            0x0C, 0x0D, 0x0E, 0x0F,
        ];
        let expected256 = [
            0x28, 0xC9, 0xF4, 0x04, 0xC4, 0xB8, 0x10, 0xF4, 0xCB, 0xCC, 0xB3, 0x5C, 0xFB, 0x87,
            0xF8, 0x26, 0x3F, 0x57, 0x86, 0xE2, 0xD8, 0x0E, 0xD3, 0x26, 0xCB, 0xC7, 0xF0, 0xE7,
            0x1A, 0x99, 0xF4, 0x3B, 0xFB, 0x98, 0x8B, 0x9B, 0x7A, 0x02, 0xDD, 0x21,
        ];
        let wrapped256 = aes_key_wrap(&kek256, &kd256).unwrap();
        assert_eq!(wrapped256.as_slice(), &expected256);
        assert_eq!(
            aes_key_unwrap(&kek256, &wrapped256).unwrap().as_slice(),
            &kd256
        );
    }

    #[test]
    fn rfc6070_pbkdf2_hmac_sha1_vector() {
        // RFC 6070 §2: P="password", S="salt", c=2, dkLen=20
        let dk = pbkdf2_hmac_sha1(b"password", b"salt", 2, 20);
        assert_eq!(
            dk.as_slice(),
            &[
                0xea, 0x6c, 0x01, 0x4d, 0xc7, 0x2d, 0x6f, 0x8c, 0xcd, 0x1e, 0xd9, 0x2a, 0xce, 0x1d,
                0x41, 0xf0, 0xd8, 0xde, 0x89, 0x57
            ]
        );
    }

    #[test]
    fn srt_km_message_and_ctr_roundtrip_aes128_and_aes256() {
        let salt = [
            0x10, 0x21, 0x32, 0x43, 0x54, 0x65, 0x76, 0x87, 0x98, 0xA9, 0xBA, 0xCB, 0xDC, 0xED,
            0xFE, 0x0F,
        ];
        let pass = "super-secret-broadcast-key";
        for sek in [&[0x42u8; 16][..], &[0x99u8; 32][..]] {
            let sender_ctx = SrtCipherContext::new(1, salt, sek).unwrap();
            let km = sender_ctx.build_km_message(pass).unwrap();
            assert_eq!(km.len() % 4, 0);

            // Wrong passphrase fails RFC 3394 integrity check.
            assert!(SrtCipherContext::from_km_message(&km, "wrong-passphrase").is_err());

            // Correct passphrase recovers identical SEK and decrypts CTR payload.
            let recv_ctx = SrtCipherContext::from_km_message(&km, pass).unwrap();
            let orig = b"188-byte MPEG-TS payload carrying live broadcast H.264 & Opus!".to_vec();
            let mut buf = orig.clone();
            sender_ctx.apply_ctr(12_345, &mut buf);
            assert_ne!(buf, orig);
            recv_ctx.apply_ctr(12_345, &mut buf);
            assert_eq!(buf, orig);
        }
    }
}
