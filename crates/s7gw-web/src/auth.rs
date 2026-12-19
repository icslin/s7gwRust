//! Web 管理界面的登录鉴权（v0.8.0：密码只存哈希）
//!
//! ## 为什么要在网关里做登录
//!
//! 管理界面能改配置、能重启、能通过 MQTT 操作别的网关——以前**同一个网段谁都能打开**。
//! 现场把管理端口映射出去（或者甲方运维自己要接一下）时，这就成了明面上的口子。
//!
//! ## 设计取舍
//!
//! 1. **不引依赖**：不引 argon2/bcrypt/rand。密码用**手写的 PBKDF2-HMAC-SHA256**
//!    （见 `hashpass.rs`）算成哈希存进 `config.ini`，格式
//!    `pbkdf2-sha256$12000$<salt>$<hash>`——文件被拷走也拿不到明文。
//!    会话令牌同样用 `RandomState` 的随机种子 + 时间凑出来，足够防"猜"和"重放"。
//! 2. **会话在内存里**：进程重启即全部失效，浏览器必须重新登录。
//!    这样做的好处是"重启一次 = 一脚踢掉所有登录"，现场换人接手时很省事。
//! 3. **只保护管理界面**：`/get` `/post` `/set` `/points` `/health` 这些给组态用的
//!    数据接口**不要求登录**——组态软件没有会话概念，加了就是全现场一起改地址。
//!
//! ## 老配置的明文密码怎么办
//!
//! v0.7.9 及以前 `Web密码` 是明文。读到不是哈希格式的值时：
//! - 本模块在**内存里**立刻转成哈希（登录照常用原来的明文密码）；
//! - `main.rs` 会把这个哈希写回 config.ini，并在控制台提示一次。
//! 所以升级后第一次启动，配置文件里的明文就自动变成哈希了，用户什么都不用做。
//!
//! ## 默认账户
//!
//! `Web账户` = `admin`，密码 = `admin`（config.ini 里没写就是这两个）。
//! 判断"还是不是默认密码"的方式：对哈希验证一次 `admin`（启动时 60ms，无感）。
//! 页面登录后能改密码，改密码**必须带原密码**，新密码的哈希写回 config.ini 并立刻生效。

use std::collections::hash_map::RandomState;
use std::collections::HashMap;
use std::hash::{BuildHasher, Hasher};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::hashpass;

/// 登录锁定告警要写日志，但本 crate 没引入 tracing 宏，直接用 eprintln 会绕开日志文件，
/// 所以只在本模块内 use 一次（v0.8.3）
use tracing::warn;

/// 默认会话有效期：12 小时（`Web会话时长` 不写或写了 0 以外的值时用它兜底）
pub const SESSION_TTL: Duration = Duration::from_secs(12 * 3600);

/// "永不过期"时 Cookie 的 `Max-Age`：10 年（浏览器基本不会真的留 10 年，
/// 只是给一个足够大的数，避免带着 0 或负数被浏览器当成"立刻删除"）
pub const COOKIE_MAX_AGE_FOREVER: u64 = 10 * 365 * 24 * 3600;

/// 默认账户名（config.ini 不写 `Web账户` 时用它）
pub const DEFAULT_USER: &str = "admin";
/// 默认密码（config.ini 不写 `Web密码` 时用它）
pub const DEFAULT_PASS: &str = "admin";

/// 登录态：账户 + 密码哈希 + 在线的会话令牌
pub struct WebAuth {
    inner: Mutex<Inner>,
    /// 用来生成令牌的随机源（构造一次，之后每次取一个新种子）
    seed: RandomState,
    /// 会话有效期；`None` = 永不过期（`Web会话时长 = 0`）
    ttl: Option<Duration>,
}

/// 同时保留的会话上限：超过就踢掉最久没动过的那条
///
/// `Web会话时长 = 0`（永不过期）时 `sessions` 原本只增不减，长跑一年就是无界容器。
const MAX_SESSIONS: usize = 64;
/// 连续登录失败多少次开始锁定
const MAX_FAILS: u32 = 5;
/// 锁定时长
const LOCK_FOR: Duration = Duration::from_secs(60);

