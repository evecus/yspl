use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use chrono::{DateTime, FixedOffset, NaiveDateTime, TimeZone};
use parking_lot::Mutex;
use url::Url;

use crate::constants::*;
use crate::error::{Result, YsptpError};
use crate::http_client::HttpClient;
use crate::identity::{is_ts_url, playback_request_headers};
use crate::state::{AppState, SharedChannel};
use crate::util::{
    b64_urlsafe_nopad_decode, b64_urlsafe_nopad_encode, log, now_f64, rust_round,
};

static HTTP: OnceLock<HttpClient> = OnceLock::new();

pub fn client() -> &'static HttpClient {
    HTTP.get_or_init(|| HttpClient::new(10.0, false).expect("HTTP client init failed"))
}

pub struct ApiFlowLimiter {
    min_interval: f64,
    jitter: f64,
    last_call: Mutex<f64>,
}

impl ApiFlowLimiter {
    pub fn new(min_interval_ms: i64, jitter_ms: i64) -> Self {
        Self {
            min_interval: min_interval_ms as f64 / 1000.0,
            jitter: jitter_ms as f64 / 1000.0,
            last_call: Mutex::new(0.0),
        }
    }

    pub async fn wait_slot(&self) {
        let now = now_f64();
        let target_delay = self.min_interval + rand::random::<f64>() * self.jitter;
        let diff = now - *self.last_call.lock();
        if diff < target_delay {
            tokio::time::sleep(Duration::from_secs_f64(target_delay - diff)).await;
        }
        *self.last_call.lock() = now_f64();
    }
}

pub fn rs_lines(text: &str) -> Vec<String> {
    let norm = text.replace("\r\n", "\n");
    let mut lines: Vec<String> = norm.split('\n').map(|s| s.to_string()).collect();
    if norm.ends_with('\n') {
        lines.pop();
    }
    for ln in &mut lines {
        if ln.ends_with('\r') {
            ln.pop();
        }
    }
    lines
}

/// 对 `#EXT-X-*` 标签中的 `URI="..."` 属性做绝对化（对齐 Python 20261125 新增逻辑）。
fn absolutize_ext_x_uri_attrs(line: &str, base: &Url) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    loop {
        match rest.find("URI=\"") {
            Some(pos) => {
                let prev_ok = pos > 0
                    && matches!(rest.as_bytes()[pos - 1], b':' | b',');
                let uri_start = pos + "URI=\"".len();
                let after = &rest[uri_start..];
                match after.find('"') {
                    Some(end) if prev_ok => {
                        let raw = &after[..end];
                        let joined = base
                            .join(raw)
                            .map(|u| u.to_string())
                            .unwrap_or_else(|_| raw.to_string());
                        out.push_str(&rest[..uri_start]);
                        out.push_str(&joined);
                        rest = &after[end..];
                    }
                    _ => {
                        out.push_str(&rest[..uri_start]);
                        rest = &rest[uri_start..];
                    }
                }
            }
            None => {
                out.push_str(rest);
                break;
            }
        }
    }
    out
}

pub fn rewrite_playlist_urls(text: &str, base_url: &str) -> String {
    let has_base = Url::parse(base_url)
        .map(|u| !u.scheme().is_empty() && u.host_str().is_some())
        .unwrap_or(false);
    let base = Url::parse(base_url).ok();
    let mut out = String::new();
    for orig_line in rs_lines(text) {
        let mut line = orig_line;
        let stripped = line.trim();
        if has_base && stripped.starts_with("#EXT-X-") && stripped.contains("URI=\"") {
            if let Some(b) = base.as_ref() {
                line = absolutize_ext_x_uri_attrs(&line, b);
            }
        }
        let stripped = line.trim();
        if stripped.is_empty() || stripped.starts_with('#') {
            out.push_str(&line);
        } else if has_base {
            let joined = base
                .as_ref()
                .and_then(|b| b.join(stripped).ok())
                .map(|u| u.to_string())
                .unwrap_or_else(|| stripped.to_string());
            out.push_str(&joined);
        } else {
            out.push_str(&line);
        }
        out.push('\n');
    }
    out
}

pub fn proxy_playlist_ts_urls(playlist: &str, proxy_origin: &str, proxy_prefix: Option<&str>) -> String {
    let origin = proxy_prefix.unwrap_or(proxy_origin).trim_end_matches('/');
    let proxy_query = if proxy_prefix.is_some() { "/proxy?ts=" } else { "/proxy.ts?=" };
    let mut out = String::new();
    for line in rs_lines(playlist) {
        let stripped = line.trim();
        if stripped.is_empty() || stripped.starts_with('#') {
            out.push_str(&line);
        } else if is_ts_url(stripped) {
            let encoded = b64_urlsafe_nopad_encode(stripped.as_bytes());
            out.push_str(&format!("{origin}{proxy_query}{encoded}"));
        } else {
            out.push_str(&line);
        }
        out.push('\n');
    }
    out
}

// Python 20261125：inject_hls_discontinuity 已被 timeline::LiveTimeline 取代并删除。

fn set_header(h: &mut Vec<(String, String)>, key: &str, value: &str) {
    if let Some(item) = h.iter_mut().find(|(k, _)| k.eq_ignore_ascii_case(key)) {
        item.1 = value.to_string();
    } else {
        h.push((key.to_string(), value.to_string()));
    }
}

fn pairs(h: &[(String, String)]) -> Vec<(&str, &str)> {
    h.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect()
}

