//! One way to handle HTTP replies from outside: Emby API, images, the video / subtitle cache proxy and the danmaku
//! API share the same status classes, retries and wording.
//!
//! | Class | Codes | Retry | Meaning |
//! |---|---|---|---|
//! | [`Class::Auth`] | 401 | no | credentials gone: Emby clears the token and asks to sign in; danmaku asks to check the API URL |
//! | [`Class::Denied`] | 403 | no | access denied |
//! | [`Class::Missing`] | 404, 410 | no | not there |
//! | [`Class::Busy`] | 408, 425, 429, 502, 503, 504, 520–524 | yes (not 408, 504) | upstream, reverse proxy or relay (incl. Cloudflare origin errors) briefly down or rate limiting |
//! | [`Class::Failed`] | other 5xx | no | the server itself failed; an immediate retry likely fails the same way |
//! | [`Class::Rejected`] | other 4xx | no | the request itself is refused |
//!
//! Retries: at most [`RETRIES`], waiting 0.5 s then 1.5 s, or the reply's `Retry-After` (seconds or HTTP date), capped at 5 s.
//! Unreachable (nothing sent) is retried too; timeouts, 408 and 504 are not (a whole timeout has already passed).
//! Non-idempotent requests (POST) retry only when unreachable or on 429: otherwise the server may already have
//! acted on them. Read-only POSTs use [`send_readonly`].
//! The video cache proxy has its own retries (`stream.rs`: any 5xx is transient, chunks retry indefinitely).
//! [`relayed`] names the relay request behind a reply, when a relay in front of the server says so: for logs, and
//! for the playback reports of `crate::report`.

use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    Ok,
    Auth,
    Denied,
    Missing,
    Busy,
    Failed,
    Rejected,
}

pub fn classify(code: u16) -> Class {
    match code {
        200..=399 => Class::Ok,
        401 => Class::Auth,
        403 => Class::Denied,
        404 | 410 => Class::Missing,
        408 | 425 | 429 | 502..=504 | 520..=524 => Class::Busy,
        500..=599 => Class::Failed,
        _ => Class::Rejected,
    }
}

/// Retries after the first attempt.
pub const RETRIES: usize = 2;
const BACKOFF_MS: [u64; RETRIES] = [500, 1500];
const MAX_WAIT: Duration = Duration::from_secs(5);
/// Longest reply body (chars) [`describe`] shows; Emby's 4xx bodies are usually one short sentence.
pub const DETAIL_MAX: usize = 120;

/// Wait before retry number `attempt` (from 0).
pub fn backoff(attempt: usize, retry_after: Option<Duration>) -> Duration {
    retry_after.map_or_else(
        || Duration::from_millis(BACKOFF_MS[attempt.min(RETRIES - 1)]),
        |d| d.min(MAX_WAIT),
    )
}

/// `Retry-After` as seconds or an HTTP date (a date already past means no wait).
/// A date is measured from the reply's `Date` when present, so a skewed local clock does not change the wait.
pub fn retry_after(h: &reqwest::header::HeaderMap) -> Option<Duration> {
    let date = |name| httpdate::parse_http_date(h.get(name)?.to_str().ok()?.trim()).ok();
    let v = h.get(reqwest::header::RETRY_AFTER)?.to_str().ok()?.trim();
    if let Ok(secs) = v.parse() {
        return Some(Duration::from_secs(secs));
    }
    let at = date(reqwest::header::RETRY_AFTER)?;
    let now = date(reqwest::header::DATE).unwrap_or_else(std::time::SystemTime::now);
    Some(at.duration_since(now).unwrap_or_default())
}

/// Whether this status code is worth a retry (rules in the module docs).
pub fn retry_code(code: u16, idempotent: bool) -> bool {
    classify(code) == Class::Busy && !matches!(code, 408 | 504) && (idempotent || code == 429)
}

/// Whether this result is worth a retry; if so, the wait the server asked for (`None` = no request).
pub fn retry_wait(
    r: &reqwest::Result<reqwest::Response>,
    idempotent: bool,
) -> Option<Option<Duration>> {
    match r {
        Ok(resp) => {
            retry_code(resp.status().as_u16(), idempotent).then(|| retry_after(resp.headers()))
        }
        Err(e) => e.is_connect().then_some(None),
    }
}

