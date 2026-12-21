//! 密码校验、Windows CNG PBKDF2-HMAC-SHA256 派生与安全内存清零。

use std::ptr::{null, null_mut};
use std::sync::atomic::{Ordering, compiler_fence};

use windows_sys::Win32::Security::Cryptography::{
    BCRYPT_ALG_HANDLE, BCRYPT_ALG_HANDLE_HMAC_FLAG, BCRYPT_SHA256_ALGORITHM,
    BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptCloseAlgorithmProvider, BCryptDeriveKeyPBKDF2,
    BCryptGenRandom, BCryptOpenAlgorithmProvider,
};

pub const MIN_PASSWORD_LEN: usize = 4;
pub const MAX_PASSWORD_LEN: usize = 64;
pub const SALT_LEN: usize = 16;
pub const HASH_LEN: usize = 32;
pub const DEFAULT_PBKDF2_ITERATIONS: u32 = 210_000;
pub const MIN_PBKDF2_ITERATIONS: u32 = 100_000;

/// 密码格式要求：4~64 位可打印 ASCII（0x20..=0x7E）。
/// 限制为可打印 ASCII 是为了避免锁屏盲打时受中文输入法（IME）组字状态影响导致无法解锁。
pub fn validate_password_format(password: &str) -> Result<(), &'static str> {
    let bytes = password.as_bytes();
    if bytes.len() < MIN_PASSWORD_LEN {
        return Err("密码长度不能少于 4 位");
    }
    if bytes.len() > MAX_PASSWORD_LEN {
        return Err("密码长度不能超过 64 位");
    }
    if !bytes.iter().all(|&b| (0x20..=0x7E).contains(&b)) {
        return Err("密码仅支持英文、数字、空格与常见半角符号（避免锁屏时受中文输入法影响）");
    }
    Ok(())
}

/// 使用 volatile 写入彻底擦除内存中的敏感字节，防止被编译器优化掉。
pub fn zeroize_bytes(buf: &mut [u8]) {
    for slot in buf.iter_mut() {
        unsafe {
            std::ptr::write_volatile(slot, 0);
        }
    }
    compiler_fence(Ordering::SeqCst);
}

/// 常量时间字节比对，避免时序侧信道。
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff: u8 = 0;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// 使用 Windows CNG 系统安全随机源生成盐。
pub fn generate_salt() -> Result<[u8; SALT_LEN], String> {
    let mut salt = [0u8; SALT_LEN];
    let status = unsafe {
        BCryptGenRandom(
            null_mut(),
            salt.as_mut_ptr(),
            salt.len() as u32,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    };
    if status < 0 {
        return Err(format!(
            "BCryptGenRandom 失败: NTSTATUS 0x{:08X}",
            status as u32
        ));
    }
    Ok(salt)
}

/// 使用 Windows CNG `BCryptDeriveKeyPBKDF2` (HMAC-SHA256) 派生 32 字节密码哈希。
pub fn derive_pbkdf2_sha256(
    password: &[u8],
    salt: &[u8],
    iterations: u32,
) -> Result<[u8; HASH_LEN], String> {
    if iterations < MIN_PBKDF2_ITERATIONS {
        return Err(format!("PBKDF2 迭代次数过低: {iterations}"));
    }
    if salt.len() < SALT_LEN {
        return Err("密码盐长度不足".to_string());
    }

    let mut alg: BCRYPT_ALG_HANDLE = null_mut();
    let open_status = unsafe {
        BCryptOpenAlgorithmProvider(
            &mut alg,
            BCRYPT_SHA256_ALGORITHM,
            null(),
            BCRYPT_ALG_HANDLE_HMAC_FLAG,
        )
    };
    if open_status < 0 {
        return Err(format!(
            "BCryptOpenAlgorithmProvider 失败: NTSTATUS 0x{:08X}",
            open_status as u32
        ));
    }

    let mut derived = [0u8; HASH_LEN];
    let derive_status = unsafe {
        BCryptDeriveKeyPBKDF2(
            alg,
            password.as_ptr(),
            password.len() as u32,
            salt.as_ptr(),
            salt.len() as u32,
            iterations as u64,
            derived.as_mut_ptr(),
            derived.len() as u32,
            0,
        )
    };
    unsafe {
        let _ = BCryptCloseAlgorithmProvider(alg, 0);
    }

    if derive_status < 0 {
        zeroize_bytes(&mut derived);
        return Err(format!(
            "BCryptDeriveKeyPBKDF2 失败: NTSTATUS 0x{:08X}",
            derive_status as u32
        ));
    }
    Ok(derived)
}

pub fn hash_password(password: &str) -> Result<([u8; SALT_LEN], [u8; HASH_LEN], u32), String> {
    validate_password_format(password).map_err(str::to_string)?;
    let salt = generate_salt()?;
    let hash = derive_pbkdf2_sha256(password.as_bytes(), &salt, DEFAULT_PBKDF2_ITERATIONS)?;
    Ok((salt, hash, DEFAULT_PBKDF2_ITERATIONS))
}

pub fn verify_password(
    candidate: &[u8],
    salt: &[u8],
    expected_hash: &[u8],
    iterations: u32,
) -> Result<bool, String> {
    if candidate.len() < MIN_PASSWORD_LEN || candidate.len() > MAX_PASSWORD_LEN {
        return Ok(false);
    }
    let mut actual = derive_pbkdf2_sha256(candidate, salt, iterations)?;
    let matched = constant_time_eq(&actual, expected_hash);
    zeroize_bytes(&mut actual);
    Ok(matched)
}

pub fn bytes_to_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}