/// 对齐 Python 20261125 `highest_muxed_variant`：
/// 从 master playlist 中选 BANDWIDTH 最高的变体；含 EXT-X-MEDIA URI 时返回 None。
pub fn highest_muxed_variant(playlist: &str) -> Option<String> {
    let lines: Vec<String> = playlist
        .lines()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if lines
        .iter()
        .any(|s| s.starts_with("#EXT-X-MEDIA:") && s.contains("URI=\""))
    {
        return None;
    }
    let mut variants: Vec<(i64, String)> = Vec::new();
    for (tag, uri) in lines.iter().zip(lines.iter().skip(1)) {
        if tag.starts_with("#EXT-X-STREAM-INF:") && !uri.starts_with('#') {
            let attrs = tag.split_once(':').map(|x| x.1).unwrap_or("");
            let bandwidth = attrs
                .split(',')
                .filter_map(|p| p.split_once('='))
                .find(|(k, _)| k.trim() == "BANDWIDTH")
                .and_then(|(_, v)| v.trim().parse::<i64>().ok())
                .unwrap_or(0);
            variants.push((bandwidth, uri.clone()));
        }
    }
    variants
        .into_iter()
        .max_by_key(|(bw, _)| *bw)
        .map(|(_, uri)| uri)
}

fn url_origin(parsed: &Url) -> (String, String) {
    let host = parsed.host_str().unwrap_or("").to_string();
    let authority = match parsed.port() {
        Some(p) => format!("{host}:{p}"),
        None => host.clone(),
    };
    (parsed.scheme().to_string(), authority)
}

fn is_same_origin(a: &(String, String), b: &(String, String)) -> bool {
    a == b
}

/// 不依赖 AppState 的安全代理 URL 检查（对齐 Python `_is_safe_engine_proxy_url`）。
pub fn is_safe_engine_proxy_target(
    target: &str,
    suffixes: &[&'static str],
    engine_port: u16,
    depth: u8,
) -> bool {
    if depth > 2 {
        return false;
    }
    let Ok(parsed) = Url::parse(target) else { return false };
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return false;
    }
    let host = parsed.host_str().unwrap_or("").to_lowercase();
    if host.is_empty() {
        return false;
    }
    if host == "127.0.0.1" || host == "localhost" {
        if parsed.port() != Some(engine_port) || !parsed.path().starts_with("/segment") {
            return false;
        }
        let qs: HashMap<String, String> =
            url::form_urlencoded::parse(parsed.query().unwrap_or("").as_bytes())
                .map(|(k, v)| (k.into_owned(), v.into_owned()))
                .collect();
        return qs
            .get("url")
            .map(|inner| is_safe_engine_proxy_target(inner, suffixes, engine_port, depth + 1))
            .unwrap_or(false);
    }
    suffixes.iter().any(|s| host == s[1..] || host.ends_with(s))
}

pub async fn fetch_playlist_http1(
    client: &HttpClient,
    final_url: &str,
    playback_headers: &HashMap<String, String>,
    suffixes: &[&'static str],
    engine_port: u16,
) -> Result<(u16, String, String)> {
    let mut current_url = final_url.to_string();
    let mut variant_request = false;
    let original_origin = Url::parse(final_url).ok().map(|u| url_origin(&u));
    for _ in 0..4 {
        let parsed = Url::parse(&current_url)
            .map_err(|e| YsptpError::new(format!("invalid final URL: {e}")))?;
        if parsed.scheme() != "http" && parsed.scheme() != "https" {
            return Err(YsptpError::new(format!(
                "manual playlist fetch currently expects http or https URL, got {}", parsed.scheme()
            )));
        }
        let origin = url_origin(&parsed);
        if variant_request
            && !is_same_origin(&origin, original_origin.as_ref().unwrap_or(&origin))
            && !is_safe_engine_proxy_target(&current_url, suffixes, engine_port, 0)
        {
            return Err(YsptpError::new("unexpected variant playlist host"));
        }
        let host = parsed.host_str().unwrap_or("").to_string();
        if host.is_empty() {
            return Err(YsptpError::new("final URL missing host"));
        }
        let host_header = match parsed.port() {
            Some(p) => format!("{host}:{p}"),
            None => host.clone(),
        };
        let mut headers = playback_request_headers(playback_headers, None);
        if variant_request && !is_same_origin(&origin, original_origin.as_ref().unwrap_or(&origin)) {
            // 跨源变体请求精简头（对齐 Python 20261125）
            headers.retain(|(k, _)| {
                matches!(
                    k.to_ascii_lowercase().as_str(),
                    "accept" | "accept-encoding" | "connection" | "user-agent"
                )
            });
        }
        set_header(&mut headers, "Host", &host_header);
        let raw = client.raw_client();
        let resp = raw
            .get(&current_url)
            .headers(to_header_map(&pairs(&headers)))
            .timeout(Duration::from_secs(20))
            .send()
            .await
            .map_err(|e| YsptpError::new(crate::error::normalize_network_error(&e)))?;
        let status = resp.status().as_u16();
        let loc = resp.headers().get("location").and_then(|v| v.to_str().ok()).map(|s| s.to_string());
        let content_type = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("application/vnd.apple.mpegurl")
            .to_string();
        let body = resp.bytes().await.map_err(|e| YsptpError::new(crate::error::normalize_network_error(&e)))?;
        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            if let Some(loc) = loc {
                current_url = Url::parse(&current_url)
                    .ok()
                    .and_then(|b| b.join(&loc).ok())
                    .map(|u| u.to_string())
                    .unwrap_or(loc);
                continue;
            }
        }
        let mut text = String::from_utf8_lossy(&body).into_owned();
        if (200..300).contains(&status) {
            if text.contains("#EXT-X-STREAM-INF:") {
                if let Some(variant) = highest_muxed_variant(&text) {
                    let child = Url::parse(&current_url)
                        .ok()
                        .and_then(|b| b.join(&variant).ok())
                        .map(|u| u.to_string());
                    if let Some(child) = child {
                        let child_origin = Url::parse(&child).ok().map(|u| url_origin(&u));
                        let child_ok = child_origin.as_ref().map(|o| is_same_origin(o, &origin)).unwrap_or(false)
                            || is_safe_engine_proxy_target(&child, suffixes, engine_port, 0);
                        if child_ok {
                            current_url = child;
                            variant_request = true;
                            continue;
                        }
                    }
                }
            }
            text = rewrite_playlist_urls(&text, &current_url);
        }
        return Ok((status, content_type, text));
    }
    Err(YsptpError::new("too many redirects or nested variants fetching playlist"))
}

