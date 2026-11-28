//! 兜底链的时序契约：门按**时长**关，重试/冷却必须跨过那个时长。
//!
//! 背景（2026-11-20 实测）：V5 播放门关闸是秒级行为，不是单次拒绝——某次
//! 请求内空响应连击最长 22 次，按小时算半开时拒绝率约 89%。所以判据不是
//! 「试了几次」，而是「覆盖了多长时间」。
//!
//! 上游 1.0.205 的做法是「给门记健康状态 + 空响应冷却 30 秒 + 连续两轮全空
//! 才换身份」（见 `rust/src/upstream/playback_routes.rs`）。本文件验证这套
//! 策略在真实时间尺度上确实把请求救回来，而不是靠一次幸运的采样。
//!
//! 注意：这里按「门从哪一刻开始拒」建模，与机器快慢无关。

mod common;

use common::{build_server, pool_json, MockReply, MockUpstream, TempDir};
use fqapi_core::dispatch::{dispatch, Request};
use fqapi_core::endpoints::Server;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const SPADE_A: &str = "kbwf80+1N+V9nwHQSp431GWvLeBlqizTYJ0o5FOrHuZhqimysg==";
const KEY_HEX: &str = "4990a92de837e29e18031a370ab744e6";

fn playable_payload() -> Value {
    json!({"data": {"video_model": {
        "key_seed": "AAAA",
        "video_list": {
            "video_0": {
                "main_url": "https://example.invalid/h264.mp4",
                "codec_type": "h264",
                "spade_a": SPADE_A,
                "kid": KEY_HEX,
                "vwidth": 1920,
                "vheight": 1080,
            }
        }
    }}})
}

fn empty() -> MockReply {
    // 门的拒绝形态：HTTP 200 + 零字节，不是错误码。
    MockReply {
        status: 200,
        headers: Vec::new(),
        body: Vec::new(),
    }
}

fn video_tab_payload(video_id: &str) -> Value {
    let model = json!({
        "key_seed": "AAAA",
        "video_list": {
            "video_0": {
                "main_url": "https://example.invalid/h264.mp4",
                "codec_type": "h264",
                "spade_a": SPADE_A,
                "kid": KEY_HEX,
                "vwidth": 1920,
                "vheight": 1080,
            }
        }
    });
    json!({"code": 0, "data": {
        "video_model_data": {video_id: {"video_model": model.to_string()}}
    }})
}

