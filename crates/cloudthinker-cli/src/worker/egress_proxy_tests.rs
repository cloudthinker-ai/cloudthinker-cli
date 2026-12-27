use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[test]
fn normalizes_host_names() {
    assert_eq!(normalize_host("Example.COM."), Ok("example.com".into()));
    assert_eq!(
        normalize_host("a_b.example.com"),
        Ok("a_b.example.com".into())
    );
    assert_eq!(normalize_host("localhost"), Err(HostError::Invalid));
    assert_eq!(normalize_host("bad host.com"), Err(HostError::Invalid));
    assert_eq!(
        normalize_host(&format!("{}.com", "a".repeat(64))),
        Err(HostError::Invalid)
    );
}

#[test]
fn rejects_ip_literals_in_every_form() {
    for raw in [
        "127.0.0.1",
        "[::1]",
        "::1",
        "2130706433",
        "0x7f.1",
        "127.1",
        "0177.0.0.1",
        "0x7f000001",
        "10.0.0.1.",
    ] {
        assert_eq!(normalize_host(raw), Err(HostError::IpLiteral), "{raw}");
    }
}

#[test]
fn matches_allowlist_patterns() {
    let patterns = parse_allowlist("# comment\n\nexample.com\n*.github.com\nnot valid\n");
    assert_eq!(patterns.len(), 2);
    assert!(allowlist_matches(&patterns, "example.com"));
    assert!(!allowlist_matches(&patterns, "www.example.com"));
    assert!(allowlist_matches(&patterns, "api.github.com"));
    assert!(allowlist_matches(&patterns, "a.b.c.github.com"));
    assert!(!allowlist_matches(&patterns, "github.com"));
    assert!(!allowlist_matches(&patterns, "evilgithub.com"));
    assert!(!allowlist_matches(&[], "example.com"));
}

#[test]
fn classifies_non_public_addresses() {
    for ip in [
        "0.1.2.3",
        "10.1.1.1",
        "100.64.0.1",
        "100.127.255.255",
        "127.0.0.1",
        "169.254.169.254",
        "172.16.0.1",
        "172.31.255.255",
        "192.0.0.8",
        "192.0.2.1",
        "192.168.1.1",
        "198.18.0.1",
        "198.19.255.255",
        "198.51.100.1",
        "203.0.113.1",
        "224.0.0.1",
        "240.0.0.1",
        "255.255.255.255",
        "::",
        "::1",
        "::ffff:127.0.0.1",
        "::ffff:169.254.169.254",
        "64:ff9b::a00:1",
        "100::1",
        "2001:db8::1",
        "fc00::1",
        "fd00:ec2::254",
        "fe80::1",
        "ff02::1",
    ] {
        assert!(!is_public_ip(ip.parse().unwrap()), "{ip}");
    }
    for ip in [
        "93.184.216.34",
        "8.8.8.8",
        "172.32.0.1",
        "::ffff:8.8.8.8",
        "2606:4700::1111",
    ] {
        assert!(is_public_ip(ip.parse().unwrap()), "{ip}");
    }
}

async fn send(proxy: SocketAddr, request: &[u8]) -> TcpStream {
    let mut stream = TcpStream::connect(proxy).await.unwrap();
    stream.write_all(request).await.unwrap();
    stream
}

async fn read_all(mut stream: TcpStream) -> String {
    let mut out = Vec::new();
    stream.read_to_end(&mut out).await.unwrap();
    String::from_utf8_lossy(&out).into_owned()
}