fn to_header_map(headers: &[(&str, &str)]) -> reqwest::header::HeaderMap {
    let mut map = reqwest::header::HeaderMap::new();
    for (k, v) in headers {
        if let (Ok(n), Ok(val)) = (
            k.parse::<reqwest::header::HeaderName>(),
            reqwest::header::HeaderValue::from_str(v),
        ) {
            map.insert(n, val);
        }
    }
    map
}

pub fn query_param(url: &str, name: &str) -> Option<String> {
    let (_, query) = url.split_once('?')?;
    for pair in query.split('&') {
        let (key, _, value) = pair.partition_once('=');
        if key == name {
            return Some(value.to_string());
        }
    }
    None
}

trait PartitionOnce {
    fn partition_once(&self, sep: char) -> (&str, &str, &str);
}
impl PartitionOnce for str {
    fn partition_once(&self, sep: char) -> (&str, &str, &str) {
        match self.find(sep) {
            Some(i) => (&self[..i], &self[i..i + 1], &self[i + 1..]),
            None => (self, "", ""),
        }
    }
}

pub fn proxy_ts_token(url: &str) -> Option<String> {
    let (_, query) = url.split_once('?')?;
    if let Some(t) = query.strip_prefix('=') {
        return if t.is_empty() { None } else { Some(t.to_string()) };
    }
    if let Some(t) = query_param(url, "ts") {
        return Some(t);
    }
    if let Some(t) = query_param(url, "url") {
        return Some(t);
    }
    if !query.is_empty() && !query.contains('=') {
        return Some(query.to_string());
    }
    None
}

pub fn decode_proxy_ts_url(token: &str) -> Result<String> {
    let raw = b64_urlsafe_nopad_decode(token)
        .ok_or_else(|| YsptpError::new("invalid proxy ts token"))?;
    let value = String::from_utf8(raw)
        .map_err(|e| YsptpError::new(format!("proxy ts token is not UTF-8: {e}")))?;
    let parsed = Url::parse(&value)
        .map_err(|e| YsptpError::new(format!("proxy ts token is not a URL: {e}")))?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return Err(YsptpError::new(format!(
            "proxy ts currently requires http or https URL, got {}", parsed.scheme()
        )));
    }
    if !parsed.path().to_lowercase().ends_with(".ts") {
        return Err(YsptpError::new("proxy ts URL is not a .ts segment"));
    }
    Ok(value)
}

fn cst() -> FixedOffset {
    FixedOffset::east_opt(8 * 3600).unwrap()
}

pub fn parse_catchup_time_val(val_str: Option<&str>) -> Option<i64> {
    let val = val_str?.trim();
    if val.is_empty() {
        return None;
    }
    let is_utc = val.to_uppercase().ends_with('Z');
    if val.contains('T') || (val.contains('-') && val.contains(':')) {
        let iso = if is_utc {
            format!("{}+00:00", &val[..val.len() - 1])
        } else {
            val.to_string()
        };
        if let Ok(dt) = DateTime::parse_from_rfc3339(&iso) {
            return Some(dt.timestamp());
        }
        for fmt in ["%Y-%m-%dT%H:%M:%S", "%Y-%m-%d %H:%M:%S", "%Y-%m-%dT%H:%M:%S%.f"] {
            if let Ok(naive) = NaiveDateTime::parse_from_str(&iso, fmt) {
                return Some(cst().from_local_datetime(&naive).single()?.timestamp());
            }
        }
    }
    let clean = {

        let mut s = String::new();
        let mut chars = val.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '.' {
                while let Some(&d) = chars.peek() {
                    if d.is_ascii_digit() { chars.next(); } else { break; }
                }
            } else {
                s.push(c);
            }
        }
        s
    };
    let digits: String = clean.chars().filter(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return None;
    }
    if digits.len() == 10 {
        return digits.parse::<i64>().ok();
    }
    if digits.len() == 13 {
        return digits.parse::<i64>().ok().map(|v| v / 1000);
    }
    let tz = if is_utc { FixedOffset::east_opt(0).unwrap() } else { cst() };
    if digits.len() >= 14 {
        if let Ok(naive) = NaiveDateTime::parse_from_str(&digits[..14], "%Y%m%d%H%M%S") {
            return Some(tz.from_local_datetime(&naive).single()?.timestamp());
        }
    }
    if digits.len() == 12 {
        if let Ok(naive) = NaiveDateTime::parse_from_str(&digits, "%Y%m%d%H%M") {
            return Some(tz.from_local_datetime(&naive).single()?.timestamp());
        }
    }
    None
}

pub fn parse_catchup_query(query_str: &str) -> Option<(i64, i64)> {
    if query_str.is_empty() {
        return None;
    }
    let qs: HashMap<String, String> = url::form_urlencoded::parse(query_str.as_bytes())
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    let now = now_f64() as i64;
    let mut start_ts: Option<i64> = None;
    let mut end_ts: Option<i64> = None;
    if let Some(ps) = qs.get("playseek") {
        if let Some((a, b)) = ps.split_once('-') {
            start_ts = parse_catchup_time_val(Some(a));
            end_ts = parse_catchup_time_val(Some(b));
        } else {
            start_ts = parse_catchup_time_val(Some(ps));
        }
    }
    for k in ["start", "utc", "starttime", "end", "lutc", "endtime"] {
        let target = if matches!(k, "end" | "lutc" | "endtime") { &mut end_ts } else { &mut start_ts };
        if target.is_none() {
            *target = parse_catchup_time_val(qs.get(k).map(|s| s.as_str()));
        }
    }
    let start = start_ts?;
    let end = match end_ts {
        Some(e) if e > start => e,
        _ => (start + 60).max((start + 7200).min(now)),
    };
    Some((start, end))
}

type Segment = (f64, String, String);

pub fn seg_key(url: &str, pdt: &str) -> String {
    if !pdt.is_empty() {
        return format!("pdt:{pdt}");
    }
    Url::parse(url)
        .map(|p| format!("{}://{}{}", p.scheme(), p.host_str().unwrap_or(""), p.path()))
        .unwrap_or_else(|_| url.to_string())
}