pub fn hex_to_bytes(hex: &str) -> Result<Vec<u8>, String> {
    let s = hex.trim();
    if s.is_empty() {
        return Err("十六进制编码不能为空".to_string());
    }
    let (pairs, remainder) = s.as_bytes().as_chunks::<2>();
    if !remainder.is_empty() {
        return Err("十六进制编码长度必须为偶数".to_string());
    }
    let mut out = Vec::with_capacity(pairs.len());
    for &[hi_byte, lo_byte] in pairs {
        let hi = decode_hex_nibble(hi_byte)?;
        let lo = decode_hex_nibble(lo_byte)?;
        out.push((hi << 4) | lo);
    }
    Ok(out)
}

fn decode_hex_nibble(b: u8) -> Result<u8, String> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(format!("非法的十六进制字符: 0x{b:02X}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn password_format_validation_boundaries() {
        assert!(validate_password_format("123").is_err());
        assert!(validate_password_format("1234").is_ok());
        assert!(validate_password_format("A@b1 !~").is_ok());
        assert!(validate_password_format(&"a".repeat(64)).is_ok());
        assert!(validate_password_format(&"a".repeat(65)).is_err());
        assert!(validate_password_format("密码1234").is_err());
        assert!(validate_password_format("abc\n123").is_err());
    }

    #[test]
    fn pbkdf2_hash_and_verify_roundtrip() {
        let (salt, hash, iters) = hash_password("MyS3cret!Pass").expect("hash should succeed");
        assert!(verify_password(b"MyS3cret!Pass", &salt, &hash, iters).unwrap());
        assert!(!verify_password(b"MyS3cret!Pas", &salt, &hash, iters).unwrap());
        assert!(!verify_password(b"mys3cret!pass", &salt, &hash, iters).unwrap());
        assert!(!verify_password(b"", &salt, &hash, iters).unwrap());
    }

    #[test]
    fn hex_roundtrip_and_zeroize() {
        let mut raw = [0x01, 0xAB, 0xCD, 0xEF];
        let encoded = bytes_to_hex(&raw);
        assert_eq!(encoded, "01abcdef");
        assert_eq!(hex_to_bytes(&encoded).unwrap(), raw);
        assert!(hex_to_bytes("abc").is_err());
        assert!(hex_to_bytes("zz").is_err());

        zeroize_bytes(&mut raw);
        assert_eq!(raw, [0, 0, 0, 0]);
    }
}
