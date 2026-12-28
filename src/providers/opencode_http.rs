//! HTTP side of the OpenCode adapter: a loopback client, the SSE reader and the encoders for
//! everything that goes into a request line (paths, ids, directories). Plain HTTP on 127.0.0.1 only.

use crate::http1::{self, Truncation};
use base64::Engine as _;
use serde_json::Value;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// Cap on a non-streaming response body.
const MAX_BODY: u64 = 16 * 1024 * 1024;
/// Cap on one SSE line and on one event's joined `data:` text.
const EVENT_CAP: usize = 1 << 20;
const HEAD_TIMEOUT: Duration = Duration::from_secs(30);
const ERROR_BODY_CLIP: usize = 300;

/// Keeps `A-Za-z0-9 - _ . ~` and, when `keep_slash`, `/`; every other byte becomes `%XX`.
fn encode(s: &str, keep_slash: bool) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') || (keep_slash && b == b'/') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

pub fn percent_encode(s: &str) -> String {
    encode(s, true)
}

/// One path segment: `/` is encoded too, and names that climb or vanish are refused.
pub fn encode_segment(s: &str) -> Result<String, String> {
    if matches!(s, "" | "." | "..") {
        return Err(format!("not a usable path segment: {s:?}"));
    }
    Ok(encode(s, false))
}

/// Append `directory=` to a request target.
pub fn target(path: &str, dir: Option<&str>) -> String {
    match dir {
        Some(d) => format!("{path}{}directory={}", if path.contains('?') { '&' } else { '?' }, percent_encode(d)),
        None => path.to_string(),
    }
}

/// `^[A-Za-z0-9_-]{1,64}$`.
pub fn valid_id(s: &str) -> bool {
    (1..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// An absolute, existing directory, canonicalised.
pub fn valid_cwd(s: &str) -> Result<PathBuf, String> {
    if s.contains('\0') || !std::path::Path::new(s).is_absolute() {
        return Err(format!("not an absolute directory: {s:?}"));
    }
    std::fs::canonicalize(s).map_err(|e| format!("cannot use directory {s}: {e}"))
}

pub fn basic_auth(password: &str) -> String {
    format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("opencode:{password}")))
}

/// Replace every occurrence of every secret with `***`. Overlapping and adjacent matches become one
/// span, so what is left cannot be glued back into a secret.
pub fn redact(text: &str, secrets: &[&str]) -> String {
    let mut spans: Vec<(usize, usize)> = secrets.iter().filter(|s| !s.is_empty()).flat_map(|s| text.match_indices(s).map(|(i, m)| (i, i + m.len()))).collect();
    spans.sort_unstable();
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    let mut i = 0;
    while i < spans.len() {
        let (start, mut end) = spans[i];
        while i + 1 < spans.len() && spans[i + 1].0 <= end {
            i += 1;
            end = end.max(spans[i].1);
        }
        out.push_str(&text[at..start]);
        out.push_str("***");
        at = end;
        i += 1;
    }
    out.push_str(&text[at..]);
    out
}

/// Removes the password, its Basic token and every `Bearer <token>` value.
pub fn scrub(text: &str, password: &str) -> String {
    let basic = basic_auth(password);
    let mut secrets: Vec<&str> = text.split("Bearer ").skip(1).filter_map(|rest| rest.split_whitespace().next()).collect();
    if !password.is_empty() {
        secrets.push(password);
        secrets.push(basic.strip_prefix("Basic ").unwrap_or_default());
    }
    redact(text, &secrets)
}

pub struct Client {
    port: u16,
    password: String,
    auth: String,
    /// Another secret to keep out of error text (the zilong key).
    secret: String,
}

impl Client {
    pub fn new(port: u16, password: &str) -> Result<Client, String> {
        if password.bytes().any(|b| matches!(b, b'\r' | b'\n' | 0)) {
            return Err("the OpenCode password holds a line break or NUL".into());
        }
        Ok(Client { port, password: password.to_string(), auth: basic_auth(password), secret: String::new() })
    }

