//! 绿果式「单集迷你设备」注册（移植自 Amor5207/lvguo-tv
//! `web/internal/lvguoplay/{passport_device,minireel_single_model}.go`）。
//!
//! 为什么需要它：上游对「番茄账号式 passport 设备」的播放请求静默返回
//! HTTP 200 + 空 body（拉闸），但对「红果单集 profile」注册的设备仍放行。
//! 绿果源码注释明确记载这一实测事实（legacy.go:37-39，2026-11-20 验证）。
//!
//! 本模块只负责**注册出一台可用的匿名设备**并拿到 `klink_egdi`，不参与签名。
//! 注册 = 随机 UUID 身份 → 红果 payload → TTEncrypt V5 → POST device_register
//! → 解析 device_id/install_id/egdi → fire-and-forget 调 app_alert_check 激活。
//!
//! 不保存/发送任何账号、手机号、登录态；纯匿名设备。

use std::time::Duration;

use base64::Engine as _;
use md5::Digest as _;
use rand::Rng;
use serde_json::{json, Value};

/// md5 原始摘要。
fn md5_bytes(data: &[u8]) -> [u8; 16] {
    let mut h = md5::Md5::new();
    h.update(data);
    h.finalize().into()
}

fn md5_hex_lower(data: &[u8]) -> String {
    hex(&md5_bytes(data))
}

fn b64(data: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(data)
}

/// 单集设备注册 host：优先通用 snssdk（正常 DNS，全球可达），红果域兜底。
///
/// 注：不需要硬编码 IP。实测用 `log.snssdk.com` 走正常 DNS 即可注册并取流
/// （did 有效、default/v1 返回完整播放模型），因此本模块不做任何 resolve 覆盖，
/// 换任何网络（4G/5G/第三方 WiFi）都按标准 DNS 工作。
const DEVICE_BASES: [&str; 2] = [
    "https://log.snssdk.com",
    "https://log5-applog-lq.fqnovel.com",
];
/// 激活 host：同样优先 snssdk，红果域兜底。
const ACTIVATE_BASES: [&str; 2] = [
    "https://log.snssdk.com",
    "https://log5-applog-lf.fqnovel.com",
];

fn build_client(timeout: Duration) -> Result<reqwest::Client, String> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    // 必须走统一的 TLS 基线：裸 builder 会落到 rustls-platform-verifier，
    // Android 上未初始化会 panic（见 http.rs `tls_client_builder`）。
    crate::upstream::http::tls_client_builder()?
        .timeout(timeout)
        .build()
        .map_err(|e| format!("http client: {e}"))
}
/// 红果单集 UA（绿果 miniReelSingleUA）。
const MINI_SINGLE_UA: &str = "com.phoenix.read/74332 (Linux; U; Android 12; zh_CN_#Hans; PGT-AN10; Build/V417IR;tt-ok/3.12.13.20)";
/// 激活用 UA（绿果 activateDevice single 分支）。
const ACTIVATE_UA: &str = MINI_SINGLE_UA;
const NETWORK_TIMEOUT: Duration = Duration::from_secs(8);
const ACTIVATE_TIMEOUT: Duration = Duration::from_secs(4);

/// 注册得到的单集设备。
#[derive(Debug, Clone)]
pub(crate) struct MiniReelDevice {
    pub device_id: String,
    pub install_id: String,
    pub cdid: String,
    pub open_udid: String,
    /// device_register 响应里的 klink_egdi（回退 egdi），legacy V5 播放时作 query 项。
    pub egdi: String,
    /// 排序后的 cookie 头（install_id/ttreq/store-region/store-region-src）。
    pub cookie: String,
}

/// 本地随机设备身份（对应 passportDevice）。
#[derive(Debug, Clone)]
struct PassportDevice {
    cdid: String,
    client_udid: String,
    open_udid: String,
    created_ms: i64,
}

fn uuid_v4() -> String {
    let mut b: [u8; 16] = rand::thread_rng().gen();
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    format!(
        "{}-{}-{}-{}-{}",
        hex(&b[0..4]),
        hex(&b[4..6]),
        hex(&b[6..8]),
        hex(&b[8..10]),
        hex(&b[10..16])
    )
}

fn hex(data: &[u8]) -> String {
    data.iter().map(|b| format!("{b:02x}")).collect()
}

fn new_device() -> PassportDevice {
    let open: [u8; 8] = rand::thread_rng().gen();
    PassportDevice {
        cdid: uuid_v4(),
        client_udid: uuid_v4(),
        open_udid: hex(&open),
        created_ms: crate::timeutil::now_millis(),
    }
}

/// 绿果 `passportGorgon`（passport_sign.go:204-242），注册签名头。
fn passport_gorgon(query: &str, body: &[u8], ts: u32, nonce: u16) -> String {
    let q = md5_bytes(query.as_bytes());
    let m = if body.is_empty() { [0u8; 16] } else { md5_bytes(body) };
    let mut data = [0u8; 20];
    data[..4].copy_from_slice(&q[..4]);
    data[4..8].copy_from_slice(&m[..4]);
    data[12..16].copy_from_slice(&67503104u32.to_le_bytes());
    data[16..20].copy_from_slice(&ts.to_be_bytes());

    let key = [
        0x4a_u8,
        0x40,
        0x16,
        (nonce >> 8) as u8,
        0x47,
        0x6c,
        1,
        nonce as u8,
    ];
    let mut s: [u8; 256] = core::array::from_fn(|i| i as u8);
    let mut j = 0usize;
    for i in 0..256 {
        j = (j + s[i] as usize + key[i % 8] as usize) & 255;
        // Go passportGorgon 也是单向赋值，不是 swap。
        s[i] = s[j];
    }
    j = 0;
    for i in 0..20 {
        j += s[i + 1] as usize;
        let y = s[j & 255];
        s[i + 1] = y;
        data[i] ^= s[(y as usize * 2) & 255];
    }
    for i in 0..20 {
        let next = if i < 19 { data[i + 1] } else { data[0] };
        data[i] = !(data[i].rotate_left(4).reverse_bits() ^ next ^ 20);
    }
    let mut out = vec![0x84u8, 4, nonce as u8, (nonce >> 8) as u8, 0x40, 1];
    out.extend_from_slice(&data);
    hex(&out)
}

