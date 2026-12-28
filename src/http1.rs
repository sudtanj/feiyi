//! HTTP/1.1 pieces shared by push.rs (HTTPS to Expo, Turso, LiteLLM) and the
//! OpenCode client (plain HTTP on loopback): request building, response
//! parsing with hard limits, and a one-shot exchange over any stream.

use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const HEAD_CAP: usize = 64 * 1024;

/// What to do with a response that ends early or runs past the body cap.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Truncation {
    /// Keep the whole chunks (or bytes) that arrived and cut at the cap.
    KeepWhole,
    /// Fail.
    Error,
}

pub struct Head {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body_start: usize,
}

fn status_code(line: &str) -> Option<u16> {
    let mut parts = line.strip_prefix("HTTP/1.")?.splitn(3, ' ');
    let (minor, code) = (parts.next()?, parts.next()?);
    let digits = |s: &str, n: usize| s.len() == n && s.bytes().all(|b| b.is_ascii_digit());
    if !digits(minor, 1) || !digits(code, 3) {
        return None;
    }
    code.parse().ok()
}

/// Parse the status line and headers; the head must end within 64 KiB.
pub fn split_head(raw: &[u8]) -> Result<Head, String> {
    let window = &raw[..raw.len().min(HEAD_CAP + 4)];
    let end = window.windows(4).position(|w| w == b"\r\n\r\n").ok_or("malformed HTTP response")?;
    let head = &raw[..end];
    if head.contains(&0) {
        return Err("NUL byte in the response head".into());
    }
    if head.iter().enumerate().any(|(i, b)| *b == b'\n' && (i == 0 || head[i - 1] != b'\r')) {
        return Err("bare line feed in the response head".into());
    }
    let text = String::from_utf8_lossy(head);
    let mut lines = text.split("\r\n");
    let status = lines.next().and_then(status_code).ok_or("malformed status line")?;
    let headers = lines
        .map(|l| l.split_once(':').map(|(k, v)| (k.trim().to_string(), v.trim().to_string())).ok_or("malformed header line"))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Head { status, headers, body_start: end + 4 })
}

fn header_values<'a>(headers: &'a [(String, String)], name: &'a str) -> impl Iterator<Item = &'a str> {
    headers.iter().filter(move |(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
}

pub fn parse_response(raw: &[u8], max_body: u64, t: Truncation) -> Result<(u16, Vec<u8>), String> {
    let head = split_head(raw)?;
    let chunked = header_values(&head.headers, "transfer-encoding").any(|v| v.to_ascii_lowercase().contains("chunked"));
    let lengths: Vec<&str> = header_values(&head.headers, "content-length").collect();
    if lengths.len() > 1 || (chunked && !lengths.is_empty()) {
        return Err("conflicting Content-Length and Transfer-Encoding".into());
    }
    let length = match lengths.first() {
        Some(v) if !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()) => Some(v.parse::<u64>().map_err(|_| "bad Content-Length")?),
        Some(_) => return Err("bad Content-Length".into()),
        None => None,
    };
    let body = &raw[head.body_start..];
    if chunked {
        return Ok((head.status, dechunk(body, max_body, t)?));
    }
    let body = match length {
        Some(n) if body.len() as u64 >= n => &body[..n as usize],
        Some(_) if t == Truncation::Error => return Err("response cut off".into()),
        _ => body,
    };
    if body.len() as u64 <= max_body {
        return Ok((head.status, body.to_vec()));
    }
    match t {
        Truncation::Error => Err("response over the size limit".into()),
        Truncation::KeepWhole => Ok((head.status, body[..max_body as usize].to_vec())),
    }
}

fn cut_off(out: Vec<u8>, t: Truncation) -> Result<Vec<u8>, String> {
    match t {
        Truncation::KeepWhole => Ok(out),
        Truncation::Error => Err("response cut off".into()),
    }
}

/// Decode a chunked body of at most `max_body` bytes in total.
pub fn dechunk(mut rest: &[u8], max_body: u64, t: Truncation) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    loop {
        let Some(eol) = rest.windows(2).position(|w| w == b"\r\n") else { return cut_off(out, t) };
        let line = std::str::from_utf8(&rest[..eol]).map_err(|_| "bad chunk size")?;
        let digits = line.split(';').next().unwrap_or("").trim();
        if digits.is_empty() || digits.len() > 16 || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("bad chunk size".into());
        }
        let size = u64::from_str_radix(digits, 16).map_err(|_| "bad chunk size")?;
        if size > max_body - out.len() as u64 {
            return Err("chunk larger than the body limit".into());
        }
        if size == 0 {
            return Ok(out);
        }
        let size = usize::try_from(size).map_err(|_| "bad chunk size")?;
        let data = &rest[eol + 2..];
        if data.len() < size {
            return cut_off(out, t);
        }
        out.extend_from_slice(&data[..size]);
        match &data[size..] {
            [b'\r', b'\n', tail @ ..] => rest = tail,
            tail if tail.len() < 2 && b"\r\n".starts_with(tail) => return cut_off(out, t),
            _ => return Err("chunk not followed by CRLF".into()),
        }
    }
}

