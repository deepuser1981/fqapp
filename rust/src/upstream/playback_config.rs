//! 远端取流动态配置（移植自 Amor5207/lvguo-tv `web/internal/lvguoplay/config.go`）。
//!
//! 上游（番茄/红果）会周期性调整取流网关的路由与签名参数。绿果 TV 通过
//! `https://update.pengfei.ink/api/v1/playback-config` 每 5 分钟拉取一次配置，
//! 让客户端无需发版即可跟上规则变化。本模块复刻这套机制：
//!
//! - GET + `Cache-Control: no-cache`，4s 超时，禁重定向，16KiB 上限；
//! - 强校验（schema/revision/routes/endpoint/host/path 白名单）；
//! - Revision 单调递增，旧配置一律拒绝；
//! - 原子落盘 `<data_dir>/playback-config-v1.json`（tmp + rename）；
//! - 进程内 RwLock 缓存；失败时保留上一份可用配置（fail-safe）。
//!
//! 只保存路由与参数，不保存任何身份、地址、请求正文或响应字节。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::RwLock;

/// 远端配置地址（与绿果 v2.0.11 一致）。
pub(crate) const PLAYBACK_CONFIG_URL: &str =
    "https://update.pengfei.ink/api/v1/playback-config";
/// 单次拉取超时。
const FETCH_TIMEOUT: Duration = Duration::from_secs(4);
/// 响应体上限（绿果用 16385 做 LimitReader 截断判定）。
const MAX_CONFIG_BYTES: usize = 16 * 1024;
/// 刷新周期。
pub(crate) const REFRESH_INTERVAL: Duration = Duration::from_secs(5 * 60);
/// 落盘文件名。
const CACHE_FILE: &str = "playback-config-v1.json";

/// 允许的线路名（与绿果 routes 校验一致）。
pub(crate) const ROUTE_DYNAMIC: &str = "dynamic";
pub(crate) const ROUTE_VIDEOTAB: &str = "videotab";
pub(crate) const ROUTE_LEGACY: &str = "legacy";
pub(crate) const ROUTE_SINGLE: &str = "single";

/// 一条线路的参数（legacy / single）。
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) struct PlaybackRouteConfig {
    #[serde(default)]
    pub endpoint: String,
    #[serde(default)]
    pub dr_scene: String,
    #[serde(default)]
    pub device_level: i32,
    #[serde(default)]
    pub video_platform: i32,
    /// 绿果里是指针 bool（必须存在）；这里用 Option 表达"缺失即非法"。
    #[serde(default)]
    pub need_all: Option<bool>,
}

/// 一个具名 API 的端点策略（detail/rank/comments 等）。
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) struct ApiEndpointConfig {
    #[serde(default)]
    pub method: String,
    #[serde(default)]
    pub host: String,
    #[serde(default)]
    pub backup_host: String,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub sign: String,
    #[serde(default)]
    pub query: HashMap<String, String>,
    #[serde(default)]
    pub body: serde_json::Value,
}

/// 完整取流配置。
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) struct PlaybackConfig {
    #[serde(default)]
    pub schema: i32,
    #[serde(default)]
    pub revision: i64,
    #[serde(default)]
    pub routes: Vec<String>,
    #[serde(default)]
    pub dynamic: PlaybackRouteConfig,
    #[serde(default)]
    pub legacy: PlaybackRouteConfig,
    #[serde(default)]
    pub single: PlaybackRouteConfig,
    #[serde(default)]
    pub videotab: PlaybackRouteConfig,
    #[serde(default)]
    pub apis: HashMap<String, ApiEndpointConfig>,
}

