//! 会合服务器的访问密钥（可选）。
//!
//! 服务器设置了访问密钥时，注册、长轮询、查询（含中转分配）都要求请求带上 MAC：
//!
//! | 头部 | 内容 |
//! |---|---|
//! | `x-vv-time` | 发送时的 Unix 时间（秒） |
//! | `x-vv-nonce` | 32 个十六进制字符的随机数，每个请求都不同 |
//! | `x-vv-mac` | `BLAKE3-keyed(K, 方法, 路径, 时间, 随机数, 请求体)` 的十六进制 |
//!
//! `K = BLAKE3-derive_key("vv远程 access-key v1", 访问密钥)`。访问密钥本身从不在网络上出现。
//! 服务器只接受时间在 ±[`MAX_SKEW_SECS`] 以内的请求，并在这段时间内记住见过的 MAC，拒绝重放。
//! 注意：MAC 只保护请求，不加密内容；回复也没有签名（会合接口仍是明文 HTTP）。

/// 时间头。
pub const HDR_TIME: &str = "x-vv-time";
/// 随机数头。
pub const HDR_NONCE: &str = "x-vv-nonce";
/// MAC 头。
pub const HDR_MAC: &str = "x-vv-mac";
/// 允许的时钟偏差（秒）。
pub const MAX_SKEW_SECS: u64 = 300;
/// 访问密钥错误、缺失、过期或重放时统一返回的提示。
pub const ACCESS_DENIED_MSG: &str = "访问被拒绝：访问密钥错误或缺失";

/// 由用户设置的访问密钥（任意字符串）派生 MAC 密钥。
pub fn derive_key(access_key: &str) -> [u8; 32] {
    blake3::derive_key("vv远程 access-key v1", access_key.as_bytes())
}

fn put(h: &mut blake3::Hasher, part: &[u8]) {
    h.update(&(part.len() as u64).to_be_bytes());
    h.update(part);
}

fn compute(
    key: &[u8; 32],
    method: &str,
    path: &str,
    time: u64,
    nonce: &str,
    body: &[u8],
) -> blake3::Hash {
    let mut h = blake3::Hasher::new_keyed(key);
    put(&mut h, b"vv-req-v1");
    put(&mut h, method.as_bytes());
    put(&mut h, path.as_bytes());
    put(&mut h, time.to_string().as_bytes());
    put(&mut h, nonce.as_bytes());
    put(&mut h, body);
    h.finalize()
}

/// 计算请求的 MAC（十六进制）。`path` 是 URL 的路径部分，例如 `/v1/lookup`。
pub fn sign(
    key: &[u8; 32],
    method: &str,
    path: &str,
    time: u64,
    nonce: &str,
    body: &[u8],
) -> String {
    compute(key, method, path, time, nonce, body)
        .to_hex()
        .to_string()
}

/// 校验 MAC（常数时间比较）。成功时返回 MAC 的原始字节，供服务器做重放检查。
pub fn verify(
    key: &[u8; 32],
    method: &str,
    path: &str,
    time: u64,
    nonce: &str,
    body: &[u8],
    mac_hex: &str,
) -> Option<[u8; 32]> {
    let given = blake3::Hash::from_hex(mac_hex).ok()?;
    let want = compute(key, method, path, time, nonce, body);
    // blake3::Hash 的 == 是常数时间比较。
    (want == given).then(|| *want.as_bytes())
}

/// 随机数格式是否合法（32 个十六进制字符）。
pub fn nonce_valid(nonce: &str) -> bool {
    nonce.len() == 32 && nonce.bytes().all(|b| b.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sign_and_verify() {
        let k = derive_key("secret");
        let n = "0123456789abcdef0123456789abcdef";
        let m = sign(&k, "POST", "/v1/lookup", 100, n, b"{}");
        assert!(verify(&k, "POST", "/v1/lookup", 100, n, b"{}", &m).is_some());
        assert!(verify(&k, "POST", "/v1/lookup", 101, n, b"{}", &m).is_none());
        assert!(verify(&k, "POST", "/v1/poll", 100, n, b"{}", &m).is_none());
        assert!(verify(&k, "POST", "/v1/lookup", 100, n, b"{ }", &m).is_none());
        assert!(
            verify(
                &derive_key("other"),
                "POST",
                "/v1/lookup",
                100,
                n,
                b"{}",
                &m
            )
            .is_none()
        );
        assert!(verify(&k, "POST", "/v1/lookup", 100, n, b"{}", "zz").is_none());
        assert!(nonce_valid(n));
        assert!(!nonce_valid("xyz"));
    }
}