#[tokio::test]
async fn proxies_allowed_hosts_and_blocks_others() {
    let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = upstream.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = upstream.accept().await.unwrap();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap();
                let text = String::from_utf8_lossy(&buf[..n]).into_owned();
                if text.starts_with("GET ") {
                    let body = text.lines().next().unwrap_or_default().to_string();
                    let reply = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                        body.len()
                    );
                    stream.write_all(reply.as_bytes()).await.unwrap();
                } else {
                    stream.write_all(&buf[..n]).await.unwrap();
                }
            });
        }
    });

    let dir = tempfile::tempdir().unwrap();
    let allowlist = dir.path().join("allowlist");
    std::fs::write(&allowlist, "allowed.test\n").unwrap();
    let resolver: Resolver =
        Arc::new(move |_host, _port| Box::pin(async move { Ok(vec![upstream_addr]) }));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy = listener.local_addr().unwrap();
    let port = upstream_addr.port();
    tokio::spawn(serve(
        listener,
        ProxyConfig {
            allowlist_file: allowlist.clone(),
            allowed_ports: BTreeSet::from([port]),
            resolver,
            address_allowed: Arc::new(|ip: IpAddr| ip.is_loopback()),
        },
    ));

    let mut tunnel = send(
        proxy,
        format!("CONNECT allowed.test:{port} HTTP/1.1\r\n\r\n").as_bytes(),
    )
    .await;
    let mut buf = [0u8; 256];
    let n = tunnel.read(&mut buf).await.unwrap();
    assert!(String::from_utf8_lossy(&buf[..n]).starts_with("HTTP/1.1 200"));
    tunnel.write_all(b"ping").await.unwrap();
    let n = tunnel.read(&mut buf).await.unwrap();
    assert_eq!(&buf[..n], b"ping");

    let denied = read_all(
        send(
            proxy,
            format!("CONNECT denied.test:{port} HTTP/1.1\r\n\r\n").as_bytes(),
        )
        .await,
    )
    .await;
    assert!(denied.starts_with("HTTP/1.1 403 Blocked by the Worker egress policy: "));
    assert!(denied.contains(
        "Blocked by the Worker egress policy: denied.test is not on the allowlist. For your own self-hosted sandbox, add it under Settings > Sandboxes; for a shared one, ask a workspace admin."
    ));

    let request = format!(
        "GET http://allowed.test:{port}/path?q=1 HTTP/1.1\r\n\
         Host: allowed.test\r\nProxy-Authorization: x\r\n\r\n"
    );
    let forwarded = read_all(send(proxy, request.as_bytes()).await).await;
    assert!(forwarded.starts_with("HTTP/1.1 200 OK"));
    assert!(forwarded.ends_with("GET /path?q=1 HTTP/1.1"));

    tokio::time::sleep(Duration::from_millis(1100)).await;
    std::fs::write(&allowlist, "other.test\n").unwrap();
    let revoked = read_all(
        send(
            proxy,
            format!("CONNECT allowed.test:{port} HTTP/1.1\r\n\r\n").as_bytes(),
        )
        .await,
    )
    .await;
    assert!(revoked.starts_with("HTTP/1.1 403 Blocked by the Worker egress policy: "));
}

#[tokio::test]
async fn a_host_that_does_not_resolve_is_blocked_as_unresolved() {
    let dir = tempfile::tempdir().unwrap();
    let allowlist = dir.path().join("allowlist");
    std::fs::write(&allowlist, "missing.test\n").unwrap();
    let resolver: Resolver = Arc::new(|_host, _port| {
        Box::pin(async { Err(io::Error::new(io::ErrorKind::NotFound, "no such host")) })
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy = listener.local_addr().unwrap();
    tokio::spawn(serve(
        listener,
        ProxyConfig {
            allowlist_file: allowlist,
            allowed_ports: BTreeSet::from([443]),
            resolver,
            address_allowed: public_address_policy(),
        },
    ));

    let reply = read_all(send(proxy, b"CONNECT missing.test:443 HTTP/1.1\r\n\r\n").await).await;

    assert!(reply.starts_with("HTTP/1.1 403 Blocked by the Worker egress policy: "));
    assert!(reply.contains("Blocked by the Worker egress policy: missing.test did not resolve."));
    assert!(!reply.contains("private"));
}

#[tokio::test]
async fn idle_tunnel_times_out_and_releases_connection_permit() {
    let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = upstream.local_addr().unwrap();
    let upstream_task = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = upstream.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 256];
                while let Ok(n) = stream.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    if stream.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                }
            });
        }
    });

    let dir = tempfile::tempdir().unwrap();
    let allowlist = dir.path().join("allowlist");
    std::fs::write(&allowlist, "allowed.test\n").unwrap();
    let resolver: Resolver =
        Arc::new(move |_host, _port| Box::pin(async move { Ok(vec![upstream_addr]) }));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy = listener.local_addr().unwrap();
    let port = upstream_addr.port();
    let proxy_task = tokio::spawn(serve_with_limits(
        listener,
        ProxyConfig {
            allowlist_file: allowlist,
            allowed_ports: BTreeSet::from([port]),
            resolver,
            address_allowed: Arc::new(|ip: IpAddr| ip.is_loopback()),
        },
        1,
        Duration::from_millis(120),
    ));

    let mut idle_tunnel = send(
        proxy,
        format!("CONNECT allowed.test:{port} HTTP/1.1\r\n\r\n").as_bytes(),
    )
    .await;
    let mut buf = [0u8; 256];
    let n = idle_tunnel.read(&mut buf).await.unwrap();
    assert!(String::from_utf8_lossy(&buf[..n]).starts_with("HTTP/1.1 200"));

    let eof = tokio::time::timeout(Duration::from_secs(2), idle_tunnel.read(&mut buf))
        .await
        .expect("idle tunnel should be closed by timeout")
        .unwrap();
    assert_eq!(eof, 0);

    let mut follow_up = tokio::time::timeout(
        Duration::from_secs(2),
        send(
            proxy,
            format!("CONNECT allowed.test:{port} HTTP/1.1\r\n\r\n").as_bytes(),
        ),
    )
    .await
    .expect("released permit must allow a subsequent connection");
    let n = tokio::time::timeout(Duration::from_secs(2), follow_up.read(&mut buf))
        .await
        .expect("follow-up connection should establish")
        .unwrap();
    assert!(String::from_utf8_lossy(&buf[..n]).starts_with("HTTP/1.1 200"));
    follow_up.write_all(b"pong").await.unwrap();
    let n = follow_up.read(&mut buf).await.unwrap();
    assert_eq!(&buf[..n], b"pong");

    proxy_task.abort();
    upstream_task.abort();
}