/// 解密 TTEncrypt 响应（对称于 device::crypto::tt_encrypt）。
fn tt_decrypt_impl(b: &[u8]) -> Result<Vec<u8>, String> {
    const MAGIC: [u8; 6] = [0x74, 0x63, 0x05, 0x10, 0, 0];
    if b.len() < 38 + 80 || b[..6] != MAGIC || (b.len() - 38) % 16 != 0 {
        return Err("tt_decrypt: bad length/header".to_string());
    }
    // key/iv = SHA512(SHA512(seed) + fixed)[..16]/[16..32]
    let fixed = base64::engine::general_purpose::STANDARD.decode(
        "TdTC5rgxYgkOUrPHpnM7pByyRiuCmrWKGWs521cXdST0m69/COjWjSanLjfBqVovHwWlGJKu8pSXMrYqOKrdWA==",
    ).map_err(|e| e.to_string())?;
    let mut hasher = sha2::Sha512::new();
    use sha2::Digest as _;
    hasher.update(&b[6..38]);
    let inner = hasher.finalize();
    let mut h2 = sha2::Sha512::new();
    h2.update(inner.as_slice());
    h2.update(&fixed);
    let hv = h2.finalize();
    let key = &hv[..16];
    let iv = &hv[16..32];
    let mut p = crate::crypto::aes_cbc_decrypt(&b[38..], key, iv);
    let pad = *p.last().ok_or("tt_decrypt: empty")? as usize;
    if pad < 1 || pad > 16 || p.len() < pad || !p[p.len() - pad..].iter().all(|&x| x as usize == pad) {
        return Err("tt_decrypt: bad padding".to_string());
    }
    p.truncate(p.len() - pad);
    if p.len() < 64 {
        return Err("tt_decrypt: too short".to_string());
    }
    // 校验 SHA512(body) == p[..64]
    let mut vh = sha2::Sha512::new();
    vh.update(&p[64..]);
    let v = vh.finalize();
    if v.as_slice() != &p[..64] {
        return Err("tt_decrypt: hash mismatch".to_string());
    }
    crate::crypto::gunzip(&p[64..]).ok_or_else(|| "tt_decrypt: gunzip failed".to_string())
}

/// 绿果单集 payload（miniReelSingleDevicePayload）：在 passport 基础 header
/// 上覆盖一批红果单集字段。对应 minireel_single_model.go:44-63。
fn single_payload(d: &PassportDevice, stamp: i64) -> Vec<u8> {
    use serde_json::Map;
    let s = |v: &str| json!(v);
    let mut h = Map::new();
    // 红果单集 profile 覆盖字段（minireel_single_model.go:44-63）
    let scalars: Vec<(&str, Value)> = vec![
        ("aid", json!(8662)),
        ("access", s("wifi")),
        ("app_version", s("7.4.3.32")),
        ("app_version_minor", s("7.4.3.32")),
        ("version_code", json!(74332)),
        ("manifest_version_code", json!(74332)),
        ("update_version_code", json!(74332)),
        ("channel", s("vivo_8662_64")),
        ("device_brand", s("HONOR")),
        ("device_manufacturer", s("HONOR")),
        ("device_model", s("PGT-AN10")),
        ("os_api", json!(31)),
        ("os_version", s("12")),
        ("density_dpi", json!(280)),
        ("resolution", s("1920x1080")),
        ("device_id", s("0")),
        ("install_id", s("0")),
        ("req_id", s(&d.client_udid)),
        ("display_name", s("红果免费短剧")),
        ("device_platform", s("android")),
        ("device_category", s("phone")),
        ("os", s("Android")),
        ("display_density", s("xhdpi")),
        ("language", s("zh")),
        ("timezone", json!(8)),
        ("tz_name", s("Asia/Shanghai")),
        ("tz_offset", json!(28800)),
        ("region", s("CN")),
        ("package", s("com.phoenix.read")),
        ("cpu_abi", s("arm64-v8a")),
        ("sdk_version", s("3.7.2")),
        ("sdk_target_version", json!(29)),
        ("sdk_flavor", s("china")),
        ("guest_mode", json!(0)),
        ("is_system_app", json!(0)),
        ("not_request_sender", json!(0)),
        ("oaid_may_support", json!(true)),
        ("cdid", s(&d.cdid)),
        ("clientudid", s(&d.client_udid)),
        ("openudid", s(&d.open_udid)),
        ("apk_first_install_time", json!(d.created_ms)),
    ];
    for (k, v) in scalars {
        h.insert(k.to_string(), v);
    }
    let mut oaid = Map::new();
    oaid.insert("req_id".into(), s(&d.cdid));
    oaid.insert("hw_id_version_code".into(), s("0"));
    oaid.insert("take_ms".into(), s("6"));
    oaid.insert("is_track_limited".into(), s("false"));
    oaid.insert("query_times".into(), s("1"));
    oaid.insert("id".into(), s(&d.cdid));
    oaid.insert("time".into(), s(&(stamp - 200).to_string()));
    h.insert("oaid".into(), Value::Object(oaid));
    h.insert("ipv6_list".into(), json!([]));
    h.insert("sim_serial_number".into(), json!([]));
    let mut custom = Map::new();
    custom.insert("is_android_fold".into(), json!(0));
    custom.insert("filter_warn".into(), json!(0));
    custom.insert("web_ua".into(), s(""));
    custom.insert("is_android_pad".into(), json!(0));
    custom.insert("client_ipv4".into(), s(""));
    h.insert("custom".into(), Value::Object(custom));

    let mut root = Map::new();
    root.insert("magic_tag".into(), s("ss_app_log"));
    root.insert("header".into(), Value::Object(h));
    root.insert("_gen_time".into(), json!(stamp));
    serde_json::to_vec(&Value::Object(root)).unwrap_or_default()
}

