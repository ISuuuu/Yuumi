//! 腾讯国服 SGP 公共工具
//!
//! 战绩查询、观战、TFT 战绩等模块共用的大区白名单、SGP base 构造，
//! 以及进程级复用的 SGP HTTP 客户端与带 30 分钟 TTL 的 accessToken 缓存。

use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

/// 腾讯大区白名单（SGP 仅在这些大区可用）
pub const TENCENT_SERVERS: &[&str] = &[
    "hn1", "hn10", "bgp2", "tj100", "cq100", "gz100", "nj100", "tj101",
];

/// 需要 k8s-sgp 子域名的特殊大区
pub const K8S_SGP_SERVERS: &[&str] = &["hn1", "hn10", "bgp2"];

/// SGP 单次请求超时
pub const SGP_TIMEOUT: Duration = Duration::from_secs(15);

/// accessToken 缓存有效期：30 分钟（token 实际约 1 小时过期，留出安全裕量）
pub const SGP_TOKEN_TTL: Duration = Duration::from_secs(30 * 60);

/// LCU 不可用时沿用缓存 accessToken 的最小剩余有效期（为请求在途时间留裕量）
const SGP_TOKEN_EXPIRY_MARGIN: Duration = Duration::from_secs(60);

/// SGP 请求使用的 UA（与旧版保持一致）
pub const SGP_USER_AGENT: &str = "RiotClient/78.0.1.1352 (Windows;10;co;red)";

/// 判断大区是否为腾讯国服（SGP 可用），入参为小写的大区标识
pub fn is_tencent_server(server_lower: &str) -> bool {
    TENCENT_SERVERS.contains(&server_lower)
}

/// 构建 SGP base URL，入参为小写的大区标识
pub fn sgp_base_url(server_lower: &str) -> String {
    if K8S_SGP_SERVERS.contains(&server_lower) {
        format!("https://{}-k8s-sgp.lol.qq.com:21019", server_lower)
    } else {
        format!("https://{}-sgp.lol.qq.com:21019", server_lower)
    }
}

/// 获取进程级复用的外网 SGP HTTP 客户端（正常校验 TLS 证书 + 不走代理 + 超时）
pub fn get_sgp_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .no_proxy()
            .user_agent(SGP_USER_AGENT)
            .timeout(SGP_TIMEOUT)
            .build()
            .unwrap_or_else(|_| reqwest::Client::new())
    })
}

/// 专用于访问本地 LCU 端口获取 token 的客户端（允许自签证书 + 不走代理）
fn get_local_lcu_token_client() -> &'static reqwest::Client {
    static LOCAL_CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    LOCAL_CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .danger_accept_invalid_certs(true)
            .no_proxy()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new())
    })
}

/// accessToken 缓存条目（绑定 LCU 端口，LCU 重启端口变化即失效）
struct SgpTokenCache {
    port: u16,
    token: String,
    fetched_at: Instant,
}

static SGP_TOKEN_CACHE: OnceLock<Mutex<Option<SgpTokenCache>>> = OnceLock::new();

/// 获取 SGP 鉴权用 accessToken（/entitlements/v1/token 的 accessToken 字段）。
/// 结果按 LCU 端口缓存 30 分钟，避免每次 SGP 请求都重复获取；
/// LCU 不可用时沿用缓存中按 JWT exp 仍未过期的令牌。
pub async fn get_sgp_token(port: u16, auth: &str) -> Result<String, String> {
    get_sgp_token_impl(port, auth, false).await
}

/// 强制刷新并获取最新的 SGP accessToken（当遇到 401 时重试用）
pub async fn get_sgp_token_force_refresh(port: u16, auth: &str) -> Result<String, String> {
    get_sgp_token_impl(port, auth, true).await
}