#[tokio::test]
async fn active_tunnel_stays_open_past_idle_timeout_while_traffic_flows() {
    let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = upstream.local_addr().unwrap();
    let upstream_task = tokio::spawn(async move {
        let Ok((mut stream, _)) = upstream.accept().await else {
            return;
        };
        let mut buf = [0u8; 256];
        while let Ok(n) = stream.read(&mut buf).await {
            if n == 0 {
                break;
            }
            if stream.write_all(&buf[..n]).await.is_err() {
                break;
            }
        }
    });

    let dir = tempfile::tempdir().unwrap();
    let allowlist = dir.path().join("allowlist");
    std::fs::write(&allowlist, "allowed.test\n").unwrap();
    let resolver: Resolver =
        Arc::new(move |_host, _port| Box::pin(async move { Ok(vec![upstream_addr]) }));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy = listener.local_addr().unwrap();
    let port = upstream_addr.port();
    let proxy_task = tokio::spawn(serve_with_limits(
        listener,
        ProxyConfig {
            allowlist_file: allowlist,
            allowed_ports: BTreeSet::from([port]),
            resolver,
            address_allowed: Arc::new(|ip: IpAddr| ip.is_loopback()),
        },
        4,
        Duration::from_millis(250),
    ));

    let mut tunnel = send(
        proxy,
        format!("CONNECT allowed.test:{port} HTTP/1.1\r\n\r\n").as_bytes(),
    )
    .await;
    let mut buf = [0u8; 256];
    let n = tunnel.read(&mut buf).await.unwrap();
    assert!(String::from_utf8_lossy(&buf[..n]).starts_with("HTTP/1.1 200"));

    for round in 0..4 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let payload = format!("msg-{round}");
        tunnel.write_all(payload.as_bytes()).await.unwrap();
        let n = tokio::time::timeout(Duration::from_secs(1), tunnel.read(&mut buf))
            .await
            .expect("active tunnel must stay open")
            .unwrap();
        assert_eq!(&buf[..n], payload.as_bytes());
    }

    let eof = tokio::time::timeout(Duration::from_secs(2), tunnel.read(&mut buf))
        .await
        .expect("tunnel should close once idle")
        .unwrap();
    assert_eq!(eof, 0);

    proxy_task.abort();
    upstream_task.abort();
}

#[tokio::test]
async fn keepalive_is_enabled_on_client_and_upstream_sockets() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let accept_task = tokio::spawn(async move { listener.accept().await.unwrap().0 });

    let upstream = connect_any(&[addr])
        .await
        .expect("connect_any should succeed");
    let accepted = accept_task.await.unwrap();
    let client = enable_keepalive(accepted).unwrap();

    let upstream_std = upstream.into_std().unwrap();
    let upstream_keepalive = TcpSocket::from_std_stream(upstream_std.try_clone().unwrap())
        .keepalive()
        .unwrap();
    assert!(
        upstream_keepalive,
        "upstream socket must enable SO_KEEPALIVE"
    );

    let client_std = client.into_std().unwrap();
    let client_keepalive = TcpSocket::from_std_stream(client_std.try_clone().unwrap())
        .keepalive()
        .unwrap();
    assert!(client_keepalive, "client socket must enable SO_KEEPALIVE");
}

fn header(name: &str, value: &str) -> (String, Vec<u8>) {
    (name.to_string(), value.as_bytes().to_vec())
}

fn make_head(method: &str, target: &str, headers: Vec<(String, Vec<u8>)>) -> Head {
    Head {
        method: method.to_string(),
        target: target.to_string(),
        headers,
        rest: Vec::new(),
    }
}

