// Goes into src/providers/opencode_http.rs (new file, step 3). Signatures are the ones in plan section 3.1.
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
}
