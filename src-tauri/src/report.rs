//! Playback reports to the relay: time to first frame, stalls and the first of a run of failed fetches, posted to
//! `/__piano/report` on the origin of the reply that named the relay request (after redirects, not necessarily the
//! server's address). The client's log stays on the viewer's machine; this is how the relay's
//! operator learns what the viewer saw. Sent only to a relay that times its requests as piano does
//! ([`crate::status::Relayed::takes_reports`]), never to a plain server, and only while the setting is on.
//! Fire and forget: a bounded queue, one try each, a short timeout, a budget against loops.

use crate::status::Relayed;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

const PATH: &str = "/__piano/report";
/// Reports waiting to go out; more are dropped.
const QUEUE: usize = 16;
const TIMEOUT: Duration = Duration::from_secs(5);
/// At most this many reports per [`WINDOW`]: a stall loop gone wrong must not flood the relay.
const BUDGET: u32 = 30;
const WINDOW: Duration = Duration::from_secs(600);
/// Longest failure reason and item id the relay takes.
const WHY_MAX: usize = 80;
const ITEM_MAX: usize = 64;

pub struct Reporter {
    /// Each report with the number of times reporting had been turned off when it was queued.
    tx: mpsc::Sender<(String, Value, u64)>,
    on: AtomicBool,
    /// Times reporting was turned off: the sender drops what was queued before the latest, even if it is on again.
    offs: Arc<AtomicU64>,
    /// Queued or being sent (for [`Reporter::flush`]).
    pending: Arc<AtomicUsize>,
    /// Start of the current budget window and the reports sent in it.
    spent: Mutex<(Instant, u32)>,
}

/// One stall, as the player saw it.
pub struct Stall<'a> {
    pub item: &'a str,
    pub ms: u64,
    pub pos: u64,
    /// Began while a seek was loading.
    pub seek: bool,
    /// What this file received meanwhile (KB/s), when the cache proxy is in use.
    pub kbps: Option<u64>,
    pub seeked: bool,
    pub paused: bool,
    /// Ended by leaving (next episode, quit), not by playback resuming.
    pub gave_up: bool,
}

impl Reporter {
    /// Starts the sender; `on` is the setting.
    pub fn new(http: reqwest::Client, on: bool) -> Arc<Self> {
        let (tx, mut rx) = mpsc::channel::<(String, Value, u64)>(QUEUE);
        let pending = Arc::new(AtomicUsize::new(0));
        let offs = Arc::new(AtomicU64::new(0));
        let (left, offs_now) = (pending.clone(), offs.clone());
        tauri::async_runtime::spawn(async move {
            while let Some((url, body, offs)) = rx.recv().await {
                if offs == offs_now.load(Ordering::SeqCst) {
                    match http.post(&url).timeout(TIMEOUT).json(&body).send().await {
                        Ok(resp) if resp.status().is_success() => {}
                        Ok(resp) => {
                            log::debug!("播放报告被中继拒绝：HTTP {}", resp.status().as_u16());
                        }
                        Err(e) => log::debug!("播放报告没发出去：{}", e.without_url()),
                    }
                }
                left.fetch_sub(1, Ordering::SeqCst);
            }
        });
        Arc::new(Self {
            tx,
            on: AtomicBool::new(on),
            offs,
            pending,
            spent: Mutex::new((Instant::now(), 0)),
        })
    }

    pub fn set_on(&self, on: bool) {
        if !on {
            self.offs.fetch_add(1, Ordering::SeqCst);
        }
        self.on.store(on, Ordering::Relaxed);
    }

    /// The file reached its first frame `ms` after mpv started loading it.
    pub fn start(&self, relay: &Relayed, item: &str, ms: u64, pos: u64) {
        self.send(relay, start_body(relay, item, ms, pos));
    }

    pub fn stall(&self, relay: &Relayed, s: &Stall<'_>) {
        self.send(relay, stall_body(relay, s));
    }

    /// The first of a run of failed fetches by the cache proxy; `why` is a short ASCII reason.
    pub fn fail(&self, relay: &Relayed, why: &str) {
        self.send(relay, fail_body(relay, why));
    }