impl Default for PlaybackConfig {
    fn default() -> Self {
        let yes = Some(true);
        Self {
            schema: 1,
            revision: 0, // 与绿果内置默认一致；远端 revision>0 即覆盖
            routes: vec![
                ROUTE_DYNAMIC.to_string(),
                ROUTE_VIDEOTAB.to_string(),
                ROUTE_LEGACY.to_string(),
            ],
            dynamic: PlaybackRouteConfig {
                endpoint: String::new(),
                dr_scene: "default".to_string(),
                device_level: 1,
                video_platform: 1024,
                need_all: yes,
            },
            legacy: PlaybackRouteConfig {
                endpoint: String::new(),
                dr_scene: String::new(),
                device_level: 1,
                video_platform: 1024,
                need_all: yes,
            },
            single: PlaybackRouteConfig {
                endpoint: String::new(),
                dr_scene: String::new(),
                device_level: 0,
                video_platform: 3,
                need_all: yes,
            },
            videotab: PlaybackRouteConfig {
                endpoint: String::new(),
                dr_scene: String::new(),
                device_level: 1,
                video_platform: 1024,
                need_all: yes,
            },
            apis: HashMap::new(),
        }
    }
}

// ---- 校验（对齐 config.go:89-200） ----

fn valid_api_host(host: &str) -> bool {
    let h = host.trim().to_ascii_lowercase();
    if h.is_empty() || h.chars().any(|c| matches!(c, '/' | ':' | '?' | '#' | '@' | '\\' | ' ' | '\t' | '\r' | '\n')) {
        return false;
    }
    (h.ends_with(".fqnovel.com") && h != ".fqnovel.com")
        || (h.ends_with(".snssdk.com") && h != ".snssdk.com")
}

fn valid_api_path(path: &str) -> bool {
    if path.len() < 2 || path.len() > 160 || !path.starts_with('/') || path.contains("..") {
        return false;
    }
    !path.chars().any(|c| matches!(c, '?' | '#' | '\\' | ' ' | '\t' | '\r' | '\n'))
}

fn valid_playback_endpoint(raw: &str, expected_path: &str) -> bool {
    // 绿果用 url.Parse 严格校验：https、无 userinfo、无 query/fragment、无显式端口、host 后缀白名单。
    let rest = match raw.strip_prefix("https://") {
        Some(v) => v,
        None => return false,
    };
    if rest.contains('@') || rest.contains('?') || rest.contains('#') {
        return false;
    }
    let (host, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, ""),
    };
    if host.is_empty() || !host.ends_with(".fqnovel.com") || host == ".fqnovel.com" {
        return false;
    }
    // 显式端口（host 里带冒号）拒绝。
    if host.contains(':') {
        return false;
    }
    let path_ok = path == expected_path
        || (expected_path == "/novel/player/multi_video_model/player/v1/"
            && path == "/novel/player/multi_video_model/v1/");
    path_ok
}

impl PlaybackConfig {
    /// 校验配置合法性；非法返回人类可读原因（会记录到诊断日志，不含敏感信息）。
    pub(crate) fn validate(&self) -> Result<(), String> {
        if self.schema != 1 {
            return Err("配置 schema 不是 1".to_string());
        }
        if self.revision < 0 {
            return Err("配置 revision 为负".to_string());
        }
        if self.routes.is_empty() || self.routes.len() > 4 {
            return Err("routes 数量非法".to_string());
        }
        let mut seen = std::collections::HashSet::new();
        for r in &self.routes {
            if !matches!(r.as_str(), ROUTE_DYNAMIC | ROUTE_VIDEOTAB | ROUTE_LEGACY | ROUTE_SINGLE) {
                return Err(format!("未知线路: {r}"));
            }
            if !seen.insert(r) {
                return Err(format!("线路重复: {r}"));
            }
        }
        if self.need_all_missing() {
            return Err("legacy/single 缺少 need_all".to_string());
        }
        if self.legacy.device_level < 0 || self.legacy.device_level > 5 {
            return Err("legacy.device_level 越界".to_string());
        }
        if !(1..=10000).contains(&self.legacy.video_platform) {
            return Err("legacy.video_platform 越界".to_string());
        }
        if !(1..=10000).contains(&self.single.video_platform) {
            return Err("single.video_platform 越界".to_string());
        }
        for (name, api) in &self.apis {
            let m = api.method.trim().to_ascii_uppercase();
            if m != "GET" && m != "POST" {
                return Err(format!("api {name} method 非法"));
            }
            if !valid_api_host(&api.host)
                || (!api.backup_host.is_empty() && !valid_api_host(&api.backup_host))
            {
                return Err(format!("api {name} host 非法"));
            }
            if !valid_api_path(&api.path) {
                return Err(format!("api {name} path 非法"));
            }
            let sign = api.sign.trim().to_ascii_lowercase();
            if !matches!(sign.as_str(), "" | "v5" | "minireel" | "none") {
                return Err(format!("api {name} sign 非法"));
            }
        }
        Ok(())
    }

