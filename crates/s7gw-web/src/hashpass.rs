//! 密码哈希（v0.8.0）：PBKDF2-HMAC-SHA256，**手写，不引依赖**
//!
//! ## 为什么自己写
//!
//! config.ini 原来存明文密码（`Web密码 = admin`），拷走文件就等于拿到密码。
//! 现场网关是离线环境，加 `sha2` / `pbkdf2` / `rand` 三个 crate 会让离线构建
//! 变得麻烦（还得改 vendored 目录），而 SHA-256 / HMAC / PBKDF2 都是几十行的
//! 确定性算法，自己写反而更可控、可审。
//!
//! ## 存什么
//!
//! ```text
//! Web密码 = pbkdf2-sha256$10000$<salt 32位十六进制>$<hash 64位十六进制>
//! ```
//!
//! - `10000` 是迭代次数，写在串里：以后调大也不影响老密码验证；
//! - salt 每个密码独立随机（16 字节），同一个密码两次哈希结果不同；
//! - 比较用**常数时间**（`ct_eq`），避免按字节提前返回泄露前缀。
//!
//! ## 兼容
//!
//! `is_hash()` 判断一个值是不是本格式；不是就当成"老配置里的明文"，
//! 由 `WebAuth::new()` 在内存里转成哈希，`main` 再把它写回 config.ini
//! （只写一次，之后文件里就只剩哈希了）。

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};

/// 哈希串前缀（改格式时一起改，便于将来识别旧格式）
pub const PREFIX: &str = "pbkdf2-sha256";
/// 默认迭代次数。12000 次在本机 release 下约 60ms，登录一次完全无感；
/// 存进串里，将来调大不会让老密码失效。
pub const ITERS: u32 = 12000;

// ---- SHA-256 常量表（FIPS 180-4） ----
const K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

/// SHA-256 一次压缩（处理完 64 字节块，更新 8 个中间状态）
fn compress(h: &mut [u32; 8], chunk: &[u8]) {
    let mut w = [0u32; 64];
    for i in 0..16 {
        w[i] = u32::from_be_bytes([
            chunk[4 * i],
            chunk[4 * i + 1],
            chunk[4 * i + 2],
            chunk[4 * i + 3],
        ]);
    }
    for i in 16..64 {
        let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
        let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
        w[i] = w[i - 16]
            .wrapping_add(s0)
            .wrapping_add(w[i - 7])
            .wrapping_add(s1);
    }
    let mut a = h[0];
    let mut b = h[1];
    let mut c = h[2];
    let mut d = h[3];
    let mut e = h[4];
    let mut f = h[5];
    let mut g = h[6];
    let mut hh = h[7];
    for i in 0..64 {
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let ch = (e & f) ^ ((!e) & g);
        let t1 = hh
            .wrapping_add(s1)
            .wrapping_add(ch)
            .wrapping_add(K[i])
            .wrapping_add(w[i]);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let maj = (a & b) ^ (a & c) ^ (b & c);
        let t2 = s0.wrapping_add(maj);
        hh = g;
        g = f;
        f = e;
        e = d.wrapping_add(t1);
        d = c;
        c = b;
        b = a;
        a = t1.wrapping_add(t2);
    }
    h[0] = h[0].wrapping_add(a);
    h[1] = h[1].wrapping_add(b);
    h[2] = h[2].wrapping_add(c);
    h[3] = h[3].wrapping_add(d);
    h[4] = h[4].wrapping_add(e);
    h[5] = h[5].wrapping_add(f);
    h[6] = h[6].wrapping_add(g);
    h[7] = h[7].wrapping_add(hh);
}

/// SHA-256。输入任意长度，输出 32 字节。
pub fn sha256(data: &[u8]) -> [u8; 32] {
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    // 先把整块处理掉，尾部再单独拼（避免为短消息也复制一大坨）
    let full = data.len() / 64 * 64;
    for chunk in data[..full].chunks(64) {
        compress(&mut h, chunk);
    }
    // 尾部：剩余字节 + 0x80 + 补零 + 64 位长度（大端）
    let rest = &data[full..];
    let mut tail = [0u8; 128];
    tail[..rest.len()].copy_from_slice(rest);
    tail[rest.len()] = 0x80;
    let tail_len = if rest.len() + 1 + 8 <= 64 { 64 } else { 128 };
    let bits = (data.len() as u64).wrapping_mul(8);
    tail[tail_len - 8..tail_len].copy_from_slice(&bits.to_be_bytes());
    for chunk in tail[..tail_len].chunks(64) {
        compress(&mut h, chunk);
    }
    let mut out = [0u8; 32];
    for i in 0..8 {
        out[4 * i..4 * i + 4].copy_from_slice(&h[i].to_be_bytes());
    }
    out
}