pub fn defn_label(defn: &str) -> String {
    match defn.trim().to_lowercase().as_str() {
        "fhd" => "1080p".to_string(),
        "shd" => "720p".to_string(),
        _ => if defn.is_empty() { "1080p".to_string() } else { defn.to_string() },
    }
}

/// 对齐 Python 20261125 `_parse_jce_playlist_segments`。
fn parse_jce_playlist_segments(text: &str, base_url: &str) -> Vec<Segment> {
    let base = Url::parse(base_url).ok();
    let mut segs = Vec::new();
    let mut dur = 6.0f64;
    let mut pdt = String::new();
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("#EXTINF:") {
            dur = rest.split(',').next().unwrap_or("").parse::<f64>().unwrap_or(6.0);
        } else if let Some(v) = line.strip_prefix("#EXT-X-PROGRAM-DATE-TIME:") {
            pdt = v.to_string();
        } else if !line.is_empty() && !line.starts_with('#') {
            let url = base
                .as_ref()
                .and_then(|b| b.join(line).ok())
                .map(|u| u.to_string())
                .unwrap_or_else(|| line.to_string());
            segs.push((dur, pdt.clone(), url));
            pdt.clear();
        }
    }
    segs
}

type CatchupKey = (String, i64, i64);

struct CatchupCache {
    map: HashMap<CatchupKey, (String, f64)>,
    order: VecDeque<CatchupKey>,
}

static CATCHUP_CACHE: OnceLock<Mutex<CatchupCache>> = OnceLock::new();

fn catchup_cache() -> &'static Mutex<CatchupCache> {
    CATCHUP_CACHE.get_or_init(|| {
        Mutex::new(CatchupCache {
            map: HashMap::new(),
            order: VecDeque::new(),
        })
    })
}

fn get_cached_catchup_url(key: &CatchupKey) -> Option<String> {
    let now = now_f64();
    let mut st = catchup_cache().lock();
    match st.map.get(key) {
        None => None,
        Some((_, exp)) if now >= *exp => {
            st.map.remove(key);
            st.order.retain(|k| k != key);
            None
        }
        Some((url, _)) => {
            let url = url.clone();
            // LRU move-to-end
            st.order.retain(|k| k != key);
            st.order.push_back(key.clone());
            Some(url)
        }
    }
}

fn set_cached_catchup_url(key: CatchupKey, url: &str) {
    let now = now_f64();
    let mut st = catchup_cache().lock();
    st.order.retain(|k| k != &key);
    st.order.push_back(key.clone());
    st.map.insert(key, (url.to_string(), now + JCE_CATCHUP_CACHE_TTL));
    while st.order.len() > JCE_CATCHUP_CACHE_MAX {
        if let Some(old) = st.order.pop_front() {
            st.map.remove(&old);
        }
    }
}

fn evict_cached_catchup_url(key: &CatchupKey) {
    let mut st = catchup_cache().lock();
    st.map.remove(key);
    st.order.retain(|k| k != key);
}

/// 对齐 Python 20261125 `fetch_jce_catchup_playlist`：
/// 时移回看按 (slug, start, end) 缓存签名 URL（LRU 128 条 / TTL 60s），
/// 主 CDN 失败回退 bkt 备用域名；等待签名期间客户端断开则自动取消（tokio drop）。
pub async fn fetch_jce_catchup_playlist(
    ch: &SharedChannel,
    start_ts: i64,
    end_ts: i64,
) -> Result<String> {
    let (slug, pid, sid, defn) = {
        let c = ch.lock();
        (c.slug.clone(), c.pid.clone(), c.sid.clone(), c.defn.clone())
    };
    let key: CatchupKey = (slug, start_ts, end_ts);
    let headers = crate::jce::jce_playlist_headers();
    for attempt in 0..2 {
        let cached_url = if attempt == 0 { get_cached_catchup_url(&key) } else { None };
        let had_cached = cached_url.is_some();
        let m3u8_url = match cached_url {
            Some(u) => u,
            None => {
                let url = crate::jce::jce_timeshift_url(
                    client(), &pid, &sid, start_ts, end_ts, &defn, true,
                )
                .await?;
                set_cached_catchup_url(key.clone(), &url);
                url
            }
        };
        let mut last_err: Option<YsptpError> = None;
        for cand in crate::jce::jce_playback_candidates(&m3u8_url) {
            match crate::jce::fetch_abs_playlist(client(), &cand, 0, Some(&headers), 8.0).await {
                Ok(pl) if pl.contains("#EXTM3U") => {
                    if cand != m3u8_url {
                        set_cached_catchup_url(key.clone(), &cand);
                    }
                    return Ok(pl);
                }
                Ok(_) => last_err = Some(YsptpError::new("invalid catchup playlist")),
                Err(e) => last_err = Some(e),
            }
        }
        if had_cached {
            evict_cached_catchup_url(&key);
            continue;
        }
        if let Some(e) = last_err {
            return Err(e);
        }
    }
    Err(YsptpError::new("catchup playlist unavailable"))
}