#[test]
fn validates_host_header_rules() {
    let valid_cases = [
        (
            "GET",
            "http://allowed.test/a",
            "allowed.test",
            80,
            vec![header("Host", "allowed.test")],
        ),
        (
            "GET",
            "http://allowed.test/a",
            "allowed.test",
            80,
            vec![header("Host", "ALLOWED.TEST.")],
        ),
        (
            "GET",
            "http://allowed.test/a",
            "allowed.test",
            80,
            vec![header("Host", "allowed.test:80")],
        ),
        (
            "GET",
            "http://allowed.test:8080/a",
            "allowed.test",
            8080,
            vec![header("Host", "allowed.test")],
        ),
        (
            "GET",
            "http://allowed.test:8080/a",
            "allowed.test",
            8080,
            vec![header("Host", "allowed.test:8080")],
        ),
        ("GET", "http://allowed.test/a", "allowed.test", 80, vec![]),
        ("CONNECT", "allowed.test:443", "allowed.test", 443, vec![]),
        (
            "CONNECT",
            "allowed.test:443",
            "allowed.test",
            443,
            vec![header("Host", "allowed.test")],
        ),
        (
            "CONNECT",
            "allowed.test:443",
            "allowed.test",
            443,
            vec![header("Host", "allowed.test:443")],
        ),
    ];
    for (method, target, raw_host, port, headers) in valid_cases {
        let head = make_head(method, target, headers);
        let connect = method.eq_ignore_ascii_case("CONNECT");
        assert_eq!(
            validate_request_headers(&head, connect, raw_host, port),
            Ok(())
        );
    }

    let invalid_cases = [
        (
            "GET",
            vec![
                header("Host", "allowed.test"),
                header("host", "allowed.test"),
            ],
            RequestValidationError::DuplicateHost,
        ),
        (
            "CONNECT",
            vec![
                header("Host", "allowed.test:443"),
                header("Host", "other.test:443"),
            ],
            RequestValidationError::DuplicateHost,
        ),
        (
            "GET",
            vec![header("Host", "")],
            RequestValidationError::InvalidHost,
        ),
        (
            "GET",
            vec![header("Host", "user@allowed.test")],
            RequestValidationError::InvalidHost,
        ),
        (
            "GET",
            vec![header("Host", "allowed.test:")],
            RequestValidationError::InvalidHost,
        ),
        (
            "GET",
            vec![header("Host", "allowed.test:+80")],
            RequestValidationError::InvalidHost,
        ),
        (
            "GET",
            vec![("Host".to_string(), vec![0xff])],
            RequestValidationError::InvalidHost,
        ),
        (
            "GET",
            vec![header("Host", "blocked.internal")],
            RequestValidationError::MismatchedHost,
        ),
        (
            "GET",
            vec![header("Host", "127.0.0.1")],
            RequestValidationError::MismatchedHost,
        ),
        (
            "GET",
            vec![header("Host", "allowed.test:8080")],
            RequestValidationError::MismatchedHost,
        ),
        (
            "GET",
            vec![header("Host", "sub.allowed.test")],
            RequestValidationError::MismatchedHost,
        ),
    ];
    for (method, headers, expected) in invalid_cases {
        let connect = method.eq_ignore_ascii_case("CONNECT");
        let port = if connect { 443 } else { 80 };
        let head = make_head(method, "http://allowed.test/", headers);
        assert_eq!(
            validate_request_headers(&head, connect, "allowed.test", port),
            Err(expected)
        );
    }
}

#[test]
fn validates_plain_http_framing_headers() {
    let valid_cases = [
        vec![header("Content-Length", "0")],
        vec![header("Content-Length", "5"), header("Content-Length", "5")],
        vec![header("Content-Length", "5, 5")],
        vec![header("Transfer-Encoding", "chunked")],
    ];
    for headers in valid_cases {
        let head = make_head("POST", "http://allowed.test/", headers);
        assert_eq!(
            validate_request_headers(&head, false, "allowed.test", 80),
            Ok(())
        );
    }

    let invalid_cases = [
        (
            vec![
                header("Transfer-Encoding", "chunked"),
                header("Content-Length", "5"),
            ],
            RequestValidationError::ConflictingFraming,
        ),
        (
            vec![
                header("Content-Length", "0"),
                header("Transfer-Encoding", "chunked"),
            ],
            RequestValidationError::ConflictingFraming,
        ),
        (
            vec![header("Content-Length", "")],
            RequestValidationError::InvalidContentLength,
        ),
        (
            vec![header("Content-Length", "abc")],
            RequestValidationError::InvalidContentLength,
        ),
        (
            vec![header("Content-Length", "+5")],
            RequestValidationError::InvalidContentLength,
        ),
        (
            vec![header("Content-Length", "-1")],
            RequestValidationError::InvalidContentLength,
        ),
        (
            vec![header("Content-Length", "5, ")],
            RequestValidationError::InvalidContentLength,
        ),
        (
            vec![header("Content-Length", "99999999999999999999999999")],
            RequestValidationError::InvalidContentLength,
        ),
        (
            vec![
                header("Content-Length", "5"),
                header("Content-Length", "10"),
            ],
            RequestValidationError::ConflictingContentLength,
        ),
        (
            vec![header("Content-Length", "5, 10")],
            RequestValidationError::ConflictingContentLength,
        ),
        (
            vec![
                header("Content-Length", "05"),
                header("Content-Length", "5"),
            ],
            RequestValidationError::ConflictingContentLength,
        ),
    ];
    for (headers, expected) in invalid_cases {
        let head = make_head("POST", "http://allowed.test/", headers);
        assert_eq!(
            validate_request_headers(&head, false, "allowed.test", 80),
            Err(expected)
        );
    }
}

