//! 密码字段的加密与密钥保护。
//!
//! 设计目标：
//! - **内容加密**：AES-256-GCM，每次随机 nonce，密文格式 `aes:<base64(nonce || ciphertext)>`；
//! - **密钥绑定本机**：数据库里只保存「被 Windows DPAPI 保护过的随机密钥」，
//!   复制 `swallowmail.db` 到其他电脑/其他 Windows 用户下无法解密密码；
//! - **向后兼容**：仍能解开旧版本用编译期常量密钥写下的 `aes:` / `enc:` 数据，
//!   并在打开数据库时自动迁移到新密钥（见 `MailStore::migrate_passwords`）。

use aes_gcm::aead::{Aead, AeadCore, OsRng};
use aes_gcm::{Aes256Gcm, KeyInit, Nonce};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use sha2::{Digest, Sha256};

/// 新密文的固定前缀，便于识别与迁移。
pub const ENCRYPTED_PREFIX: &str = "aes:";
/// 更早版本的十六进制异或格式前缀。
pub const LEGACY_PREFIX: &str = "enc:";
/// 旧版本的编译期密钥种子。只用于解密历史数据，不再用于新写入。
const LEGACY_SEED: &[u8] = b"SwallowMail-AES256-Key-Seed-2024";
const KEY_LEN: usize = 32;

#[derive(Debug, thiserror::Error)]
pub enum CryptoError {
    #[error("密钥长度无效：期望 {expected} 字节，实际 {actual} 字节")]
    InvalidKeyLength { expected: usize, actual: usize },
    #[error("DPAPI 保护密钥失败: {0}")]
    Protect(String),
    #[error("DPAPI 解保护密钥失败: {0}")]
    Unprotect(String),
}

/// 一个只持有 32 字节密钥的密码加解密器。
#[derive(Clone)]
pub struct PasswordCipher {
    key: [u8; KEY_LEN],
}

impl PasswordCipher {
    /// 生成随机密钥（仅用于首次创建数据库）。
    pub fn generate() -> Result<Self, CryptoError> {
        let key = Aes256Gcm::generate_key(OsRng);
        Self::from_key_bytes(key.as_slice())
    }

    pub fn from_key_bytes(bytes: &[u8]) -> Result<Self, CryptoError> {
        if bytes.len() != KEY_LEN {
            return Err(CryptoError::InvalidKeyLength {
                expected: KEY_LEN,
                actual: bytes.len(),
            });
        }
        let mut key = [0u8; KEY_LEN];
        key.copy_from_slice(bytes);
        Ok(Self { key })
    }

    /// 从数据库里保存的 DPAPI 密文恢复密钥。
    pub fn from_protected(blob: &[u8]) -> Result<Self, CryptoError> {
        let raw = dpapi::unprotect(blob).map_err(CryptoError::Unprotect)?;
        Self::from_key_bytes(&raw)
    }

    /// 把密钥交给 DPAPI 保护，得到可落库的密文。
    pub fn to_protected(&self) -> Result<Vec<u8>, CryptoError> {
        dpapi::protect(&self.key).map_err(CryptoError::Protect)
    }

    fn cipher(&self) -> Aes256Gcm {
        Aes256Gcm::new_from_slice(&self.key).expect("32 字节密钥必定合法")
    }

    /// 加密密码；极端情况下（内存分配失败）退回明文，保证用户仍能登录。
    pub fn encrypt(&self, plain: &str) -> String {
        let nonce = Aes256Gcm::generate_nonce(&mut OsRng);
        match self.cipher().encrypt(&nonce, plain.as_bytes()) {
            Ok(ciphertext) => {
                let mut combined = nonce.to_vec();
                combined.extend_from_slice(&ciphertext);
                format!("{}{}", ENCRYPTED_PREFIX, BASE64.encode(&combined))
            }
            Err(_) => plain.to_string(),
        }
    }

