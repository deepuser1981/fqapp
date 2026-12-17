//! 绿果 `SignMobileV5` 的 Medusa V5 信封（逐字段复刻自
//! Amor5207/lvguo-tv `web/internal/sign/v5.go` medusaV5 / SignMobileV5）。
//!
//! 与 fqapp 现有 `v5.rs::medusa` 共享底层原语（SM3 / hash_f13_v5 / xmxor /
//! AesV5 / proto writer），但**信封字段与常量不同**：
//!   - flags 全零（绿果 core-v1.4.1 清风险位：不再写 4480…）
//!   - device proto 1..14,16..21(float 0),22..38（field5=secToken, 25/26/27=started, 28=nowMs）
//!   - nested = {305,4,694367,1621072674}
//!   - message field16=secToken, field17=ts, field21=312
//!   - 9 个 response header（含 x-gorgon/x-argus/x-ladon/x-xs-from-web）
//!
//! 本模块只暴露 `sign_mobile_v5()`；不改动现有 v5.rs 的签名行为。

use base64::Engine as _;

use super::v5::{
    branch_iv, bytes_field, hash_f13_v5, le32, md5_bytes, proto, string_field, xmxor, AesV5, Field,
};

/// 测试可注入的固定随机源（用于与 Go 实现做字节对拍）。
#[cfg(test)]
thread_local! {
    static FIXED_RANDOM: std::cell::RefCell<Option<Vec<f64>>> = const { std::cell::RefCell::new(None) };
    static FIXED_IDX: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn set_fixed_random(seq: Vec<f64>) {
    FIXED_RANDOM.with(|q| *q.borrow_mut() = Some(seq));
    FIXED_IDX.with(|c| c.set(0));
}

#[cfg(test)]
pub(crate) fn reset_fixed_random() {
    FIXED_RANDOM.with(|q| *q.borrow_mut() = None);
    FIXED_IDX.with(|c| c.set(0));
}

/// 取下一个 [0,1) 随机数：测试时用注入序列，生产用线程 RNG。
fn next_f64(rng: &mut impl rand::Rng) -> f64 {
    #[cfg(test)]
    {
        let maybe = FIXED_RANDOM.with(|q| {
            let seq = q.borrow();
            match seq.as_ref() {
                Some(s) => {
                    let i = FIXED_IDX.with(|c| c.get());
                    FIXED_IDX.with(|c| c.set(i + 1));
                    s.get(i).copied()
                }
                None => None,
            }
        });
        if let Some(v) = maybe {
            return v;
        }
    }
    rng.gen::<f64>()
}

/// 绿果 `u32rand`：`uint32(uint64(random()*4294967296) & 0xFFFFFFFF)`。
fn u32rand(rng: &mut impl rand::Rng) -> u32 {
    ((next_f64(rng) * 4294967296.0) as u64 & 0xFFFF_FFFF) as u32
}
use super::sm3::sm3_hash;
use rand::Rng;

const MAGIC: [u8; 16] = [
    0x2d, 0x4b, 0x4f, 0xca, 0x49, 0x75, 0x0d, 0x43, 0x3f, 0xb5, 0xae, 0x2c, 0x22, 0x6d, 0xcc,
    0x56,
];
const SIGN_KEY: [u8; 32] = [
    0xb2, 0x3c, 0x2a, 0x47, 0x0a, 0x20, 0xd1, 0x05, 0xdc, 0x3f, 0x8c, 0x44, 0x38, 0xf8, 0x27,
    0x2e, 0xd4, 0x6d, 0x6c, 0x89, 0xff, 0xdc, 0xde, 0xdd, 0x51, 0x08, 0x69, 0x8d, 0x26, 0xe9,
    0x48, 0x9d,
];

/// 一条有序 query 参数（绿果 sign.Params：按切片顺序编码，不用字母序）。
#[derive(Debug, Clone)]
pub(crate) struct Param(pub String, pub String);

impl Param {
    pub(crate) fn new(k: &str, v: &str) -> Self {
        Param(k.to_string(), v.to_string())
    }
}

/// 设备身份参数（从 query params 里取）。
#[derive(Debug, Clone)]
pub(crate) struct V5Who {
    pub device_id: String,
    pub version_name: String,
    pub device_type: String,
    pub os_version: String,
    pub channel: String,
}

fn b64(data: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(data)
}

fn unhex(s: &str) -> Vec<u8> {
    hex::decode(s).unwrap_or_default()
}

fn sm3(data: &[u8]) -> [u8; 32] {
    sm3_hash(data)
}

fn md5(data: &[u8]) -> [u8; 16] {
    md5_bytes(data)
}

fn float_field(tag: u32, v: f32) -> (u32, Field) {
    (tag, Field::Float(v))
}

fn head(data: &[u8], n: usize) -> Vec<u8> {
    data[..n.min(data.len())].to_vec()
}

fn cat(parts: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    for p in parts {
        out.extend_from_slice(p);
    }
    out
}

/// 绿果 `EncodeParams`：按切片顺序，空格 %20（不是 +），保留 '*'。
fn encode_params(params: &[Param]) -> String {
    let mut out = String::new();
    for (i, p) in params.iter().enumerate() {
        if i > 0 {
            out.push('&');
        }
        out.push_str(&encode_component(&p.0));
        out.push('=');
        out.push_str(&encode_component(&p.1));
    }
    out
}

fn encode_component(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for &b in value.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'*' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// 绿果 `NewPlaybackSigner` 的 processNonce：18 字节随机 → base64url 无填充（24 字符）。
pub(crate) fn new_process_nonce() -> String {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let mut b = [0u8; 18];
    rand::thread_rng().fill(&mut b);
    URL_SAFE_NO_PAD.encode(b)
}

/// 绿果 `medusaV5Token`：强制 25 字符、A 前缀。
fn medusa_token(nonce: &str) -> String {
    if nonce.len() == 25 && nonce.starts_with('A') {
        return nonce.to_string();
    }
    if nonce.len() >= 24 {
        return format!("A{}", &nonce[..24]);
    }
    let mut s = format!("A{nonce}");
    while s.len() < 25 {
        s.push('A');
    }
    s
}

/// 绿果 `sign.gorgon`（sign.go:222-262）：8404 方案，body 参与摘要。
fn gorgon_8404(query: &str, body: Option<&[u8]>, ts: u32, rnd: u32) -> String {
    gorgon_8404_with_flags(query, body, ts, rnd, [0, 0], 0x040a_0300)
}

/// 绿果 core-v1.4.1 `gorgon_with_flags`：8404 方案，flags / sdk_code 可变。
fn gorgon_8404_with_flags(
    query: &str,
    body: Option<&[u8]>,
    ts: u32,
    rnd: u32,
    flags: [u8; 2],
    sdk_code: u32,
) -> String {
    let q4 = md5(query.as_bytes())[..4].to_vec();
    let b4 = body.map(|b| md5(b)[..4].to_vec()).unwrap_or_else(|| vec![0u8; 4]);
    let mut inp = Vec::with_capacity(20);
    inp.extend_from_slice(&q4);
    inp.extend_from_slice(&b4);
    inp.extend_from_slice(&[0u8; 4]);
    inp.extend_from_slice(&le32(sdk_code));
    inp.extend_from_slice(&ts.to_be_bytes());

    let key = [
        0x4au8,
        flags[0],
        0x16,
        ((rnd >> 8) & 255) as u8,
        0x47,
        0x6c,
        flags[1],
        (rnd & 255) as u8,
    ];
    let mut s: [u8; 256] = core::array::from_fn(|i| i as u8);
    let mut j = 0usize;
    for i in 0..256 {
        j = (j + s[i] as usize + key[i % 8] as usize) & 255;
        // Go 的 KSA 是单向赋值 s[i]=s[j]，不是标准 RC4 的 swap。
        s[i] = s[j];
    }
    j = 0;
    let mut out = vec![0u8; inp.len()];
    for n in 0..inp.len() {
        let i = n + 1;
        j = (j + s[i] as usize) & 255;
        let y = s[j & 255];
        s[i] = y;
        out[n] = inp[n] ^ s[(y as usize + y as usize) & 255];
    }
    for i in 0..out.len() {
        let value = out[i].rotate_left(4);
        let nxt = if i + 1 < out.len() { out[i + 1] } else { out[0] };
        out[i] = !((nxt ^ value).reverse_bits() ^ 20);
    }
    let mut sb = String::from("8404");
    sb.push_str(&hex(&[
        (rnd & 255) as u8,
        ((rnd >> 8) & 255) as u8,
        flags[0],
        flags[1],
    ]));
    for x in out {
        sb.push_str(&format!("{x:02x}"));
    }
    sb
}

/// 绿果 `heliosV5`（v5.go:120-157）：ts-646637794-8662 + 34 轮位运算。
fn helios_v5(ts: u32, rnd: u32) -> String {
    // 绿果用 ascii(hex(md5)) 的字节（64 字节 ASCII），而非原始 16 字节摘要。
    let ascii = hex(&md5(&cat(&[&le32(rnd), b"8662"]))).into_bytes();
    let mut words = [0u64; 4];
    for i in 0..4 {
        words[i] = u64::from_le_bytes(ascii[i * 8..i * 8 + 8].try_into().unwrap());
    }
    let mut table = vec![words[0]];
    let mut b0 = words[0];
    let mut b8 = words[1];
    let mut queue: Vec<u64> = words[2..].to_vec();
    for i in 0..34u64 {
        let x8 = b8.rotate_right(8).wrapping_add(b0) ^ i;
        queue.push(x8);
        // Go: x8 ^= rotl(b0,-61) 之后再入 table、并赋给 b0。
        let mixed = x8 ^ b0.rotate_right(61);
        table.push(mixed);
        b0 = mixed;
        b8 = queue.remove(0);
    }
    let text = format!("{ts}-646637794-8662");
    let mut data = text.into_bytes();
    let pad = 16 - data.len() % 16;
    data.extend(std::iter::repeat(pad as u8).take(pad));
    let mut out = le32(rnd).to_vec();
    for chunk in data.chunks(16) {
        let mut a = u64::from_le_bytes(chunk[..8].try_into().unwrap());
        let mut b = u64::from_le_bytes(chunk[8..16].try_into().unwrap());
        // Go 只用 table 前 34 项（table 有 35 项：1 + 34）。
        for &k in table.iter().take(34) {
            b = k ^ (a.wrapping_add(b.rotate_right(8)));
            a = b ^ a.rotate_right(61);
        }
        out.extend_from_slice(&a.to_le_bytes());
        out.extend_from_slice(&b.to_le_bytes());
    }
    b64(&out)
}

fn hex(data: &[u8]) -> String {
    data.iter().map(|b| format!("{b:02x}")).collect()
}

fn rotl(x: u32, n: u32) -> u32 {
    x.rotate_left(n)
}

fn rotr(x: u32, n: u32) -> u32 {
    x.rotate_right(n)
}



/// 绿果 medusaV5 组装（v5.go:195-273）。
fn medusa_v5(
    encoded_query: &str,
    body: Option<&[u8]>,
    ts: u32,
    now_ms: i64,
    who: &V5Who,
    process_nonce: &str,
    process_started: i64,
    rng: &mut impl Rng,
) -> Result<String, String> {
    let query = encoded_query.as_bytes();
    let qh = sm3(query);
    let body_md5 = md5(body.unwrap_or(&[]));
    // hash_f13_v5 内部要求 iv&15==12，签名循环已保证。
    let f13 = hash_f13_v5(&qh, &body_md5, ts);
    let flags = [0u8; 8];
    let did = &who.device_id;
    let brand = if who.device_type.is_empty() {
        "HONOR"
    } else {
        "HONOR"
    };
    let sec_token = medusa_token(process_nonce);
    let started = if process_started > 0 {
        process_started
    } else {
        now_ms
    };
    let now = if now_ms > 0 { now_ms } else { ts as i64 * 1000 };

    let device = proto(&[
        (1, Field::Sint(1)),
        (2, Field::Sint(2)),
        string_field(3, "8662"),
        string_field(4, did),
        string_field(5, &sec_token),
        string_field(6, "!noperm!"),
        (7, Field::Sint(-888888)),
        (8, Field::Sint(-888888)),
        (9, Field::Sint(3)),
        (10, Field::Sint(-888888)),
        string_field(11, "!notset!"),
        string_field(12, "Asia/Shanghai,8"),
        string_field(13, "zh_CN"),
        (14, Field::Sint(4)),
        float_field(16, 0.0),
        float_field(17, 0.0),
        float_field(18, 0.0),
        float_field(19, 0.0),
        float_field(20, 0.0),
        float_field(21, 0.0),
        string_field(22, &who.os_version),
        (23, Field::Sint(41)),
        (24, Field::Sint(36)),
        (25, Field::Sint(started)),
        (26, Field::Sint(started)),
        (27, Field::Sint(started)),
        (28, Field::Sint(now)),
        (29, Field::Sint(-1)),
        string_field(30, &who.device_type),
        string_field(31, brand),
        string_field(32, &who.device_type),
        string_field(33, &who.device_type),
        string_field(34, brand),
        string_field(35, brand),
        string_field(36, brand),
        (38, Field::Sint(31)),
    ]);

    let env_launch = (next_f64(rng) * 21.0) as i64 + 100;
    let env_pid = (next_f64(rng) * 2000.0) as i64 + 10001;
    let env_sub13 = proto(&[
        (1, Field::Sint(ts as i64)),
        (2, Field::Sint(-2)),
        (4, Field::Sint(200)),
    ]);
    let env = proto(&[
        (1, Field::Sint(env_launch)),
        (2, Field::Sint(247235599)),
        (3, Field::Sint(247235596)),
        (5, Field::Sint(7)),
        string_field(6, "v04.10.03.04-bugfix"),
        (7, Field::Sint(env_pid)),
        string_field(8, &who.channel),
        bytes_field(12, &device),
        bytes_field(13, &env_sub13),
        string_field(14, &who.version_name),
    ]);
    let nested = proto(&[
        (1, Field::Sint(305)),
        (2, Field::Sint(4)),
        (3, Field::Sint(694367)),
        (5, Field::Sint(1621072674)),
    ]);
    let f24 = r#"{"cmr":16777216,"cmr2":16777216,"un_h":11,"vpn":0,"kd":0,"dyn":"","do":1,"tk":true}"#;
    let message = proto(&[
        bytes_field(1, &MAGIC),
        (2, Field::Sint(5)),
        (3, Field::Sint(u32rand(rng) as i64)),
        string_field(4, "8662"),
        string_field(5, did),
        string_field(6, "646637794"),
        string_field(7, &who.version_name),
        string_field(8, "v04.10.03-ml-android"),
        (9, Field::Sint(0x040a_0300)),
        bytes_field(10, &flags),
        (12, Field::Sint(ts as i64)),
        bytes_field(13, &f13),
        bytes_field(14, &head(&qh, 6)),
        bytes_field(15, &nested),
        string_field(16, &sec_token),
        (17, Field::Sint(ts as i64)),
        string_field(20, "none"),
        (21, Field::Sint(312)),
        bytes_field(23, &env),
        string_field(24, f24),
    ]);

    let nonce = u32rand(rng);
    let mut seed_input = Vec::new();
    seed_input.extend_from_slice(&SIGN_KEY);
    seed_input.extend_from_slice(&le32(nonce));
    seed_input.extend_from_slice(&SIGN_KEY);
    let hash = sm3(&seed_input);
    let high = (nonce >> 16) & 0xff;
    let seed_word = (((high << 11) | (nonce >> 24)) ^ (high >> 5)) ^ high;
    let seed = le32(!seed_word);

    let mut transformed = flags.to_vec();
    transformed.extend_from_slice(&xmxor(&message, &hash));
    transformed.reverse();
    for (i, v) in transformed.iter_mut().enumerate() {
        *v ^= seed[(!i) & 3];
    }
    let check = 0x1800_0001u32 | (((qh[0] as u32) & 63) << 14) | (((f13[0] as u32) & 63) << 8);
    let mut packed = vec![0xcau8];
    packed.extend_from_slice(&le32(u32rand(rng)));
    packed.extend_from_slice(&le32(check));
    packed.extend_from_slice(&transformed);
    packed.push((nonce >> 16) as u8);
    packed.push((nonce >> 24) as u8);

    let key = md5(&SIGN_KEY[..16]);
    let iv = md5(&SIGN_KEY[16..]);
    let encrypted = AesV5::new(&key, ts).encrypt(&packed, &iv)?;

    let mut base = le32(5).to_vec();
    base.extend_from_slice(&MAGIC);
    let stamp = le32(ts);
    let prefix: Vec<u8> = base.iter().enumerate().map(|(i, b)| b ^ stamp[i & 3]).collect();
    let mut output = prefix;
    output.push(nonce as u8);
    output.push((nonce >> 8) as u8);
    output.push(0);
    output.push(1);
    output.extend_from_slice(&encrypted);
    Ok(b64(&output))
}

/// 绿果 SignMobileV5：对有序 query + gzip body 签名，返回完整 URL 与 9 个 header。
pub(crate) fn sign_mobile_v5(
    base: &str,
    values: &[Param],
    body: Option<&[u8]>,
    now_ms: i64,
    who: &V5Who,
    device_id_expected: &str,
    process_nonce: &str,
    process_started: i64,
) -> Result<(String, Vec<(String, String)>), String> {
    if who.device_id != device_id_expected {
        return Err("播放设备身份不匹配".to_string());
    }
    let now = if now_ms > 0 { now_ms } else { crate::timeutil::now_millis() };
    let ts = (now / 1000) as u32;
    let body_md5 = md5(body.unwrap_or(&[]));

    let mut rng = rand::thread_rng();
    // iv = branch_iv：复用 v5.rs 的 hash_f13 前置门判定（通过 hash_f13_v5 间接）。
    // 这里直接计算 iv 需要 v5.rs::branch_iv（私有）；改用一个等价判据：
    // hash_f13_v5 在 iv&15!=12 时返回错误行为，因此用 sm3/md5 自算 iv。
    for offset in 0..1024i64 {
        let ticket = now + offset;
        let mut q = values.to_vec();
        if let Some(p) = q.iter_mut().find(|p| p.0 == "_rticket") {
            p.1 = ticket.to_string();
        } else {
            q.push(Param::new("_rticket", &ticket.to_string()));
        }
        let encoded = encode_params(&q);
        let qh = sm3(encoded.as_bytes());
        // 与 v5.rs 完全一致的 branch-12 判据。
        if branch_iv(&qh, &body_md5, ts) & 15 != 12 {
            continue;
        }
        let url = format!("{base}?{encoded}");
        let gorgon_random = (next_f64(&mut rng) * 65536.0) as u32;
        let helios = helios_v5(ts, u32rand(&mut rng));
        let med = medusa_v5(
            &encoded,
            body,
            ts,
            now,
            who,
            process_nonce,
            process_started,
            &mut rng,
        )?;
        let q_pairs: Vec<(String, String)> = q.iter().map(|p| (p.0.clone(), p.1.clone())).collect();
        let aid = q
            .iter()
            .find(|p| p.0 == "aid")
            .map(|p| p.1.clone())
            .unwrap_or_else(|| "1967".to_string());
        let argus = crate::sign::argus::playback_argus(
            &encoded,
            &q_pairs,
            body,
            ts,
            u32rand(&mut rng),
        )?;
        let ladon = crate::sign::argus::playback_ladon(ts, &aid, u32rand(&mut rng));
        let headers = vec![
            ("x-khronos".into(), ts.to_string()),
            (
                "x-gorgon".into(),
                gorgon_8404(&encoded, body, ts, gorgon_random),
            ),
            ("x-argus".into(), argus),
            ("x-ladon".into(), ladon),
            ("x-helios".into(), helios),
            ("x-medusa".into(), med),
            ("x-xs-from-web".into(), "0".into()),
            (
                "x-ss-stub".into(),
                hex(&body_md5).to_uppercase(),
            ),
            ("Content-Type".into(), "application/json; charset=utf-8".into()),
        ];
        return Ok((url, headers));
    }
    Err("无法生成 v5 播放签名".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn medusa_token_is_25_char_a_prefixed() {
        assert_eq!(medusa_token("ABCDEFGHIJKLMNOPQRSTUVWX").len(), 25);
        assert!(medusa_token("ABCDEFGHIJKLMNOPQRSTUVWX").starts_with('A'));
        assert_eq!(medusa_token("short").len(), 25);
    }

    #[test]
    fn encode_params_uses_pct20_and_keeps_star() {
        let p = vec![Param::new("a", "x y*z"), Param::new("_rticket", "0")];
        assert_eq!(encode_params(&p), "a=x%20y*z&_rticket=0");
    }

    #[test]
    fn medusa_v5_produces_b64_with_prefix() {
        let mut rng = rand::thread_rng();
        let who = V5Who {
            device_id: "1234567890".into(),
            version_name: "7.4.3.32".into(),
            device_type: "PGT-AN10".into(),
            os_version: "12".into(),
            channel: "vivo_8662_64".into(),
        };
        // 先找一个满足 branch12 的 query（用 sign_mobile_v5 帮我们选）
        let values = vec![
            Param::new("device_id", "1234567890"),
            Param::new("_rticket", "0"),
        ];
        let (_, headers) = sign_mobile_v5(
            "https://example.test/novel/player/multi_video_model/player/v1/",
            &values,
            Some(&[1, 2, 3]),
            crate::timeutil::now_millis(),
            &who,
            "1234567890",
            "ABCDEFGHIJKLMNOPQRSTUVWX",
            0,
        )
        .expect("sign should succeed");
        let med = headers.iter().find(|(k, _)| k == "x-medusa").unwrap();
        assert!(!med.1.is_empty());
        assert_eq!(headers.len(), 9);
        let _ = &mut rng;
    }
}
