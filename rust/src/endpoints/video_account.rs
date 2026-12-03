//! 账号态取流门：绿果 `web/internal/lvguo/playback_account.go`（PlaybackV2）的
//! Rust 实现。
//!
//! 与匿名 V5 门的差别：
//! - 签名走 V3 族（`crate::sign::v3::sign_v3`，含 F13 / Medusa V3 / AesV3），
//!   而不是 V5 族；
//! - 请求带登录 Cookie，设备三元组来自登录态（`upstream::account_session`）；
//! - body 里额外有 `NovelCommonParam`，路径按 dr_scene 拼。
//!
//! ## 当前状态：已实现、未真机验证
//!
//! 开发时本机海外出口不通（GitHub 与番茄域名都解析到 OpenClash fake-ip 后连
//! 不通），没法对着线上跑一次。所以这一门：
//! - 排在线路表**最后**，默认配置里本来也没有它；
//! - 未登录（没有会话）时根本不进线路表；
//! - 任何失败只返回 `Err`，由调度器落到其它门，不影响既有取流。
//!
//! 真机验证要点记在 `docs/平台笔记` 之外，这里只列判据：HTTP 200 + JSON 里
//! `code` 为 0 + 至少一档非 bytevc 的 `main_url`。

use std::time::Duration;

use tokio::time::Instant;

/// 账号线路可用的两个 host（绿果 playback_account.go 的 PLAYBACK_HOSTS）。
const ACCOUNT_HOSTS: [&str; 2] = [
    "https://api5-normal-sinfonlinea.fqnovel.com",
    "https://api5-normal-sinfonlineb.fqnovel.com",
];

/// 账号线路的客户端版本（绿果 playback_account.go 的 7.4.5.32 profile）。
const ACCOUNT_VERSION: &str = "7.4.5.32";
const ACCOUNT_VERSION_CODE: &str = "74532";
const ACCOUNT_DEVICE_TYPE: &str = "25053RT47C";
const ACCOUNT_DEVICE_BRAND: &str = "Redmi";
const ACCOUNT_ROM: &str = "BP2A.250605.031.A3";

const ACCOUNT_UA: &str = "com.phoenix.read/74532 (Linux; U; Android 16; zh_CN; 25053RT47C; Build/BP2A.250605.031.A3; Cronet/TTNetVersion:8d40f833 2026-03-03 QuicVersion:21ac1950 2025-11-18)";

/// 单 host 超时（绿果 6s）。
const ACCOUNT_HOST_TIMEOUT: Duration = Duration::from_secs(6);

/// 组装 account 线路的 body（未 gzip）。
pub(crate) fn account_playback_body(
    video_id: &str,
    need_all: bool,
    video_platform: i32,
) -> serde_json::Value {
    serde_json::json!({
        "biz_param": {
            "detail_page_version": 0,
            "device_level": 3,
            "disable_digg_stat": false,
            "disable_video_relate_book": false,
            "need_all_video_definition": need_all,
            "need_mp4_align": false,
            "use_os_player": false,
            "use_server_dns": false,
            "video_platform": video_platform,
        },
        "mixed_video_id_map": { "1004": [video_id] },
        "NovelCommonParam": {
            "app_language": "zh",
            "app_region": "CN",
            "carrier_region": "CN",
            "carrier_region_v2": "CN",
            "compliance_status": 0,
            "current_region": "CN",
            "device_dpi": 520,
            "language": "zh",
            "mcc_mnc": "46000",
            "region": "CN",
            "sys_language": "zh",
            "sys_region": "CN",
            "time_zone": "Asia/Shanghai",
            "ui_language": "zh",
            "user_language": "zh",
            "User-Agent": ACCOUNT_UA,
            "X-Xs-From-Web": false,
        },
        // 与绿果一致：端点按 dr_scene 拼，body 里也带同一个值。
        "dr_scene": "player",
    })
}