/// Sends, retrying transient failures per the rules above (idempotency from the method). `build` makes a fresh
/// request each time (a sent `RequestBuilder` is gone). Returns the last result and the number of retries.
pub async fn send(
    build: impl Fn() -> reqwest::RequestBuilder,
) -> (reqwest::Result<reqwest::Response>, usize) {
    send_as(build, false).await
}

/// Like [`send`] for a read-only request that is safe to resend (a POST query, login): retried as idempotent.
pub async fn send_readonly(
    build: impl Fn() -> reqwest::RequestBuilder,
) -> (reqwest::Result<reqwest::Response>, usize) {
    send_as(build, true).await
}

async fn send_as(
    build: impl Fn() -> reqwest::RequestBuilder,
    readonly: bool,
) -> (reqwest::Result<reqwest::Response>, usize) {
    let mut n = 0;
    loop {
        let (client, req) = build().build_split();
        let req = match req {
            Ok(req) => req,
            Err(e) => return (Err(e), n),
        };
        let idempotent = readonly || req.method().is_idempotent();
        let r = client.execute(req).await;
        match retry_wait(&r, idempotent) {
            Some(wait) if n < RETRIES => {
                tokio::time::sleep(backoff(n, wait)).await;
                n += 1;
            }
            _ => return (r, n),
        }
    }
}

/// Readable text for users. `body` is the reply body: shown, on one line, only when it is short plain text (not HTML
/// or JSON).
pub fn describe(code: u16, body: &str) -> String {
    let what = match classify(code) {
        Class::Ok => "成功",
        Class::Auth => "未登录或登录已失效",
        Class::Denied => "服务器拒绝访问",
        Class::Missing => "服务器上找不到",
        Class::Busy if code == 429 => "请求太频繁，服务器限流了，稍后再试",
        Class::Busy => "服务器暂时不可用，稍后再试",
        Class::Failed => "服务器内部出错",
        Class::Rejected => "请求被服务器拒绝",
    };
    let d = detail(body);
    let plain = !d.is_empty() && d.chars().count() <= DETAIL_MAX && !d.starts_with(['<', '{', '[']);
    if plain {
        format!("{what}（{code}）：{d}")
    } else {
        format!("{what}（{code}）")
    }
}

/// A reply body as [`describe`] reads it: one line (runs of whitespace, control characters and BOMs become one
/// space), cut to one char over [`DETAIL_MAX`] so that a longer body still reads as too long.
pub fn detail(body: &str) -> String {
    body.split(|c: char| c.is_whitespace() || c.is_control() || c == '\u{FEFF}')
        .filter(|w| !w.is_empty())
        .enumerate()
        .flat_map(|(i, w)| (i > 0).then_some(' ').into_iter().chain(w.chars()))
        .take(DETAIL_MAX + 1)
        .collect()
}

/// Longest request id [`relayed`] repeats.
const RELAY_ID_MAX: usize = 64;
/// Longest relay time [`relayed`] believes (a day, in ms); anything beyond is not a measurement.
const RELAY_MS_MAX: f64 = 86_400_000.0;

/// What a relay in front of the server said about one reply: its request id (`X-Request-Id`, which finds the
/// relay's own log line) and its share of the wait (the `relay` entry of `Server-Timing`: from the relay reading
/// the request to having the reply head). Shown in logs as "中继请求 <id>，中继耗时 X.X 秒": against the time
/// measured here, it tells waiting behind the relay from the network between it and us.
#[derive(Clone, Debug, PartialEq)]
pub struct Relayed {
    pub id: String,
    pub ms: Option<f64>,
    /// Origin (`scheme://host[:port]`) of the reply, which may differ from the address asked after redirects:
    /// the relay that issued `id` is there. Set by [`Relayed::at`].
    pub origin: Option<String>,
}

