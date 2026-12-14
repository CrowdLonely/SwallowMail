//! 应用锁的 PIN 派生与校验。
//!
//! 只保留「校验」相关的纯函数：PIN 明文不落库，落库的是「随机盐 + 迭代哈希」，
//! 存放在 `app_meta`（与 OAuth client_id 同一张键值表），因此不需要新增表。
//!
//! 安全边界必须说清：应用锁挡的是「别人随手打开这台机器上的客户端」，
//! 不是磁盘加密。能直接读到 `swallowmail.db` 的人可以删掉这两个键绕过校验，
//! 所以不引入证书或系统级凭据，避免把便利功能做成需要额外授权的负担。

use sha2::{Digest, Sha256};

/// PIN 长度区间：4 位是下限（再短几乎等于没有锁），8 位是上限（再长就不像 PIN 了）。
///
/// 前端 `src/utils/appLock.ts` 里的 `PIN_MIN_LENGTH` / `PIN_MAX_LENGTH` 是同一组值，
/// 跨语言无法共享常量，改这里必须同步改那边，否则前端会放过后端拒绝的形态。
pub const PIN_MIN_LEN: usize = 4;
pub const PIN_MAX_LEN: usize = 8;

/// 迭代次数：抬高离线暴力试 PIN 的成本，同时把单次校验耗时控制在 10ms 量级。
///
/// 不追求 PBKDF2 的强度——PIN 只有 4~8 位数字，可枚举空间本就很小，
/// 真要离线爆破，迭代次数只能延缓而不能阻止；这里的目标是「够用且不拖慢启动」。
const HASH_ROUNDS: usize = 20_000;

/// `app_meta` 里存盐与哈希的键名。两者分开存，校验时要同时读到。
pub const SALT_META_KEY: &str = "app_lock_salt";
pub const HASH_META_KEY: &str = "app_lock_hash";

/// 校验 PIN 形态：非空、纯数字、长度落在区间内。
///
/// 错误文案直接给中文短句：这些错误只经命令层透传给前端，
/// 前端会把「形态错误」统一换成自己的 i18n 文案，不会原样展示。
pub fn validate_pin(pin: &str) -> Result<(), String> {
    if pin.is_empty() {
        return Err("PIN 不能为空".to_string());
    }
    if !pin.chars().all(|c| c.is_ascii_digit()) {
        return Err("PIN 只能包含数字".to_string());
    }
    let len = pin.chars().count();
    if len < PIN_MIN_LEN {
        return Err(format!("PIN 至少 {} 位", PIN_MIN_LEN));
    }
    if len > PIN_MAX_LEN {
        return Err(format!("PIN 最多 {} 位", PIN_MAX_LEN));
    }
    Ok(())
}

/// 生成随机盐。用 uuid v4 而不是引第三方 RNG：122 位随机量做盐足够，
/// 且项目已有该依赖，不为一个盐新增 crate。
pub fn new_salt() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// 派生 PIN 的哈希（十六进制小写）。
///
/// 首轮把盐与 PIN 一起喂进 SHA-256，之后每轮把上一轮结果再与盐混合，
/// 这样同一 PIN 在不同盐下得到不同结果，盐被改掉也无法复用旧哈希。
pub fn hash_pin(pin: &str, salt: &str) -> String {
    let mut digest = {
        let mut hasher = Sha256::new();
        hasher.update(salt.as_bytes());
        hasher.update(pin.as_bytes());
        hasher.finalize()
    };
    for _ in 1..HASH_ROUNDS {
        let mut hasher = Sha256::new();
        hasher.update(digest);
        hasher.update(salt.as_bytes());
        digest = hasher.finalize();
    }
    to_hex(&digest)
}

/// 校验 PIN 是否匹配已保存的哈希。
///
/// 比较走常量时间：先算候选值再逐字节异或累加，不因「第几位不匹配」提前返回。
/// 这里的攻击面很小（本地、单用户），但不写成 `==` 是零成本的正确做法。
pub fn verify_pin(pin: &str, salt: &str, expected_hash: &str) -> bool {
    let candidate = hash_pin(pin, salt);
    constant_time_eq(candidate.as_bytes(), expected_hash.trim().as_bytes())
}

fn to_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{:02x}", byte));
    }
    out
}

/// 常量时间字符串比较：长度不同直接 false（长度本身不是秘密）。
fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in left.iter().zip(right.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_pin_accepts_boundary_lengths() {
        assert!(validate_pin("1234").is_ok());
        assert!(validate_pin("12345678").is_ok());
    }

    #[test]
    fn validate_pin_rejects_bad_shape() {
        assert!(validate_pin("").is_err());
        assert!(validate_pin("123").is_err());
        assert!(validate_pin("123456789").is_err());
        assert!(validate_pin("12a4").is_err());
        assert!(validate_pin(" 1234").is_err());
    }

    #[test]
    fn hash_is_stable_for_same_pin_and_salt() {
        let salt = "salt-fixed";
        assert_eq!(hash_pin("1234", salt), hash_pin("1234", salt));
    }

    #[test]
    fn hash_changes_with_salt_or_pin() {
        let salt_a = "salt-a";
        let salt_b = "salt-b";
        assert_ne!(hash_pin("1234", salt_a), hash_pin("1234", salt_b));
        assert_ne!(hash_pin("1234", salt_a), hash_pin("4321", salt_a));
    }

    #[test]
    fn verify_accepts_matching_pin_only() {
        let salt = new_salt();
        let hash = hash_pin("1234", &salt);
        assert!(verify_pin("1234", &salt, &hash));
        assert!(!verify_pin("1235", &salt, &hash));
        assert!(!verify_pin("1234", "other-salt", &hash));
    }

    #[test]
    fn verify_rejects_tampered_hash() {
        let salt = new_salt();
        let hash = hash_pin("1234", &salt);
        let mut tampered = hash.clone();
        tampered.push('0');
        assert!(!verify_pin("1234", &salt, &tampered));
    }
}