#[test]
fn rewrite_request_emits_canonical_host_and_protects_end_to_end_headers() {
    let head = make_head(
        "POST",
        "http://ALLOWED.TEST./upload",
        vec![
            header("hOsT", "ALLOWED.TEST."),
            header("Connection", "host, content-length, x-strip"),
            header("Content-Length", "5"),
            header("X-Strip", "gone"),
            header("Proxy-Authorization", "secret"),
            header("X-Keep", "yes"),
        ],
    );
    let rewritten =
        String::from_utf8(rewrite_request(&head, "/upload", "allowed.test", 80)).unwrap();
    assert_eq!(
        rewritten,
        "POST /upload HTTP/1.1\r\n\
         Host: allowed.test\r\n\
         Content-Length: 5\r\n\
         X-Keep: yes\r\n\
         Connection: close\r\n\r\n"
    );

    let te_head = make_head(
        "POST",
        "http://allowed.test:8080/stream",
        vec![
            header("Connection", "transfer-encoding, keep-alive, x-drop"),
            header("Transfer-Encoding", "chunked"),
            header("Keep-Alive", "timeout=5"),
            header("X-Drop", "gone"),
        ],
    );
    let te_rewritten =
        String::from_utf8(rewrite_request(&te_head, "/stream", "allowed.test", 8080)).unwrap();
    assert_eq!(
        te_rewritten,
        "POST /stream HTTP/1.1\r\n\
         Host: allowed.test:8080\r\n\
         Transfer-Encoding: chunked\r\n\
         Connection: close\r\n\r\n"
    );
}