    /// Also keep `secret` out of error text.
    pub fn redacting(mut self, secret: &str) -> Client {
        self.secret = secret.to_string();
        self
    }

    fn redact(&self, text: &str) -> String {
        let token = self.auth.strip_prefix("Basic ").unwrap_or_default();
        scrub(&redact(text, &[self.password.as_str(), self.auth.as_str(), token, self.secret.as_str()]), &self.password)
    }

    fn head(&self, method: &str, path: &str, dir: Option<&str>, body: Option<&Value>, accept: &str) -> Result<Vec<u8>, String> {
        let encoded_dir = dir.map(percent_encode);
        let mut headers = vec![("Authorization", self.auth.as_str()), ("Accept", accept)];
        if let Some(d) = &encoded_dir {
            headers.push(("x-opencode-directory", d.as_str()));
        }
        if body.is_some() {
            headers.push(("Content-Type", "application/json"));
        }
        let body = body.map(|b| b.to_string().into_bytes());
        http1::build_request(method, &target(path, dir), &format!("127.0.0.1:{}", self.port), &headers, body.as_deref())
    }

    fn addr(&self) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], self.port))
    }

    /// Connect, send, read the whole response, all within `timeout`. `dir` goes into the
    /// `directory` query and the `x-opencode-directory` header, percent-encoded.
    pub async fn request(&self, method: &str, path: &str, dir: Option<&str>, body: Option<&Value>, timeout: Duration) -> Result<(u16, Vec<u8>), String> {
        let request = self.head(method, path, dir, body, "application/json")?;
        let work = async {
            let mut stream = TcpStream::connect(self.addr()).await.map_err(|e| e.to_string())?;
            let _ = stream.set_nodelay(true);
            let raw = http1::exchange(&mut stream, &request, MAX_BODY, timeout).await?;
            http1::parse_response(&raw, MAX_BODY, Truncation::Error)
        };
        tokio::time::timeout(timeout, work).await.map_err(|_| "timed out".to_string())?
    }

    /// The status of `GET path` sent without the password.
    pub async fn status_without_password(&self, path: &str, timeout: Duration) -> Result<u16, String> {
        let request = http1::build_request("GET", path, &format!("127.0.0.1:{}", self.port), &[("Accept", "application/json")], None)?;
        let work = async {
            let mut stream = TcpStream::connect(self.addr()).await.map_err(|e| e.to_string())?;
            let raw = http1::exchange(&mut stream, &request, MAX_BODY, timeout).await?;
            http1::parse_response(&raw, MAX_BODY, Truncation::Error)
        };
        tokio::time::timeout(timeout, work).await.map_err(|_| "timed out".to_string())?.map(|(status, _)| status)
    }

    /// A non-2xx status becomes `Err("HTTP {status}: {clipped, redacted body}")`; an empty body is `Null`.
    pub async fn json(&self, method: &str, path: &str, dir: Option<&str>, body: Option<&Value>, timeout: Duration) -> Result<Value, String> {
        let (status, raw) = self.request(method, path, dir, body, timeout).await?;
        if !(200..300).contains(&status) {
            let text = self.redact(&String::from_utf8_lossy(&raw));
            return Err(format!("HTTP {status}: {}", crate::util::truncate(text.trim(), ERROR_BODY_CLIP)));
        }
        if raw.iter().all(u8::is_ascii_whitespace) {
            return Ok(Value::Null);
        }
        serde_json::from_slice(&raw).map_err(|e| format!("OpenCode sent invalid JSON: {e}"))
    }

    /// Open an event stream. The headers must arrive within 30 s; reads after that have no timeout.
    /// A 404 is `Err("HTTP 404")`.
    pub async fn open_events(&self, path: &str, dir: Option<&str>) -> Result<SseReader, String> {
        let request = self.head("GET", path, dir, None, "text/event-stream")?;
        let work = async {
            let mut stream = TcpStream::connect(self.addr()).await.map_err(|e| e.to_string())?;
            let _ = stream.set_nodelay(true);
            stream.write_all(&request).await.map_err(|e| e.to_string())?;
            let mut raw = Vec::new();
            let mut buf = [0u8; 8192];
            while !raw.windows(4).any(|w| w == b"\r\n\r\n") {
                if raw.len() > http1::HEAD_CAP + buf.len() {
                    return Err("response head too large".to_string());
                }
                match stream.read(&mut buf).await.map_err(|e| e.to_string())? {
                    0 => return Err("the server closed the connection before answering".to_string()),
                    n => raw.extend_from_slice(&buf[..n]),
                }
            }
            let head = http1::split_head(&raw)?;
            if !(200..300).contains(&head.status) {
                return Err(format!("HTTP {}", head.status));
            }
            let chunked = head.headers.iter().any(|(k, v)| k.eq_ignore_ascii_case("transfer-encoding") && v.to_ascii_lowercase().contains("chunked"));
            let mut reader = SseReader::new(stream, chunked);
            reader.feed(&raw[head.body_start..])?;
            Ok(reader)
        };
        tokio::time::timeout(HEAD_TIMEOUT, work).await.map_err(|_| "timed out waiting for the event stream".to_string())?
    }
}