    /// Waits up to `within` for the queue to empty: a stall the viewer quits on matters most.
    pub async fn flush(&self, within: Duration) {
        let deadline = tokio::time::Instant::now() + within;
        while self.pending.load(Ordering::SeqCst) > 0 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Posts to the relay that issued the request id, on the origin its reply came from (after redirects, not
    /// necessarily the server's address).
    fn send(&self, relay: &Relayed, body: Value) {
        if !self.on.load(Ordering::Relaxed) || !relay.takes_reports() {
            return;
        }
        let Some(origin) = &relay.origin else { return };
        let url = format!("{origin}{PATH}");
        {
            let mut spent = self
                .spent
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if spent.0.elapsed() >= WINDOW {
                *spent = (Instant::now(), 0);
            }
            if spent.1 >= BUDGET {
                return;
            }
            spent.1 += 1;
        }
        // Full queue: the relay is slow or gone, and this report is not worth waiting for.
        self.pending.fetch_add(1, Ordering::SeqCst);
        if self
            .tx
            .try_send((url, body, self.offs.load(Ordering::SeqCst)))
            .is_err()
        {
            self.pending.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

/// The relay refuses a whole report over a bad member; Emby ids are short ASCII, anything else is left out.
fn item_ok(item: &str) -> bool {
    (1..=ITEM_MAX).contains(&item.len()) && item.bytes().all(|b| b.is_ascii_graphic())
}

fn start_body(relay: &Relayed, item: &str, ms: u64, pos: u64) -> Value {
    let mut v = json!({ "v": 1, "kind": "start", "rid": relay.id, "ms": ms, "pos": pos });
    if item_ok(item) {
        v["item"] = json!(item);
    }
    v
}

fn stall_body(relay: &Relayed, s: &Stall<'_>) -> Value {
    let flags: Vec<&str> = [
        (s.seeked, "seeked"),
        (s.paused, "paused"),
        (s.gave_up, "gave_up"),
    ]
    .into_iter()
    .filter_map(|(on, f)| on.then_some(f))
    .collect();
    let mut v = json!({
        "v": 1, "kind": "stall", "rid": relay.id, "ms": s.ms, "pos": s.pos,
        "cause": if s.seek { "seek" } else { "buffer" }, "flags": flags,
    });
    if item_ok(s.item) {
        v["item"] = json!(s.item);
    }
    if let Some(k) = s.kbps {
        v["kbps"] = json!(k);
    }
    v
}

fn fail_body(relay: &Relayed, why: &str) -> Value {
    let kept: String = why
        .chars()
        .filter(|c| c.is_ascii_graphic() || *c == ' ')
        .collect();
    let why: String = kept.trim().chars().take(WHY_MAX).collect();
    let why = why.trim_end();
    json!({ "v": 1, "kind": "fail", "rid": relay.id, "why": if why.is_empty() { "unknown" } else { why } })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn piano() -> Relayed {
        piano_at("https://media.example.com")
    }

    fn piano_at(origin: &str) -> Relayed {
        Relayed {
            id: "6b10c8dd0000000d".into(),
            ms: Some(12.0),
            origin: Some(origin.into()),
        }
    }

    #[test]
    fn bodies_carry_what_the_relay_checks() {
        let r = piano();
        assert_eq!(
            start_body(&r, "123", 2400, 0),
            json!({"v":1,"kind":"start","rid":"6b10c8dd0000000d","item":"123","ms":2400,"pos":0})
        );
        let s = Stall {
            item: "123",
            ms: 6200,
            pos: 1234,
            seek: false,
            kbps: Some(180),
            seeked: false,
            paused: true,
            gave_up: true,
        };
        assert_eq!(
            stall_body(&r, &s),
            json!({"v":1,"kind":"stall","rid":"6b10c8dd0000000d","item":"123","ms":6200,"pos":1234,
                   "cause":"buffer","flags":["paused","gave_up"],"kbps":180})
        );
        assert_eq!(start_body(&r, "a b", 1, 0).get("item"), None, "not an id");
        assert_eq!(fail_body(&r, "HTTP 502")["why"], "HTTP 502");
        assert_eq!(fail_body(&r, "连接\n失败")["why"], "unknown");
        assert_eq!(
            fail_body(&r, " 连接 失败 ")["why"],
            "unknown",
            "spaces alone"
        );
        assert_eq!(fail_body(&r, " HTTP 502 ")["why"], "HTTP 502");
        assert_eq!(
            fail_body(&r, &format!("{}HTTP 502", "连 ".repeat(100)))["why"],
            "HTTP 502",
            "leading spaces do not use up the limit"
        );
        assert_eq!(
            fail_body(&r, &"x".repeat(200))["why"]
                .as_str()
                .unwrap()
                .len(),
            WHY_MAX
        );
    }

    fn lock_spent(r: &Reporter) -> u32 {
        r.spent.lock().unwrap().1
    }

    /// Receives what a reporter posts, as (path, body), answering each after `delay`.
    async fn sink(delay: Duration) -> (String, mpsc::UnboundedReceiver<(String, Value)>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = l.accept().await {
                let tx = tx.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut b = [0u8; 4096];
                    loop {
                        let Ok(n) = s.read(&mut b).await else { return };
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&b[..n]);
                        let text = String::from_utf8_lossy(&buf).into_owned();
                        let Some((head, body)) = text.split_once("\r\n\r\n") else {
                            continue;
                        };
                        let len = head
                            .lines()
                            .find_map(|l| {
                                l.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                            })
                            .unwrap_or(0);
                        if body.len() < len {
                            continue;
                        }
                        let path = head.split(' ').nth(1).unwrap_or_default().to_owned();
                        let _ = tx.send((path, serde_json::from_str(body).unwrap_or(Value::Null)));
                        tokio::time::sleep(delay).await;
                        let _ = s
                            .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                            .await;
                        return;
                    }
                });
            }
        });
        (base, rx)
    }