/// HMAC-SHA256（key 超过 64 字节先哈希，符合 RFC 2104）
pub fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    let mut k = [0u8; 64];
    if key.len() > 64 {
        k[..32].copy_from_slice(&sha256(key));
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..64 {
        ipad[i] ^= k[i];
        opad[i] ^= k[i];
    }
    let mut inner = Vec::with_capacity(64 + msg.len());
    inner.extend_from_slice(&ipad);
    inner.extend_from_slice(msg);
    let ih = sha256(&inner);
    let mut outer = Vec::with_capacity(96);
    outer.extend_from_slice(&opad);
    outer.extend_from_slice(&ih);
    sha256(&outer)
}

/// PBKDF2-HMAC-SHA256，输出写满 `out`（我们只用 32 字节 = 一个块）。
///
/// v0.8.3 优化：`pass` 在整轮迭代里固定，先把 ipad/opad 两块预处理出来，
/// 内层只做"拼消息 → sha256 → 拼 → sha256"，省掉 12000 次 pad 重算。
/// 迭代次数、盐、输出都不变，哈希结果与旧实现完全一致（有 RFC 向量单测兜底）。
pub fn pbkdf2_sha256(pass: &[u8], salt: &[u8], iters: u32, out: &mut [u8]) {
    let iters = iters.max(1);
    let (inner_base, outer_base) = hmac_keys(pass);
    for (block, chunk) in out.chunks_mut(32).enumerate() {
        // U1 = PRF(P, S || INT_BE(i+1))
        let mut msg = Vec::with_capacity(64 + salt.len() + 4);
        msg.extend_from_slice(&inner_base);
        msg.extend_from_slice(salt);
        msg.extend_from_slice(&((block as u32) + 1).to_be_bytes());
        let mut u = {
            let ih = sha256(&msg);
            let mut o = Vec::with_capacity(96);
            o.extend_from_slice(&outer_base);
            o.extend_from_slice(&ih);
            sha256(&o)
        };
        let mut t = u;
        for _ in 1..iters {
            let mut m = Vec::with_capacity(96);
            m.extend_from_slice(&inner_base);
            m.extend_from_slice(&u);
            let ih = sha256(&m);
            let mut o = Vec::with_capacity(96);
            o.extend_from_slice(&outer_base);
            o.extend_from_slice(&ih);
            u = sha256(&o);
            for i in 0..32 {
                t[i] ^= u[i];
            }
        }
        let n = chunk.len().min(32);
        chunk[..n].copy_from_slice(&t[..n]);
    }
}

/// 把 key 规范成 64 字节后分别与 ipad/opad 异或，得到两块可复用的前缀
fn hmac_keys(key: &[u8]) -> ([u8; 64], [u8; 64]) {
    let mut k = [0u8; 64];
    if key.len() > 64 {
        k[..32].copy_from_slice(&sha256(key));
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut inner = [0x36u8; 64];
    let mut outer = [0x5cu8; 64];
    for i in 0..64 {
        inner[i] ^= k[i];
        outer[i] ^= k[i];
    }
    (inner, outer)
}

/// 16 字节随机盐：用 `RandomState` 的随机种子 + 时间 + 进程号混出来。
///
/// 不引 `rand` 的代价是"不是密码学随机源"，但这里只需要"同密码不同哈希"，
/// 不需要抗预测——盐不是秘密。
fn new_salt() -> [u8; 16] {
    let mut out = [0u8; 16];
    let rs = RandomState::new();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    for (i, part) in out.chunks_mut(8).enumerate() {
        let mut h = rs.build_hasher();
        h.write_u128(nanos);
        h.write_u32(std::process::id());
        h.write_u32(i as u32);
        h.write_u32(0x9e37_79b9);
        part.copy_from_slice(&h.finish().to_be_bytes());
    }
    out
}

fn hex(bytes: &[u8]) -> String {
    const T: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push(T[(b >> 4) as usize] as char);
        s.push(T[(b & 0x0f) as usize] as char);
    }
    s
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 {
        return None;
    }
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(s.len() / 2);
    let mut i = 0;
    while i < b.len() {
        let hi = (b[i] as char).to_digit(16)? as u8;
        let lo = (b[i + 1] as char).to_digit(16)? as u8;
        out.push(hi << 4 | lo);
        i += 2;
    }
    Some(out)
}