enum ChunkState {
    Size,
    Data(usize),
    Crlf,
    Done,
}

/// A `text/event-stream` body from a socket, decoded incrementally (the stream has no end to wait for).
pub struct SseReader {
    stream: TcpStream,
    /// Some for a chunked body: the framing state and the bytes not yet decoded.
    chunks: Option<(ChunkState, Vec<u8>)>,
    /// Decoded bytes not yet parsed.
    pending: Vec<u8>,
    pos: usize,
    eof: bool,
    line: Vec<u8>,
    data: Vec<u8>,
    has_data: bool,
    /// The current line or event went over the cap: skip it up to the next blank line.
    dropping: bool,
    line_overflow: bool,
    after_cr: bool,
    first_line: bool,
}

impl SseReader {
    fn new(stream: TcpStream, chunked: bool) -> SseReader {
        SseReader {
            stream,
            chunks: chunked.then(|| (ChunkState::Size, Vec::new())),
            pending: Vec::new(),
            pos: 0,
            eof: false,
            line: Vec::new(),
            data: Vec::new(),
            has_data: false,
            dropping: false,
            line_overflow: false,
            after_cr: false,
            first_line: true,
        }
    }

    /// Take bytes read from the socket: decode the chunk framing if there is any.
    fn feed(&mut self, input: &[u8]) -> Result<(), String> {
        let Some((state, buf)) = &mut self.chunks else {
            self.pending.extend_from_slice(input);
            return Ok(());
        };
        buf.extend_from_slice(input);
        loop {
            match state {
                ChunkState::Size => {
                    let Some(eol) = buf.windows(2).position(|w| w == b"\r\n") else {
                        return if buf.len() > 1024 { Err("bad chunk size".into()) } else { Ok(()) };
                    };
                    let line = std::str::from_utf8(&buf[..eol]).map_err(|_| "bad chunk size")?;
                    let digits = line.split(';').next().unwrap_or("").trim();
                    if digits.is_empty() || digits.len() > 16 || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
                        return Err("bad chunk size".into());
                    }
                    let size = u64::from_str_radix(digits, 16).map_err(|_| "bad chunk size")?;
                    buf.drain(..eol + 2);
                    *state = if size == 0 { ChunkState::Done } else { ChunkState::Data(usize::try_from(size).map_err(|_| "bad chunk size")?) };
                }
                ChunkState::Data(left) => {
                    let take = (*left).min(buf.len());
                    self.pending.extend(buf.drain(..take));
                    *left -= take;
                    if *left > 0 {
                        return Ok(());
                    }
                    *state = ChunkState::Crlf;
                }
                ChunkState::Crlf => {
                    if buf.len() < 2 {
                        return if b"\r\n".starts_with(buf) { Ok(()) } else { Err("chunk not followed by CRLF".into()) };
                    }
                    if !buf.starts_with(b"\r\n") {
                        return Err("chunk not followed by CRLF".into());
                    }
                    buf.drain(..2);
                    *state = ChunkState::Size;
                }
                ChunkState::Done => {
                    buf.clear();
                    self.eof = true;
                    return Ok(());
                }
            }
        }
    }

    /// The next event's `data:` lines joined with `\n`, or `Ok(None)` when the stream ends.
    pub async fn next_event(&mut self) -> Result<Option<String>, String> {
        loop {
            while self.pos < self.pending.len() {
                let b = self.pending[self.pos];
                self.pos += 1;
                if let Some(event) = self.push_byte(b) {
                    return Ok(Some(event));
                }
            }
            self.pending.clear();
            self.pos = 0;
            if self.eof {
                return Ok(None);
            }
            let mut buf = [0u8; 16 * 1024];
            match self.stream.read(&mut buf).await.map_err(|e| e.to_string())? {
                0 => self.eof = true,
                n => self.feed(&buf[..n])?,
            }
        }
    }

    fn push_byte(&mut self, b: u8) -> Option<String> {
        if std::mem::take(&mut self.after_cr) && b == b'\n' {
            return None;
        }
        match b {
            b'\r' | b'\n' => {
                self.after_cr = b == b'\r';
                self.end_line()
            }
            _ if self.line.len() >= EVENT_CAP => {
                self.line_overflow = true;
                None
            }
            _ => {
                self.line.push(b);
                None
            }
        }
    }

    fn end_line(&mut self) -> Option<String> {
        let mut line = std::mem::take(&mut self.line);
        if std::mem::take(&mut self.first_line) && line.starts_with(b"\xef\xbb\xbf") {
            line.drain(..3);
        }
        if std::mem::take(&mut self.line_overflow) && !self.dropping {
            self.drop_event();
        }
        if line.is_empty() {
            let event = (self.has_data && !self.dropping).then(|| String::from_utf8_lossy(&self.data).into_owned());
            self.data.clear();
            self.has_data = false;
            self.dropping = false;
            return event;
        }
        let (field, value) = match line.iter().position(|b| *b == b':') {
            Some(0) => return None,
            Some(i) => (&line[..i], line[i + 1..].strip_prefix(b" ").unwrap_or(&line[i + 1..])),
            None => (&line[..], &line[line.len()..]),
        };
        if field == b"data" && !self.dropping {
            if self.has_data {
                self.data.push(b'\n');
            }
            self.data.extend_from_slice(value);
            self.has_data = true;
            if self.data.len() > EVENT_CAP {
                self.drop_event();
            }
        }
        None
    }

    fn drop_event(&mut self) {
        crate::log!("opencode: dropped an event over {EVENT_CAP} bytes");
        self.dropping = true;
        self.data.clear();
        self.has_data = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn xorshift(state: &mut u64) -> u64 {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        *state
    }

    fn decode(s: &str) -> Vec<u8> {
        let b = s.as_bytes();
        let mut out = Vec::new();
        let mut i = 0;
        while i < b.len() {
            if b[i] == b'%' {
                out.push(u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap(), 16).unwrap());
                i += 3;
            } else {
                out.push(b[i]);
                i += 1;
            }
        }
        out
    }

    #[test]
    fn percent_encode_is_ascii_and_reversible() {
        let encoded = percent_encode("/tmp/caf\u{e9} \u{65e5}\u{672c} \u{1f600} a#b&c");
        assert!(encoded.is_ascii() && !encoded.contains([' ', '#', '&', '\r', '\n']), "{encoded}");
        assert_eq!(String::from_utf8(decode(&encoded)).unwrap(), "/tmp/caf\u{e9} \u{65e5}\u{672c} \u{1f600} a#b&c");
        assert_eq!(percent_encode("/a-b_c.d~e/9"), "/a-b_c.d~e/9", "unreserved characters and '/' stay");
        assert_eq!(percent_encode("%41"), "%2541");
    }

    #[test]
    fn percent_encode_round_trips_any_string() {
        let pool: Vec<char> = "ab Z09/%#&?=+\r\n\0\u{e9}\u{301}\u{202e}\u{5d0}\u{65e5}\u{1f600}\u{10ffff}~.-_".chars().collect();
        let mut seed = 7u64;
        for _ in 0..3000 {
            let s: String = (0..xorshift(&mut seed) % 24).map(|_| pool[(xorshift(&mut seed) % pool.len() as u64) as usize]).collect();
            let e = percent_encode(&s);
            assert!(e.is_ascii() && !e.contains([' ', '\r', '\n', '\0']), "{e:?}");
            assert_eq!(decode(&e), s.as_bytes(), "{s:?}");
        }
    }

    #[test]
    fn encode_segment_encodes_slash_and_rejects_dot_names() {
        assert_eq!(encode_segment("a/b").unwrap(), "a%2Fb");
        assert_eq!(encode_segment("%2f").unwrap(), "%252f");
        assert_eq!(encode_segment("ses_abc-1").unwrap(), "ses_abc-1");
        for bad in ["", ".", ".."] {
            assert!(encode_segment(bad).is_err(), "{bad:?}");
        }
        assert!(encode_segment("...").is_ok() && encode_segment("a..b").is_ok());
        assert!(!encode_segment("../x").unwrap().contains('/'));
    }

    #[test]
    fn valid_id_is_the_documented_regex() {
        for ok in ["ses_abc-123", "a", "A_-9", &"a".repeat(64)] {
            assert!(valid_id(ok), "{ok}");
        }
        for bad in ["", "../x", "a/b", "a%2fb", "a\0b", "a b", "a\nb", "\u{e9}", ".", &"a".repeat(65)] {
            assert!(!valid_id(bad), "{bad:?}");
        }
        let pool: Vec<char> = "aZ09_-/.%\0 \r\n\u{e9}".chars().collect();
        let mut seed = 11u64;
        for _ in 0..3000 {
            let s: String = (0..xorshift(&mut seed) % 70).map(|_| pool[(xorshift(&mut seed) % pool.len() as u64) as usize]).collect();
            let want = !s.is_empty() && s.len() <= 64 && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
            assert_eq!(valid_id(&s), want, "{s:?}");
        }
    }

    #[test]
    fn valid_cwd_needs_an_existing_absolute_path() {
        let dir = std::env::temp_dir().join(format!("feiyi-cwd-{}", crate::util::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(valid_cwd(dir.to_str().unwrap()).unwrap(), std::fs::canonicalize(&dir).unwrap());
        for bad in ["", "relative/dir", ".", "..", "/tmp/with\0nul", "/definitely/not/here"] {
            assert!(valid_cwd(bad).is_err(), "{bad:?}");
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn target_appends_the_directory_query() {
        assert_eq!(target("/session", None), "/session");
        assert_eq!(target("/session", Some("/a b")), "/session?directory=/a%20b");
        assert_eq!(target("/x?y=1", Some("/d")), "/x?y=1&directory=/d");
        assert!(!target("/session", Some("/a#b&c")).contains(['#', ' ']));
    }

    #[test]
    fn basic_auth_uses_the_opencode_user() {
        let want = format!("Basic {}", base64::engine::general_purpose::STANDARD.encode("opencode:pw"));
        assert_eq!(basic_auth("pw"), want);
    }

    #[test]
    fn client_rejects_passwords_that_could_split_a_header() {
        for bad in ["a\rb", "a\nb", "a\0b"] {
            assert!(Client::new(4096, bad).is_err(), "{bad:?}");
        }
        assert!(Client::new(4096, "dummy-password").is_ok());
    }

    /// Accepts connections, saves each request head and body, answers with `reply`.
    async fn recording_server(reply: String) -> (u16, Arc<Mutex<Vec<String>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = listener.accept().await else { return };
                let (log, reply) = (log.clone(), reply.clone());
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        match s.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => buf.extend_from_slice(&chunk[..n]),
                        }
                    }
                    log.lock().unwrap().push(String::from_utf8_lossy(&buf).into_owned());
                    let _ = s.write_all(reply.as_bytes()).await;
                });
            }
        });
        (port, seen)
    }

    #[tokio::test]
    async fn directories_reach_the_server_decoded_and_identical_in_query_and_header() {
        let (port, seen) = recording_server("HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}".into()).await;
        let client = Client::new(port, "dummy-password").unwrap();
        let dirs = ["/tmp/caf\u{e9}", "/tmp/\u{65e5}\u{672c}\u{8a9e}", "/tmp/emoji-\u{1f600}", "/tmp/with space", "/tmp/a#b", "/tmp/a&b=c", "/tmp/%41"];
        for dir in dirs {
            client.json("GET", "/session/ses_1", Some(dir), None, Duration::from_secs(5)).await.unwrap();
        }
        let heads = seen.lock().unwrap().clone();
        assert_eq!(heads.len(), dirs.len());
        for (head, dir) in heads.iter().zip(dirs) {
            let line = head.lines().next().unwrap();
            assert!(line.starts_with("GET /session/ses_1?directory=") && line.ends_with(" HTTP/1.1") && line.matches(' ').count() == 2, "{line}");
            let query = line.split("?directory=").nth(1).unwrap().trim_end_matches(" HTTP/1.1");
            assert_eq!(decode(query), dir.as_bytes());
            let header = head.lines().find_map(|l| l.strip_prefix("x-opencode-directory: ").or_else(|| l.strip_prefix("X-Opencode-Directory: "))).unwrap();
            assert_eq!(decode(header), dir.as_bytes());
            assert!(head.contains(&format!("Authorization: {}", basic_auth("dummy-password"))) || head.to_ascii_lowercase().contains("authorization: basic "));
            assert!(head.contains("127.0.0.1:"), "Host header is the loopback literal");
        }
    }

    #[tokio::test]
    async fn json_errors_carry_the_status_and_hide_secrets() {
        let leaked = format!("failed for dummy-password with {}", basic_auth("dummy-password"));
        let (port, _) = recording_server(format!("HTTP/1.1 500 Error\r\nConnection: close\r\n\r\n{leaked}")).await;
        let client = Client::new(port, "dummy-password").unwrap();
        let err = client.json("POST", "/session", None, Some(&serde_json::json!({})), Duration::from_secs(5)).await.unwrap_err();
        assert!(err.starts_with("HTTP 500"), "{err}");
        assert!(!err.contains("dummy-password") && !err.contains(&basic_auth("dummy-password")), "{err}");
    }

    #[tokio::test]
    async fn json_returns_null_for_an_empty_body_and_times_out_on_silence() {
        let (port, _) = recording_server("HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n".into()).await;
        let client = Client::new(port, "pw").unwrap();
        assert_eq!(client.json("POST", "/x", None, None, Duration::from_secs(5)).await.unwrap(), serde_json::Value::Null);
        let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let silent_port = silent.local_addr().unwrap().port();
        let _hold = tokio::spawn(async move {
            let _conn = silent.accept().await;
            tokio::time::sleep(Duration::from_secs(5)).await;
        });
        let started = std::time::Instant::now();
        assert!(Client::new(silent_port, "pw").unwrap().json("GET", "/x", None, None, Duration::from_millis(200)).await.is_err());
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[tokio::test]
    async fn open_events_reports_a_404_for_the_fallback() {
        let (port, _) = recording_server("HTTP/1.1 404 Not Found\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}".into()).await;
        let err = Client::new(port, "pw").unwrap().open_events("/global/event", None).await.err().expect("404 is an error");
        assert!(err.contains("HTTP 404"), "{err}");
    }

    /// Serves `parts` as the body of an event stream, one write per part with a pause between.
    async fn stream_server(head: &'static str, parts: Vec<Vec<u8>>) -> u16 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            s.set_nodelay(true).unwrap();
            let mut buf = [0u8; 4096];
            let _ = s.read(&mut buf).await;
            let _ = s.write_all(head.as_bytes()).await;
            for part in parts {
                let _ = s.write_all(&part).await;
                let _ = s.flush().await;
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            let _ = s.shutdown().await;
        });
        port
    }

    const PLAIN: &str = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
    const CHUNKED: &str = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n";

    fn chunk(data: &[u8]) -> Vec<u8> {
        let mut v = format!("{:x}\r\n", data.len()).into_bytes();
        v.extend_from_slice(data);
        v.extend_from_slice(b"\r\n");
        v
    }

    async fn events(head: &'static str, parts: Vec<Vec<u8>>) -> Result<Vec<String>, String> {
        let port = stream_server(head, parts).await;
        let mut reader = Client::new(port, "pw").unwrap().open_events("/event", None).await?;
        let mut out = Vec::new();
        while let Some(e) = reader.next_event().await? {
            out.push(e);
        }
        Ok(out)
    }

    #[tokio::test]
    async fn sse_events_are_the_same_for_every_split_point() {
        let body: &[u8] = b"\xef\xbb\xbf: comment\r\nevent: x\r\nid: 1\r\nretry: 5\r\ndata: {\"a\":1}\r\n\r\ndata: one\ndata: two\n\ndata: \xe6\x97\xa5\xe6\x9c\xac\r\rdata: last\r\n\r\n";
        let whole = events(PLAIN, vec![body.to_vec()]).await.unwrap();
        assert_eq!(whole, ["{\"a\":1}", "one\ntwo", "\u{65e5}\u{672c}", "last"]);
        for at in 1..body.len() {
            let plain = events(PLAIN, vec![body[..at].to_vec(), body[at..].to_vec()]).await.unwrap();
            assert_eq!(plain, whole, "plain split at {at}");
            let chunked = events(CHUNKED, vec![chunk(&body[..at]), chunk(&body[at..]), b"0\r\n\r\n".to_vec()]).await.unwrap();
            assert_eq!(chunked, whole, "chunked split at {at}");
        }
        let bytewise: Vec<Vec<u8>> = body.iter().map(|b| chunk(&[*b])).chain([b"0\r\n\r\n".to_vec()]).collect();
        assert_eq!(events(CHUNKED, bytewise).await.unwrap(), whole);
    }

    #[tokio::test]
    async fn sse_replaces_invalid_utf8_and_ends_at_eof() {
        let got = events(PLAIN, vec![b"data: a\xffb\n\n".to_vec()]).await.unwrap();
        assert_eq!(got, ["a\u{fffd}b"]);
        assert!(events(PLAIN, vec![]).await.unwrap().is_empty(), "EOF gives Ok(None)");
    }

    #[tokio::test]
    async fn sse_drops_an_oversized_event_and_keeps_reading() {
        let mut body = b"data: ".to_vec();
        body.extend(std::iter::repeat(b'x').take(3 << 20));
        body.extend_from_slice(b"\n\ndata: after\n\n");
        let parts: Vec<Vec<u8>> = body.chunks(64 * 1024).map(|c| c.to_vec()).collect();
        let got = events(PLAIN, parts).await.unwrap();
        assert_eq!(got, ["after"], "the 3 MiB event is dropped, the next one parses");
    }

    #[tokio::test]
    async fn sse_never_ending_line_does_not_grow_without_bound_or_hang() {
        let mut parts: Vec<Vec<u8>> = vec![b"data: ".to_vec()];
        parts.extend(std::iter::repeat(vec![b'y'; 64 * 1024]).take(64));
        let got = events(PLAIN, parts).await;
        assert!(matches!(got, Ok(ref e) if e.is_empty()) || got.is_err(), "{:?}", got.map(|e| e.len()));
    }

    #[tokio::test]
    async fn sse_chunk_sizes_over_16_hex_digits_are_an_error() {
        let got = events(CHUNKED, vec![b"fffffffffffffffff\r\ndata: x\n\n\r\n".to_vec()]).await;
        assert!(got.is_err(), "{got:?}");
        let got = events(CHUNKED, vec![b"zz\r\n".to_vec()]).await;
        assert!(got.is_err(), "{got:?}");
    }

    #[test]
    fn client_errors_lose_bearer_values_the_password_and_the_extra_secret() {
        let client = Client::new(4096, "dummy-password").unwrap().redacting("zl-key-1");
        let out = client.redact("Authorization: Bearer abc.def-123 and zl-key-1 and dummy-password");
        for leaked in ["abc.def-123", "zl-key-1", "dummy-password"] {
            assert!(!out.contains(leaked), "{leaked} in {out}");
        }
    }
}