#[tokio::test]
async fn rejects_spoofed_duplicate_and_smuggled_requests_before_dialing() {
    let resolver_calls = Arc::new(AtomicU64::new(0));
    let upstream_accepts = Arc::new(AtomicU64::new(0));
    let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = upstream.local_addr().unwrap();
    let accepts_counter = upstream_accepts.clone();
    let upstream_task = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = upstream.accept().await else {
                break;
            };
            accepts_counter.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap();
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {n}\r\n\r\n{}",
                    String::from_utf8_lossy(&buf[..n])
                );
                let _ = stream.write_all(reply.as_bytes()).await;
            });
        }
    });

    let dir = tempfile::tempdir().unwrap();
    let allowlist = dir.path().join("allowlist");
    std::fs::write(&allowlist, "allowed.test\n").unwrap();
    let calls_counter = resolver_calls.clone();
    let resolver: Resolver = Arc::new(move |_host, _port| {
        calls_counter.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move { Ok(vec![upstream_addr]) })
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy = listener.local_addr().unwrap();
    let port = upstream_addr.port();
    let proxy_task = tokio::spawn(serve(
        listener,
        ProxyConfig {
            allowlist_file: allowlist,
            allowed_ports: BTreeSet::from([port]),
            resolver,
            address_allowed: Arc::new(|ip: IpAddr| ip.is_loopback()),
        },
    ));

    let rejected = [
        format!(
            "GET http://allowed.test:{port}/secret HTTP/1.1\r\n\
             Host: blocked-tenant.internal\r\n\r\n"
        ),
        format!(
            "GET http://allowed.test:{port}/secret HTTP/1.1\r\n\
             Host: allowed.test:{port}\r\n\
             Host: allowed.test:{port}\r\n\r\n"
        ),
        format!(
            "GET http://allowed.test:{port}/secret HTTP/1.1\r\n\
             Host: allowed.test:9999\r\n\r\n"
        ),
        format!(
            "CONNECT allowed.test:{port} HTTP/1.1\r\n\
             Host: blocked-tenant.internal:{port}\r\n\r\n"
        ),
        format!(
            "POST http://allowed.test:{port}/upload HTTP/1.1\r\n\
             Host: allowed.test:{port}\r\n\
             Transfer-Encoding: chunked\r\n\
             Content-Length: 5\r\n\r\nhello"
        ),
        format!(
            "POST http://allowed.test:{port}/upload HTTP/1.1\r\n\
             Host: allowed.test:{port}\r\n\
             Content-Length: 5\r\n\
             Content-Length: 10\r\n\r\nhello"
        ),
    ];

    for request in rejected {
        let reply = read_all(send(proxy, request.as_bytes()).await).await;
        assert!(
            reply.starts_with("HTTP/1.1 400 Bad Request"),
            "expected 400 for request {request:?}, got {reply:?}"
        );
    }
    assert_eq!(resolver_calls.load(Ordering::SeqCst), 0);
    assert_eq!(upstream_accepts.load(Ordering::SeqCst), 0);

    let protected_req = format!(
        "POST http://ALLOWED.TEST.:{port}/echo HTTP/1.1\r\n\
         Host: allowed.test\r\n\
         Connection: host, content-length, x-strip\r\n\
         Content-Length: 5\r\n\
         X-Strip: remove-me\r\n\r\nhello"
    );
    let reply = read_all(send(proxy, protected_req.as_bytes()).await).await;
    assert!(reply.starts_with("HTTP/1.1 200 OK"), "got {reply:?}");
    let (_, forwarded) = reply.split_once("\r\n\r\n").unwrap();
    assert_eq!(
        forwarded,
        format!(
            "POST /echo HTTP/1.1\r\n\
             Host: allowed.test:{port}\r\n\
             Content-Length: 5\r\n\
             Connection: close\r\n\r\nhello"
        )
    );
    assert_eq!(resolver_calls.load(Ordering::SeqCst), 1);
    assert_eq!(upstream_accepts.load(Ordering::SeqCst), 1);

    let te_req = format!(
        "POST http://allowed.test:{port}/chunked HTTP/1.1\r\n\
         Host: allowed.test:{port}\r\n\
         Connection: transfer-encoding, x-strip\r\n\
         Transfer-Encoding: chunked\r\n\
         X-Strip: remove-me\r\n\r\n0\r\n\r\n"
    );
    let reply = read_all(send(proxy, te_req.as_bytes()).await).await;
    assert!(reply.starts_with("HTTP/1.1 200 OK"), "got {reply:?}");
    let (_, forwarded) = reply.split_once("\r\n\r\n").unwrap();
    assert_eq!(
        forwarded,
        format!(
            "POST /chunked HTTP/1.1\r\n\
             Host: allowed.test:{port}\r\n\
             Transfer-Encoding: chunked\r\n\
             Connection: close\r\n\r\n0\r\n\r\n"
        )
    );

    proxy_task.abort();
    upstream_task.abort();
}

fn force_reload(allowlist: &Allowlist) -> Arc<Vec<Pattern>> {
    allowlist
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .checked = None;
    allowlist.current()
}

fn cached_stamp(allowlist: &Allowlist) -> Option<FileStamp> {
    allowlist
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .stamp
}

#[test]
fn transient_read_failure_clears_stamp_and_recovers_on_same_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("allowlist");
    std::fs::write(&path, "allowed.test\n").unwrap();

    let allowlist = Allowlist::new(path.clone());
    let first = allowlist.current();
    assert!(allowlist_matches(&first, "allowed.test"));
    let original_stamp = cached_stamp(&allowlist);
    assert!(original_stamp.is_some());

    {
        let mut state = allowlist.state.lock().unwrap();
        state.apply_reload(ReloadOutcome::Failed, Instant::now());
        assert!(state.patterns.is_empty());
        assert!(state.stamp.is_none());
    }

    let recovered = force_reload(&allowlist);
    assert!(allowlist_matches(&recovered, "allowed.test"));
    assert_eq!(cached_stamp(&allowlist), original_stamp);
}

#[test]
fn invalid_utf8_fails_closed_clears_stamp_and_recovers() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("allowlist");
    std::fs::write(&path, "allowed.test\n").unwrap();

    let allowlist = Allowlist::new(path.clone());
    assert!(allowlist_matches(&allowlist.current(), "allowed.test"));

    std::fs::write(&path, [0xff, 0xfe, 0xfd]).unwrap();
    let bad = force_reload(&allowlist);
    assert!(bad.is_empty());
    assert!(cached_stamp(&allowlist).is_none());

    std::fs::write(&path, "fixed.test\n").unwrap();
    let recovered = force_reload(&allowlist);
    assert!(allowlist_matches(&recovered, "fixed.test"));
    assert!(cached_stamp(&allowlist).is_some());
}

