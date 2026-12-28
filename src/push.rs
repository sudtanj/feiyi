//! Phone notifications, same as upstream: the app registers an Expo push
//! token (`register_push_token`, renewed on a 48h lease) and the daemon posts
//! "Agent finished" / "Agent needs permission" to Expo's push API when no
//! client is actively looking at the app.

use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use crate::http1::{self, Truncation};
#[cfg(test)]
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const LEASE_MS: u64 = 48 * 60 * 60 * 1000;
const EXPO_HOST: &str = "exp.host";
const EXPO_PATH: &str = "/--/api/v2/push/send";
const PREVIEW_LIMIT: usize = 220;
/// A client counts as present (gets an in-app notice instead of a push)
/// when it reported activity this recently.
pub const PRESENCE_WINDOW: Duration = Duration::from_secs(180);

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// Push tokens with lease expiry, persisted in `push-tokens.json`.
pub struct TokenStore {
    path: PathBuf,
    tokens: HashMap<String, u64>,
}

impl TokenStore {
    pub fn load(home: &std::path::Path) -> TokenStore {
        let path = home.join("push-tokens.json");
        let tokens = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice::<HashMap<String, u64>>(&b).ok()).unwrap_or_default();
        TokenStore { path, tokens }
    }

    fn save(&self) {
        if let Ok(data) = serde_json::to_vec(&self.tokens) {
            if let Err(e) = crate::util::write_atomic(&self.path, &data, true) {
                crate::warn!("could not save push tokens: {e}");
            }
        }
    }

    pub fn renew(&mut self, token: &str) {
        let token = token.trim();
        if token.is_empty() {
            return;
        }
        let now = now_ms();
        // Skip the disk write while more than half the lease remains.
        if self.tokens.get(token).map(|exp| exp.saturating_sub(now) > LEASE_MS / 2).unwrap_or(false) {
            return;
        }
        self.tokens.insert(token.to_string(), now + LEASE_MS);
        self.save();
    }

    pub fn revoke(&mut self, token: &str) {
        if self.tokens.remove(token.trim()).is_some() {
            self.save();
        }
    }

    pub fn active(&mut self) -> Vec<String> {
        let now = now_ms();
        let before = self.tokens.len();
        self.tokens.retain(|_, exp| *exp > now);
        if self.tokens.len() != before {
            self.save();
        }
        self.tokens.keys().cloned().collect()
    }
}

/// Markdown-ish assistant text -> one short plain line for a notification.
pub fn preview(text: &str) -> Option<String> {
    let plain: String = text
        .lines()
        .map(|l| l.trim())
        .filter(|l| !l.starts_with("```") && !l.starts_with("~~~"))
        .map(|l| l.trim_start_matches(|c| c == '#' || c == '>').trim_start())
        .map(|l| l.strip_prefix("- ").or_else(|| l.strip_prefix("* ")).unwrap_or(l))
        .collect::<Vec<_>>()
        .join(" ")
        .replace(['*', '`'], "");
    let plain = plain.split_whitespace().collect::<Vec<_>>().join(" ");
    if plain.is_empty() {
        return None;
    }
    if plain.chars().count() <= PREVIEW_LIMIT {
        return Some(plain);
    }
    let cut: String = plain.chars().take(PREVIEW_LIMIT - 3).collect();
    Some(format!("{}...", cut.trim_end()))
}

/// Upstream's `buildAgentAttentionNotificationPayload`.
pub fn attention_payload(reason: &str, server_id: &str, workspace_id: &str, agent_id: &str, detail: Option<&str>) -> Value {
    let title = match reason {
        "permission" => "Agent needs permission",
        "error" => "Agent needs attention",
        _ => "Agent finished",
    };
    let fallback = match reason {
        "permission" => "Permission requested.",
        "error" => "Encountered an error.",
        _ => "Finished working.",
    };
    let body = if reason == "error" { None } else { detail.and_then(preview) }.unwrap_or_else(|| fallback.to_string());
    json!({ "title": title, "body": body, "data": { "serverId": server_id, "workspaceId": workspace_id, "agentId": agent_id, "reason": reason } })
}

