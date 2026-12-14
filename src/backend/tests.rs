use super::*;
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
};

// A real TCP peer checks the transport boundary without depending on backend internals.
fn peer(
    replies: Vec<(&'static str, &'static str)>,
) -> (Backend, std::thread::JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let backend = Backend::connect(
        listener.local_addr().unwrap(),
        "test-secret".into(),
        "test-server".into(),
    )
    .unwrap();
    let thread = std::thread::spawn(move || {
        let mut requests = Vec::new();
        for (status, body) in replies {
            let (stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(stream);
            let mut request = String::new();
            let mut length = 0;
            loop {
                let mut line = String::new();
                assert_ne!(reader.read_line(&mut line).unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap();
                }
                request.push_str(&line);
            }
            let mut body_bytes = vec![0; length];
            reader.read_exact(&mut body_bytes).unwrap();
            request.push_str(&String::from_utf8_lossy(&body_bytes));
            requests.push(request);
            write!(reader.get_mut(), "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
        }
        requests
    });
    (backend, thread)
}

#[test]
fn event_queries_preserve_newest_and_opaque_resume_cursors() {
    let (backend, peer) = peer(vec![("200 OK", r#"{"items":[],"nextCursor":"42"}"#); 2]);
    let _: Value = backend.events("account", None, 100).unwrap();
    let _: Value = backend.events("account", Some("42"), 50).unwrap();
    let requests = peer.join().unwrap();
    assert!(requests[0].starts_with("GET /v1/accounts/account/events?limit=100&newest=true "));
    assert!(requests[1].starts_with("GET /v1/accounts/account/events?limit=50&after=42 "));
    assert!(
        requests
            .iter()
            .all(|request| request.contains("authorization: Bearer test-secret\r\n"))
    );
}

#[test]
fn qr_generation_and_api_errors_survive_worker_wrapping() {
    let (backend, peer) = peer(vec![(
        "409 Conflict",
        r#"{"error":{"code":"login_challenge_superseded"}}"#,
    )]);
    let error =
        crate::worker::Error::from(backend.qr("account", "operation", Some(7)).unwrap_err());
    assert!(has_code(&error, "login_challenge_superseded"));
    assert!(!has_code(&error, "event_cursor_expired"));
    assert!(
        peer.join().unwrap()[0]
            .starts_with("GET /v1/accounts/account/account-operations/operation/qr?generation=7 ")
    );
}

#[test]
fn sends_and_recovery_use_the_same_key_and_json_contract() {
    let (backend, peer) = peer(vec![
        ("202 Accepted", r#"{"id":"send","state":"accepted"}"#),
        ("200 OK", r#"{"id":"send","state":"accepted"}"#),
    ]);
    backend
        .send(
            "account",
            "thread",
            &SendContent::Text {
                text: "hello".into(),
            },
            "key + &",
        )
        .unwrap();
    let _: Value = backend.send_by_key("account", "key + &").unwrap();
    let requests = peer.join().unwrap();
    assert!(requests[0].starts_with("POST /v1/accounts/account/sends "));
    assert!(requests[0].contains("idempotency-key: key + &\r\n"));
    assert!(requests[0].contains(r#""text":"hello""#));
    assert!(
        requests[1]
            .starts_with("GET /v1/accounts/account/sends/by-idempotency-key?key=key+%2B+%26 ")
    );
}

#[test]
fn paths_and_pagination_do_not_interpolate_ids_or_cursors() {
    let (backend, peer) = peer(vec![("200 OK", r#"{"items":[]}"#)]);
    let _: Value = backend
        .catalog(
            "account",
            "messages",
            Some("thread/with?punctuation#"),
            CatalogQuery {
                limit: Some(50),
                cursor: Some("opaque&cursor=1".into()),
            },
        )
        .unwrap();
    assert!(peer.join().unwrap()[0].starts_with("GET /v1/accounts/account/threads/thread%2Fwith%3Fpunctuation%23/messages?limit=50&cursor=opaque%26cursor%3D1 "));
}

#[test]
fn redirects_are_not_followed() {
    let (backend, peer) = peer(vec![(
        "302 Found",
        r#"{"error":{"code":"unexpected_redirect"}}"#,
    )]);
    assert!(has_code(
        &backend.accounts::<Value>().unwrap_err(),
        "unexpected_redirect"
    ));
    peer.join().unwrap();
}

#[test]
fn embedded_hub_releases_its_directory_and_rejects_stale_handles() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("backend");
    let mut engine = Engine::open(&path).unwrap();
    let backend = engine.backend();
    let namespace = backend.cache_namespace().to_owned();
    let accounts: Value = backend.accounts().unwrap();
    assert_eq!(accounts["items"], json!([]));
    backend.create_account("fixture").unwrap();
    assert!(Engine::open(&path).is_err());
    assert!(
        backend
            .operation::<Value>("fixture", "missing")
            .unwrap()
            .is_none()
    );
    for key in [String::new(), "x".repeat(201), "bad\nkey".into()] {
        assert!(matches!(
            backend.send(
                "missing",
                "thread",
                &SendContent::Text {
                    text: "hello".into()
                },
                &key
            ),
            Err(Error::InvalidSendKey)
        ));
    }
    engine.shutdown().unwrap();
    assert!(matches!(
        backend.accounts::<Value>(),
        Err(Error::ShuttingDown)
    ));
    let engine = Engine::open(&path).unwrap();
    assert_eq!(engine.backend().cache_namespace(), namespace);
    let accounts: Value = engine.backend().accounts().unwrap();
    assert_eq!(accounts["items"][0]["id"], "fixture");
    let mut bytes = std::io::Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(2, 2)
        .write_to(&mut bytes, image::ImageFormat::Png)
        .unwrap();
    let upload = engine
        .backend()
        .upload_image("fixture", bytes.into_inner(), "image/png")
        .unwrap();
    assert!(upload["id"].as_str().is_some_and(|id| !id.is_empty()));
}

#[test]
fn avatar_cache_miss_refreshes_and_polls_before_reading_again() {
    let (backend, peer) = peer(vec![
        ("404 Not Found", r#"{"error":{"code":"media_not_cached"}}"#),
        ("202 Accepted", r#"{"id":"refresh"}"#),
        ("200 OK", r#"{"id":"refresh","state":"succeeded"}"#),
        ("200 OK", "picture bytes"),
    ]);
    assert_eq!(
        backend.avatar("account", "contact").unwrap(),
        b"picture bytes"
    );
    let requests = peer.join().unwrap();
    assert!(requests[0].starts_with("GET /v1/accounts/account/avatars/contact "));
    assert!(requests[1].starts_with("POST /v1/accounts/account/avatars/contact/refresh "));
    assert!(requests[2].starts_with("GET /v1/accounts/account/account-operations/refresh "));
    assert!(requests[3].starts_with("GET /v1/accounts/account/avatars/contact "));
}

#[test]
fn media_preview_and_file_download_use_the_content_resource() {
    let (backend, peer) = peer(vec![
        ("200 OK", "preview bytes"),
        ("200 OK", "original bytes"),
    ]);
    assert_eq!(
        backend.media_content("account", "asset", true).unwrap(),
        b"preview bytes"
    );
    let file = tempfile::NamedTempFile::new().unwrap();
    backend
        .copy_media("account", "asset", file.reopen().unwrap())
        .unwrap();
    assert_eq!(std::fs::read(file.path()).unwrap(), b"original bytes");
    let requests = peer.join().unwrap();
    assert!(
        requests[0]
            .starts_with("GET /v1/accounts/account/media/asset/content?representation=preview ")
    );
    assert!(
        requests[1]
            .starts_with("GET /v1/accounts/account/media/asset/content?representation=original ")
    );
}

#[test]
fn missing_operations_are_optional_but_account_failures_are_reported() {
    let (backend, peer) = peer(vec![
        ("410 Gone", r#"{"error":{"code":"operation_expired"}}"#),
        ("404 Not Found", r#"{"error":{"code":"not_found"}}"#),
        ("404 Not Found", r#"{"error":{"code":"account_not_found"}}"#),
    ]);
    assert!(
        backend
            .operation::<Value>("account", "expired")
            .unwrap()
            .is_none()
    );
    assert!(
        backend
            .operation::<Value>("account", "missing")
            .unwrap()
            .is_none()
    );
    assert!(has_code(
        &backend
            .operation::<Value>("missing", "operation")
            .unwrap_err(),
        "account_not_found"
    ));
    peer.join().unwrap();
}

#[test]
fn non_json_failures_retain_the_http_status() {
    let (backend, peer) = peer(vec![("502 Bad Gateway", "unavailable")]);
    assert!(matches!(
        backend.accounts::<Value>(),
        Err(Error::InvalidErrorResponse { status: 502 })
    ));
    peer.join().unwrap();
}

#[test]
fn sticker_downloads_use_stable_identities_and_fresh_job_keys() {
    let (backend, peer) = peer(vec![("202 Accepted", r#"{"id":"job"}"#); 3]);
    backend
        .download_sticker(
            "account",
            &StickerSource::Saved {
                sticker_id: "saved-id".into(),
            },
        )
        .unwrap();
    backend
        .download_sticker(
            "account",
            &StickerSource::Pack {
                pack_id: "pack-id".into(),
                sticker_id: "item-id".into(),
            },
        )
        .unwrap();
    backend.download_preview("account", "preview-id").unwrap();
    let requests = peer.join().unwrap();
    let bodies: Vec<Value> = requests
        .iter()
        .map(|request| serde_json::from_str(request.lines().last().unwrap()).unwrap())
        .collect();
    assert_eq!(
        bodies,
        vec![
            json!({"stickerId":"saved-id"}),
            json!({"packId":"pack-id","stickerId":"item-id"}),
            json!({"assetId":"preview-id"})
        ]
    );
    let keys: std::collections::HashSet<_> = requests
        .iter()
        .map(|request| {
            request
                .lines()
                .find(|line| line.starts_with("idempotency-key:"))
                .unwrap()
        })
        .collect();
    assert_eq!(keys.len(), 3);
}

#[test]
fn api_codes_survive_context_and_backend_wrapping() {
    let source = anyhow::Error::new(Error::Api {
        status: 410,
        code: "event_cursor_expired".into(),
    })
    .context("Reading account events");
    let error = crate::worker::Error::from(Error::Upstream(source));
    assert!(has_code(&error, "event_cursor_expired"));
}

#[test]
fn message_downloads_include_the_required_body_identity() {
    let (backend, peer) = peer(vec![("202 Accepted", r#"{"id":"download"}"#)]);
    backend
        .download_message_media("account", "message-id", "original")
        .unwrap();
    let requests = peer.join().unwrap();
    assert!(
        requests[0].starts_with("POST /v1/accounts/account/messages/message-id/media-transfers ")
    );
    let body: Value = serde_json::from_str(requests[0].lines().last().unwrap()).unwrap();
    assert_eq!(body, json!({"messageId":"message-id","quality":"original"}));
}

#[test]
fn diagnostic_routes_omit_account_ids_resource_ids_and_query_secrets() {
    for (url, expected) in [
        (
            "http://127.0.0.1/v1/accounts/private-account/threads/private-chat/messages?cursor=secret",
            "/v1/accounts/:account/threads/:id/messages",
        ),
        (
            "http://127.0.0.1/v1/accounts/private-account/sends/by-idempotency-key?key=secret",
            "/v1/accounts/:account/sends/by-idempotency-key",
        ),
        (
            "http://127.0.0.1/v1/accounts/private-account/sticker-packs/private-pack/stickers/private-sticker",
            "/v1/accounts/:account/sticker-packs/:id/stickers/:id",
        ),
        (
            "http://127.0.0.1/v1/accounts/messages/messages/private%2Fmessage",
            "/v1/accounts/:account/messages/:id",
        ),
    ] {
        assert_eq!(
            super::diagnostic_route(&url::Url::parse(url).unwrap()),
            expected
        );
    }
}

#[test]
fn text_send_limit_counts_utf8_bytes_and_rejects_before_backend_io() {
    use crate::{
        replies::{Draft, Reference},
        state::MAX_MESSAGE_TEXT_BYTES,
    };
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = calls.clone();
    let backend = Backend::stub(move |name, _| {
        assert_eq!(name, "send");
        observed.fetch_add(1, Ordering::SeqCst);
        Ok(serde_json::json!({"state":"accepted"}))
    });
    let draft = Draft {
        reference: Reference {
            message_id: "original".into(),
            server_id: "1".into(),
        },
        sender: "Sender".into(),
        preview: "Original".into(),
    };
    let boundary = format!("{}a", "한".repeat(MAX_MESSAGE_TEXT_BYTES / 3));
    assert_eq!(boundary.len(), MAX_MESSAGE_TEXT_BYTES);
    for quoted in [false, true] {
        let content = |text| {
            if quoted {
                SendContent::Reply {
                    text,
                    draft: draft.clone(),
                }
            } else {
                SendContent::Text { text }
            }
        };
        backend
            .send("account", "chat", &content(boundary.clone()), "key")
            .unwrap();
        let oversized = content(format!("{boundary}b"));
        assert!(matches!(
            backend.send("account", "chat", &oversized, "key"),
            Err(Error::MessageTooLong)
        ));
        let mut state = crate::state::ClientState::default();
        assert!(
            state
                .begin_content("account", "chat", oversized, "key".into())
                .is_err()
        );
        assert!(state.outbox.is_empty());
    }
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[test]
fn worker_with_stale_login_and_retained_sends_stays_idle_on_connected_stream() {
    let directory = tempfile::tempdir().unwrap();
    let state_file = directory.path().join("client.json");
    let mut state = crate::state::ClientState {
        account: Some("account".into()),
        login: Some(crate::login::Attempt {
            account: "account".into(),
            key: "lost-login".into(),
            qr: false,
            operation: None,
        }),
        ..Default::default()
    };
    for index in 0..100 {
        let mut send = crate::state::PendingSend::new(
            "account",
            "inactive",
            SendContent::Text {
                text: "sent".into(),
            },
            format!("key-{index}"),
        );
        send.stage = crate::state::SendStage::Accepted;
        send.message_id = Some(format!("message-{index}"));
        state.outbox.push(send);
    }
    state.save(&state_file).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let backend = Backend::connect(
        listener.local_addr().unwrap(),
        "secret".into(),
        "server".into(),
    )
    .unwrap();
    listener.set_nonblocking(true).unwrap();
    let (requests, received) = std::sync::mpsc::channel();
    let (stop, stopped) = std::sync::mpsc::channel();
    let streams = Arc::new(std::sync::Mutex::new(Vec::new()));
    let peer_streams = streams.clone();
    let peer = std::thread::spawn(move || {
        loop {
            match listener.accept() {
                Ok((socket, _)) => {
                    socket
                        .set_read_timeout(Some(Duration::from_secs(5)))
                        .unwrap();
                    let mut reader = BufReader::new(socket);
                    let mut request = String::new();
                    reader.read_line(&mut request).unwrap();
                    loop {
                        let mut line = String::new();
                        assert_ne!(reader.read_line(&mut line).unwrap(), 0);
                        if line == "\r\n" {
                            break;
                        }
                    }
                    let route = request.split_whitespace().nth(1).unwrap().to_owned();
                    if route.starts_with("/v1/accounts/account/events/stream?") {
                        write!(reader.get_mut(), "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n: connected\n\n").unwrap();
                        reader.get_mut().flush().unwrap();
                        peer_streams.lock().unwrap().push(reader.into_inner());
                    } else {
                        let body = if route == "/v1/accounts" {
                            r#"{"items":[{"id":"account","authenticated":true,"connection":"online"}]}"#
                        } else if route.starts_with("/v1/accounts/account/threads?") {
                            r#"{"items":[]}"#
                        } else if route.starts_with("/v1/accounts/account/events?") {
                            r#"{"items":[],"nextCursor":"42"}"#
                        } else {
                            panic!("Unexpected request: {route}")
                        };
                        write!(reader.get_mut(), "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
                    }
                    if requests.send(route).is_err() {
                        break;
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    match stopped.recv_timeout(Duration::from_millis(10)) {
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                        _ => break,
                    }
                }
                Err(error) => panic!("Accept failed: {error}"),
            }
        }
    });
    let (_connection, session) = crate::worker::start(crate::worker::Settings {
        backend,
        state_file: state_file.clone(),
    })
    .unwrap();
    let mut event_reads = 0;
    let mut summary_reads = 0;
    while summary_reads < 2 {
        let route = received.recv_timeout(Duration::from_secs(5)).unwrap();
        if route.starts_with("/v1/accounts/account/events?") {
            if event_reads == 0 {
                assert!(route.contains("newest=true"));
                assert_eq!(summary_reads, 0);
            } else {
                assert!(route.contains("after=42"));
                assert_eq!(summary_reads, 1);
            }
            event_reads += 1;
        }
        if route.starts_with("/v1/accounts/account/threads?") {
            summary_reads += 1;
        }
    }
    assert_eq!(
        event_reads, 2,
        "startup establishes a boundary and replays changes once"
    );
    // Observe the actual worker across two former one-second polling intervals.
    assert!(matches!(
        received.recv_timeout(Duration::from_millis(2200)),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout)
    ));
    assert!(
        crate::state::ClientState::load(&state_file)
            .unwrap()
            .login
            .is_none()
    );
    // Consume real SSE payloads: diagnostics perform no HTTP reads, and a
    // thread change refreshes only summaries, never accounts or the event log.
    {
        let mut streams = streams.lock().unwrap();
        write!(
            &mut streams[0],
            "id: 43\ndata: {{\"kind\":\"diagnostic\",\"data\":{{}}}}\n\n"
        )
        .unwrap();
        streams[0].flush().unwrap();
    }
    assert!(matches!(
        received.recv_timeout(Duration::from_millis(200)),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout)
    ));
    {
        let mut streams = streams.lock().unwrap();
        write!(&mut streams[0], "id: 44\ndata: {{\"kind\":\"thread.updated\",\"data\":{{\"threadId\":\"inactive\"}}}}\n\n").unwrap();
        streams[0].flush().unwrap();
    }
    let route = received.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(
        route.starts_with("/v1/accounts/account/threads?"),
        "Unexpected read: {route}"
    );
    assert!(matches!(
        received.recv_timeout(Duration::from_millis(200)),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout)
    ));
    drop(session);
    stop.send(()).unwrap();
    peer.join().unwrap();
}