async fn get_sgp_token_impl(port: u16, auth: &str, force_refresh: bool) -> Result<String, String> {
    let cache = SGP_TOKEN_CACHE.get_or_init(|| Mutex::new(None));

    // 非强制刷新时命中缓存则直接复用（锁仅短暂持有，不在 await 期间持有）
    if !force_refresh {
        let guard = cache
            .lock()
            .map_err(|e| format!("SGP token 缓存锁异常: {}", e))?;
        if let Some(entry) = guard.as_ref() {
            if entry.port == port && entry.fetched_at.elapsed() < SGP_TOKEN_TTL {
                return Ok(entry.token.clone());
            }
        }
    }

    let token = match fetch_access_token_from_lcu(port, auth).await {
        Ok(token) => token,
        Err(e) => {
            // LCU 不可用（客户端开启了「在游戏期间关闭客户端」）：缓存令牌按 JWT exp
            // 仍未过期则继续沿用，客户端回来后会按常规流程重新获取
            if should_reuse_cached_token(force_refresh, &e) {
                if let Some(cached) = reusable_cached_token(port, SystemTime::now()) {
                    log::info!(
                        "[SGP] LCU 不可用，沿用未过期的缓存 accessToken: {}",
                        e.message()
                    );
                    return Ok(cached);
                }
            }
            return Err(e.message().to_string());
        }
    };

    if let Ok(mut guard) = cache.lock() {
        *guard = Some(SgpTokenCache {
            port,
            token: token.clone(),
            fetched_at: Instant::now(),
        });
    }

    Ok(token)
}

/// 向本地 LCU 换取 accessToken 失败的原因
#[derive(Debug)]
enum LcuTokenError {
    /// LCU 进程不可达或无响应（客户端开启了「在游戏期间关闭客户端」等）
    Unreachable(String),
    /// LCU 有响应，但返回错误状态或异常载荷
    Rejected(String),
}

impl LcuTokenError {
    fn message(&self) -> &str {
        match self {
            LcuTokenError::Unreachable(message) | LcuTokenError::Rejected(message) => message,
        }
    }
}

/// 换取失败后是否允许沿用缓存中的 accessToken：仅非强制刷新且 LCU 不可达时允许。
/// 强制刷新意味着当前令牌已被 SGP 拒绝；LCU 有响应时的失败也不能证明旧令牌仍然有效
fn should_reuse_cached_token(force_refresh: bool, error: &LcuTokenError) -> bool {
    !force_refresh && matches!(error, LcuTokenError::Unreachable(_))
}

/// 向本地 LCU 换取 SGP 鉴权用 accessToken（/entitlements/v1/token 的 accessToken 字段）
async fn fetch_access_token_from_lcu(port: u16, auth: &str) -> Result<String, LcuTokenError> {
    let token_url = format!("https://127.0.0.1:{}/entitlements/v1/token", port);
    let token_resp = get_local_lcu_token_client()
        .get(&token_url)
        .header("Authorization", auth)
        .send()
        .await
        .map_err(|e| {
            let message = format!("获取 SGP token 失败: {}", e);
            // 连接被拒 / 中断或等不到响应：LCU 进程大概率已退出；其余发送失败按 LCU 侧异常处理
            if e.is_connect() || e.is_timeout() {
                LcuTokenError::Unreachable(message)
            } else {
                LcuTokenError::Rejected(message)
            }
        })?;

    if !token_resp.status().is_success() {
        return Err(LcuTokenError::Rejected(format!(
            "获取 SGP token 失败: HTTP {}",
            token_resp.status().as_u16()
        )));
    }

    let token_data: serde_json::Value = token_resp
        .json()
        .await
        .map_err(|e| LcuTokenError::Rejected(format!("解析 SGP token 失败: {}", e)))?;
    token_data
        .get("accessToken")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .ok_or_else(|| LcuTokenError::Rejected("SGP token 数据中缺少 accessToken".to_string()))
}

/// LCU 不可用时可继续沿用的缓存令牌
fn reusable_cached_token(port: u16, now: SystemTime) -> Option<String> {
    let cache = SGP_TOKEN_CACHE.get()?;
    let guard = cache.lock().ok()?;
    reusable_token(guard.as_ref(), port, now)
}

/// 缓存令牌须属于同一 LCU 端口，且按 JWT exp 距过期仍有裕量，才允许在 LCU 不可用时沿用
fn reusable_token(entry: Option<&SgpTokenCache>, port: u16, now: SystemTime) -> Option<String> {
    let entry = entry?;
    (entry.port == port && token_unexpired_at(&entry.token, now)).then(|| entry.token.clone())
}