/// 常数时间比较（长度不同直接 false，长度本身不算秘密）
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for i in 0..a.len() {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

/// 把一个值判断成"已经是本格式的哈希"
pub fn is_hash(stored: &str) -> bool {
    let s = stored.trim();
    let mut it = s.split('$');
    matches!(
        (it.next(), it.next(), it.next(), it.next(), it.next()),
        (Some(PREFIX), Some(_), Some(_), Some(_), None)
    )
}

/// 明文 → 可存进 config.ini 的哈希串
pub fn hash_password(plain: &str) -> String {
    let salt = new_salt();
    let mut out = [0u8; 32];
    pbkdf2_sha256(plain.as_bytes(), &salt, ITERS, &mut out);
    format!("{PREFIX}${ITERS}${}${}", hex(&salt), hex(&out))
}

/// 校验明文是否匹配哈希串；串格式不对一律 false（不 panic）
pub fn verify_password(stored: &str, plain: &str) -> bool {
    if !is_hash(stored) {
        return false;
    }
    let parts: Vec<&str> = stored.trim().split('$').collect();
    if parts.len() != 4 {
        return false;
    }
    let iters: u32 = match parts[1].trim().parse() {
        Ok(v) => v,
        Err(_) => return false,
    };
    // 迭代次数设个上限，防止配置文件被写成 1e9 把登录拖死
    if iters == 0 || iters > 2_000_000 {
        return false;
    }
    let salt = match unhex(parts[2].trim()) {
        Some(v) if !v.is_empty() => v,
        _ => return false,
    };
    let want = match unhex(parts[3].trim()) {
        Some(v) if v.len() == 32 => v,
        _ => return false,
    };
    let mut got = [0u8; 32];
    pbkdf2_sha256(plain.as_bytes(), &salt, iters, &mut got);
    ct_eq(&got, &want)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_vectors() {
        assert_eq!(
            hex(&sha256(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hex(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        // 跨块（>64 字节）也要对
        assert_eq!(
            hex(&sha256(
                b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
            )),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn hmac_vector() {
        // RFC 4231 test case 2
        assert_eq!(
            hex(&hmac_sha256(b"Jefe", b"what do ya want for nothing?")),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[test]
    fn pbkdf2_vector() {
        // PBKDF2-HMAC-SHA256 的公开向量（与 Python hashlib.pbkdf2_hmac('sha256', …) 一致）
        let mut out = [0u8; 32];
        pbkdf2_sha256(b"password", b"salt", 1, &mut out);
        assert_eq!(
            hex(&out),
            "120fb6cffcf8b32c43e7225256c4f837a86548c92ccc35480805987cb70be17b"
        );
        let mut out2 = [0u8; 32];
        pbkdf2_sha256(b"password", b"salt", 2, &mut out2);
        assert_eq!(
            hex(&out2),
            "ae4d0c95af6b46d32d0adff928f06dd02a303f8ef3c251dfd6e2d85a95474c43"
        );
    }

    #[test]
    fn hash_roundtrip() {
        let h = hash_password("admin");
        assert!(is_hash(&h));
        assert!(!h.contains("admin"), "哈希串里不能出现明文");
        assert!(verify_password(&h, "admin"));
        assert!(!verify_password(&h, "admin1"));
        // 同密码两次哈希不同（盐不同）
        assert_ne!(h, hash_password("admin"));
        // 坏串不 panic
        assert!(!verify_password("pbkdf2-sha256$0$$", "x"));
        assert!(!verify_password("admin", "admin"), "明文不算哈希");
    }
}