    fn need_all_missing(&self) -> bool {
        self.legacy.need_all.is_none() || self.single.need_all.is_none()
    }

    /// 取 legacy 的 need_all，缺失按 true（默认配置永远 Some）。
    pub(crate) fn legacy_need_all(&self) -> bool {
        self.legacy.need_all.unwrap_or(true)
    }

    /// dynamic 门的 dr_scene（远端 dynamic.dr_scene，缺省 default）。
    pub(crate) fn dynamic_scene(&self) -> String {
        let s = self.dynamic.dr_scene.trim();
        if s.is_empty() { "default".to_string() } else { s.to_string() }
    }
    pub(crate) fn dynamic_device_level(&self) -> i32 {
        if (0..=5).contains(&self.dynamic.device_level) { self.dynamic.device_level } else { 1 }
    }
    pub(crate) fn dynamic_video_platform(&self) -> i32 {
        if (1..=10000).contains(&self.dynamic.video_platform) { self.dynamic.video_platform } else { 1024 }
    }
    pub(crate) fn dynamic_need_all(&self) -> bool {
        self.dynamic.need_all.unwrap_or(true)
    }
    pub(crate) fn single_device_level(&self) -> i32 {
        if (0..=5).contains(&self.single.device_level) && self.single.device_level > 0 { self.single.device_level } else { 1 }
    }
    pub(crate) fn single_video_platform(&self) -> i32 {
        if (1..=10000).contains(&self.single.video_platform) { self.single.video_platform } else { 3 }
    }
    pub(crate) fn single_need_all(&self) -> bool {
        self.single.need_all.unwrap_or(true)
    }
    /// legacy 门的地址（绿果 v2.1.0 语义）。
    ///
    /// 远端 `legacy.endpoint` 非空且通过白名单时用它；否则返回 None，由调用方
    /// 回退内置 `/novel/player/multi_video_model/player/v1/`。
    /// 修复点：此前本模块只解析不消费该字段，legacy 门被写死成 dynamic 的
    /// `player/v1`，远端一旦把 legacy 切到 `/multi_video_model/v1/` 就跟不上。
    pub(crate) fn legacy_endpoint(&self) -> Option<&str> {
        let endpoint = self.legacy.endpoint.trim();
        if endpoint.is_empty() {
            return None;
        }
        valid_playback_endpoint(endpoint, "/novel/player/multi_video_model/player/v1/")
            .then_some(endpoint)
    }

    /// legacy 门的 device_level（越界回退 1）。
    pub(crate) fn legacy_device_level(&self) -> i32 {
        if (0..=5).contains(&self.legacy.device_level) {
            self.legacy.device_level
        } else {
            1
        }
    }

    /// legacy 门的 video_platform（越界回退 1024）。
    pub(crate) fn legacy_video_platform(&self) -> i32 {
        if (1..=10000).contains(&self.legacy.video_platform) {
            self.legacy.video_platform
        } else {
            1024
        }
    }
}

/// 进程级配置管理器。core 初始化时 install 一次，取流路径全局读取。
static PLAYBACK_CONFIG: OnceLock<Arc<PlaybackConfigManager>> = OnceLock::new();