/// 账号线路的 query 参数（顺序即提交顺序，签名对其编码结果取 SM3）。
///
/// `ts` 与 `_rticket` 由 `sign_v3` 在试位循环里写入，这里不预置。
pub(crate) fn account_playback_params(
    device_id: &str,
    install_id: &str,
    cdid: &str,
) -> Vec<(String, String)> {
    let mut params: Vec<(String, String)> = [
        ("device_platform", "android"),
        ("os", "android"),
        ("ssmix", "a"),
        ("cdid", cdid),
        ("channel", "update_64"),
        ("aid", "8662"),
        ("app_name", "novelread"),
        ("version_code", ACCOUNT_VERSION_CODE),
        ("version_name", ACCOUNT_VERSION),
        ("manifest_version_code", ACCOUNT_VERSION_CODE),
        ("update_version_code", ACCOUNT_VERSION_CODE),
        ("resolution", "1280*2772"),
        ("dpi", "520"),
        ("device_type", ACCOUNT_DEVICE_TYPE),
        ("device_brand", ACCOUNT_DEVICE_BRAND),
        ("language", "zh"),
        ("os_api", "36"),
        ("os_version", "16"),
        ("ac", "wifi"),
        ("host_abi", "arm64-v8a"),
        ("dragon_device_type", "phone"),
        ("pv_player", ACCOUNT_VERSION_CODE),
        ("compliance_status", "0"),
        ("need_personal_recommend", "1"),
        ("player_so_load", "1"),
        ("is_android_pad_screen", "0"),
        ("rom_version", ACCOUNT_ROM),
        ("iid", install_id),
        ("device_id", device_id),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    params.retain(|(_, v)| !v.is_empty());
    params
}

/// 发一次账号线路取流；成功返回原始 body 字节。
pub(crate) async fn fetch_account_playback(
    video_id: &str,
    need_all: bool,
    video_platform: i32,
    deadline: tokio::time::Instant,
) -> Result<Vec<u8>, String> {
    let session = crate::upstream::account_session::current().ok_or("未登录：没有会话")?;

    // 账号线路必须用登录设备自己的三元组：绿果用登录会话的 DeviceStore，这里的
    // 三元组由绑定会话时一起传进来。缺项就直接失败（fail-open，落到其它门）。
    if session.device_id.is_empty() {
        return Err("账号取流缺少登录设备".to_string());
    }
    let (device_id, install_id, cdid) = (
        session.device_id.clone(),
        session.install_id.clone(),
        session.cdid.clone(),
    );

    let body = account_playback_body(video_id, need_all, video_platform);
    let plain =
        serde_json::to_vec(&body).map_err(|e| format!("账号取流 body 序列化失败: {e}"))?;
    let gz = crate::crypto::gzip(&plain);
    let params = account_playback_params(&device_id, &install_id, &cdid);

    let mut last = String::from("账号取流暂无可用 host");
    for host in ACCOUNT_HOSTS {
        if Instant::now() >= deadline {
            last = "账号取流超时".to_string();
            break;
        }
        let endpoint = format!("{host}/novel/player/multi_video_model/player/v1/");
        let now_ms = crate::timeutil::now_millis();
        let mut random = crate::sign::v3::rand_f64;
        let signed = match crate::sign::v3::sign_v3(
            &endpoint,
            &params,
            Some(&gz),
            &device_id,
            ACCOUNT_VERSION,
            now_ms,
            &mut random,
        ) {
            Ok(signed) => signed,
            Err(e) => {
                last = format!("账号取流签名失败: {e}");
                continue;
            }
        };

        let budget = deadline.saturating_duration_since(Instant::now());
        let timeout = ACCOUNT_HOST_TIMEOUT.min(budget.max(Duration::from_millis(200)));
        let _ = rustls::crypto::ring::default_provider().install_default();
        let built = crate::upstream::http::tls_client_builder()
            .and_then(|builder| {
                builder
                    .timeout(timeout)
                    .build()
                    .map_err(|e| format!("build account client: {e}"))
            });
        let client = match built {
            Ok(client) => client,
            Err(e) => {
                last = format!("账号取流 http client: {e}");
                continue;
            }
        };
        let mut request = client
            .post(&signed.url)
            .header("User-Agent", ACCOUNT_UA)
            .header("Content-Encoding", "gzip")
            .header("x-ss-dp", "8662")
            .header("lc", "101")
            .header("Cookie", &session.cookie)
            .body(gz.clone());
        for (key, value) in &signed.headers {
            request = request.header(key.as_str(), value.as_str());
        }
        match request.send().await {
            Ok(response) => {
                let status = response.status().as_u16();
                if status != 200 {
                    last = format!("账号取流 HTTP {status}");
                    continue;
                }
                match response.bytes().await {
                    Ok(bytes) if !bytes.is_empty() => return Ok(bytes.to_vec()),
                    Ok(_) => {
                        last = "账号取流空响应".to_string();
                        continue;
                    }
                    Err(e) => {
                        last = format!("账号取流读响应失败: {e}");
                        continue;
                    }
                }
            }
            Err(e) => {
                last = format!("账号取流请求失败: {e}");
                continue;
            }
        }
    }
    Err(last)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn body_carries_login_envelope() {
        let body = account_playback_body("123", true, 1024);
        assert_eq!(body["dr_scene"], "player");
        assert_eq!(body["mixed_video_id_map"]["1004"][0], "123");
        assert_eq!(body["biz_param"]["device_level"], 3);
        assert_eq!(body["NovelCommonParam"]["carrier_region"], "CN");
        assert!(body["NovelCommonParam"]["User-Agent"]
            .as_str()
            .unwrap()
            .starts_with("com.phoenix.read/74532"));
    }

    #[test]
    fn params_are_ordered_and_skip_empty_identity() {
        let params = account_playback_params("111", "", "cdid-1");
        let keys: Vec<&str> = params.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(keys.first().copied(), Some("device_platform"));
        assert_eq!(keys.last().copied(), Some("device_id"));
        assert!(!keys.contains(&"iid"), "空 install_id 必须被剔除");
        assert!(keys.contains(&"cdid"));
    }
}