async fn jce_fetch(ch: &SharedChannel, is_foreground: bool) -> Result<Vec<Segment>> {
    let headers = crate::jce::jce_playlist_headers();
    let client_online = || -> bool {
        let c = ch.lock();
        c.has_live_client(LIVE_CLIENT_GRACE_SEC)
    };
    for attempt in 0..2 {
        if is_foreground && !client_online() {
            return Err(YsptpError::jce_disconnected());
        }
        let (cached_url, soft_exp, hard_exp, pid, sid, defn) = {
            let c = ch.lock();
            (
                c.jce_m3u8_url.clone(),
                c.jce_url_soft_expire,
                c.jce_url_hard_expire,
                c.pid.clone(),
                c.sid.clone(),
                c.defn.clone(),
            )
        };
        let now_f = now_f64();
        let can_reuse = !cached_url.is_empty()
            && (now_f < soft_exp
                || (now_f < hard_exp
                    && !is_foreground
                    && crate::jce_gate::global_jce_gate().cooldown_remaining() > 0.0));
        let (m3u8_url, used_cached) = if can_reuse && attempt == 0 {
            (cached_url.clone(), true)
        } else {
            let now_i = now_f as i64;
            let url = crate::jce::jce_timeshift_url(
                client(),
                &pid,
                &sid,
                now_i - JCE_LIVE_PAST_SEC,
                now_i + JCE_LIVE_FUTURE_SEC,
                &defn,
                is_foreground,
            )
            .await?;
            {
                let mut c = ch.lock();
                c.jce_m3u8_url = url.clone();
                c.jce_url_soft_expire = now_f + JCE_LIVE_SOFT_TTL_SEC;
                c.jce_url_hard_expire = now_f + JCE_LIVE_HARD_TTL_SEC;
            }
            (url, false)
        };
        let mut last_err: Option<YsptpError> = None;
        for cand in crate::jce::jce_playback_candidates(&m3u8_url) {
            if is_foreground && !client_online() {
                return Err(YsptpError::jce_disconnected());
            }
            match client()
                .send_timeout(reqwest::Method::GET, &cand, &pairs(&headers), None, Duration::from_secs(6))
                .await
            {
                Ok(resp) => {
                    let final_url = if resp.final_url.is_empty() { cand.clone() } else { resp.final_url.clone() };
                    let segs = parse_jce_playlist_segments(&resp.text(), &final_url);
                    if segs.is_empty() {
                        last_err = Some(YsptpError::new("empty playlist"));
                        continue;
                    }
                    if cand != m3u8_url {
                        let mut c = ch.lock();
                        if c.jce_m3u8_url == m3u8_url {
                            c.jce_m3u8_url = cand.clone();
                        }
                    }
                    return Ok(segs);
                }
                Err(e) => last_err = Some(e),
            }
        }
        if used_cached {
            // 缓存 URL 拉取失败：失效并重新签名
            let mut c = ch.lock();
            if c.jce_m3u8_url == cached_url {
                c.jce_m3u8_url.clear();
                c.jce_url_soft_expire = 0.0;
                c.jce_url_hard_expire = 0.0;
            }
            continue;
        }
        if let Some(e) = last_err {
            return Err(e);
        }
    }
    Err(YsptpError::new("jce playlist fetch failed"))
}

async fn ch_app_flow_limiter() {

    static L: OnceLock<ApiFlowLimiter> = OnceLock::new();
    L.get_or_init(|| ApiFlowLimiter::new(700, 250)).wait_slot().await;
}

async fn jce_refresh(ch: &SharedChannel, is_foreground: bool) -> Result<bool> {
    let segs = jce_fetch(ch, is_foreground).await?;
    let is_init;
    let mut added = 0i64;
    let info;
    {
        let mut c = ch.lock();
        is_init = c.order.is_empty();
        if is_init {
            for (_, pdt, url) in &segs {
                let k = seg_key(url, pdt);
                if !c.seen_keys.contains(&k) {
                    if c.seen_keys.len() >= SEEN_KEYS_MAX { c.seen_keys.pop_front(); }
                    c.seen_keys.push_back(k);
                }
            }
            let start = segs.len().saturating_sub(25);
            for (dur, pdt, url) in &segs[start..] {
                let key = seg_key(url, pdt);
                c.seq += 1;
                let seq = c.seq;
                c.segments.insert(key.clone(), (seq, *dur, pdt.clone(), url.clone()));
                c.order.push_back(key);
                added += 1;
                if !pdt.is_empty() { c.last_pdt = pdt.clone(); }
            }
        } else {
            for (dur, pdt, url) in &segs {
                if !pdt.is_empty() && !c.last_pdt.is_empty() && pdt.as_str() <= c.last_pdt.as_str() {
                    continue;
                }
                let key = seg_key(url, pdt);
                if let Some(seg) = c.segments.get_mut(&key) {
                    seg.3 = url.clone();
                    continue;
                }
                if c.seen_keys.contains(&key) {
                    continue;
                }
                if c.seen_keys.len() >= SEEN_KEYS_MAX { c.seen_keys.pop_front(); }
                c.seen_keys.push_back(key.clone());
                c.seq += 1;
                let seq = c.seq;
                c.segments.insert(key.clone(), (seq, *dur, pdt.clone(), url.clone()));
                c.order.push_back(key);
                if !pdt.is_empty() { c.last_pdt = pdt.clone(); }
                added += 1;
            }
        }
        while c.order.len() > MAX_SEGS {
            if let Some(old) = c.order.pop_front() {
                c.segments.remove(&old);
            }
        }
        c.last_error.clear();
        info = (c.slug.clone(), defn_label(&c.defn), c.segments.len());
    }
    if is_init && added > 0 {
        log(format!("[{}] {} 备用流缓冲就绪 ({} 片)", info.0, info.1, info.2), 0.0);
    }
    Ok(true)
}