/// Send one notification to every token. Returns tokens Expo reports as
/// dead (DeviceNotRegistered) so they can be dropped.
pub async fn send(tokens: Vec<String>, payload: Value) -> Vec<String> {
    let mut dead = Vec::new();
    for batch in tokens.chunks(100) {
        let messages: Vec<Value> = batch
            .iter()
            .map(|t| json!({ "to": t, "title": payload["title"], "body": payload["body"], "data": payload["data"], "sound": "default" }))
            .collect();
        match post_json(EXPO_HOST, EXPO_PATH, &Value::Array(messages).to_string()).await {
            Ok((200, body)) => {
                let tickets = serde_json::from_str::<Value>(&body).ok().and_then(|v| v.get("data").and_then(|d| d.as_array()).cloned()).unwrap_or_default();
                for (token, ticket) in batch.iter().zip(tickets.iter()) {
                    if ticket.get("status").and_then(|s| s.as_str()) == Some("error") {
                        let code = ticket.pointer("/details/error").and_then(|e| e.as_str()).unwrap_or("");
                        crate::warn!("push to a device failed: {}", ticket.get("message").and_then(|m| m.as_str()).unwrap_or(code));
                        // InvalidCredentials is a project-level problem, not a dead device.
                        if code == "DeviceNotRegistered" {
                            dead.push(token.clone());
                        }
                    }
                }
            }
            Ok((status, body)) => crate::warn!("expo push API returned {status}: {}", crate::util::truncate(&body, 200)),
            Err(e) => crate::warn!("push notification failed: {e}"),
        }
    }
    dead
}

/// Minimal HTTPS POST (HTTP/1.1, `Connection: close`) returning status and body.
async fn post_json(host: &str, path: &str, body: &str) -> Result<(u16, String), String> {
    request("POST", host, path, Some(body), "", 256 * 1024, Duration::from_secs(20)).await
}

/// Minimal HTTPS GET returning status and body (at most `max` bytes read).
pub async fn get(host: &str, path: &str, max: u64, timeout: Duration) -> Result<(u16, String), String> {
    request("GET", host, path, None, "", max, timeout).await
}

/// `headers`: extra request header lines, each ending in `\r\n`.
pub(crate) async fn request(method: &str, host: &str, path: &str, body: Option<&str>, headers: &str, max: u64, timeout: Duration) -> Result<(u16, String), String> {
    request_via(443, crate::relay::tls_config(), method, host, path, body, headers, max, timeout).await
}

#[allow(clippy::too_many_arguments)]
async fn request_via(port: u16, tls_config: std::sync::Arc<rustls::ClientConfig>, method: &str, host: &str, path: &str, body: Option<&str>, headers: &str, max: u64, timeout: Duration) -> Result<(u16, String), String> {
    let work = async {
        let tcp = tokio::net::TcpStream::connect((host, port)).await.map_err(|e| e.to_string())?;
        let _ = tcp.set_nodelay(true);
        let name = rustls::pki_types::ServerName::try_from(host.to_string()).map_err(|e| e.to_string())?;
        let mut tls = tokio_rustls::TlsConnector::from(tls_config).connect(name, tcp).await.map_err(|e| e.to_string())?;
        let agent = format!("feiyi/{}", env!("CARGO_PKG_VERSION"));
        let mut lines = Vec::new();
        if body.is_some() {
            lines.extend([("Content-Type", "application/json"), ("Accept", "application/json")]);
        }
        lines.push(("User-Agent", agent.as_str()));
        lines.extend(headers.split("\r\n").filter_map(|l| l.split_once(':')).map(|(k, v)| (k, v.trim())));
        let request = http1::build_request(method, path, host, &lines, body.map(str::as_bytes))?;
        let raw = http1::exchange_with(&mut tls, &request, max, timeout, Truncation::KeepWhole).await?;
        let (status, body) = http1::parse_response(&raw, max, Truncation::KeepWhole)?;
        Ok((status, String::from_utf8_lossy(&body).into_owned()))
    };
    tokio::time::timeout(timeout, work).await.map_err(|_| "timed out".to_string())?
}

pub(crate) fn parse_response(raw: &[u8]) -> Result<(u16, String), String> {
    let (status, body) = http1::parse_response(raw, u64::MAX, Truncation::KeepWhole)?;
    Ok((status, String::from_utf8_lossy(&body).into_owned()))
}