/// 安装全局配置管理器并启动 5 分钟刷新循环。重复调用只保留第一次。
pub(crate) fn install_global(data_dir: &Path) -> Arc<PlaybackConfigManager> {
    if let Some(existing) = PLAYBACK_CONFIG.get() {
        return existing.clone();
    }
    let manager = Arc::new(PlaybackConfigManager::new(data_dir));
    let _ = PLAYBACK_CONFIG.set(manager.clone());
    manager.clone().spawn_refresh_loop();
    manager
}

/// 读取全局配置；尚未初始化或锁竞争时返回内置默认（fail-safe）。
///
/// 注意：取流路径运行在 tokio 运行时的 async 上下文中，绝不能调用
/// `blocking_read()`（会在 runtime 内 panic），必须用非阻塞 `try_read()`。
pub(crate) fn current() -> Arc<PlaybackConfig> {
    match PLAYBACK_CONFIG.get() {
        Some(m) => match m.current.try_read() {
            Ok(guard) => guard.clone(),
            Err(_) => Arc::new(PlaybackConfig::default()),
        },
        None => Arc::new(PlaybackConfig::default()),
    }
}

/// 配置管理器：进程内缓存 + 磁盘快照 + 周期刷新。
pub(crate) struct PlaybackConfigManager {
    current: RwLock<Arc<PlaybackConfig>>,
    cache_path: PathBuf,
}

impl PlaybackConfigManager {
    /// 构造并从磁盘加载上次成功配置（非法/缺失则用内置默认）。
    pub(crate) fn new(data_dir: &Path) -> Self {
        let cache_path = data_dir.join(CACHE_FILE);
        let initial = Self::load_from_disk(&cache_path).unwrap_or_default();
        Self {
            current: RwLock::new(Arc::new(initial)),
            cache_path,
        }
    }

    fn load_from_disk(path: &Path) -> Option<PlaybackConfig> {
        let bytes = std::fs::read(path).ok()?;
        if bytes.len() > MAX_CONFIG_BYTES {
            return None;
        }
        let cfg: PlaybackConfig = serde_json::from_slice(&bytes).ok()?;
        cfg.validate().ok()?;
        Some(cfg)
    }

    /// 当前配置快照（Arc，读锁极短）。
    pub(crate) async fn snapshot(&self) -> Arc<PlaybackConfig> {
        self.current.read().await.clone()
    }

    /// 同步版本，供非 async 上下文读取（初始化阶段）。
    pub(crate) fn snapshot_blocking(&self) -> Arc<PlaybackConfig> {
        self.current.blocking_read().clone()
    }

    /// 拉取并应用一次远端配置；成功返回 true。
    pub(crate) async fn refresh(&self) -> bool {
        let data = match fetch_config().await {
            Some(v) => v,
            None => {
                log::warn!("playback-config: fetch failed, keeping previous revision");
                return false;
            }
        };
        let cfg: PlaybackConfig = match serde_json::from_slice(&data) {
            Ok(v) => v,
            Err(e) => {
                log::warn!("playback-config: parse failed: {e}");
                return false;
            }
        };
        if let Err(e) = cfg.validate() {
            log::warn!("playback-config: validation failed: {e}");
            return false;
        }
        {
            let cur = self.current.read().await;
            if cfg.revision < cur.revision {
                log::warn!(
                    "playback-config: stale revision {} < {}, ignored",
                    cfg.revision,
                    cur.revision
                );
                return false;
            }
        }
        if !atomic_write(&self.cache_path, &data) {
            log::warn!("playback-config: persist failed, still applying in memory");
        }
        let mut cur = self.current.write().await;
        *cur = Arc::new(cfg);
        log::info!(
            "playback-config: applied revision {} routes={:?}",
            cur.revision,
            cur.routes
        );
        true
    }

    /// 后台刷新循环：首刷立即，之后每 5 分钟。
    pub(crate) fn spawn_refresh_loop(self: Arc<Self>) {
        tokio::spawn(async move {
            // 启动时立即刷新一次，不阻塞调用方。
            let _ = self.refresh().await;
            loop {
                tokio::time::sleep(REFRESH_INTERVAL).await;
                let _ = self.refresh().await;
            }
        });
    }
}