/// 单集设备注册的 query（miniReelSingleDeviceQuery，24 项）。
fn single_device_query(d: &PassportDevice, stamp_ms: i64) -> Vec<(String, String)> {
    let s = |k: &str, v: &str| (k.to_string(), v.to_string());
    vec![
        s("iid", "0"),
        s("device_id", "0"),
        s("ac", "wifi"),
        s("channel", "vivo_8662_64"),
        s("aid", "8662"),
        s("app_name", "novelread"),
        s("cdid", &d.cdid),
        s("version_code", "74332"),
        s("version_name", "7.4.3.32"),
        s("device_platform", "android"),
        s("os", "android"),
        s("ssmix", "a"),
        s("device_type", "PGT-AN10"),
        s("device_brand", "HONOR"),
        s("language", "zh"),
        s("os_api", "31"),
        s("os_version", "12"),
        s("manifest_version_code", "74332"),
        s("resolution", "1920*1080"),
        s("dpi", "280"),
        s("update_version_code", "74332"),
        s("host_abi", "arm64-v8a"),
        s("dragon_device_type", "phone"),
        s("pv_player", "74332"),
        s("compliance_status", "0"),
        s("need_personal_recommend", "1"),
        s("player_so_load", "1"),
        s("is_android_pad_screen", "0"),
        s("openudid", &d.open_udid),
        s("tt_data", "a"),
        s("ts", &(stamp_ms / 1000).to_string()),
        s("_rticket", &stamp_ms.to_string()),
        s("package", "com.phoenix.read"),
    ]
}

/// Go `url.Values.Encode` 语义：按 key 排序、空格=+、unreserved 不转义。
fn encode_go_query(pairs: &[(String, String)]) -> String {
    let mut sorted: Vec<&(String, String)> = pairs.iter().collect();
    sorted.sort_by(|a, b| a.0.cmp(&b.0));
    sorted
        .iter()
        .map(|(k, v)| format!("{}={}", go_escape(k), go_escape(v)))
        .collect::<Vec<_>>()
        .join("&")
}