impl Relayed {
    /// The reply came from `url` (the final one, after redirects).
    pub fn at(mut self, url: &reqwest::Url) -> Self {
        let o = url.origin();
        self.origin = o.is_tuple().then(|| o.ascii_serialization());
        self
    }

    /// The relay names and times its requests as piano does (16 hex digits and a `relay` timing), so it takes
    /// playback reports (`crate::report`). A bare `X-Request-Id` is common to many servers and proxies.
    pub fn takes_reports(&self) -> bool {
        self.ms.is_some()
            && self.origin.is_some()
            && self.id.len() == 16
            && self.id.bytes().all(|b| b.is_ascii_hexdigit())
    }
}

impl std::fmt::Display for Relayed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "中继请求 {}", self.id)?;
        match self.ms {
            Some(ms) => write!(f, "，中继耗时 {:.1} 秒", ms / 1000.0),
            None => Ok(()),
        }
    }
}

/// The relay behind a reply; `None` without a usable id. No server is required to send these headers.
pub fn relayed(h: &reqwest::header::HeaderMap) -> Option<Relayed> {
    let id = h.get("x-request-id")?.to_str().ok()?;
    if id.is_empty() || id.len() > RELAY_ID_MAX || !id.bytes().all(|b| b.is_ascii_graphic()) {
        return None;
    }
    let ms = h
        .get_all("server-timing")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| split_unquoted(v, ','))
        .find_map(relay_ms);
    Some(Relayed {
        id: id.to_owned(),
        ms,
        origin: None,
    })
}

/// [`relayed`] as the text logs carry.
pub fn relay_note(h: &reqwest::header::HeaderMap) -> Option<String> {
    relayed(h).map(|r| r.to_string())
}

/// Milliseconds of a `Server-Timing` metric named `relay` (`relay;dur=12.3`).
fn relay_ms(metric: &str) -> Option<f64> {
    let mut params = split_unquoted(metric, ';').into_iter().map(str::trim);
    if !params.next()?.eq_ignore_ascii_case("relay") {
        return None;
    }
    params
        .filter_map(|p| p.split_once('='))
        .find(|(k, _)| k.trim().eq_ignore_ascii_case("dur"))?
        .1
        .trim()
        .trim_matches('"')
        .parse::<f64>()
        .ok()
        .filter(|ms| (0.0..=RELAY_MS_MAX).contains(ms))
}