#[cfg(unix)]
#[test]
fn same_mtime_and_len_replacement_reloads_via_inode_and_ctime() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("allowlist");
    std::fs::write(&path, "alpha.test\n").unwrap();
    let orig_mtime = std::fs::metadata(&path).unwrap().modified().unwrap();

    let allowlist = Allowlist::new(path.clone());
    assert!(allowlist_matches(&allowlist.current(), "alpha.test"));
    let stamp_alpha = cached_stamp(&allowlist).unwrap();

    let replacement = dir.path().join("allowlist.tmp");
    std::fs::write(&replacement, "bravo.test\n").unwrap();
    std::fs::File::open(&replacement)
        .unwrap()
        .set_modified(orig_mtime)
        .unwrap();
    std::fs::rename(&replacement, &path).unwrap();
    assert_eq!(
        std::fs::metadata(&path).unwrap().modified().unwrap(),
        orig_mtime
    );
    assert_eq!(
        std::fs::metadata(&path).unwrap().len(),
        "alpha.test\n".len() as u64
    );

    let after_rename = force_reload(&allowlist);
    assert!(!allowlist_matches(&after_rename, "alpha.test"));
    assert!(allowlist_matches(&after_rename, "bravo.test"));
    let stamp_bravo = cached_stamp(&allowlist).unwrap();
    assert_ne!(stamp_alpha, stamp_bravo);

    std::thread::sleep(Duration::from_millis(5));
    std::fs::write(&path, "delta.test\n").unwrap();
    std::fs::File::open(&path)
        .unwrap()
        .set_modified(orig_mtime)
        .unwrap();
    assert_eq!(
        std::fs::metadata(&path).unwrap().modified().unwrap(),
        orig_mtime
    );
    assert_eq!(
        std::fs::metadata(&path).unwrap().len(),
        "bravo.test\n".len() as u64
    );

    let after_inplace = force_reload(&allowlist);
    assert!(!allowlist_matches(&after_inplace, "bravo.test"));
    assert!(allowlist_matches(&after_inplace, "delta.test"));
    let stamp_delta = cached_stamp(&allowlist).unwrap();
    assert_eq!(stamp_delta.ino, stamp_bravo.ino);
    assert_eq!(stamp_delta.mtime_sec, stamp_bravo.mtime_sec);
    assert_eq!(stamp_delta.mtime_nsec, stamp_bravo.mtime_nsec);
    assert_eq!(stamp_delta.len, stamp_bravo.len);
    assert_ne!(
        (stamp_delta.ctime_sec, stamp_delta.ctime_nsec),
        (stamp_bravo.ctime_sec, stamp_bravo.ctime_nsec)
    );
}

#[cfg(unix)]
#[tokio::test]
async fn fifo_and_directory_fail_closed_without_blocking_and_recover() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("allowlist");
    std::fs::write(&path, "allowed.test\n").unwrap();

    let allowlist = Arc::new(Allowlist::new(path.clone()));
    assert!(allowlist_matches(&allowlist.current(), "allowed.test"));

    std::fs::remove_file(&path).unwrap();
    rustix::fs::mknodat(
        rustix::fs::CWD,
        &path,
        rustix::fs::FileType::Fifo,
        rustix::fs::Mode::from_raw_mode(0o600),
        0,
    )
    .unwrap();

    let reader = allowlist.clone();
    let patterns = tokio::time::timeout(
        Duration::from_millis(500),
        tokio::task::spawn_blocking(move || force_reload(&reader)),
    )
    .await
    .expect("opening FIFO must not block")
    .unwrap();
    assert!(patterns.is_empty());
    assert!(cached_stamp(&allowlist).is_none());

    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    assert!(force_reload(&allowlist).is_empty());
    assert!(cached_stamp(&allowlist).is_none());

    std::fs::remove_dir(&path).unwrap();
    std::fs::write(&path, "recovered.test\n").unwrap();
    assert!(allowlist_matches(
        &force_reload(&allowlist),
        "recovered.test"
    ));
}

#[test]
fn oversized_allowlist_fails_closed_while_exact_limit_succeeds() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("allowlist");
    std::fs::write(&path, "allowed.test\n").unwrap();

    let allowlist = Allowlist::new(path.clone());
    assert!(allowlist_matches(&allowlist.current(), "allowed.test"));

    std::fs::write(&path, vec![b'a'; MAX_ALLOWLIST_BYTES + 1]).unwrap();
    assert!(force_reload(&allowlist).is_empty());
    assert!(cached_stamp(&allowlist).is_none());

    let mut exact = b"exact.test\n#".to_vec();
    exact.resize(MAX_ALLOWLIST_BYTES, b'x');
    std::fs::write(&path, exact).unwrap();
    let loaded = force_reload(&allowlist);
    assert!(allowlist_matches(&loaded, "exact.test"));
    assert!(cached_stamp(&allowlist).is_some());
}