    #[tokio::test]
    async fn only_a_reporting_relay_while_on_within_budget() {
        let (base, mut rx) = sink(Duration::ZERO).await;
        let rep = reporter();
        let plain = Relayed {
            id: "abc".into(),
            ms: None,
            origin: Some(base.clone()),
        };
        rep.fail(&plain, "HTTP 502");
        rep.fail(&piano_at(&base), "HTTP 502");
        let (path, body) = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(path, PATH);
        assert_eq!(
            body["rid"], "6b10c8dd0000000d",
            "the plain server's report was not sent"
        );
        let s = Stall {
            item: "1",
            ms: 1,
            pos: 0,
            seek: true,
            kbps: None,
            seeked: false,
            paused: false,
            gave_up: false,
        };
        rep.stall(&piano_at(&base), &s);
        let (_, body) = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (&body["kind"], &body["cause"]),
            (&json!("stall"), &json!("seek"))
        );
        rep.set_on(false);
        rep.fail(&piano_at(&base), "off");
        rep.set_on(true);
        // Spaced out so the queue never fills: only the budget may drop reports here.
        for _ in 0..BUDGET + 5 {
            rep.start(&piano_at(&base), "1", 1, 0);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(lock_spent(&rep), BUDGET);
        rep.flush(Duration::from_secs(5)).await;
        assert_eq!(rep.pending.load(Ordering::SeqCst), 0, "flushed");
        let mut got = 0;
        while let Ok(Some((_, b))) =
            tokio::time::timeout(Duration::from_millis(500), rx.recv()).await
        {
            assert_ne!(b["why"], "off", "nothing while off");
            got += 1;
        }
        assert_eq!(got, BUDGET as usize - 2, "two were spent above");
    }

    fn reporter() -> Arc<Reporter> {
        Reporter::new(reqwest::Client::builder().no_proxy().build().unwrap(), true)
    }

    async fn first(rx: &mut mpsc::UnboundedReceiver<(String, Value)>) -> Value {
        tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap()
            .1
    }

    #[tokio::test]
    async fn flush_waits_for_a_slow_relay_but_not_forever() {
        let (base, mut rx) = sink(Duration::from_millis(300)).await;
        let rep = reporter();
        rep.start(&piano_at(&base), "1", 1, 0);
        let t = Instant::now();
        rep.flush(Duration::from_secs(5)).await;
        assert_eq!(
            rep.pending.load(Ordering::SeqCst),
            0,
            "sent before flush returned"
        );
        assert!(
            t.elapsed() < Duration::from_secs(2),
            "returned once sent: {:?}",
            t.elapsed()
        );
        first(&mut rx).await;

        let (base, _rx) = sink(Duration::from_secs(30)).await;
        rep.start(&piano_at(&base), "1", 1, 0);
        let t = Instant::now();
        rep.flush(Duration::from_millis(200)).await;
        assert_eq!(
            rep.pending.load(Ordering::SeqCst),
            1,
            "still waiting on the relay"
        );
        let waited = t.elapsed();
        assert!(
            waited >= Duration::from_millis(200) && waited < Duration::from_secs(2),
            "gave up at the deadline: {waited:?}"
        );
    }

    /// Turning reports off also drops the ones already queued: the setting means nothing more leaves.
    #[tokio::test]
    async fn off_drops_the_queue() {
        let (base, mut rx) = sink(Duration::from_millis(300)).await;
        let rep = reporter();
        // Setting it on while on keeps the queue.
        for _ in 0..2 {
            rep.start(&piano_at(&base), "1", 1, 0);
        }
        first(&mut rx).await;
        rep.set_on(true);
        first(&mut rx).await;
        for _ in 0..3 {
            rep.start(&piano_at(&base), "1", 1, 0);
        }
        first(&mut rx).await;
        rep.set_on(false);
        rep.set_on(true); // back on before the queue drains: what was queued earlier still stays
        rep.flush(Duration::from_secs(5)).await;
        assert_eq!(rep.pending.load(Ordering::SeqCst), 0);
        assert!(
            tokio::time::timeout(Duration::from_millis(500), rx.recv())
                .await
                .is_err(),
            "nothing sent after off"
        );
    }
}