    /// 解密密码；格式不认识、密钥不匹配或密文损坏时返回 `None`。
    pub fn decrypt(&self, stored: &str) -> Option<String> {
        let encoded = stored.strip_prefix(ENCRYPTED_PREFIX)?;
        let combined = BASE64.decode(encoded).ok()?;
        if combined.len() <= 12 {
            return None;
        }
        let (nonce_bytes, ciphertext) = combined.split_at(12);
        let plaintext = self
            .cipher()
            .decrypt(Nonce::from_slice(nonce_bytes), ciphertext)
            .ok()?;
        String::from_utf8(plaintext).ok()
    }

    /// UI 读取密码时的入口：能解就解，解不开就原样返回（兼容历史明文/损坏数据）。
    pub fn decrypt_or_plain(&self, stored: &str) -> String {
        self.decrypt(stored).unwrap_or_else(|| stored.to_string())
    }
}

/// 用旧版编译期密钥解密历史数据。
///
/// 返回 `None` 表示不是旧格式或无法解密（例如已经是新密钥的密文）。
pub fn decrypt_legacy(stored: &str) -> Option<String> {
    if let Some(encoded) = stored.strip_prefix(ENCRYPTED_PREFIX) {
        let combined = BASE64.decode(encoded).ok()?;
        if combined.len() <= 12 {
            return None;
        }
        let (nonce_bytes, ciphertext) = combined.split_at(12);
        let plaintext = legacy_cipher()
            .decrypt(Nonce::from_slice(nonce_bytes), ciphertext)
            .ok()?;
        return String::from_utf8(plaintext).ok();
    }

    let hex = stored.strip_prefix(LEGACY_PREFIX)?;
    let bytes = hex.as_bytes();
    if bytes.len() % 2 != 0 {
        return None;
    }
    let mut decoded = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks_exact(2) {
        let pair = std::str::from_utf8(pair).ok()?;
        let byte = u8::from_str_radix(pair, 16).ok()?;
        decoded.push(byte);
    }
    let plain: Vec<u8> = decoded
        .iter()
        .enumerate()
        .map(|(idx, &byte)| byte ^ LEGACY_SEED[idx % LEGACY_SEED.len()])
        .collect();
    String::from_utf8(plain).ok()
}

fn legacy_cipher() -> Aes256Gcm {
    let mut hasher = Sha256::new();
    hasher.update(LEGACY_SEED);
    let key = hasher.finalize();
    Aes256Gcm::new_from_slice(&key).expect("SHA-256 输出必定是 32 字节")
}

/// 仅供测试与迁移测试构造旧格式 `aes:` 密文。
#[cfg(test)]
pub fn encrypt_with_legacy_key(plain: &str) -> String {
    let nonce = Aes256Gcm::generate_nonce(&mut OsRng);
    let ciphertext = legacy_cipher()
        .encrypt(&nonce, plain.as_bytes())
        .expect("测试加密不应失败");
    let mut combined = nonce.to_vec();
    combined.extend_from_slice(&ciphertext);
    format!("{}{}", ENCRYPTED_PREFIX, BASE64.encode(&combined))
}

/// 仅供测试构造更早的 `enc:` 十六进制异或数据。
#[cfg(test)]
pub fn encode_legacy_hex(plain: &str) -> String {
    let bytes: Vec<u8> = plain
        .as_bytes()
        .iter()
        .enumerate()
        .map(|(idx, &byte)| byte ^ LEGACY_SEED[idx % LEGACY_SEED.len()])
        .collect();
    let hex: String = bytes.iter().map(|b| format!("{:02x}", b)).collect();
    format!("{}{}", LEGACY_PREFIX, hex)
}