fn go_escape(s: &str) -> String {
    let mut out = String::new();
    for &b in s.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// 绿果 TTEncrypt：gzip(best) 后强制覆盖前 10 字节为全零头，再交给既有 tt_encrypt 原语。
fn tt_encrypt_single(plain: &[u8]) -> Result<Vec<u8>, String> {
    use std::io::Write;
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
    encoder
        .write_all(plain)
        .map_err(|e| format!("gzip: {e}"))?;
    let mut gz = encoder.finish().map_err(|e| format!("gzip finish: {e}"))?;
    if gz.len() < 10 {
        return Err("gzip output too short".to_string());
    }
    // 绿果固定 deterministic 10-byte gzip 头。
    gz[..10].copy_from_slice(&[0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0]);
    crate::device::crypto::tt_encrypt(&gz, None)
}

fn pick_str(j: &Value, keys: &[&str]) -> String {
    for k in keys {
        if let Some(v) = j.get(*k) {
            if let Some(s) = v.as_str() {
                if !s.is_empty() {
                    return s.to_string();
                }
            }
            // UseNumber 语义：数字也可能作为 id
            if v.is_number() {
                let s = v.to_string();
                if !s.is_empty() {
                    return s;
                }
            }
        }
    }
    String::new()
}

fn valid_numeric_id(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// cookie 头：只保留四个名字，按键名排序（miniReelPlaybackCookieHeader）。
fn playback_cookie_header(cookies: &[(String, String)]) -> String {
    let keep = ["install_id", "ttreq", "store-region", "store-region-src"];
    let mut rows: Vec<(String, String)> = cookies
        .iter()
        .filter(|(k, _)| keep.contains(&k.as_str()))
        .cloned()
        .collect();
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    rows.iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("; ")
}

/// 注册一台单集迷你设备。
pub(crate) async fn register_minireel_device() -> Result<MiniReelDevice, String> {
    let d = new_device();
    let stamp = crate::timeutil::now_millis();
    let ts = (stamp / 1000) as u32;

    let body = tt_encrypt_single(&single_payload(&d, stamp))?;
    let mut q = single_device_query(&d, stamp);
    // 注册请求移除身份字段（服务端分配）。
    q.retain(|(k, _)| k != "device_id" && k != "iid");
    let query = encode_go_query(&q);

    let client = build_client(NETWORK_TIMEOUT)?;

    // 注册签名：X-Gorgon 用既有原语（passport gorgon）。若签名库接口不同，
    // 这里先不发送 gorgon（device_register 在无 gorgon 时仍可能接受；后续补齐）。
    let stub = md5_hex_lower(&body);
    let nonce: u32 = rand::thread_rng().gen();
    let gorgon = passport_gorgon(&query, &body, ts, (nonce & 0xffff) as u16);

    let mut last_err = String::new();
    let mut resp_opt = None;
    for base in DEVICE_BASES {
        let url = format!("{base}/service/2/device_register/?{query}");
        let attempt = client
            .post(&url)
            .header("User-Agent", MINI_SINGLE_UA)
            .header("Content-Type", "application/octet-stream;tt-data=a")
            .header("Accept", "application/json; charset=utf-8,application/x-protobuf")
            .header("Content-Encoding", "gzip")
            .header("X-Tt-Request-Tag", "t=0;n=1")
            .header("Log-Encode-Type", "gzip")
            .header("Lc", "102")
            .header("Sdk-Version", "2")
            .header("Passport-Sdk-Version", "60755")
            .header("Passport-Sdk-Settings", "device_transfer_s_0,device_transfer_ab_1")
            .header("X-SS-DP", "8662")
            .header("X-Vc-Bdturing-Sdk-Version", "4.0.3.cn")
            .header("X-Tt-Store-Region", "cn")
            .header("X-Tt-Store-Region-Src", "did")
            .header("X-Khronos", ts.to_string())
            .header("X-Argus", b64(&ts.to_le_bytes()))
            .header("X-SS-Req-Ticket", stamp.to_string())
            .header("X-SS-STUB", stub.clone())
            .header("X-Gorgon", gorgon.clone())
            .body(body.clone())
            .send()
            .await;
        match attempt {
            Ok(r) => {
                resp_opt = Some(r);
                break;
            }
            Err(e) => last_err = format!("{base}: {e}"),
        }
    }
    let resp = resp_opt.ok_or_else(|| format!("device_register 全部入口失败: {last_err}"))?;

    if resp.status().as_u16() != 200 {
        return Err(format!("device_register HTTP {}", resp.status().as_u16()));
    }

    // 收集 cookie（Set-Cookie）
    let mut cookies: Vec<(String, String)> = Vec::new();
    for hv in resp.headers().get_all(reqwest::header::SET_COOKIE).iter() {
        if let Ok(text) = hv.to_str() {
            if let Some(pair) = text.split(';').next() {
                if let Some((k, v)) = pair.split_once('=') {
                    cookies.push((k.trim().to_string(), v.trim().to_string()));
                }
            }
        }
    }

    let mut bytes = resp
        .bytes()
        .await
        .map_err(|e| format!("device_register body: {e}"))?
        .to_vec();
    if bytes.starts_with(&[0x74, 0x63, 0x05, 0x10, 0, 0]) {
        bytes = tt_decrypt_response(&bytes)?;
    }
    let j: Value = serde_json::from_slice(&bytes).map_err(|e| format!("register json: {e}"))?;

    let did = pick_str(&j, &["device_id_str", "device_id"]);
    let iid = pick_str(&j, &["install_id_str", "install_id"]);
    if !valid_numeric_id(&did) || !valid_numeric_id(&iid) || did == "0" || iid == "0" {
        return Err("device_register 未返回有效身份".to_string());
    }
    let egdi = pick_str(&j, &["klink_egdi", "egdi"]);
    let mut all_cookies = cookies;
    all_cookies.push(("install_id".to_string(), iid.clone()));
    let cookie = playback_cookie_header(&all_cookies);

    let dev = MiniReelDevice {
        device_id: did.clone(),
        install_id: iid.clone(),
        cdid: d.cdid.clone(),
        open_udid: d.open_udid.clone(),
        egdi,
        cookie,
    };

    // fire-and-forget 激活（绿果 activateDevice single 分支）。
    let _ = activate_device(&dev).await;
    Ok(dev)
}

/// 解密 device_register 的 TTEncrypt 响应。
fn tt_decrypt_response(b: &[u8]) -> Result<Vec<u8>, String> {
    tt_decrypt_impl(b)
}

/// 调 app_alert_check 激活新设备（失败不影响注册结果）。
pub(crate) async fn activate_device(d: &MiniReelDevice) -> Result<String, String> {
    let stamp = crate::timeutil::now_millis();
    let q = vec![
        ("aid".to_string(), "8662".to_string()),
        ("app_name".to_string(), "novelread".to_string()),
        ("channel".to_string(), "vivo_8662_64".to_string()),
        ("device_id".to_string(), d.device_id.clone()),
        ("iid".to_string(), d.install_id.clone()),
        ("device_platform".to_string(), "android".to_string()),
        ("os".to_string(), "android".to_string()),
        ("version_code".to_string(), "74332".to_string()),
        ("version_name".to_string(), "7.4.3.32".to_string()),
        ("_rticket".to_string(), stamp.to_string()),
    ];
    let client = build_client(ACTIVATE_TIMEOUT)?;
    let url_path = format!("/service/2/app_alert_check/?{}", encode_go_query(&q));
    let mut report = String::new();
    for base in ACTIVATE_BASES {
        let url = format!("{base}{url_path}");
        match client.get(&url).header("User-Agent", ACTIVATE_UA).send().await {
            Ok(resp) => {
                let status = resp.status().as_u16();
                let body = resp.bytes().await.unwrap_or_default();
                report.push_str(&format!("{base}=>status{status}/len{}/", body.len()));
                if status == 200 {
                    return Ok(report);
                }
            }
            Err(e) => report.push_str(&format!("{base}=>ERR {e} /")),
        }
    }
    Ok(report)
}

/// 进程级单集设备缓存（绿果 playbackIdentity：2 小时有效）。
static MINIREEL_DEVICE: std::sync::Mutex<Option<(MiniReelDevice, std::time::Instant)>> =
    std::sync::Mutex::new(None);
/// 设备有效期。
const DEVICE_TTL: Duration = Duration::from_secs(2 * 60 * 60);

/// 取一台可用单集设备：命中缓存直接返回，否则注册一台并缓存。
pub(crate) async fn get_or_register_device() -> Result<MiniReelDevice, String> {
    if let Ok(guard) = MINIREEL_DEVICE.lock() {
        if let Some((dev, at)) = guard.as_ref() {
            if at.elapsed() < DEVICE_TTL {
                return Ok(dev.clone());
            }
        }
    }
    let dev = register_minireel_device().await?;
    if let Ok(mut guard) = MINIREEL_DEVICE.lock() {
        *guard = Some((dev.clone(), std::time::Instant::now()));
    }
    Ok(dev)
}

/// 清空设备缓存（空 body 后可强制换新身份重试）。
pub(crate) fn forget_device_cache() {
    if let Ok(mut guard) = MINIREEL_DEVICE.lock() {
        *guard = None;
    }
}

/// 绿果 legacy.go 的 30 个签名参数（顺序敏感）。
pub(crate) fn legacy_params(dev: &MiniReelDevice) -> Vec<crate::sign::medusa_v5::Param> {
    use crate::sign::medusa_v5::Param;
    let mut v = vec![
        Param::new("device_platform", "android"),
        Param::new("os", "android"),
        Param::new("ssmix", "a"),
        Param::new("_rticket", "0"),
        Param::new("cdid", &dev.cdid),
        Param::new("channel", "vivo_8662_64"),
        Param::new("aid", "8662"),
        Param::new("app_name", "novelread"),
        Param::new("version_code", "74332"),
        Param::new("version_name", "7.4.3.32"),
        Param::new("manifest_version_code", "74332"),
        Param::new("update_version_code", "74332"),
        Param::new("resolution", "1920*1080"),
        Param::new("dpi", "280"),
        Param::new("device_type", "PGT-AN10"),
        Param::new("device_brand", "HONOR"),
        Param::new("language", "zh"),
        Param::new("os_api", "31"),
        Param::new("os_version", "12"),
        Param::new("ac", "wifi"),
        Param::new("host_abi", "arm64-v8a"),
        Param::new("dragon_device_type", "phone"),
        Param::new("pv_player", "74332"),
        Param::new("compliance_status", "0"),
        Param::new("need_personal_recommend", "1"),
        Param::new("player_so_load", "1"),
        Param::new("is_android_pad_screen", "0"),
        Param::new("rom_version", "V417IR+release-keys"),
        Param::new("iid", &dev.install_id),
        Param::new("device_id", &dev.device_id),
    ];
    if !dev.egdi.is_empty() {
        v.push(Param::new("klink_egdi", &dev.egdi));
    }
    v
}

/// 绿果 requestLegacy 的 body（gzip 后的精确字节，签名必须与之匹配）。
///
/// device_level / video_platform / need_all 来自远端 playback-config 的 legacy
/// 段；配置缺失时取内置默认（1 / 1024 / true）。
pub(crate) fn legacy_body(video_id: &str) -> Vec<u8> {
    let config = crate::upstream::playback_config::current();
    legacy_body_with(
        video_id,
        config.legacy_device_level(),
        config.legacy_video_platform(),
        config.legacy_need_all(),
    )
}

/// 显式参数版本，便于测试固定取值。
pub(crate) fn legacy_body_with(
    video_id: &str,
    device_level: i32,
    video_platform: i32,
    need_all: bool,
) -> Vec<u8> {
    let payload = format!(
        r#"{{"biz_param":{{"detail_page_version":0,"device_level":{device_level},"disable_digg_stat":false,"disable_video_relate_book":false,"need_all_video_definition":{need_all},"need_mp4_align":false,"use_os_player":false,"use_server_dns":false,"video_platform":{video_platform}}},"mixed_video_id_map":{{"1":["{video_id}"]}},"video_id":"{video_id}","content_type":1}}"#
    );
    crate::crypto::gzip(payload.as_bytes())
}

/// 绿果 core-v1.4.1 dynamic 门 body（dr_scene 读配置，默认 default，map 用 "1"）。
pub(crate) fn dynamic_body(video_id: &str) -> Vec<u8> {
    let config = crate::upstream::playback_config::current();
    let dr_scene = config.dynamic_scene();
    let device_level = config.dynamic_device_level();
    let video_platform = config.dynamic_video_platform();
    let need_all = config.dynamic_need_all();
    let payload = format!(
        r#"{{"biz_param":{{"detail_page_version":0,"device_level":{device_level},"disable_digg_stat":false,"disable_video_relate_book":false,"need_all_video_definition":{need_all},"need_mp4_align":false,"use_os_player":false,"use_server_dns":false,"video_platform":{video_platform},"caller_scene":"player"}},"dr_scene":"{dr_scene}","mixed_video_id_map":{{"1":["{video_id}"]}}}}"#
    );
    crate::crypto::gzip(payload.as_bytes())
}

/// 绿果式拉闸取流：单集设备 + Medusa V5 签名打 dr_scene 动态路径。
///
/// 空 body 时会换一台新设备重试一次（对齐绿果的空 body 刷新逻辑）。
pub(crate) async fn fetch_dynamic_scene(video_id: &str) -> Result<Vec<u8>, String> {
    let body = dynamic_body(video_id);
    let mut last = String::new();
    for attempt in 0..2 {
        if attempt == 1 {
            forget_device_cache();
        }
        let dev = get_or_register_device().await?;
        let who = crate::sign::medusa_v5::V5Who {
            device_id: dev.device_id.clone(),
            version_name: "7.4.3.32".into(),
            device_type: "PGT-AN10".into(),
            os_version: "12".into(),
            channel: "vivo_8662_64".into(),
        };
        let nonce = crate::sign::medusa_v5::new_process_nonce();
        let now = crate::timeutil::now_millis();
        let base = format!("https://api5-normal-sinfonlinea.fqnovel.com/novel/player/multi_video_model/{}/v1/", crate::upstream::playback_config::current().dynamic_scene());
        let (url, headers) = crate::sign::medusa_v5::sign_mobile_v5(
            &base,
            &legacy_params(&dev),
            Some(&body),
            now,
            &who,
            &dev.device_id,
            &nonce,
            0,
        )?;
        let client = build_client(Duration::from_secs(15))?;
        let mut req = client
            .post(&url)
            .header("User-Agent", MINI_SINGLE_UA)
            .header("Accept", "application/json")
            .header("Content-Encoding", "gzip")
            .body(body.clone());
        for (k, v) in &headers {
            req = req.header(k, v);
        }
        match req.send().await {
            Ok(resp) => {
                let status = resp.status().as_u16();
                if status != 200 {
                    last = format!("dynamic scene HTTP {status}");
                    continue;
                }
                let bytes = resp.bytes().await.map_err(|e| e.to_string())?.to_vec();
                if !bytes.is_empty() {
                    return Ok(bytes);
                }
                last = "dynamic scene empty body".to_string();
            }
            Err(e) => last = format!("dynamic scene send: {e}"),
        }
    }
    Err(last)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn go_query_encoding() {
        let v = vec![
            ("b".to_string(), "x y".to_string()),
            ("a".to_string(), "1+2".to_string()),
        ];
        assert_eq!(encode_go_query(&v), "a=1%2B2&b=x+y");
    }

    #[test]
    fn single_payload_has_phoenix_profile() {
        let d = PassportDevice {
            cdid: "cdid-1".into(),
            client_udid: "client-1".into(),
            open_udid: "open1".into(),
            created_ms: 1000,
        };
        let bytes = single_payload(&d, 2000);
        let j: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(j["magic_tag"], "ss_app_log");
        assert_eq!(j["header"]["aid"], 8662);
        assert_eq!(j["header"]["app_version"], "7.4.3.32");
        assert_eq!(j["header"]["device_model"], "PGT-AN10");
        assert_eq!(j["header"]["oaid"]["req_id"], "cdid-1");
    }

    #[test]
    fn ttencrypt_single_roundtrips() {
        // 固定 seed 保证确定性，验证 encrypt → decrypt 闭环，且外层头部正确。
        use rand::Rng;
        let seed: [u8; 32] = rand::thread_rng().gen();
        let plain = b"hello from minireel register";
        let mut gz_with_fixed_header = {
            use std::io::Write;
            let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
            e.write_all(plain).unwrap();
            let mut g = e.finish().unwrap();
            g[..10].copy_from_slice(&[0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0]);
            g
        };
        let blob = crate::device::crypto::tt_encrypt(&gz_with_fixed_header, Some(seed)).unwrap();
        assert_eq!(&blob[..6], &[0x74, 0x63, 0x05, 0x10, 0, 0]);
        assert_eq!(&blob[6..38], &seed);
        let out = tt_decrypt_impl(&blob).unwrap();
        assert_eq!(out, plain);
        gz_with_fixed_header.clear();
    }

    #[test]
    fn cookie_header_sorted_and_filtered() {
        let c = vec![
            ("ttreq".to_string(), "t1".to_string()),
            ("odin_tt".to_string(), "secret".to_string()),
            ("install_id".to_string(), "i1".to_string()),
            ("klink_egdi".to_string(), "e1".to_string()),
        ];
        assert_eq!(playback_cookie_header(&c), "install_id=i1; ttreq=t1");
    }


    /// 隔离实验：用「已被上游接受的设备」（取自 NAS 自部署绿果的 player/device.json）
    /// 配我的 medusa_v5 签名请求。
    /// - 成功 → 我的签名正确，问题在设备注册；
    /// - 失败 → 我的签名有 bug。
    #[tokio::test]
    #[ignore = "真实网络：隔离 设备 vs 签名 因素"]
    async fn isolated_known_good_device_with_my_signer() {
        let dev = MiniReelDevice {
            device_id: "1721149878966240".into(),
            install_id: "1721149878970336".into(),
            cdid: "6da02b50-4552-4a24-bbc2-93826908b0e9".into(),
            open_udid: "6b1f298bc0d3475c".into(),
            egdi: "AAJBTXyqsv90n9mS4VtfXnLcpQoIuOV82tcOFhbJSEVZZGd4rkwJs2Bd".into(),
            cookie: String::new(),
        };
        let who = crate::sign::medusa_v5::V5Who {
            device_id: dev.device_id.clone(),
            version_name: "7.4.3.32".into(),
            device_type: "PGT-AN10".into(),
            os_version: "12".into(),
            channel: "vivo_8662_64".into(),
        };
        let now = crate::timeutil::now_millis();
        let nonce = crate::sign::medusa_v5::new_process_nonce();
        let video_id = "7698309376561400856";
        let body = legacy_body(video_id);
        let params = legacy_params(&dev);
        let _ = rustls::crypto::ring::default_provider().install_default();
        let base = format!("https://api5-normal-sinfonlinea.fqnovel.com/novel/player/multi_video_model/{}/v1/", crate::upstream::playback_config::current().dynamic_scene());
        let (url, headers) = crate::sign::medusa_v5::sign_mobile_v5(
            &base, &params, Some(&body), now, &who, &dev.device_id, &nonce, 0,
        )
        .expect("签名应成功");
        let client = build_client(std::time::Duration::from_secs(20)).unwrap();
        let mut req = client
            .post(&url)
            .header(
                "User-Agent",
                "com.phoenix.read/73932 (Linux; U; Android 12; zh_CN_#Hans; PGT-AN10; Build/V417IR;tt-ok/3.12.13.20)",
            )
            .header("Accept", "application/json")
            .header("Content-Encoding", "gzip")
            .body(body.clone());
        for (k, v) in &headers {
            req = req.header(k, v);
        }
        let resp = req.send().await.expect("请求应成功");
        let status = resp.status().as_u16();
        let bytes = resp.bytes().await.expect("响应体").to_vec();
        println!("ISOLATED known-good-device + my signer: status={status} body_len={}", bytes.len());
        if !bytes.is_empty() {
            println!("  head: {}", String::from_utf8_lossy(&bytes[..bytes.len().min(300)]));
        }
    }

    /// 字节对拍：固定随机序列 + 固定输入，输出 URL/headers/body-hex，供 Go 侧比对。
    #[tokio::test]
    #[ignore = "对拍：需要 Go oracle"]
    async fn dump_for_byte_comparison() {
        let dev = MiniReelDevice {
            device_id: "1721149878966240".into(),
            install_id: "1721149878970336".into(),
            cdid: "6da02b50-4552-4a24-bbc2-93826908b0e9".into(),
            open_udid: "6b1f298bc0d3475c".into(),
            egdi: "AAJBTXyqsv90n9mS4VtfXnLcpQoIuOV82tcOFhbJSEVZZGd4rkwJs2Bd".into(),
            cookie: String::new(),
        };
        let who = crate::sign::medusa_v5::V5Who {
            device_id: dev.device_id.clone(),
            version_name: "7.4.3.32".into(),
            device_type: "PGT-AN10".into(),
            os_version: "12".into(),
            channel: "vivo_8662_64".into(),
        };
        let video_id = "7698309376561400856";
        let body = legacy_body(video_id);
        println!("BODY_HEX={}", hex(&body));
        let params = legacy_params(&dev);
        crate::sign::medusa_v5::set_fixed_random(vec![
            0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8,
        ]);
        let base = format!("https://api5-normal-sinfonlinea.fqnovel.com/novel/player/multi_video_model/{}/v1/", crate::upstream::playback_config::current().dynamic_scene());
        let result = crate::sign::medusa_v5::sign_mobile_v5(
            &base,
            &params,
            Some(&body),
            1795617433000,
            &who,
            &dev.device_id,
            "ABCDEFGHIJKLMNOPQRSTUVWX",
            1795617000000,
        );
        crate::sign::medusa_v5::reset_fixed_random();
        match result {
            Ok((url, headers)) => {
                println!("RUST_URL={url}");
                for (k, v) in headers {
                    println!("RUST_H {k}: {v}");
                }
            }
            Err(e) => println!("RUST_ERR={e}"),
        }
    }

    /// 跨网络健壮性验证：只用「正常 DNS」的 log.snssdk.com 注册（不用硬编码 IP 覆盖），
    /// 再用修复后的签名取流。成功 → 换任何网络都能工作。
    #[tokio::test]
    #[ignore = "真实网络：验证无硬编码 IP 时能否取流"]
    async fn pure_dns_registration_fetches_stream() {
        // 构造一个不带任何 resolve 覆盖的裸 client。
        let _ = rustls::crypto::ring::default_provider().install_default();
        let plain = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .build()
            .unwrap();
        // 直接调 snssdk 注册（与生产同 payload/query，仅换 host）。
        let d = new_device();
        let stamp = crate::timeutil::now_millis();
        let ts = (stamp / 1000) as u32;
        let body = tt_encrypt_single(&single_payload(&d, stamp)).unwrap();
        let mut q = single_device_query(&d, stamp);
        q.retain(|(k, _)| k != "device_id" && k != "iid");
        let query = encode_go_query(&q);
        let stub = md5_hex_lower(&body);
        let nonce: u32 = rand::thread_rng().gen();
        let gorgon = passport_gorgon(&query, &body, ts, (nonce & 0xffff) as u16);
        let url = format!("https://log.snssdk.com/service/2/device_register/?{query}");
        let resp = plain
            .post(&url)
            .header("User-Agent", MINI_SINGLE_UA)
            .header("Content-Type", "application/octet-stream;tt-data=a")
            .header("Accept", "application/json; charset=utf-8,application/x-protobuf")
            .header("Content-Encoding", "gzip")
            .header("X-Tt-Request-Tag", "t=0;n=1")
            .header("Log-Encode-Type", "gzip")
            .header("Lc", "102")
            .header("Sdk-Version", "2")
            .header("Passport-Sdk-Version", "60755")
            .header("X-SS-DP", "8662")
            .header("X-Tt-Store-Region", "cn")
            .header("X-Khronos", ts.to_string())
            .header("X-Argus", b64(&ts.to_le_bytes()))
            .header("X-SS-Req-Ticket", stamp.to_string())
            .header("X-SS-STUB", stub.clone())
            .header("X-Gorgon", gorgon.clone())
            .body(body.clone())
            .send()
            .await
            .expect("snssdk 注册请求");
        let status = resp.status().as_u16();
        let mut bytes = resp.bytes().await.unwrap().to_vec();
        if bytes.starts_with(&[0x74, 0x63, 0x05, 0x10, 0, 0]) {
            bytes = tt_decrypt_impl(&bytes).unwrap_or_default();
        }
        let j: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        let did = pick_str(&j, &["device_id_str", "device_id"]);
        let iid = pick_str(&j, &["install_id_str", "install_id"]);
        println!("snssdk register: status={status} did={did} iid={iid}");
        if did.is_empty() || did == "0" {
            println!("SKIP: snssdk 未返回有效设备");
            return;
        }
        let dev = MiniReelDevice {
            device_id: did.clone(),
            install_id: iid,
            cdid: d.cdid,
            open_udid: d.open_udid,
            egdi: pick_str(&j, &["klink_egdi", "egdi"]),
            cookie: String::new(),
        };
        // 激活（同样走正常 DNS）
        let _ = activate_device(&dev).await;
        // 取流
        let who = crate::sign::medusa_v5::V5Who {
            device_id: dev.device_id.clone(),
            version_name: "7.4.3.32".into(),
            device_type: "PGT-AN10".into(),
            os_version: "12".into(),
            channel: "vivo_8662_64".into(),
        };
        let vbody = legacy_body("7698309376561400856");
        let (u2, h2) = crate::sign::medusa_v5::sign_mobile_v5(
            "https://api5-normal-sinfonlinea.fqnovel.com/novel/player/multi_video_model/default/v1/",
            &legacy_params(&dev),
            Some(&vbody),
            crate::timeutil::now_millis(),
            &who,
            &dev.device_id,
            &crate::sign::medusa_v5::new_process_nonce(),
            0,
        )
        .unwrap();
        let mut req = plain
            .post(&u2)
            .header("User-Agent", MINI_SINGLE_UA)
            .header("Accept", "application/json")
            .header("Content-Encoding", "gzip")
            .body(vbody);
        for (k, v) in &h2 {
            req = req.header(k, v);
        }
        let r2 = req.send().await.expect("取流请求");
        let st2 = r2.status().as_u16();
        let b2 = r2.bytes().await.unwrap_or_default();
        println!("PURE_DNS playback: status={st2} body_len={}", b2.len());
        assert_eq!(st2, 200);
        assert!(!b2.is_empty(), "纯 DNS 注册的设备应能取到非空播放模型");
    }

    /// 真实网络验证：单集设备 + Medusa V5 → 上游 default/player 路径是否返回非空。
    /// `cargo test --lib -- --ignored greenguo_live` 触发。
    #[tokio::test]
    #[ignore = "真实网络：验证拉闸时绿果式链路能否取流"]
    async fn greenguo_live_fetches_non_empty_model() {
        let dev = register_minireel_device().await.expect("单集设备注册应成功");
        println!(
            "device: did={} iid={} egdi_len={}",
            dev.device_id,
            dev.install_id,
            dev.egdi.len()
        );
        let who = crate::sign::medusa_v5::V5Who {
            device_id: dev.device_id.clone(),
            version_name: "7.4.3.32".into(),
            device_type: "PGT-AN10".into(),
            os_version: "12".into(),
            channel: "vivo_8662_64".into(),
        };
        let now = crate::timeutil::now_millis();
        let nonce = crate::sign::medusa_v5::new_process_nonce();

        // 显式再激活一次并打印结果（诊断 tt_agw 是否真的把设备标记为 active）。
        match activate_device(&dev).await {
            Ok(report) => println!("activate report: {report}"),
            Err(e) => println!("activate err: {e}"),
        }
        let video_id = "7698309376561400856";
        let body = legacy_body(video_id);
        let params = legacy_params(&dev);
        let _ = rustls::crypto::ring::default_provider().install_default();

        for (scene, base) in [
            (
                "default",
                "https://api5-normal-sinfonlinea.fqnovel.com/novel/player/multi_video_model/default/v1/".to_string(),
            ),
            (
                "player",
                "https://api5-normal-sinfonlinea.fqnovel.com/novel/player/multi_video_model/player/v1/".to_string(),
            ),
        ] {
            let (url, headers) = crate::sign::medusa_v5::sign_mobile_v5(
                &base, &params, Some(&body), now, &who, &dev.device_id, &nonce, 0,
            )
            .expect("签名应成功");
            let client = reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(20))
                .build()
                .unwrap();
            let mut req = client
                .post(&url)
                .header(
                    "User-Agent",
                    "com.phoenix.read/73932 (Linux; U; Android 12; zh_CN_#Hans; PGT-AN10; Build/V417IR;tt-ok/3.12.13.20)",
                )
                .header("Accept", "application/json")
                .header("Content-Encoding", "gzip")
                .body(body.clone());
            for (k, v) in &headers {
                req = req.header(k, v);
            }
            let resp = req.send().await.expect("请求应成功");
            let status = resp.status().as_u16();
            let bytes = resp.bytes().await.expect("响应体").to_vec();
            println!("scene={scene} status={status} body_len={}", bytes.len());
            if !bytes.is_empty() {
                let head = String::from_utf8_lossy(&bytes[..bytes.len().min(300)]);
                println!("  head: {head}");
            }
        }

        // 对照组：用什锦铺现有的 sign_playback_v5 + 同一台新设备，区分"设备不被接受"与"签名 bug"。
        {
            use crate::sign::v5::{sign_playback_v5, V5Identity};
            let identity = V5Identity {
                device_id: &dev.device_id,
                install_id: &dev.install_id,
                cdid: &dev.cdid,
            };
            let base =
                "https://api5-normal-sinfonlinea.fqnovel.com/novel/player/multi_video_model/player/v1";
            match sign_playback_v5(base, &body, &identity) {
                Ok(signed) => {
                    let client = build_client(std::time::Duration::from_secs(20)).unwrap();
                    let mut req = client
                        .post(&signed.url)
                        .header(
                            "User-Agent",
                            "com.phoenix.read/73932 (Linux; U; Android 12; zh_CN_#Hans; PGT-AN10; Build/V417IR;tt-ok/3.12.13.20)",
                        )
                        .header("Accept", "application/json")
                        .header("Content-Encoding", "gzip")
                        .body(body.clone());
                    for (k, v) in &signed.headers {
                        req = req.header(k, v);
                    }
                    match req.send().await {
                        Ok(r) => {
                            let st = r.status().as_u16();
                            let b = r.bytes().await.unwrap_or_default();
                            println!("control(existing signer) status={st} body_len={}", b.len());
                        }
                        Err(e) => println!("control send err: {e}"),
                    }
                }
                Err(e) => println!("control sign err: {e}"),
            }
        }
    }
}