/// Splits on `sep` outside quoted strings (`desc="a,b"`), as `Server-Timing` values are written.
fn split_unquoted(s: &str, sep: char) -> Vec<&str> {
    let (mut out, mut start, mut quoted, mut escaped) = (Vec::new(), 0, false, false);
    for (i, c) in s.char_indices() {
        match c {
            _ if escaped => escaped = false,
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            c if c == sep && !quoted => {
                out.push(&s[start..i]);
                start = i + c.len_utf8();
            }
            _ => {}
        }
    }
    out.push(&s[start..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn only_piano_style_relays_take_reports() {
        let url = reqwest::Url::parse("https://media.example.com:8443/emby/Videos/1").unwrap();
        let r = |id: &str, ms: Option<f64>| Relayed {
            id: id.into(),
            ms,
            origin: None,
        };
        let piano = r("6b10c8dd0000000d", Some(1.0)).at(&url);
        assert_eq!(
            piano.origin.as_deref(),
            Some("https://media.example.com:8443")
        );
        assert!(piano.takes_reports());
        assert!(
            !r("6b10c8dd0000000d", Some(1.0)).takes_reports(),
            "no origin known"
        );
        assert!(
            !r("6b10c8dd0000000d", None).at(&url).takes_reports(),
            "no relay timing"
        );
        assert!(
            !r("123e4567-e89b-12d3-a456-426614174000", Some(1.0))
                .at(&url)
                .takes_reports(),
            "not piano's id"
        );
        assert!(!r("6b10c8dd0000000g", Some(1.0)).at(&url).takes_reports());
    }

    #[test]
    fn relay_notes() {
        use reqwest::header::{HeaderMap, HeaderValue};
        let headers = |pairs: &[(&'static str, &str)]| {
            let mut h = HeaderMap::new();
            for (k, v) in pairs {
                h.append(*k, HeaderValue::from_str(v).unwrap());
            }
            h
        };
        assert_eq!(relay_note(&headers(&[])), None);
        assert_eq!(
            relay_note(&headers(&[("server-timing", "relay;dur=10")])),
            None,
            "no id, nothing to look up"
        );
        assert_eq!(
            relay_note(&headers(&[("x-request-id", "6b10c8dd0000000d")])).as_deref(),
            Some("中继请求 6b10c8dd0000000d")
        );
        assert_eq!(
            relay_note(&headers(&[
                ("x-request-id", "6b10c8dd0000000d"),
                ("server-timing", "cfL4;desc=\"?rtt=1\", cfEdge;dur=3"),
                ("server-timing", "RELAY; dur=3912.4"),
            ]))
            .as_deref(),
            Some("中继请求 6b10c8dd0000000d，中继耗时 3.9 秒"),
            "found among other metrics and header lines, any case"
        );
        // A quoted description may hold commas, semicolons and what looks like a relay metric.
        assert_eq!(
            relay_note(&headers(&[
                ("x-request-id", "a1"),
                (
                    "server-timing",
                    r#"cdn;desc="x, relay;dur=9999", relay;desc="a,b;c";dur=12"#
                ),
            ]))
            .as_deref(),
            Some("中继请求 a1，中继耗时 0.0 秒")
        );
        for bad in [
            "relay",
            "relay;desc=x",
            "relay;dur=-1",
            "relay;dur=NaN",
            "relay;dur=x",
            "relay;dur=1e300",
        ] {
            assert_eq!(
                relay_note(&headers(&[("x-request-id", "a1"), ("server-timing", bad)])).as_deref(),
                Some("中继请求 a1"),
                "{bad}"
            );
        }
        assert_eq!(
            relayed(&headers(&[("x-request-id", &"x".repeat(64))])).map(|r| r.id.len()),
            Some(64)
        );
        // A backslash escapes only inside quotes.
        assert_eq!(
            relay_note(&headers(&[
                ("x-request-id", "a1"),
                ("server-timing", r"a\, relay;dur=7000")
            ]))
            .as_deref(),
            Some("中继请求 a1，中继耗时 7.0 秒")
        );
        // An escaped quote does not end the quoted description.
        assert_eq!(
            relay_note(&headers(&[
                ("x-request-id", "a1"),
                (
                    "server-timing",
                    r#"cdn;desc="a\"b, relay;dur=9", relay;dur=2000"#
                ),
            ]))
            .as_deref(),
            Some("中继请求 a1，中继耗时 2.0 秒")
        );
        for bad in ["", "a b", &"x".repeat(65)] {
            assert_eq!(
                relay_note(&headers(&[("x-request-id", bad)])),
                None,
                "{bad:?}"
            );
        }
    }

    #[test]
    fn classes_and_text() {
        assert_eq!(classify(204), Class::Ok);
        assert_eq!(classify(401), Class::Auth);
        assert_eq!(classify(403), Class::Denied);
        assert_eq!(classify(410), Class::Missing);
        for c in [408, 425, 429, 502, 503, 504, 522] {
            assert_eq!(classify(c), Class::Busy, "{c}");
        }
        assert!(retry_code(503, true) && retry_code(429, false));
        assert!(!retry_code(503, false), "POST is not resent on 503");
        assert!(
            !retry_code(504, true) && !retry_code(408, true),
            "timeouts are not retried"
        );
        assert_eq!(classify(500), Class::Failed);
        assert_eq!(classify(418), Class::Rejected);
        assert_eq!(
            describe(502, "<html>bad gateway</html>"),
            "服务器暂时不可用，稍后再试（502）"
        );
        assert_eq!(
            describe(400, "Value cannot be null."),
            "请求被服务器拒绝（400）：Value cannot be null."
        );
        assert_eq!(describe(404, "{\"a\":1}"), "服务器上找不到（404）");
        // A long body cut to what describe may show still reads as too long, however much whitespace it had.
        let trace = format!(
            "Error processing request.\r\n{}",
            "   at A.B()\r\n".repeat(30)
        );
        assert_eq!(detail(&trace).chars().count(), DETAIL_MAX + 1);
        assert_eq!(describe(400, &detail(&trace)), "请求被服务器拒绝（400）");
        assert_eq!(
            describe(400, "\u{FEFF}{\"a\":1}"),
            "请求被服务器拒绝（400）",
            "BOM"
        );
        assert_eq!(
            describe(400, "Line one.\r\n\tLine two.\u{0}"),
            "请求被服务器拒绝（400）：Line one. Line two.",
            "one line in the UI"
        );
        assert_eq!(
            describe(429, ""),
            "请求太频繁，服务器限流了，稍后再试（429）"
        );
        let mut h = reqwest::header::HeaderMap::new();
        assert_eq!(retry_after(&h), None);
        h.insert(reqwest::header::RETRY_AFTER, " 2 ".parse().unwrap());
        assert_eq!(retry_after(&h), Some(Duration::from_secs(2)));
        let soon = httpdate::fmt_http_date(std::time::SystemTime::now() + Duration::from_secs(3));
        h.insert(reqwest::header::RETRY_AFTER, soon.parse().unwrap());
        let d = retry_after(&h).unwrap();
        assert!(
            d > Duration::from_secs(1) && d <= Duration::from_secs(3),
            "{d:?}"
        );
        h.insert(
            reqwest::header::RETRY_AFTER,
            "Wed, 21 Oct 2015 07:28:00 GMT".parse().unwrap(),
        );
        assert_eq!(retry_after(&h), Some(Duration::ZERO));
        // Server clock ahead of ours: the wait counts from the reply's Date, not the local clock
        h.insert(
            reqwest::header::DATE,
            "Wed, 21 Oct 2015 07:27:58 GMT".parse().unwrap(),
        );
        assert_eq!(retry_after(&h), Some(Duration::from_secs(2)));
        h.remove(reqwest::header::DATE);
        h.insert(reqwest::header::RETRY_AFTER, "soon".parse().unwrap());
        assert_eq!(retry_after(&h), None);
        assert_eq!(backoff(0, None), Duration::from_millis(500));
        assert_eq!(backoff(5, None), Duration::from_millis(1500));
        assert_eq!(backoff(0, Some(Duration::from_secs(60))), MAX_WAIT);
    }

    /// 503 (with Retry-After: 0), 502, then 200: succeeds after two retries; 404 is not retried; POST is not resent on 502.
    #[tokio::test]
    async fn retries_only_transient() {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move {
            let mut n = 0;
            while let Ok((mut s, _)) = l.accept().await {
                let mut buf = [0u8; 1024];
                let len = s.read(&mut buf).await.unwrap_or(0);
                let head = String::from_utf8_lossy(&buf[..len]).to_string();
                n += 1;
                let resp: &[u8] = if head.starts_with("GET /missing") {
                    b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                } else if head.starts_with("POST") {
                    b"HTTP/1.1 502 Bad\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                } else if n == 1 {
                    b"HTTP/1.1 503 Busy\r\nretry-after: 0\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                } else if n == 2 {
                    b"HTTP/1.1 502 Bad\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                } else {
                    b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok"
                };
                let _ = s.write_all(resp).await;
            }
        });
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let (r, n) = send(|| http.get(format!("http://{addr}/x"))).await;
        assert_eq!((r.unwrap().status().as_u16(), n), (200, 2));
        let (r, n) = send(|| http.get(format!("http://{addr}/missing"))).await;
        assert_eq!((r.unwrap().status().as_u16(), n), (404, 0));
        let (r, n) = send(|| http.post(format!("http://{addr}/p"))).await;
        assert_eq!((r.unwrap().status().as_u16(), n), (502, 0));
        let (r, n) = send_readonly(|| http.post(format!("http://{addr}/p"))).await;
        assert_eq!(
            (r.unwrap().status().as_u16(), n),
            (502, 2),
            "read-only POST is retried"
        );
    }
}