struct Inner {
    user: String,
    /// **只存哈希**（`pbkdf2-sha256$…`），明文不留在内存里
    pass_hash: String,
    /// 令牌 → 上次使用时间（每次访问顺延，长期不动自然过期）
    sessions: HashMap<String, Instant>,
    /// 是否还是出厂默认密码（页面顶部提醒"去改密码"）
    default_pw: bool,
    /// 连续失败次数（v0.8.3）：达到阈值锁一段时间，压掉在线爆破
    fails: u32,
    /// 锁定到什么时候（`None` = 没锁）
    locked_until: Option<Instant>,
}

impl WebAuth {
    /// 用配置里的账户/密码建一个，会话有效期用默认 12 小时
    ///
    /// `stored` 可以是三种东西：
    /// 1. 空串 → 用出厂 `admin`；
    /// 2. 哈希串（`pbkdf2-sha256$…`）→ 直接用；
    /// 3. 明文（老配置/现场手改）→ 现场算哈希，只在内存里用。
    pub fn new(user: &str, stored: &str) -> Arc<Self> {
        Self::with_ttl(user, stored, Some(SESSION_TTL))
    }

    /// 同上，但可以指定会话有效期；`None` = 永不过期
    pub fn with_ttl(user: &str, stored: &str, ttl: Option<Duration>) -> Arc<Self> {
        let user = trim_or(user, DEFAULT_USER);
        let raw = stored.trim();
        let (pass_hash, default_pw) = if hashpass::is_hash(raw) {
            // 已经是哈希：验证一次 admin 就知道还是不是出厂密码
            let def = user == DEFAULT_USER && hashpass::verify_password(raw, DEFAULT_PASS);
            (raw.to_string(), def)
        } else {
            let plain = if raw.is_empty() { DEFAULT_PASS } else { raw };
            let def = user == DEFAULT_USER && plain == DEFAULT_PASS;
            (hashpass::hash_password(plain), def)
        };
        Arc::new(Self {
            inner: Mutex::new(Inner {
                user,
                pass_hash,
                sessions: HashMap::new(),
                default_pw,
                fails: 0,
                locked_until: None,
            }),
            seed: RandomState::new(),
            ttl,
        })
    }

    /// 当前会话有效期（`None` = 永不过期）；登录时算 Cookie 的 Max-Age 用
    pub fn session_ttl(&self) -> Option<Duration> {
        self.ttl
    }

    /// 当前账户名（页面显示用）
    pub fn user(&self) -> String {
        self.lock().user.clone()
    }

    /// 是否还挂着出厂默认密码
    pub fn uses_default_password(&self) -> bool {
        self.lock().default_pw
    }

    /// 校验账户 + 密码；成功则发一个令牌
    ///
    /// v0.8.3：连错 `MAX_FAILS` 次锁定 `LOCK_FOR`（防在线爆破）；会话表按"最久未动"淘汰，
    /// 保证"永不过期"模式下也不会无限增长。
    pub fn login(&self, user: &str, pass: &str) -> Option<String> {
        // 锁定窗口内直接拒绝：连哈希都不算，省 CPU（也是爆破最贵的那一步）
        {
            let g = self.lock();
            if let Some(until) = g.locked_until {
                if Instant::now() < until {
                    return None;
                }
            }
        }
        // 哈希验证要 60ms，先比账户名（不用锁那么久也顺手挡掉错账户的暴力猜）
        let (u, h) = {
            let g = self.lock();
            (g.user.clone(), g.pass_hash.clone())
        };
        if u != user.trim() || !hashpass::verify_password(&h, pass) {
            let mut g = self.lock();
            g.fails = g.fails.saturating_add(1);
            if g.fails >= MAX_FAILS {
                g.fails = 0;
                g.locked_until = Some(Instant::now() + LOCK_FOR);
                warn!("登录连续失败 {} 次，锁定 {} 秒", MAX_FAILS, LOCK_FOR.as_secs());
            }
            return None;
        }
        let mut g = self.lock();
        g.fails = 0;
        g.locked_until = None;
        // 顺手清掉过期令牌，免得一个长跑进程攒一堆（永不过期时没什么可清的）
        let now = Instant::now();
        if let Some(ttl) = self.ttl {
            g.sessions.retain(|_, at| now.duration_since(*at) < ttl);
        }
        // 无论是否过期模式，都按"最久未动"淘汰，保证会话表有上界
        while g.sessions.len() >= MAX_SESSIONS {
            let Some(oldest) = g
                .sessions
                .iter()
                .min_by_key(|(_, at)| **at)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            g.sessions.remove(&oldest);
        }
        let token = self.new_token();
        g.sessions.insert(token.clone(), now);
        Some(token)
    }

