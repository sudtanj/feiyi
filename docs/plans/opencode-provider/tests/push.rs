// Goes into the existing `mod tests` of src/push.rs (step 2), after `request_flushes_a_multi_megabyte_body`.
// The existing tests there stay unchanged. This one pins the behaviour `request_via` keeps when it moves onto
// `http1::exchange` with `Truncation::KeepWhole`: a TLS server that closes without close_notify still yields its data.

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