/// 令牌按 JWT exp 距过期是否仍有裕量；不是带 exp 的合法 JWT 时视为不可沿用
fn token_unexpired_at(token: &str, now: SystemTime) -> bool {
    jwt_expiry(token)
        .and_then(|exp| exp.checked_sub(SGP_TOKEN_EXPIRY_MARGIN))
        .is_some_and(|deadline| now <= deadline)
}

/// 解析 accessToken（JWT）载荷中的过期时刻；不是带 exp 的合法 JWT 时返回 None
fn jwt_expiry(token: &str) -> Option<SystemTime> {
    use base64::Engine;

    let payload = token.split('.').nth(1)?.trim_end_matches('=');
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(payload))
        .ok()?;
    let exp = serde_json::from_slice::<serde_json::Value>(&bytes)
        .ok()?
        .get("exp")?
        .as_u64()?;
    SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(exp))
}

/// 仅 SGP 模式（LCU 确认已不可用时）直接读取缓存中按 JWT exp 仍未过期的令牌，
/// 绝不尝试连接已关闭的 127.0.0.1 端口（避免 Windows 回环端口 1~2s 拒连/10s 超时）
pub fn get_cached_sgp_token(port: u16) -> Result<String, String> {
    reusable_cached_token(port, SystemTime::now())
        .ok_or_else(|| "SGP 缓存令牌不可用或已过期".to_string())
}

/// 由 LCU WebSocket `/entitlements/v1/token` 推送实时刷新 SGP accessToken 缓存
pub fn update_sgp_token_cache(port: u16, token: String) {
    if token.trim().is_empty() {
        return;
    }
    let cache = SGP_TOKEN_CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = cache.lock() {
        *guard = Some(SgpTokenCache {
            port,
            token,
            fetched_at: Instant::now(),
        });
    }
}