    /// 令牌是否有效（有效则顺延过期时间；`Web会话时长 = 0` 时永不过期）
    pub fn valid(&self, token: &str) -> bool {
        if token.is_empty() {
            return false;
        }
        let mut g = self.lock();
        // 永不过期：只要在表里就算有效，也不需要顺延
        let Some(ttl) = self.ttl else {
            return g.sessions.contains_key(token);
        };
        match g.sessions.get(token).copied() {
            Some(at) if at.elapsed() < ttl => {
                g.sessions.insert(token.to_string(), Instant::now());
                true
            }
            Some(_) => {
                g.sessions.remove(token);
                false
            }
            None => false,
        }
    }

    /// 注销一个令牌（登出）
    pub fn logout(&self, token: &str) {
        self.lock().sessions.remove(token);
    }

    /// 改密码：**必须带正确的原密码**
    ///
    /// 返回**新密码的哈希串**（调用方原样写进 config.ini 的 `Web密码`，
    /// 明文不落盘、也不出这个函数）；校验失败返回中文原因。
    /// 改完把**所有旧会话踢掉**（包括自己这次），页面会跳回登录页重新登——
    /// 比"改了密码但别的浏览器还开着"安全得多。
    pub fn change_password(&self, old: &str, new: &str) -> Result<String, String> {
        let new = new.trim();
        if new.is_empty() {
            return Err("新密码不能为空".to_string());
        }
        if new.chars().count() > 64 {
            return Err("新密码最长 64 个字符".to_string());
        }
        // 记下校验时用的是哪一份哈希：第二次加锁要求它没变过（并发改密的 CAS）
        let checked = {
            let g = self.lock();
            if !hashpass::verify_password(&g.pass_hash, old) {
                return Err("原密码不对".to_string());
            }
            if old == new {
                return Err("新密码和原密码一样，没有修改".to_string());
            }
            g.pass_hash.clone()
        };
        let fresh = hashpass::hash_password(new);
        {
            let mut g = self.lock();
            // 哈希计算要 60ms，这段时间锁是放开的：如果别人抢先改过密码，
            // 这里必须明确失败，而不是把对方的修改静默覆盖掉
            if g.pass_hash != checked {
                return Err("密码刚刚被别处修改过，请重新登录后再改".to_string());
            }
            g.pass_hash = fresh.clone();
            g.default_pw = false;
            g.sessions.clear();
            // 改密成功顺手解除登录锁定（否则刚改完还得等 60 秒才能登）
            g.fails = 0;
            g.locked_until = None;
        }
        Ok(fresh)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        match self.inner.lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        }
    }

    /// 32 位十六进制令牌
    fn new_token(&self) -> String {
        let mut h = self.seed.build_hasher();
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        h.write_u128(n);
        h.write_u32(std::process::id());
        // 再混一次随机种子：同样的纳秒两次调用几乎不可能，但多一层不亏
        let mut h2 = self.seed.build_hasher();
        h2.write_u64(h.finish());
        h2.write_u32(0x5eed_7a11);
        format!("{:016x}{:016x}", h.finish(), h2.finish())
    }
}

fn trim_or(raw: &str, def: &str) -> String {
    let t = raw.trim();
    if t.is_empty() {
        def.to_string()
    } else {
        t.to_string()
    }
}

/// 从 Cookie 头里找出会话令牌
pub fn cookie_token(cookie_header: Option<&str>) -> String {
    let Some(raw) = cookie_header else {
        return String::new();
    };
    for part in raw.split(';') {
        let part = part.trim();
        if let Some(v) = part.strip_prefix("s7gw_sess=") {
            return v.trim().to_string();
        }
    }
    String::new()
}

