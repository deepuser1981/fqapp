//! 登录态会话（account 取流门用）。
//!
//! 只保存三样东西：网页会话 Cookie、登录设备的 device_id / install_id / cdid。
//! 由「书架采集 / 历史同步」这两条已经收 Cookie 的路径 bind 进来——它们本来
//! 就是用户登录后才会走到的入口，因此不需要新增 UI。
//!
//! 进程内单例，**不落盘**：重启即失效，下次登录重新 bind。这样磁盘上不会多出
//! 一份会话凭据（对齐 `account_history.rs` 的「不持久化 cookie」约束）。

use std::sync::{Arc, Mutex, OnceLock};

/// 一条登录态会话。
#[derive(Debug, Clone)]
pub(crate) struct AccountSession {
    /// 网页会话 Cookie（`sessionid=…; sid_tt=…` 形态）。
    pub cookie: String,
    /// 登录设备三元组；缺项时用设备池里的匿名设备补齐。
    pub device_id: String,
    pub install_id: String,
    pub cdid: String,
}

static SESSION: OnceLock<Mutex<Option<Arc<AccountSession>>>> = OnceLock::new();

fn slot() -> &'static Mutex<Option<Arc<AccountSession>>> {
    SESSION.get_or_init(|| Mutex::new(None))
}

/// Cookie 里必须含一个未登录用户标识，否则账号门没有意义。
fn has_session_cookie(cookie: &str) -> bool {
    cookie.split(';').any(|part| {
        part.trim()
            .split_once('=')
            .is_some_and(|(key, value)| {
                matches!(key, "sessionid" | "sessionid_ss" | "sid_tt") && !value.is_empty()
            })
    })
}

/// 绑定/刷新登录态。`cookie` 非法时返回 false 并保持原会话不变。
pub(crate) fn bind(
    cookie: &str,
    device_id: Option<&str>,
    install_id: Option<&str>,
    cdid: Option<&str>,
) -> bool {
    let cookie = cookie.trim();
    if cookie.is_empty()
        || cookie.len() > 12 * 1024
        || !cookie.bytes().all(|b| (0x20..=0x7e).contains(&b))
        || !has_session_cookie(cookie)
    {
        return false;
    }
    // 设备三元组允许为空：调用方可能只有网页 Cookie，取流时用设备池补。
    let session = Arc::new(AccountSession {
        cookie: cookie.to_string(),
        device_id: device_id.unwrap_or("").trim().to_string(),
        install_id: install_id.unwrap_or("").trim().to_string(),
        cdid: cdid.unwrap_or("").trim().to_string(),
    });
    if let Ok(mut guard) = slot().lock() {
        *guard = Some(session);
        return true;
    }
    false
}

/// 当前登录态；未登录返回 None。
pub(crate) fn current() -> Option<Arc<AccountSession>> {
    slot().lock().ok().and_then(|guard| guard.clone())
}

/// 退出登录。
pub(crate) fn clear() {
    if let Ok(mut guard) = slot().lock() {
        *guard = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_cookie_without_session_id() {
        assert!(!bind("ttwid=abc; odin_tt=def", None, None, None));
    }

    #[test]
    fn accepts_and_clears_session() {
        assert!(bind(
            "sessionid=deadbeef; sid_tt=deadbeef",
            Some("111"),
            Some("222"),
            Some("cdid-1")
        ));
        let session = current().expect("session");
        assert_eq!(session.device_id, "111");
        assert_eq!(session.install_id, "222");
        clear();
        assert!(current().is_none());
    }
}