/// `host` is written as is (`name` or `ip:port`). Every value must be free of CR, LF and NUL, and
/// the path of spaces and control characters, so nothing can split the request line.
pub fn build_request(method: &str, path: &str, host: &str, headers: &[(&str, &str)], body: Option<&[u8]>) -> Result<Vec<u8>, String> {
    let clean = |s: &str| !s.bytes().any(|b| matches!(b, b'\r' | b'\n' | 0));
    let plain = [method, path, host].iter().all(|s| clean(s)) && !path.bytes().any(|b| b <= b' ' || b == 0x7f) && headers.iter().all(|(k, v)| clean(k) && clean(v));
    if !plain {
        return Err("CR, LF or NUL in the request".into());
    }
    let mut out = format!("{method} {path} HTTP/1.1\r\nHost: {host}\r\n");
    for (k, v) in headers {
        out.push_str(&format!("{k}: {v}\r\n"));
    }
    if let Some(body) = body {
        out.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    out.push_str("Connection: close\r\n\r\n");
    let mut out = out.into_bytes();
    out.extend_from_slice(body.unwrap_or_default());
    Ok(out)
}

/// Write `request`, then read until EOF, never holding more than `max` body bytes plus the head.
pub async fn exchange<S: AsyncRead + AsyncWrite + Unpin>(s: &mut S, request: &[u8], max: u64, timeout: Duration) -> Result<Vec<u8>, String> {
    exchange_with(s, request, max, timeout, Truncation::Error).await
}

/// `exchange` with the push.rs rules for `KeepWhole`: stop quietly at the cap, and a read that
/// fails after data arrived (a TLS peer that skips close_notify) keeps what was read.
pub async fn exchange_with<S: AsyncRead + AsyncWrite + Unpin>(s: &mut S, request: &[u8], max: u64, timeout: Duration, t: Truncation) -> Result<Vec<u8>, String> {
    let work = async {
        s.write_all(request).await.map_err(|e| e.to_string())?;
        // Large bodies leave TLS records buffered once the socket fills; without a flush
        // the server waits for the rest of the body while we wait for its reply.
        s.flush().await.map_err(|e| e.to_string())?;
        let limit = max.saturating_add(HEAD_CAP as u64);
        let mut raw = Vec::new();
        let mut buf = [0u8; 16 * 1024];
        loop {
            match s.read(&mut buf).await {
                Ok(0) => return Ok(raw),
                Ok(n) => raw.extend_from_slice(&buf[..n]),
                Err(_) if t == Truncation::KeepWhole && !raw.is_empty() => return Ok(raw),
                Err(e) => return Err(e.to_string()),
            }
            if raw.len() as u64 > limit {
                return if t == Truncation::KeepWhole { Ok(raw) } else { Err("response over the size limit".into()) };
            }
        }
    };
    tokio::time::timeout(timeout, work).await.map_err(|_| "timed out".to_string())?
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const CAP: u64 = 1 << 20;

    fn xorshift(state: &mut u64) -> u64 {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        *state
    }

    fn parse(raw: &[u8]) -> Result<(u16, Vec<u8>), String> {
        parse_response(raw, CAP, Truncation::KeepWhole)
    }

    #[test]
    fn plain_chunked_and_empty_bodies() {
        assert_eq!(parse(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok").unwrap(), (200, b"ok".to_vec()));
        let chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n";
        assert_eq!(parse(chunked).unwrap(), (200, b"hello world".to_vec()));
        let mixed = b"HTTP/1.1 200 OK\r\ntransfer-encoding: Chunked\r\n\r\n3;ext=1\r\nabc\r\n0\r\n\r\n";
        assert_eq!(parse(mixed).unwrap(), (200, b"abc".to_vec()));
        assert_eq!(parse(b"HTTP/1.1 204 No Content\r\n\r\n").unwrap(), (204, Vec::new()));
        assert!(parse(b"").is_err() && parse(b"garbage").is_err());
    }

    #[test]
    fn head_limits_and_status_line() {
        let mut huge = b"HTTP/1.1 200 OK\r\n".to_vec();
        huge.extend(std::iter::repeat(b'a').take(70 * 1024));
        huge.extend_from_slice(b": x\r\n\r\n");
        assert!(parse(&huge).is_err(), "head over 64 KiB");
        assert!(parse(b"HTTP/1.1 200 OK\r\nContent-Length: 2").is_err(), "no end of head");
        for bad in ["HTTP/1.1 20", "FOO 200", "HTTP/1.1 abc", "HTTP/1.1 2000", "HTTP/2.0 200", "200"] {
            assert!(parse(format!("{bad}\r\n\r\n").as_bytes()).is_err(), "{bad}");
        }
    }

    #[test]
    fn hostile_headers_are_rejected() {
        let cases: [&[u8]; 7] = [
            b"HTTP/1.1 200 OK\r\nX-A: b\nX-B: c\r\n\r\nok",
            b"HTTP/1.1 200 OK\r\nX-A: b\0c\r\n\r\nok",
            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nTransfer-Encoding: chunked\r\n\r\nok",
            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nContent-Length: 2\r\n\r\nok",
            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nContent-Length: 3\r\n\r\nok",
            b"HTTP/1.1 200 OK\r\nContent-Length: abc\r\n\r\nok",
            b"HTTP/1.1 200 OK\r\nContent-Length: -1\r\n\r\nok",
        ];
        for raw in cases {
            assert!(parse(raw).is_err(), "{}", String::from_utf8_lossy(raw).escape_debug());
        }
    }

    #[test]
    fn chunk_sizes_are_checked() {
        let with = |size: &str| format!("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{size}\r\nabc\r\n0\r\n\r\n");
        assert!(parse(with("ffffffffffffffffff").as_bytes()).is_err(), "17 hex digits");
        assert!(parse(with("ffffffffffffffff").as_bytes()).is_err(), "u64::MAX is over the cap");
        assert!(parse(with("-3").as_bytes()).is_err() && parse(with("zz").as_bytes()).is_err() && parse(with("").as_bytes()).is_err());
        assert!(parse_response(with("100").as_bytes(), 16, Truncation::KeepWhole).is_err(), "larger than the remaining cap");
        let missing_crlf = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabcXX0\r\n\r\n";
        assert!(parse(missing_crlf).is_err(), "a chunk not followed by CRLF");
    }

    #[test]
    fn remaining_cap_counts_bytes_already_produced() {
        let two = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n8\r\naaaaaaaa\r\n8\r\nbbbbbbbb\r\n0\r\n\r\n";
        assert!(parse_response(two, 10, Truncation::Error).is_err());
        assert_eq!(parse_response(two, 16, Truncation::Error).unwrap().1.len(), 16);
    }

    #[test]
    fn truncation_modes_differ_on_a_cut_off_stream() {
        let cut = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n9\r\nshort";
        assert_eq!(parse_response(cut, CAP, Truncation::KeepWhole).unwrap(), (200, b"abc".to_vec()));
        assert!(parse_response(cut, CAP, Truncation::Error).is_err());
        let short = b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nabc";
        assert_eq!(parse_response(short, CAP, Truncation::KeepWhole).unwrap().1, b"abc");
        assert!(parse_response(short, CAP, Truncation::Error).is_err());
        let over = b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\n0123456789";
        assert_eq!(parse_response(over, 4, Truncation::KeepWhole).unwrap().1, b"0123", "truncates at the cap");
        assert!(parse_response(over, 4, Truncation::Error).is_err());
    }

    #[test]
    fn dechunk_handles_multibyte_and_garbage() {
        assert_eq!(dechunk("2\r\n\u{e9}\r\n0\r\n\r\n".as_bytes(), CAP, Truncation::KeepWhole).unwrap(), "\u{e9}".as_bytes());
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        for _ in 0..2000 {
            let len = (xorshift(&mut seed) % 64) as usize;
            let bytes: Vec<u8> = (0..len).map(|_| b"0123456789abcdefABCDEF;\r\n xz\0"[(xorshift(&mut seed) % 29) as usize]).collect();
            for mode in [Truncation::KeepWhole, Truncation::Error] {
                let _ = dechunk(&bytes, 64, mode);
            }
            let mut raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
            raw.extend_from_slice(&bytes);
            let _ = parse_response(&raw, 64, Truncation::Error);
        }
    }

    #[test]
    fn chunked_round_trip_for_any_split() {
        let mut seed = 42u64;
        for _ in 0..300 {
            let body: Vec<u8> = (0..xorshift(&mut seed) % 200).map(|_| (xorshift(&mut seed) % 256) as u8).collect();
            let mut raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
            let mut rest = &body[..];
            while !rest.is_empty() {
                let take = (1 + xorshift(&mut seed) as usize % 40).min(rest.len());
                raw.extend_from_slice(format!("{:x}\r\n", take).as_bytes());
                raw.extend_from_slice(&rest[..take]);
                raw.extend_from_slice(b"\r\n");
                rest = &rest[take..];
            }
            raw.extend_from_slice(b"0\r\n\r\n");
            assert_eq!(parse_response(&raw, CAP, Truncation::Error).unwrap().1, body);
        }
    }

    #[test]
    fn split_head_reports_where_the_body_starts() {
        let raw = b"HTTP/1.1 200 OK\r\nA: b\r\nC: d\r\n\r\nbody";
        let head = split_head(raw).unwrap();
        assert_eq!(head.status, 200);
        assert_eq!(&raw[head.body_start..], b"body");
        assert!(head.headers.iter().any(|(k, v)| k.eq_ignore_ascii_case("c") && v == "d"));
    }

    #[test]
    fn build_request_writes_host_and_close_and_rejects_injection() {
        let ok = build_request("POST", "/session?directory=%2Ftmp", "127.0.0.1:4096", &[("Authorization", "Basic abc")], Some(b"{}")).unwrap();
        let text = String::from_utf8(ok).unwrap();
        assert!(text.starts_with("POST /session?directory=%2Ftmp HTTP/1.1\r\n"), "{text}");
        assert!(text.contains("Host: 127.0.0.1:4096\r\n") && text.contains("Connection: close\r\n") && text.contains("Content-Length: 2\r\n"), "{text}");
        assert!(text.ends_with("\r\n\r\n{}"));
        for bad in ["a\rb", "a\nb", "a\0b"] {
            assert!(build_request(bad, "/x", "127.0.0.1:1", &[], None).is_err(), "method {bad:?}");
            assert!(build_request("GET", bad, "127.0.0.1:1", &[], None).is_err(), "path {bad:?}");
            assert!(build_request("GET", "/x", "127.0.0.1:1", &[(bad, "v")], None).is_err(), "header name {bad:?}");
            assert!(build_request("GET", "/x", "127.0.0.1:1", &[("X", bad)], None).is_err(), "header value {bad:?}");
            assert!(build_request("GET", "/x", "127.0.0.1:1", &[("Authorization", bad)], None).is_err(), "authorization {bad:?}");
        }
    }

    #[tokio::test]
    async fn exchange_stops_at_the_cap_instead_of_buffering_a_huge_body() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let _ = s.read(&mut buf).await;
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 20971520\r\n\r\n").await;
            let chunk = vec![b'x'; 64 * 1024];
            for _ in 0..320 {
                if s.write_all(&chunk).await.is_err() {
                    return;
                }
            }
        });
        let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let request = build_request("GET", "/", &format!("127.0.0.1:{port}"), &[], None).unwrap();
        let result = exchange(&mut s, &request, 1 << 20, Duration::from_secs(10)).await;
        assert!(result.is_err(), "a 20 MiB body over a 1 MiB cap is an error");
        drop(s);
        let _ = server.await;
    }

    #[tokio::test]
    async fn exchange_times_out_on_a_silent_server() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let _keep = tokio::spawn(async move {
            let (_s, _) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(5)).await;
        });
        let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let request = build_request("GET", "/", &format!("127.0.0.1:{port}"), &[], None).unwrap();
        let started = std::time::Instant::now();
        assert!(exchange(&mut s, &request, CAP, Duration::from_millis(200)).await.is_err());
        assert!(started.elapsed() < Duration::from_secs(3));
    }
}