/// 生成 `Set-Cookie`：HttpOnly（JS 读不到，防 XSS 偷令牌）+ SameSite=Lax
///
/// `ttl` 为 `None`（永不过期）时给 10 年的 Max-Age——注意浏览器自己仍可能
/// 在关浏览器/隐私窗口时清掉它，那是浏览器行为，服务端已不做失效判断。
pub fn set_cookie(token: &str, ttl: Option<Duration>) -> String {
    let max_age = match ttl {
        Some(d) => d.as_secs(),
        None => COOKIE_MAX_AGE_FOREVER,
    };
    format!("s7gw_sess={token}; Path=/; HttpOnly; SameSite=Lax; Max-Age={max_age}")
}

/// 清掉 Cookie（登出）
pub fn clear_cookie() -> String {
    "s7gw_sess=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_and_session() {
        let a = WebAuth::new("admin", "admin"); // 明文入参 = 老配置
        assert!(a.uses_default_password());
        assert!(a.login("admin", "wrong").is_none());
        let t = a.login("admin", "admin").expect("默认账户能登");
        assert!(a.valid(&t));
        assert!(!a.valid("deadbeef"));
        a.logout(&t);
        assert!(!a.valid(&t));
    }

    #[test]
    fn change_password_requires_old() {
        let a = WebAuth::new("", "");
        assert!(a.change_password("nope", "newpass").is_err());
        let t = a.login("admin", "admin").unwrap();
        let stored = a.change_password("admin", "newpass").expect("原密码对就能改");
        // 返回的是哈希，不是明文
        assert!(hashpass::is_hash(&stored));
        assert!(!stored.contains("newpass"));
        // 改完所有旧会话失效
        assert!(!a.valid(&t));
        assert!(a.login("admin", "admin").is_none());
        assert!(a.login("admin", "newpass").is_some());
        // 用这个哈希重新起一个实例（模拟重启）：新密码能登、老密码不能
        let b = WebAuth::new("admin", &stored);
        assert!(b.login("admin", "newpass").is_some());
        assert!(b.login("admin", "admin").is_none());
        assert!(!b.uses_default_password());
    }

    #[test]
    fn hash_config_keeps_default_flag() {
        // 老配置是明文 admin → 自动哈希后仍要认得"这是默认密码"
        let h = hashpass::hash_password(DEFAULT_PASS);
        let a = WebAuth::new("admin", &h);
        assert!(a.uses_default_password(), "admin 的哈希要认出是默认密码");
        // 自定义密码的哈希不算默认
        let h2 = hashpass::hash_password("Strong#2026");
        let b = WebAuth::new("admin", &h2);
        assert!(!b.uses_default_password());
    }

    #[test]
    fn cookie_parse() {
        assert_eq!(cookie_token(Some("a=1; s7gw_sess=abc; b=2")), "abc");
        assert_eq!(cookie_token(None), "");
    }

    #[test]
    fn ttl_configurable() {
        // 永不过期：登录后一直有效，也不带 Max-Age 有效期限制
        let a = WebAuth::with_ttl("admin", "admin", None);
        assert!(a.session_ttl().is_none());
        let t = a.login("admin", "admin").unwrap();
        assert!(a.valid(&t));
        assert!(set_cookie(&t, None).contains(&format!("Max-Age={COOKIE_MAX_AGE_FOREVER}")));

        // 极短有效期：睡一下就过期
        let b = WebAuth::with_ttl("admin", "admin", Some(Duration::from_millis(1)));
        let t2 = b.login("admin", "admin").unwrap();
        std::thread::sleep(Duration::from_millis(5));
        assert!(!b.valid(&t2));

        // 默认构造仍是 12 小时
        let c = WebAuth::new("admin", "admin");
        assert_eq!(c.session_ttl(), Some(SESSION_TTL));
        let t3 = c.login("admin", "admin").unwrap();
        assert!(set_cookie(&t3, c.session_ttl()).contains(&format!("Max-Age={}", 12 * 3600)));
    }
}
