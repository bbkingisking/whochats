use super::*;
use crate::worker::Command;
use std::sync::{Mutex, mpsc::SyncSender};

/// A cancellable SSE connection. Reconnect from the worker's applied cursor,
/// never from a cursor whose application is still waiting in the command queue.
pub(crate) struct EventStream {
    pub account: String,
    cursor: Arc<Mutex<Option<String>>>,
    cancel: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for EventStream {
    fn drop(&mut self) {
        self.cancel.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl EventStream {
    pub fn checkpoint(&self, cursor: Option<String>) {
        *self.cursor.lock().unwrap() = cursor;
    }
}

impl Backend {
    pub(crate) fn watch(
        &self,
        account: String,
        cursor: Option<String>,
        commands: SyncSender<Command>,
    ) -> Result<EventStream> {
        let cursor = Arc::new(Mutex::new(cursor));
        let applied = cursor.clone();
        let connection = self.connection.clone();
        let watched = account.clone();
        let (cancel, cancelled) = tokio::sync::oneshot::channel();
        let runtime = Engine::runtime()?;
        let client = runtime.block_on(async {
            reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_secs(5))
                .read_timeout(Duration::from_secs(45))
                .build()
        })?;
        let thread = std::thread::Builder::new()
            .name("whochats-events".into())
            .spawn(move || {
                runtime.block_on(async move {
                    let run = async {
                        loop {
                            let after = applied.lock().unwrap().clone();
                            let result =
                                read(&client, &connection, &watched, after, &commands).await;
                            let error = result.err().map(|error| {
                                log::warn!(
                                    "Event stream disconnected ({}); reconnecting in 1500 ms",
                                    error.kind()
                                );
                                error.to_string()
                            });
                            if !signal(&commands, &watched, error, false).await {
                                return Ok::<(), Error>(());
                            }
                            tokio::time::sleep(Duration::from_millis(1500)).await;
                        }
                    };
                    tokio::select! {
                        _ = cancelled => {},
                        result = run => {
                            if let Err(error) = result {
                                log::warn!("Event stream stopped ({})", error.kind());
                            }
                        }
                    }
                });
            })?;
        Ok(EventStream {
            account,
            cursor,
            cancel: Some(cancel),
            thread: Some(thread),
        })
    }
}

async fn signal(
    commands: &SyncSender<Command>,
    account: &str,
    error: Option<String>,
    reconcile: bool,
) -> bool {
    let mut command = Command::BackendStream {
        account: account.into(),
        error,
        reconcile,
    };
    loop {
        match commands.try_send(command) {
            Ok(()) => return true,
            Err(std::sync::mpsc::TrySendError::Disconnected(_)) => return false,
            Err(std::sync::mpsc::TrySendError::Full(pending)) => command = pending,
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn read(
    client: &reqwest::Client,
    connection: &Connection,
    account: &str,
    after: Option<String>,
    commands: &SyncSender<Command>,
) -> Result<()> {
    let mut url = connection.endpoint.clone();
    url.path_segments_mut()
        .unwrap()
        .clear()
        .extend(["v1", "accounts", account, "events", "stream"]);
    let request = client
        .get(url)
        .bearer_auth(&connection.token)
        .header(reqwest::header::ACCEPT, "text/event-stream");
    log::debug!("Opening event stream (resume={})", after.is_some());
    let request = match after {
        Some(cursor) => request.query(&[("after", cursor)]),
        None => request.query(&[("newest", "true")]),
    };
    let mut response = request.send().await.map_err(reqwest::Error::without_url)?;
    if !response.status().is_success() {
        let status = response.status().as_u16();
        let body: Value = response.json().await.map_err(reqwest::Error::without_url)?;
        return Err(Error::Api {
            status,
            code: body["error"]["code"]
                .as_str()
                .unwrap_or("stream_failed")
                .into(),
        });
    }
    if !response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("text/event-stream"))
    {
        return Err(std::io::Error::other("Expected event stream").into());
    }
    log::debug!("Event stream connected");
    // Reconcile after connecting too: this covers changes during a disconnect.
    if !signal(commands, account, None, true).await {
        return Ok(());
    }
    let mut frames = Frames::default();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(reqwest::Error::without_url)?
    {
        let mut events = frames.push(&chunk)?;
        if events.is_empty() {
            continue;
        }
        // Transport chunk boundaries need not match a burst of related
        // changes. Bound the wait from the first event, even on a busy stream.
        let deadline = tokio::time::Instant::now() + Duration::from_millis(15);
        while events.len() < 100 && tokio::time::Instant::now() < deadline {
            match tokio::time::timeout_at(deadline, response.chunk()).await {
                Ok(Ok(Some(bytes))) => events.extend(frames.push(&bytes)?),
                Ok(Err(error)) => return Err(error.without_url().into()),
                Ok(Ok(None)) | Err(_) => break,
            }
        }
        for batch in events.chunks(100) {
            let (applied, completed) = tokio::sync::oneshot::channel();
            let mut command = Command::BackendEvents {
                account: account.into(),
                events: batch.to_vec(),
                applied,
            };
            loop {
                match commands.try_send(command) {
                    Ok(()) => break,
                    Err(std::sync::mpsc::TrySendError::Disconnected(_)) => return Ok(()),
                    Err(std::sync::mpsc::TrySendError::Full(pending)) => command = pending,
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            if completed.await != Ok(true) {
                return Err(std::io::Error::other(
                    "Event application failed; replay from checkpoint",
                )
                .into());
            }
        }
    }
    Err(std::io::Error::other("Event stream closed").into())
}

/// Parse frame boundaries as bytes so split UTF-8 characters are preserved.
#[derive(Default)]
struct Frames {
    line: Vec<u8>,
    data: Vec<u8>,
    error: bool,
    cursor: String,
}
impl Frames {
    fn push(&mut self, bytes: &[u8]) -> Result<Vec<Value>> {
        let mut events = Vec::new();
        for &byte in bytes {
            if byte != b'\n' {
                self.line.push(byte);
            } else {
                if self.line.last() == Some(&b'\r') {
                    self.line.pop();
                }
                if self.line.is_empty() {
                    if !self.data.is_empty() {
                        let mut payload: Value = serde_json::from_slice(&self.data)?;
                        if self.error {
                            return Err(Error::Api {
                                status: 410,
                                code: payload["error"]["code"]
                                    .as_str()
                                    .unwrap_or("stream_failed")
                                    .into(),
                            });
                        }
                        if !payload["kind"].is_string() || !payload["data"].is_object() {
                            return Err(
                                std::io::Error::other("Invalid event stream payload").into()
                            );
                        }
                        let cursor = payload["cursor"].as_str().unwrap_or(&self.cursor);
                        if cursor.is_empty()
                            || !cursor.bytes().all(|byte| byte.is_ascii_digit())
                            || cursor.parse::<u64>().is_err()
                        {
                            return Err(std::io::Error::other("Invalid event cursor").into());
                        }
                        payload["cursor"] = Value::String(cursor.into());
                        events.push(payload);
                    }
                    self.data.clear();
                    self.error = false;
                    self.cursor.clear();
                } else if let Some(data) = self.line.strip_prefix(b"data:") {
                    if !self.data.is_empty() {
                        self.data.push(b'\n');
                    }
                    self.data
                        .extend_from_slice(data.strip_prefix(b" ").unwrap_or(data));
                } else if let Some(id) = self.line.strip_prefix(b"id:") {
                    self.cursor = String::from_utf8(id.trim_ascii().to_vec())
                        .map_err(std::io::Error::other)?;
                } else if let Some(kind) = self.line.strip_prefix(b"event:") {
                    self.error = kind.trim_ascii() == b"error";
                }
                self.line.clear();
            }
            if self.line.len() + self.data.len() > 1024 * 1024 {
                return Err(std::io::Error::other("Event stream frame exceeds limit").into());
            }
        }
        Ok(events)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};

    #[test]
    fn frames_handle_split_unicode_multiline_crlf_and_keepalives() {
        let mut frames = Frames::default();
        assert!(frames.push(b": connected\r\n\r\n").unwrap().is_empty());
        let event = "id: 42\r\ndata: {\"kind\":\"message.committed\",\r\ndata: \"data\":{\"text\":\"한글\"}}\r\n\r\n";
        let mut count = 0;
        for byte in event.as_bytes() {
            count += frames.push(&[*byte]).unwrap().len();
        }
        assert_eq!(count, 1);
        assert!(frames.push(b": keepalive\n\n").unwrap().is_empty());
    }

    #[test]
    fn frames_reject_errors_malformed_payloads_and_oversized_frames() {
        let error = Frames::default()
            .push(b"event: error\ndata: {\"error\":{\"code\":\"event_cursor_expired\"}}\n\n")
            .unwrap_err();
        assert!(has_code(&error, "event_cursor_expired"));
        assert!(Frames::default().push(b"data: {}\n\n").is_err());
        assert!(
            Frames::default()
                .push(&vec![b'a'; 1024 * 1024 + 1])
                .is_err()
        );
    }

    #[test]
    fn related_events_across_http_chunks_are_acknowledged_together() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let backend = Backend::connect(
            listener.local_addr().unwrap(),
            "secret".into(),
            "server".into(),
        )
        .unwrap();
        let (release, released) = std::sync::mpsc::channel();
        let peer = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(&socket);
            loop {
                let mut line = String::new();
                assert_ne!(reader.read_line(&mut line).unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
            }
            let mut response = String::from(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n",
            );
            for cursor in 43..=45 {
                let data = format!(
                    "id: {cursor}\ndata: {}\n\n",
                    json!({"kind":"thread.updated","data":{"threadId":"chat"}})
                );
                response.push_str(&format!("{:x}\r\n{}\r\n", data.len(), data));
            }
            socket.write_all(response.as_bytes()).unwrap();
            released.recv_timeout(Duration::from_secs(5)).unwrap();
        });
        let (commands, rx) = std::sync::mpsc::sync_channel(8);
        let stream = backend
            .watch("account".into(), Some("42".into()), commands)
            .unwrap();
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            Command::BackendStream { error: None, .. }
        ));
        let Command::BackendEvents {
            events, applied, ..
        } = rx.recv_timeout(Duration::from_secs(5)).unwrap()
        else {
            panic!("expected a batch")
        };
        assert_eq!(events.len(), 3);
        assert_eq!(events[2]["cursor"], "45");
        applied.send(true).unwrap();
        drop(stream);
        release.send(()).unwrap();
        peer.join().unwrap();
    }

    #[test]
    fn stream_authenticates_resumes_ignores_keepalives_and_cancels_idle_reads() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let backend = Backend::connect(
            listener.local_addr().unwrap(),
            "secret".into(),
            "server".into(),
        )
        .unwrap();
        let (release, released) = std::sync::mpsc::channel();
        let peer = std::thread::spawn(move || {
            let (socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(socket);
            let mut request = String::new();
            loop {
                let mut line = String::new();
                assert_ne!(reader.read_line(&mut line).unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
                request.push_str(&line);
            }
            assert!(request.starts_with("GET /v1/accounts/account/events/stream?after=42 "));
            assert!(request.contains("authorization: Bearer secret\r\n"));
            assert!(request.contains("accept: text/event-stream\r\n"));
            write!(reader.get_mut(), "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n: connected\n\n").unwrap();
            reader.get_mut().flush().unwrap();
            released.recv_timeout(Duration::from_secs(5)).unwrap();
        });
        let (commands, rx) = std::sync::mpsc::sync_channel(8);
        let stream = backend
            .watch("account".into(), Some("42".into()), commands)
            .unwrap();
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            Command::BackendStream { error: None, .. }
        ));
        assert!(rx.recv_timeout(Duration::from_millis(100)).is_err());
        let started = Instant::now();
        drop(stream);
        assert!(started.elapsed() < Duration::from_secs(1));
        release.send(()).unwrap();
        peer.join().unwrap();
    }
}

#[cfg(test)]
#[test]
fn reconnect_uses_the_applied_checkpoint() {
    use std::io::{BufRead, BufReader, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let backend = Backend::connect(
        listener.local_addr().unwrap(),
        "secret".into(),
        "server".into(),
    )
    .unwrap();
    let (release, released) = std::sync::mpsc::channel();
    let (requests, received) = std::sync::mpsc::channel();
    let peer = std::thread::spawn(move || {
        for index in 0..2 {
            let (socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(socket);
            let mut first = String::new();
            reader.read_line(&mut first).unwrap();
            loop {
                let mut line = String::new();
                assert_ne!(reader.read_line(&mut line).unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
            }
            requests.send(first).unwrap();
            write!(reader.get_mut(), "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n: connected\n\n").unwrap();
            reader.get_mut().flush().unwrap();
            if index == 0 {
                released.recv_timeout(Duration::from_secs(5)).unwrap();
            }
        }
    });
    let (commands, _rx) = std::sync::mpsc::sync_channel(16);
    let stream = backend
        .watch("account".into(), Some("42".into()), commands)
        .unwrap();
    assert!(
        received
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .contains("after=42")
    );
    stream.checkpoint(Some("57".into()));
    release.send(()).unwrap();
    assert!(
        received
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .contains("after=57")
    );
    drop(stream);
    peer.join().unwrap();
}