struct CountingReader {
    data: Vec<u8>,
    pos: usize,
    read_bytes: Arc<AtomicU64>,
}

impl std::io::Read for CountingReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let remaining = &self.data[self.pos..];
        let n = remaining.len().min(buf.len());
        buf[..n].copy_from_slice(&remaining[..n]);
        self.pos += n;
        self.read_bytes.fetch_add(n as u64, Ordering::SeqCst);
        Ok(n)
    }
}

#[test]
fn bounded_reader_rejects_oversized_growing_and_torn_reads() {
    let read_bytes = Arc::new(AtomicU64::new(0));
    let oversized_reader = CountingReader {
        data: vec![b'a'; 64],
        pos: 0,
        read_bytes: read_bytes.clone(),
    };
    assert_eq!(read_bounded_allowlist(oversized_reader, 17, 16), None);
    assert_eq!(read_bytes.load(Ordering::SeqCst), 0);

    let read_bytes = Arc::new(AtomicU64::new(0));
    let growing_reader = CountingReader {
        data: vec![b'a'; 100],
        pos: 0,
        read_bytes: read_bytes.clone(),
    };
    assert_eq!(read_bounded_allowlist(growing_reader, 10, 16), None);
    assert_eq!(read_bytes.load(Ordering::SeqCst), 17);

    let torn_reader = CountingReader {
        data: b"short".to_vec(),
        pos: 0,
        read_bytes: Arc::new(AtomicU64::new(0)),
    };
    assert_eq!(read_bounded_allowlist(torn_reader, 10, 16), None);

    let exact_reader = CountingReader {
        data: b"ok.test\n".to_vec(),
        pos: 0,
        read_bytes: Arc::new(AtomicU64::new(0)),
    };
    assert_eq!(
        read_bounded_allowlist(exact_reader, 8, 16),
        Some("ok.test\n".to_string())
    );
}

#[test]
fn unchanged_stamp_reuses_cached_patterns_arc() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("allowlist");
    std::fs::write(&path, "cached.test\n").unwrap();

    let allowlist = Allowlist::new(path);
    let first = allowlist.current();
    let second = force_reload(&allowlist);
    assert!(Arc::ptr_eq(&first, &second));
}

#[tokio::test]
async fn connect_any_enforces_shared_deadline_and_falls_through_fast_failures() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let open_addr = listener.local_addr().unwrap();

    let expired = connect_any_with_timeout(&[open_addr], Duration::ZERO).await;
    assert!(expired.is_none());

    let closed_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let closed_addr = closed_listener.local_addr().unwrap();
    drop(closed_listener);

    let accept_task = tokio::spawn(async move { listener.accept().await.unwrap().0 });
    let connected =
        connect_any_with_timeout(&[closed_addr, open_addr], Duration::from_secs(2)).await;
    assert!(connected.is_some());
    drop(connected);
    drop(accept_task.await.unwrap());
}

#[tokio::test]
async fn connect_any_bounds_total_wait_across_unreachable_addresses() {
    let unreachable: Vec<SocketAddr> = [
        "192.0.2.1:81",
        "198.51.100.1:81",
        "203.0.113.1:81",
        "192.0.2.2:81",
    ]
    .into_iter()
    .map(|addr| addr.parse().unwrap())
    .collect();
    let budget = Duration::from_millis(150);
    let started = Instant::now();
    let connected = connect_any_with_timeout(&unreachable, budget).await;
    assert!(connected.is_none());
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "connect_any exceeded shared deadline: {:?}",
        started.elapsed()
    );
}

#[cfg(unix)]
#[test]
fn inplace_overwrite_between_stat_and_read_fails_closed_and_recovers() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("allowlist");
    std::fs::write(&path, "alpha.test\n").unwrap();

    let mut file = open_allowlist_file(&path).unwrap();
    let write_path = path.clone();
    let outcome = read_allowlist_from_file(&mut file, None, move || {
        std::thread::sleep(Duration::from_millis(5));
        std::fs::write(&write_path, "bravo.test\n").unwrap();
    });
    assert!(matches!(outcome, ReloadOutcome::Failed));

    let allowlist = Allowlist::new(path);
    {
        let mut state = allowlist.state.lock().unwrap();
        state.apply_reload(outcome, Instant::now());
        assert!(state.patterns.is_empty());
        assert!(state.stamp.is_none());
    }

    let recovered = force_reload(&allowlist);
    assert!(!allowlist_matches(&recovered, "alpha.test"));
    assert!(allowlist_matches(&recovered, "bravo.test"));
    assert!(cached_stamp(&allowlist).is_some());
}