async fn bk_refresh(ch: &SharedChannel) -> Result<bool> {
    ch_app_flow_limiter().await;
    let now = now_f64();
    let (sid, pid, defn, urls, urls_time) = {
        let c = ch.lock();
        (c.sid.clone(), c.pid.clone(), c.defn.clone(), c.bk_urls.clone(), c.bk_urls_time)
    };
    let mut urls = urls;
    if now - urls_time > BK_URL_TTL || urls.is_empty() {
        urls = crate::jce::bk_playurls(client(), &sid, &pid, &defn).await?;
        {
            let mut c = ch.lock();
            c.bk_urls = urls.clone();
            c.bk_urls_time = now_f64();
        }
        log(format!("[{}] bkliveinfo 备用通道就绪 ({} 地址)", ch.lock().slug, urls.len()), 60.0);
    }
    let mut last_err = String::new();
    for attempt in 0..2 {
        for u in &urls {
            match crate::jce::fetch_abs_playlist(client(), u, 0, None, 10.0).await {
                Ok(pl) if pl.contains("#EXTM3U") => {
                    let mut c = ch.lock();
                    c.bk_playlist = pl;
                    c.last_error.clear();
                    return Ok(true);
                }
                Ok(_) => continue,
                Err(e) => {
                    let msg = e.message();
                    last_err = if msg.contains("HTTP ") {
                        format!("HTTPError: {}", msg)
                    } else {
                        msg.to_string()
                    };
                }
            }
        }
        if attempt == 0 {
            log(
                format!("[{}] BK 播放列表拉取失败: {last_err}，刷新备用地址后重试", ch.lock().slug),
                10.0,
            );
            match crate::jce::bk_playurls(client(), &sid, &pid, &defn).await {
                Ok(new_urls) if !new_urls.is_empty() => {
                    urls = new_urls.clone();
                    let mut c = ch.lock();
                    c.bk_urls = new_urls;
                    c.bk_urls_time = now_f64();
                    log(format!("[{}] BK 备用地址已更新 ({} 地址)", c.slug.clone(), urls.len()), 10.0);
                }
                Ok(_) => {
                    last_err.push_str("; refreshed URL list is empty");
                }
                Err(refresh_error) => {
                    last_err.push_str(&format!("; URL refresh: {}", refresh_error.message()));
                }
            }
        }
    }
    {
        let mut c = ch.lock();
        c.bk_urls.clear();
        c.bk_urls_time = 0.0;
        log(format!("[{}] BK 连续拉取失败: {}", c.slug.clone(), last_err.chars().take(160).collect::<String>()), 10.0);
    }
    Err(YsptpError::new(if last_err.is_empty() { "bk playlist failed".to_string() } else { last_err[..last_err.len().min(120)].to_string() }))
}

/// 对齐 Python 20261125 `refresh_once`：BK↔JCE 双向互切，
/// 前台刷新时客户端断开（JceDisconnected）立即中止，不计失败。
pub async fn refresh_once(ch: &SharedChannel, is_foreground: bool) -> bool {
    let mode = { ch.lock().mode.clone() };
    let result: Result<bool> = if mode == "bk" {
        match bk_refresh(ch).await {
            Err(e) if e.is_jce_disconnected() => return false,
            Err(bk_error) => match jce_refresh(ch, is_foreground).await {
                Ok(_) => {
                    {
                        let mut c = ch.lock();
                        c.mode = "jce".to_string();
                    }
                    log(format!("[{}] BK 暂不可用，已回退 JCE 线路", ch.lock().slug), 15.0);
                    Ok(true)
                }
                Err(e) if e.is_jce_disconnected() => return false,
                Err(jce_error) => {
                    let msg = format!("BK: {}; JCE: {}", bk_error.message(), jce_error.message());
                    let (slug, truncated) = {
                        let mut c = ch.lock();
                        c.last_error = msg.chars().take(120).collect();
                        (c.slug.clone(), c.last_error.clone())
                    };
                    log(format!("[{slug}] BK/JCE 双线路刷新失败: {truncated}"), 15.0);
                    Ok(false)
                }
            },
            ok => ok,
        }
    } else {
        match jce_refresh(ch, is_foreground).await {
            Err(e) if e.is_jce_disconnected() => return false,
            Err(jce_error) => {
                {
                    let mut c = ch.lock();
                    c.mode = "bk".to_string();
                }
                log(
                    format!(
                        "[{}] JCE 异常/限流，自动切换 bkliveinfo: {}",
                        ch.lock().slug,
                        jce_error.message()
                    ),
                    10.0,
                );
                match bk_refresh(ch).await {
                    Err(e) if e.is_jce_disconnected() => return false,
                    Err(bk_error) => {
                        let msg = format!("JCE: {}; BK: {}", jce_error.message(), bk_error.message());
                        let (slug, truncated) = {
                            let mut c = ch.lock();
                            c.last_error = msg.chars().take(120).collect();
                            (c.slug.clone(), c.last_error.clone())
                        };
                        log(format!("[{slug}] JCE/BK 双线路刷新失败: {truncated}"), 15.0);
                        Ok(false)
                    }
                    ok => ok,
                }
            }
            ok => ok,
        }
    };
    let ok = matches!(&result, Ok(true));
    if ok {
        let mut c = ch.lock();
        c.last_error.clear();
        c.last_ok = now_f64();
    }
    ok
}

pub fn build_playlist(ch: &SharedChannel, holdback: bool) -> Option<String> {
    let mut c = ch.lock();
    if c.mode == "bk" {
        if !c.bk_playlist.is_empty() {
            c.last_built_playlist = c.bk_playlist.clone();
            c.last_built_source = "bk".to_string();
            c.last_built_time = now_f64();
            return Some(c.bk_playlist.clone());
        }
        return None;
    }
    let keys: Vec<String> = c.order.iter().rev().take(15).rev().cloned().collect();
    let segs: Vec<(i64, f64, String, String)> =
        keys.iter().filter_map(|k| c.segments.get(k).cloned()).collect();
    if segs.is_empty() {
        return None;
    }
    let display: &[(i64, f64, String, String)] = if holdback && segs.len() >= 4 {
        &segs[..segs.len() - 1]
    } else {
        &segs
    };
    let target = display.iter().map(|s| rust_round(s.1) as i64).max().unwrap_or(6).max(6);
    let mut out = vec![
        "#EXTM3U".to_string(),
        "#EXT-X-VERSION:3".to_string(),
        format!("#EXT-X-TARGETDURATION:{target}"),
        format!("#EXT-X-MEDIA-SEQUENCE:{}", display[0].0),
    ];
    for (_, dur, pdt, url) in display {
        if !pdt.is_empty() {
            out.push(format!("#EXT-X-PROGRAM-DATE-TIME:{pdt}"));
        }
        out.push(format!("#EXTINF:{dur:.3},"));
        out.push(url.clone());
    }
    let res = format!("{}\n", out.join("\n"));
    c.last_built_playlist = res.clone();
    c.last_built_source = "jce".to_string();
    c.last_built_time = now_f64();
    Some(res)
}