fn atomic_write(path: &Path, data: &[u8]) -> bool {
    let Some(parent) = path.parent() else { return false };
    if std::fs::create_dir_all(parent).is_err() {
        return false;
    }
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, data).is_err() {
        return false;
    }
    std::fs::rename(&tmp, path).is_ok()
}

async fn fetch_config() -> Option<Vec<u8>> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    // 统一 TLS 基线，避免 Android 上 platform-verifier 未初始化 panic。
    let client = crate::upstream::http::tls_client_builder()
        .ok()?
        .timeout(FETCH_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .ok()?;
    let resp = client
        .get(PLAYBACK_CONFIG_URL)
        .header("Cache-Control", "no-cache")
        .header("Accept", "application/json")
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let bytes = resp.bytes().await.ok()?;
    if bytes.len() > MAX_CONFIG_BYTES {
        return None;
    }
    Some(bytes.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn minimal_cfg(rev: i64) -> PlaybackConfig {
        PlaybackConfig {
            schema: 1,
            revision: rev,
            routes: vec![ROUTE_DYNAMIC.to_string(), ROUTE_LEGACY.to_string()],
            dynamic: PlaybackRouteConfig::default(),
            videotab: PlaybackRouteConfig::default(),
            legacy: PlaybackRouteConfig {
                endpoint: "https://api5-normal-sinfonlinea.fqnovel.com/novel/player/multi_video_model/player/v1/".into(),
                dr_scene: String::new(),
                device_level: 1,
                video_platform: 1024,
                need_all: Some(true),
            },
            single: PlaybackRouteConfig {
                endpoint: "https://api5-normal-sinfonlinea.fqnovel.com/novel/player/video_model/v1/".into(),
                dr_scene: String::new(),
                device_level: 0,
                video_platform: 3,
                need_all: Some(true),
            },
            apis: HashMap::new(),
        }
    }

    #[test]
    fn default_config_is_valid() {
        PlaybackConfig::default().validate().unwrap();
    }

    #[test]
    fn minimal_config_validates() {
        minimal_cfg(9).validate().unwrap();
    }

    #[test]
    fn rejects_bad_schema_and_duplicate_routes() {
        let mut c = minimal_cfg(1);
        c.schema = 2;
        assert!(c.validate().is_err());
        let mut c = minimal_cfg(1);
        c.routes.push(ROUTE_DYNAMIC.to_string());
        assert!(c.validate().is_err());
    }

    #[test]
    fn rejects_missing_need_all() {
        let mut c = minimal_cfg(1);
        c.legacy.need_all = None;
        assert!(c.validate().is_err());
    }

    #[test]
    fn host_and_endpoint_whitelist() {
        assert!(valid_api_host("api5-normal-sinfonlinea.fqnovel.com"));
        assert!(!valid_api_host("evil.com"));
        assert!(!valid_api_host("x.fqnovel.com.evil.com"));
        assert!(valid_playback_endpoint(
            "https://api5-normal-sinfonlinea.fqnovel.com/novel/player/multi_video_model/player/v1/",
            "/novel/player/multi_video_model/player/v1/"
        ));
        assert!(!valid_playback_endpoint(
            "http://api5-normal-sinfonlinea.fqnovel.com/novel/player/multi_video_model/player/v1/",
            "/novel/player/multi_video_model/player/v1/"
        ));
    }

    #[test]
    fn disk_roundtrip() {
        let dir = std::env::temp_dir().join(format!("fqapp-config-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join(CACHE_FILE);
        let cfg = minimal_cfg(7);
        let bytes = serde_json::to_vec(&cfg).unwrap();
        assert!(atomic_write(&path, &bytes));
        let loaded = PlaybackConfigManager::load_from_disk(&path).unwrap();
        assert_eq!(loaded.revision, 7);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