async fn request_video(server: &Server) -> (u16, Value) {
    let response = dispatch(
        server,
        &Request {
            method: "GET".to_string(),
            path: "/api/v1/videos/episode".to_string(),
            query: "mode=stream".to_string(),
            ..Default::default()
        },
    )
    .await;
    let status = response.status;
    let body = response.into_bytes().await.expect("response body");
    (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
}

fn is_v5(request: &common::Recorded) -> bool {
    request.path.contains("multi_video_model/player/v1")
}

fn is_video_tab(request: &common::Recorded) -> bool {
    request.path.contains("video_tab")
}

/// 造一个「设备都可用」的池。
///
/// `common::pool_json(0)` 的第一台设备 `secret_key` 是 `format!("{:032x}", 0)`
/// 即全零串，会被判成空密钥而触发 `/service/2/device_register/`——一次多秒级
/// 的往返会把时序断言彻底淹掉。这里让每台都有非平凡密钥。
fn usable_pool(count: usize) -> String {
    let devices: Vec<serde_json::Value> = (0..count)
        .map(|i| {
            let n = i + 1;
            serde_json::json!({
                "device_id": format!("{n:016}"),
                "install_id": format!("{}", 9_000_000_000_000_000_000u64 + n as u64),
                "secret_key": format!("{:032X}", 0x5eed_0000u64 + n as u64),
                "platform": "android",
                "status": "active",
                "created_time": "2026-01-01 00:00:00",
                "last_used": format!("2026-01-01 00:00:{n:02}"),
                "use_count": n,
                "cdid": format!("cdid-{n}"),
                "openudid": format!("openudid-{n}"),
            })
        })
        .collect();
    serde_json::json!({ "android": devices, "last_update": "2026-01-01 00:00:00" }).to_string()
}

/// 记录每次门调用「是哪个门 + 相对时刻」。
async fn door_timeline(
    v5_closed_for: Duration,
    tab_closed_for: Duration,
) -> (Arc<Server>, Arc<Mutex<Vec<(Duration, &'static str)>>>) {
    let started: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(None));
    let seen: Arc<Mutex<Vec<(Duration, &'static str)>>> = Arc::new(Mutex::new(Vec::new()));
    let started_for_mock = started.clone();
    let seen_for_mock = seen.clone();

    let mock = MockUpstream::start(move |request| {
        let now = Instant::now();
        let mut guard = started_for_mock.lock().unwrap();
        let t0 = *guard.get_or_insert(now);
        let elapsed = now.duration_since(t0);
        drop(guard);

        if is_v5(request) {
            seen_for_mock.lock().unwrap().push((elapsed, "v5"));
            return if elapsed < v5_closed_for {
                empty()
            } else {
                MockReply::json(playable_payload())
            };
        }
        if is_video_tab(request) {
            seen_for_mock.lock().unwrap().push((elapsed, "tab"));
            if elapsed < tab_closed_for {
                return empty();
            }
            let id = common::query_map(&request.query)
                .get("video_id")
                .cloned()
                .unwrap_or_else(|| "episode".to_string());
            return MockReply::json(video_tab_payload(&id));
        }
        MockReply::status(404)
    })
    .await;

    let dir = TempDir::new("door-timeline");
    let server = build_server(&dir, Some(mock.origin.clone()), &[], &[], &usable_pool(3)).await;
    std::mem::forget(mock);
    (server, seen)
}

/// V5 门关、兜底门开：必须由兜底救回（2026-11-20 白天的主线场景）。
#[tokio::test]
async fn a_shut_v5_door_is_rescued_by_the_video_tab_door() {
    let (server, seen) =
        door_timeline(Duration::from_secs(3600), Duration::from_secs(0)).await;
    let (status, body) = request_video(&server).await;

    let tags: Vec<&'static str> = seen.lock().unwrap().iter().map(|(_, t)| *t).collect();
    println!("### door sequence = {tags:?}");
    assert!(
        tags.contains(&"tab"),
        "the fallback door must actually be asked; sequence={tags:?}"
    );
    assert_eq!(status, 200, "fallback door must rescue: {body}");
}

/// 两门全关：必须失败，且不能把请求无限拖住（UTC 09 那半小时的形态）。
#[tokio::test]
async fn both_doors_shut_fails_within_a_bounded_time() {
    let (server, _) =
        door_timeline(Duration::from_secs(3600), Duration::from_secs(3600)).await;
    let started = Instant::now();
    let (status, body) = request_video(&server).await;
    let elapsed = started.elapsed();

    assert_ne!(status, 200, "a closed pair must not report success");
    assert!(
        body["error"].as_str().unwrap_or_default().contains("取流失败"),
        "unexpected error body: {body}"
    );
    assert!(
        elapsed < Duration::from_secs(20),
        "bounded failure took too long: {elapsed:?}"
    );
}

/// 兜底成功的载荷必须能被复用、清晰度不打折。
#[tokio::test]
async fn the_rescued_payload_keeps_its_quality_tier() {
    let (server, _) =
        door_timeline(Duration::from_secs(3600), Duration::from_secs(0)).await;
    let (status, body) = request_video(&server).await;
    assert_eq!(status, 200, "must rescue: {body}");
    let variants = body["variants"].as_array().cloned().unwrap_or_default();
    assert!(!variants.is_empty(), "rescued payload must carry variants");
    assert_eq!(
        variants[0]["name"].as_str(),
        Some("1080P"),
        "top tier must survive the fallback path: {variants:?}"
    );
}