#[cfg(windows)]
mod dpapi {
    use std::ptr;
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };

    fn input_blob(data: &[u8]) -> CRYPT_INTEGER_BLOB {
        CRYPT_INTEGER_BLOB {
            cbData: data.len() as u32,
            // DPAPI 只读输入，转换可变指针只是为了匹配 Win32 签名
            pbData: data.as_ptr() as *mut u8,
        }
    }

    fn take_output(output: CRYPT_INTEGER_BLOB) -> Vec<u8> {
        if output.pbData.is_null() {
            return Vec::new();
        }
        let bytes =
            unsafe { std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec() };
        unsafe {
            LocalFree(output.pbData as *mut _);
        }
        bytes
    }

    fn last_error(context: &str) -> String {
        format!("{}: {}", context, std::io::Error::last_os_error())
    }

    pub fn protect(data: &[u8]) -> Result<Vec<u8>, String> {
        let input = input_blob(data);
        let mut output = CRYPT_INTEGER_BLOB::default();
        let ok = unsafe {
            CryptProtectData(
                &input,
                ptr::null(),
                ptr::null(),
                ptr::null(),
                ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        };
        if ok == 0 {
            return Err(last_error("CryptProtectData"));
        }
        Ok(take_output(output))
    }

    pub fn unprotect(data: &[u8]) -> Result<Vec<u8>, String> {
        let input = input_blob(data);
        let mut output = CRYPT_INTEGER_BLOB::default();
        let ok = unsafe {
            CryptUnprotectData(
                &input,
                ptr::null_mut(),
                ptr::null(),
                ptr::null(),
                ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        };
        if ok == 0 {
            return Err(last_error("CryptUnprotectData"));
        }
        Ok(take_output(output))
    }
}

/// 非 Windows 平台没有 DPAPI，退化为不做保护。
///
/// 当前发布目标只有 Windows；其他平台需自行接入 Keychain / Secret Service。
#[cfg(not(windows))]
mod dpapi {
    pub fn protect(data: &[u8]) -> Result<Vec<u8>, String> {
        Ok(data.to_vec())
    }

    pub fn unprotect(data: &[u8]) -> Result<Vec<u8>, String> {
        Ok(data.to_vec())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cipher_roundtrip_uses_random_nonce() {
        let cipher = PasswordCipher::generate().expect("生成密钥");
        let first = cipher.encrypt("超级机密 authCode");
        let second = cipher.encrypt("超级机密 authCode");

        assert!(first.starts_with(ENCRYPTED_PREFIX));
        assert_ne!(first, second, "同一明文两次加密必须不同");
        assert_eq!(cipher.decrypt(&first).as_deref(), Some("超级机密 authCode"));
        assert_eq!(
            cipher.decrypt(&second).as_deref(),
            Some("超级机密 authCode")
        );
    }

    #[test]
    fn decrypt_rejects_corrupt_or_plain_values() {
        let cipher = PasswordCipher::generate().unwrap();
        assert_eq!(cipher.decrypt("plain-text"), None);
        assert_eq!(cipher.decrypt("aes:"), None);
        assert_eq!(cipher.decrypt("aes:not-base64!!"), None);
        assert_eq!(cipher.decrypt_or_plain("plain-text"), "plain-text");
    }

    #[test]
    fn decrypt_legacy_reads_both_old_formats() {
        let aes = encrypt_with_legacy_key("旧版 AES 密码");
        let hex = encode_legacy_hex("旧版异或密码");
        assert_eq!(decrypt_legacy(&aes).as_deref(), Some("旧版 AES 密码"));
        assert_eq!(decrypt_legacy(&hex).as_deref(), Some("旧版异或密码"));
        assert_eq!(decrypt_legacy("aes:bad"), None);
        assert_eq!(decrypt_legacy("enc:abc"), None);
    }

    #[test]
    fn legacy_and_new_keys_do_not_mix() {
        // 新密钥不能解开旧密文，反之亦然；迁移逻辑依赖这一点区分数据来源。
        let new_cipher = PasswordCipher::generate().unwrap();
        let legacy = encrypt_with_legacy_key("历史密码");
        assert_eq!(new_cipher.decrypt(&legacy), None);
        assert_eq!(decrypt_legacy(&new_cipher.encrypt("新密码")), None);
    }

    #[cfg(windows)]
    #[test]
    fn dpapi_protects_and_restores_key() {
        let cipher = PasswordCipher::generate().unwrap();
        let protected = cipher.to_protected().expect("DPAPI 保护密钥");
        assert_ne!(
            protected.as_slice(),
            &cipher.key[..],
            "落库内容不能是裸密钥"
        );
        let restored = PasswordCipher::from_protected(&protected).expect("DPAPI 恢复密钥");
        let encrypted = restored.encrypt("DPAPI roundtrip");
        assert_eq!(
            cipher.decrypt(&encrypted).as_deref(),
            Some("DPAPI roundtrip")
        );
    }
}