pub async fn coalesce_refresh<Fut: Future<Output = ()>>(
    app: &Arc<AppState>,
    slug: &str,
    fut: Fut,
    timeout_secs: f64,
) {
    let (ev, wait) = {
        let mut m = app.inflight_events.lock();
        if let Some(e) = m.get(slug) {
            (e.clone(), true)
        } else {
            let e = Arc::new(tokio::sync::Notify::new());
            m.insert(slug.to_string(), e.clone());
            (e, false)
        }
    };
    if wait {
        let _ = tokio::time::timeout(Duration::from_secs_f64(timeout_secs), ev.notified()).await;
        return;
    }
    fut.await;
    app.inflight_events.lock().remove(slug);
    ev.notify_waiters();
}

pub async fn ensure_channel(app: &Arc<AppState>, ch: &SharedChannel) {
    let now = now_f64();
    let (need_fetch, thread_dead, wait_only, slug) = {
        let mut c = ch.lock();
        c.last_access = now;
        if c.starting {
            (false, false, true, c.slug.clone())
        } else {
            let thread_dead = !c.thread_alive;
            let cache_stale = now - c.last_ok > IDLE_TIMEOUT
                || (c.segments.is_empty() && c.bk_playlist.is_empty());
            if cache_stale {
                c.segments.clear();
                c.order.clear();
                c.seen_keys.clear();
                c.last_pdt.clear();
                c.bk_playlist.clear();
            }
            // 列表已 SOFT_STALE_SEC 没更新、却仍有客户端在拉：主动前台强刷（不清缓存）
            let soft_stale = !cache_stale
                && c.last_ok > 0.0
                && now - c.last_ok > SOFT_STALE_SEC
                && now - c.last_soft_refresh > SOFT_REFRESH_MIN_GAP;
            if soft_stale {
                c.last_soft_refresh = now;
            }
            if cache_stale || thread_dead || soft_stale {
                c.starting = true;
            } else {
                return;
            }
            (cache_stale || soft_stale, thread_dead, false, c.slug.clone())
        }
    };
    if wait_only {
        let ch2 = ch.clone();
        coalesce_refresh(app, &slug, async move { let _ = refresh_once(&ch2, true).await; }, 15.0).await;
        ch.lock().starting = false;
        return;
    }
    if need_fetch {
        let ch2 = ch.clone();
        coalesce_refresh(app, &slug, async move { let _ = refresh_once(&ch2, true).await; }, 15.0).await;
    }
    // Python 20261125：线程重启需有已缓存数据（segments 或 bk_playlist 非空），
    // 避免空频道反复起后台线程。
    let has_data = {
        let c = ch.lock();
        !c.segments.is_empty() || !c.bk_playlist.is_empty()
    };
    if thread_dead && has_data {
        ch.lock().thread_alive = true;
        let app2 = app.clone();
        let ch3 = ch.clone();
        tokio::spawn(async move {
            refresh_loop(&app2, &ch3).await;
            ch3.lock().thread_alive = false;
        });
    }
    ch.lock().starting = false;
}

async fn refresh_loop(_app: &Arc<AppState>, ch: &SharedChannel) {
    let (slug, mode, defn) = {
        let c = ch.lock();
        (c.slug.clone(), c.mode.clone(), c.defn.clone())
    };
    log(format!("[{slug}] {} 后台拉取启动 [{mode}]", defn_label(&defn)), 10.0);
    let mut fails = 0i64;
    if now_f64() - ch.lock().last_ok < REFRESH_INTERVAL {
        build_playlist(ch, true);
        tokio::time::sleep(Duration::from_secs_f64(REFRESH_INTERVAL)).await;
    }
    while now_f64() - ch.lock().last_access < IDLE_TIMEOUT {
        let ok = refresh_once(ch, false).await;
        if ok {
            build_playlist(ch, true);
        }
        fails = if ok { 0 } else { fails + 1 };
        let interval = if fails < 3 { REFRESH_INTERVAL } else { 30.0 };
        tokio::time::sleep(Duration::from_secs_f64(interval)).await;
    }
    log(format!("[{slug}] 空闲超时，已停止后台拉取"), 10.0);
}

// Python 20261125：trigger_background_refresh 已无调用点（缓存分支改为强制 5s 内
// 由 thread 刷新），不可达代码直接删除。

pub fn build_all_m3u(app: &AppState, host: &str, proto: &str, group_filter: Option<&str>, only_4k: bool) -> String {
    let mut lines = vec![
        "#EXTM3U url-tvg=\"https://epg.zsdc.eu.org/t.xml.gz,https://epg.pw/xmltv/epg_CN.xml.gz\" x-tvg-url=\"https://epg.zsdc.eu.org/t.xml.gz\"".to_string(),
        "#EXT-X-APTV-PREVIEW: FALSE".to_string(),
        "#EXT-X-APTV-LATENCY: FALSE".to_string(),
        "#EXT-X-APTV-LOGO: FALSE".to_string(),
    ];
    for meta in app.directory.unique_channels() {
        if let Some(g) = group_filter {
            if !meta.group.contains(g) {
                continue;
            }
        }
        if only_4k && !crate::channels::is_true_4k(&meta.slug) {
            continue;
        }
        let mut attrs = format!(
            " tvg-id=\"{}\" tvg-name=\"{}\" tvg-logo=\"{}\" group-title=\"{}\"",
            meta.tvg_id, meta.name, meta.logo, meta.group
        );
        if crate::channels::supports_timeshift(&meta.slug) {
            attrs.push_str(" catchup=\"append\" catchup-days=\"7\" catchup-source=\"?playseek=${(b)yyyyMMddHHmmss}-${(e)yyyyMMddHHmmss}\"");
        }
        lines.push(format!("#EXTINF:-1{attrs},{}", meta.name));
        lines.push(format!("{proto}://{host}/{}.m3u8", meta.slug));
    }
    format!("{}\n", lines.join("\n"))
}