#[cfg(test)]
fn dechunk(body: &str) -> String {
    String::from_utf8_lossy(&http1::dechunk(body.as_bytes(), u64::MAX, Truncation::KeepWhole).unwrap_or_default()).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_strips_markdown_and_whitespace() {
        let p = preview("# Title\n\n- item **one**\n```rust\nlet x = 1;\n```\nlast   line").unwrap();
        assert_eq!(p, "Title item one let x = 1; last line");
    }

    #[test]
    fn preview_truncates_long_text() {
        let p = preview(&"word ".repeat(100)).unwrap();
        assert!(p.chars().count() <= PREVIEW_LIMIT);
        assert!(p.ends_with("..."));
    }

    #[test]
    fn preview_empty_is_none() {
        assert!(preview("  \n ").is_none());
    }

    #[test]
    fn payload_titles_and_fallbacks() {
        let finished = attention_payload("finished", "srv", "ws1", "a1", Some("All done"));
        assert_eq!(finished["title"], "Agent finished");
        assert_eq!(finished["body"], "All done");
        assert_eq!(finished["data"]["agentId"], "a1");
        let perm = attention_payload("permission", "srv", "ws1", "a1", None);
        assert_eq!(perm["title"], "Agent needs permission");
        assert_eq!(perm["body"], "Permission requested.");
        let err = attention_payload("error", "srv", "ws1", "a1", Some("ignored detail"));
        assert_eq!(err["body"], "Encountered an error.");
    }

    #[test]
    fn parses_plain_and_chunked_responses() {
        let plain = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
        assert_eq!(parse_response(plain).unwrap(), (200, "ok".to_string()));
        let chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n";
        assert_eq!(parse_response(chunked).unwrap(), (200, "hello world".to_string()));
        assert!(parse_response(b"garbage").is_err());
    }

    #[test]
    fn token_store_lease_and_revoke() {
        let dir = std::env::temp_dir().join(format!("feiyi-push-{}", crate::util::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut store = TokenStore::load(&dir);
        store.renew("ExponentPushToken[abc]");
        store.renew("  ");
        assert_eq!(store.active(), vec!["ExponentPushToken[abc]".to_string()]);
        // Survives a reload.
        let mut again = TokenStore::load(&dir);
        assert_eq!(again.active().len(), 1);
        again.revoke("ExponentPushToken[abc]");
        assert!(again.active().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn turso_style_responses_survive_chunking_and_report_errors() {
        let json = r#"{"results":[{"type":"ok","response":{"type":"execute","result":{"rows":[]}}}]}"#;
        let (a, b) = json.split_at(23);
        let chunked = format!("HTTP/1.1 200 OK\r\ntransfer-encoding: Chunked\r\nContent-Type: application/json\r\n\r\n{:X};ext=1\r\n{a}\r\n{:x}\r\n{b}\r\n0\r\n\r\n", a.len(), b.len());
        assert_eq!(parse_response(chunked.as_bytes()).unwrap(), (200, json.to_string()));

        let unauthorized = b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 25\r\n\r\n{\"error\":\"Unauthorized\"}";
        assert_eq!(parse_response(unauthorized).unwrap(), (401, "{\"error\":\"Unauthorized\"}".to_string()));

        let server_error = b"HTTP/1.1 500 Internal Server Error\r\nTransfer-Encoding: chunked\r\n\r\n5\r\noops!\r\n0\r\n\r\n";
        assert_eq!(parse_response(server_error).unwrap(), (500, "oops!".to_string()));

        assert_eq!(parse_response(b"HTTP/1.1 204 No Content\r\n\r\n").unwrap(), (204, String::new()));
        assert!(parse_response(b"HTTP/1.1 200 OK\r\nContent-Length: 2").is_err(), "no end of headers");
        assert!(parse_response(b"HTTP/1.1 abc\r\n\r\n").is_err());
        assert!(parse_response(b"").is_err());
    }

    #[test]
    fn a_response_cut_off_mid_chunk_keeps_only_whole_chunks() {
        let cut = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n9\r\nshort";
        assert_eq!(parse_response(cut).unwrap(), (200, "abc".to_string()));
        assert_eq!(dechunk("2\r\n\u{e9}\r\n0\r\n\r\n"), "\u{e9}");
    }

    #[tokio::test]
    async fn request_flushes_a_multi_megabyte_body() {
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let key = rustls::pki_types::PrivateKeyDer::try_from(cert.key_pair.serialize_der()).unwrap();
        let server_config = rustls::ServerConfig::builder().with_no_client_auth().with_single_cert(vec![cert.cert.der().clone()], key).unwrap();
        let mut roots = rustls::RootCertStore::empty();
        roots.add(cert.cert.der().clone()).unwrap();
        let client_config = std::sync::Arc::new(rustls::ClientConfig::builder().with_root_certificates(roots).with_no_client_auth());

        // A tiny receive buffer and a late reader keep the client's socket full during its final write.
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.set_recv_buffer_size(4096).unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let listener = socket.listen(1).unwrap();
        let port = listener.local_addr().unwrap().port();
        let acceptor = tokio_rustls::TlsAcceptor::from(std::sync::Arc::new(server_config));
        // Replies only after the whole Content-Length body arrived, so a missing flush stalls the client.
        let server = tokio::spawn(tokio::time::timeout(Duration::from_secs(30), async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut tls = acceptor.accept(tcp).await.unwrap();
            tokio::time::sleep(Duration::from_millis(300)).await;
            let mut raw = Vec::new();
            let mut chunk = [0u8; 64 * 1024];
            let (head_len, body_len) = loop {
                let n = tls.read(&mut chunk).await.unwrap();
                assert!(n > 0, "client closed before sending the full request");
                raw.extend_from_slice(&chunk[..n]);
                if let Some(end) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&raw[..end]).to_ascii_lowercase();
                    let len = head.lines().find_map(|l| l.strip_prefix("content-length:")).unwrap().trim().parse::<usize>().unwrap();
                    break (end + 4, len);
                }
            };
            while raw.len() < head_len + body_len {
                let n = tls.read(&mut chunk).await.unwrap();
                assert!(n > 0, "client closed before sending the full body");
                raw.extend_from_slice(&chunk[..n]);
            }
            tls.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok").await.unwrap();
            tls.shutdown().await.unwrap();
            raw.len() - head_len
        }));

        let body = "x".repeat(16 * 1024 * 1024);
        let reply = request_via(port, client_config, "POST", "localhost", "/", Some(&body), "", 1024, Duration::from_secs(20)).await;
        assert_eq!(reply, Ok((200, "ok".to_string())));
        assert_eq!(server.await.unwrap().expect("server timed out"), body.len());
    }

    #[tokio::test]
    async fn a_server_that_drops_the_connection_without_close_notify_still_yields_its_data() {
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let key = rustls::pki_types::PrivateKeyDer::try_from(cert.key_pair.serialize_der()).unwrap();
        let server_config = rustls::ServerConfig::builder().with_no_client_auth().with_single_cert(vec![cert.cert.der().clone()], key).unwrap();
        let mut roots = rustls::RootCertStore::empty();
        roots.add(cert.cert.der().clone()).unwrap();
        let client_config = std::sync::Arc::new(rustls::ClientConfig::builder().with_root_certificates(roots).with_no_client_auth());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let acceptor = tokio_rustls::TlsAcceptor::from(std::sync::Arc::new(server_config));
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut tls = acceptor.accept(tcp).await.unwrap();
            let mut buf = [0u8; 1024];
            let _ = tls.read(&mut buf).await.unwrap();
            tls.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\nstill here").await.unwrap();
            tls.flush().await.unwrap();
            drop(tls);
        });
        let reply = request_via(port, client_config, "GET", "localhost", "/", None, "", 1024, Duration::from_secs(10)).await;
        assert_eq!(reply, Ok((200, "still here".to_string())));
        server.await.unwrap();
    }

    #[test]
    fn the_thin_wrappers_keep_their_old_lenient_behaviour() {
        assert_eq!(dechunk("2\r\n\u{e9}\r\n0\r\n\r\n"), "\u{e9}");
        assert_eq!(dechunk("3\r\nabc\r\n9\r\nshort"), "abc", "only whole chunks");
        assert_eq!(parse_response(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n9\r\nshort").unwrap(), (200, "abc".to_string()));
    }
}