/// 清空 SGP token 缓存（LCU 连接/断开时调用，防止使用失效 token）
pub fn clear_sgp_token_cache() {
    if let Some(cache) = SGP_TOKEN_CACHE.get() {
        if let Ok(mut guard) = cache.lock() {
            *guard = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;

    #[test]
    fn tencent_server_check_and_url_generation() {
        assert!(is_tencent_server("hn1"));
        assert!(is_tencent_server("bgp2"));
        assert!(is_tencent_server("tj100"));
        assert!(!is_tencent_server("na1"));
        assert!(!is_tencent_server("kr"));

        assert_eq!(sgp_base_url("hn1"), "https://hn1-k8s-sgp.lol.qq.com:21019");
        assert_eq!(
            sgp_base_url("bgp2"),
            "https://bgp2-k8s-sgp.lol.qq.com:21019"
        );
        assert_eq!(sgp_base_url("tj100"), "https://tj100-sgp.lol.qq.com:21019");
    }

    /// 构造仅载荷可解析的假 JWT（签名不参与校验）
    fn fake_jwt(exp: SystemTime) -> String {
        let payload = format!(
            r#"{{"sub":"x","iat":0,"exp":{}}}"#,
            exp.duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_secs()
        );
        format!(
            "eyJhbGciOiJSUzI1NiJ9.{}.sig",
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload)
        )
    }

    /// 当前时刻起 `secs` 秒后的整秒时间点（JWT exp 只精确到秒）
    fn secs_from_now(secs: u64) -> SystemTime {
        let now_secs = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        SystemTime::UNIX_EPOCH + Duration::from_secs(now_secs + secs)
    }

    #[test]
    fn cached_token_is_reused_only_when_lcu_unreachable_and_not_forced() {
        let unreachable = LcuTokenError::Unreachable("获取 SGP token 失败: 连接被拒".to_string());
        let rejected = LcuTokenError::Rejected("获取 SGP token 失败: HTTP 401".to_string());

        // LCU 不可达时的常规获取：允许沿用
        assert!(should_reuse_cached_token(false, &unreachable));
        // 强制刷新（令牌已被 SGP 拒绝）、或 LCU 有响应的失败：不得沿用
        assert!(!should_reuse_cached_token(true, &unreachable));
        assert!(!should_reuse_cached_token(false, &rejected));
        assert!(!should_reuse_cached_token(true, &rejected));
    }

    #[test]
    fn jwt_expiry_reads_exp_and_rejects_non_jwt() {
        let exp = secs_from_now(600);
        let token = fake_jwt(exp);
        assert_eq!(jwt_expiry(&token), Some(exp));
        assert_eq!(jwt_expiry("not-a-jwt"), None);
        // 载荷合法但没有 exp 字段
        let no_exp = format!(
            "header.{}.sig",
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(r#"{"sub":"x"}"#)
        );
        assert_eq!(jwt_expiry(&no_exp), None);
    }

    #[test]
    fn cached_token_is_reusable_only_while_jwt_unexpired() {
        let now = SystemTime::now();
        let entry = |port: u16, token: &str| SgpTokenCache {
            port,
            token: token.to_string(),
            fetched_at: Instant::now(),
        };
        let live = fake_jwt(secs_from_now(600));

        // 同端口 + 距过期有裕量：可沿用
        assert_eq!(
            reusable_token(Some(&entry(54321, &live)), 54321, now),
            Some(live.clone())
        );
        // 缓存为空 / 端口不同：不可沿用
        assert_eq!(reusable_token(None, 54321, now), None);
        assert_eq!(reusable_token(Some(&entry(54321, &live)), 54322, now), None);
        // 距过期不足裕量、已过期、不是合法 JWT：均不可沿用
        let almost_expired = fake_jwt(now + SGP_TOKEN_EXPIRY_MARGIN - Duration::from_secs(1));
        assert_eq!(
            reusable_token(Some(&entry(54321, &almost_expired)), 54321, now),
            None
        );
        let expired = fake_jwt(now - Duration::from_secs(1));
        assert_eq!(
            reusable_token(Some(&entry(54321, &expired)), 54321, now),
            None
        );
        assert_eq!(
            reusable_token(Some(&entry(54321, "opaque")), 54321, now),
            None
        );
    }

    /// get_cached_sgp_token / update_sgp_token_cache 读写进程级 SGP_TOKEN_CACHE，
    /// 测试并行时必须串行
    static CACHE_TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn cached_sgp_token_is_readable_only_when_unexpired_for_same_port() {
        let _guard = CACHE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear_sgp_token_cache();

        // 空缓存
        assert_eq!(
            get_cached_sgp_token(54321),
            Err("SGP 缓存令牌不可用或已过期".to_string())
        );
        // 令牌已按 JWT exp 过期
        update_sgp_token_cache(54321, fake_jwt(SystemTime::now() - Duration::from_secs(1)));
        assert!(get_cached_sgp_token(54321).is_err());
        // 令牌未过期，但 LCU 端口不同
        let live = fake_jwt(secs_from_now(600));
        update_sgp_token_cache(54321, live.clone());
        assert!(get_cached_sgp_token(54322).is_err());
        // 令牌未过期且端口一致
        assert_eq!(get_cached_sgp_token(54321), Ok(live));

        clear_sgp_token_cache();
    }

    #[test]
    fn update_sgp_token_cache_applies_immediately_and_ignores_blank_token() {
        let _guard = CACHE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear_sgp_token_cache();

        let live = fake_jwt(secs_from_now(600));
        update_sgp_token_cache(54321, live.clone());
        assert_eq!(get_cached_sgp_token(54321), Ok(live.clone()));

        // 空白令牌不覆盖已有缓存
        update_sgp_token_cache(54321, " \n ".to_string());
        assert_eq!(get_cached_sgp_token(54321), Ok(live));
        // 空白令牌也不会写入空缓存
        update_sgp_token_cache(54322, String::new());
        assert!(get_cached_sgp_token(54322).is_err());

        // 新推送的令牌覆盖旧令牌
        let renewed = fake_jwt(secs_from_now(1200));
        update_sgp_token_cache(54321, renewed.clone());
        assert_eq!(get_cached_sgp_token(54321), Ok(renewed));

        clear_sgp_token_cache();
    }
}