pub fn quote_all(s: &str) -> String {
    let mut out = String::new();
    for &b in s.as_bytes() {
        let c = b as char;
        if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '~') {
            out.push(c);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

pub fn is_safe_engine_proxy_url(app: &AppState, target: &str, depth: u8) -> bool {
    if depth > 2 {
        return false;
    }
    let Ok(parsed) = Url::parse(target) else { return false };
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return false;
    }
    let host = parsed.host_str().unwrap_or("").to_lowercase();
    if host.is_empty() {
        return false;
    }
    if host == "127.0.0.1" || host == "localhost" {
        if parsed.port() != Some(app.engine_port) || !parsed.path().starts_with("/segment") {
            return false;
        }
        let qs: HashMap<String, String> = url::form_urlencoded::parse(parsed.query().unwrap_or("").as_bytes())
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        return qs
            .get("url")
            .map(|inner| is_safe_engine_proxy_url(app, inner, depth + 1))
            .unwrap_or(false);
    }
    app.engine_proxy_suffixes
        .iter()
        .any(|s| host == s[1..] || host.ends_with(s))
}

pub async fn fetch_upstream_engine_playlist(
    app: &AppState,
    canonical: &str,
    host: &str,
    proto: &str,
) -> Option<String> {
    let scheme = if proto == "https" { "https" } else { "http" };
    for u in [
        format!("http://127.0.0.1:{}/live/{canonical}.m3u8", app.engine_port),
        format!("http://127.0.0.1:{}/{canonical}.m3u8", app.engine_port),
    ] {
        let headers = [("User-Agent", UA)];
        let Ok(resp) = client()
            .send_timeout(reqwest::Method::GET, &u, &headers, None, Duration::from_secs(10))
            .await
        else { continue };
        if resp.status != 200 {
            continue;
        }
        let text = resp.text();
        if !text.contains("#EXTM3U") {
            continue;
        }
        let base_prefix = format!("{scheme}://{host}/engine_proxy?url=");
        let base_url = Url::parse(&u).ok();
        let mut out_lines = Vec::new();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            if line.starts_with('#') {
                out_lines.push(line.to_string());
            } else {
                let full = if line.starts_with("http://") || line.starts_with("https://") {
                    line.to_string()
                } else {
                    base_url
                        .as_ref()
                        .and_then(|b| b.join(line).ok())
                        .map(|x| x.to_string())
                        .unwrap_or_else(|| line.to_string())
                };
                out_lines.push(format!("{base_prefix}{}", quote_all(&full)));
            }
        }
        return Some(format!("{}\n", out_lines.join("\n")));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewrite_playlist_absolute_urls() {
        let pl = "#EXTM3U\n#EXTINF:6.0,\nseg1.ts\n";
        let out = rewrite_playlist_urls(pl, "https://cdn.cctv.cn/live/a/playlist.m3u8");
        assert!(out.contains("https://cdn.cctv.cn/live/a/seg1.ts"));
        assert!(out.ends_with('\n'));
    }

    #[test]
    fn proxy_ts_chain_roundtrip() {
        let pl = "#EXTM3U\nhttps://cdn.cctv.cn/live/seg1.ts\n";
        let out = proxy_playlist_ts_urls(pl, "http://127.0.0.1:8767", None);
        let line = out.lines().nth(1).unwrap();
        let token = line.split("/proxy.ts?=").nth(1).unwrap();
        assert_eq!(decode_proxy_ts_url(token).unwrap(), "https://cdn.cctv.cn/live/seg1.ts");
    }

    #[test]
    fn rewrite_playlist_uri_attrs_absolute() {
        let pl = "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\",IV=0x1\n#EXTINF:6.0,\nseg1.ts\n";
        let out = rewrite_playlist_urls(pl, "https://cdn.cctv.cn/live/a/playlist.m3u8");
        assert!(out.contains("https://cdn.cctv.cn/live/a/key.bin"), "{out}");
        // 非 EXT-X 标签不做 URI 属性处理；无前导冒号/逗号的 URI= 不改写
        let pl2 = "#EXTM3U\n#EXT-X-MAP:xyzURI=\"m.bin\"\n";
        let out2 = rewrite_playlist_urls(pl2, "https://cdn.cctv.cn/live/a/playlist.m3u8");
        assert!(out2.contains("xyzURI=\"m.bin\""), "{out2}");
    }

    #[test]
    fn highest_variant_selection() {
        let pl = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=2000000\nlow.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=8000000\nhi.m3u8\n";
        assert_eq!(highest_muxed_variant(pl).as_deref(), Some("hi.m3u8"));
        // 含 EXT-X-MEDIA URI 时不选择（对齐 Python）
        let pl2 = "#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,URI=\"a.m3u8\"\n#EXT-X-STREAM-INF:BANDWIDTH=1\nv.m3u8\n";
        assert_eq!(highest_muxed_variant(pl2), None);
        assert_eq!(highest_muxed_variant("#EXTM3U\n"), None);
    }

    #[test]
    fn catchup_time_formats() {
        assert_eq!(parse_catchup_time_val(Some("1700000000")), Some(1700000000));
        assert_eq!(parse_catchup_time_val(Some("1700000000000")), Some(1700000000));
        assert!(parse_catchup_time_val(Some("20240101120000")).is_some());
        assert!(parse_catchup_time_val(Some("bogus")).is_none());
    }

    #[test]
    fn catchup_query_defaults() {
        let (s, e) = parse_catchup_query("playseek=20240101120000-20240101130000").unwrap();
        assert!(e > s);
    }

    #[test]
    fn quote_all_encodes_slash() {
        assert_eq!(quote_all("https://x.cn/a?b=1"), "https%3A%2F%2Fx.cn%2Fa%3Fb%3D1");
    }

    #[test]
    fn seg_key_prefers_pdt() {
        assert_eq!(seg_key("https://x.cn/a.ts?q=1", "2024-01-01T00:00:00Z"), "pdt:2024-01-01T00:00:00Z");
        assert_eq!(seg_key("https://x.cn/a.ts?q=1", ""), "https://x.cn/a.ts");
    }
}
