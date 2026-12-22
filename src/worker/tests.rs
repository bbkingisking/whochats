use super::*;
use anyhow::{Context, bail};
use serde_json::json;
use std::fs;

struct Expected {
    name: &'static str,
    args: Value,
}
macro_rules! call {
    ($name:literal, $args:tt) => {
        Expected {
            name: $name,
            args: json!($args),
        }
    };
}
struct Script(Arc<std::sync::Mutex<VecDeque<(Expected, u16, Value)>>>);
impl Script {
    fn join(self) -> Result<()> {
        assert!(self.0.lock().unwrap().is_empty(), "Unused fixture calls");
        Ok(())
    }
}
fn scripted_backend(script: Vec<(Expected, u16, Value)>) -> (Backend, Script) {
    let script = Arc::new(std::sync::Mutex::new(VecDeque::from(script)));
    let pending = script.clone();
    let backend = Backend::stub(move |name, args| {
        let (expected, status, response) = pending
            .lock()
            .unwrap()
            .pop_front()
            .expect("Unexpected backend call");
        assert_eq!(name, expected.name);
        if name == "create_account" {
            assert_eq!(args["id"], "test-account");
        } else if name != "accounts" {
            assert_eq!(args["account"], "test-account");
        }
        for (key, value) in expected.args.as_object().unwrap() {
            assert_eq!(&args[key], value, "argument {key}");
        }
        if status == 404 && name == "operation" {
            return Ok(Value::Null);
        }
        if status >= 400 {
            bail!("{}", response["error"]["code"].as_str().unwrap());
        }
        if matches!(name, "cancel_login" | "mark_read" | "create_account") {
            return Ok(Value::Null);
        }
        Ok(response)
    });
    (backend, Script(script))
}

fn test_worker(backend: Backend, state_file: PathBuf) -> Worker {
    Worker {
        settings: Settings {
            backend: backend.clone(),
            state_file,
        },
        backend: Some(backend),
        view: Snapshot {
            account: Some(Account {
                own_username: None,
                id: "test-account".into(),
                authenticated: true,
                connection: "online".into(),
            }),
            ..Snapshot::default()
        },
        cursor: None,
        events: None,
        media: None,
        initialized: false,
        automatic_login_started: true,
        history: VecDeque::new(),
        acks: ack::Acks::start(mpsc::sync_channel(1).0).unwrap(),
        reader: None,
        dirty: Default::default(),
        notification_events: notifications::Events::default(),
        prefetch: prefetch::Prefetch::default(),
        journal_due: None,
        collection_loader: media::CollectionLoader::new(mpsc::sync_channel(1).0),
        stale_avatars: Vec::new(),
        startup: None,
        store: Default::default(),
        unconfirmed: Default::default(),
    }
}

fn submission(response: Option<&'static str>) -> (Worker, PathBuf) {
    submission_content(
        response,
        SendContent::Text {
            text: "hello".into(),
        },
    )
}
fn submission_content(response: Option<&'static str>, content: SendContent) -> (Worker, PathBuf) {
    let expected = content.body("test-chat");
    let directory =
        std::env::temp_dir().join(format!("whochats-send-test-{}", uuid::Uuid::new_v4()));
    let state_file = directory.join("client.json");
    let inspected = state_file.clone();
    let admitted = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let backend = Backend::stub(move |name, args| {
        anyhow::ensure!(name == "send", "No fixture for {name}");
        assert!(
            !admitted.swap(true, std::sync::atomic::Ordering::SeqCst),
            "send submitted twice"
        );
        assert_eq!(args["account"], "test-account");
        assert_eq!(args["key"], "retained-key");
        assert_eq!(args["body"], expected);
        let journal = ClientState::load(&inspected).unwrap();
        assert_eq!(journal.outbox[0].key, "retained-key");
        assert!(matches!(journal.outbox[0].stage, SendStage::Uncertain(_)));
        response
            .map(|text| serde_json::from_str(text).unwrap())
            .context("Simulated interrupted admission")
    });
    let mut worker = test_worker(backend, state_file);
    worker
        .view
        .local
        .drafts
        .insert("test-chat".into(), "hello".into());
    worker
        .send_content(
            "test-chat".into(),
            content,
            "retained-key".into(),
            Some("2026-12-01T23:59:59Z".into()),
        )
        .unwrap();
    let immediate = crate::state::PendingSend::new(
        "test-account",
        "test-chat",
        worker.view.local.outbox[0].content.clone(),
        "retained-key".into(),
    )
    .with_created_at(Some("2026-12-01T23:59:59Z".into()));
    assert_eq!(worker.view.local.outbox[0].created_at, immediate.created_at);
    assert_eq!(
        ClientState::load(&directory.join("client.json"))
            .unwrap()
            .outbox[0]
            .created_at,
        immediate.created_at
    );
    (worker, directory)
}
#[test]
fn journal_precedes_submission_and_acceptance_clears_only_the_sent_draft() {
    let (worker, directory) = submission(Some(
        r#"{"state":"accepted","localMessageId":"confirmed-message"}"#,
    ));
    assert_eq!(worker.view.local.outbox[0].stage, SendStage::Accepted);
    let persisted = ClientState::load(&worker.settings.state_file).unwrap();
    assert_eq!(
        persisted.outbox[0].message_id.as_deref(),
        Some("confirmed-message")
    );
    assert!(persisted.outbox[0].awaiting_history);
    assert!(!worker.view.local.drafts.contains_key("test-chat"));
    fs::remove_dir_all(directory).unwrap();
}
#[test]
fn lost_response_preserves_the_send_key_and_draft_without_resubmitting() {
    let (worker, directory) = submission(None);
    let recovered = ClientState::load(&worker.settings.state_file).unwrap();
    assert_eq!(recovered.outbox.len(), 1);
    assert_eq!(recovered.outbox[0].key, "retained-key");
    assert!(matches!(recovered.outbox[0].stage, SendStage::Uncertain(_)));
    assert_eq!(recovered.drafts["test-chat"], "hello");
    fs::remove_dir_all(directory).unwrap();
}
#[test]
fn queued_send_is_followed_through_restart_to_acceptance_without_another_post() {
    let (mut worker, directory) = submission(Some(r#"{"id":"send-1","state":"queued"}"#));
    assert_eq!(
        worker.view.local.outbox[0].stage,
        SendStage::Pending("send-1".into())
    );
    assert_eq!(worker.view.local.drafts["test-chat"], "hello");
    worker.view.local = ClientState::load(&worker.settings.state_file).unwrap();
    assert_eq!(
        worker.view.local.outbox[0].stage,
        SendStage::Pending("send-1".into())
    );

    let (backend, peer) = scripted_backend(vec![
        (
            call!("send_by_key", {"key":"retained-key"}),
            200,
            json!({"id":"send-1","state":"submitting"}),
        ),
        (
            call!("send_by_key", {"key":"retained-key"}),
            200,
            json!({"id":"send-1","state":"accepted"}),
        ),
    ]);
    worker.backend = Some(backend);
    worker.recover().unwrap();
    assert_eq!(
        worker.view.local.outbox[0].stage,
        SendStage::Pending("send-1".into())
    );
    assert_eq!(worker.view.local.drafts["test-chat"], "hello");
    worker.follow_pending();
    assert_eq!(worker.view.local.outbox[0].stage, SendStage::Accepted);
    assert!(!worker.view.local.drafts.contains_key("test-chat"));
    peer.join().unwrap();
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn sticker_jobs_resume_by_job_id_and_do_not_clear_text() {
    let draft = crate::stickers::StickerDraft {
        source: crate::stickers::StickerSource::Pack {
            pack_id: "pack-one".into(),
            sticker_id: "sticker-one".into(),
        },
        label: "Hello".into(),
    };
    let (mut worker, directory) = submission_content(
        Some(r#"{"id":"sticker-job","state":"queued"}"#),
        SendContent::Sticker { draft, reply: None },
    );
    worker.view.local = ClientState::load(&worker.settings.state_file).unwrap();
    let (backend, peer) = scripted_backend(vec![
        (
            call!("job", {"id":"sticker-job"}),
            200,
            json!({"id":"sticker-job","state":"running"}),
        ),
        (
            call!("job", {"id":"sticker-job"}),
            200,
            json!({"id":"sticker-job","state":"accepted"}),
        ),
    ]);
    worker.backend = Some(backend);
    worker.recover().unwrap();
    assert_eq!(
        worker.view.local.outbox[0].stage,
        SendStage::Pending("sticker-job".into())
    );
    worker.follow_pending();
    assert_eq!(worker.view.local.outbox[0].stage, SendStage::Accepted);
    assert_eq!(worker.view.local.drafts["test-chat"], "hello");
    peer.join().unwrap();
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn login_lost_admission_reuses_journaled_key_and_options_then_resumes_without_post() {
    let (mut worker, directory) = submission(Some(r#"{"state":"accepted"}"#));
    worker.view.account.as_mut().unwrap().authenticated = false;
    let state_file = worker.settings.state_file.clone();
    let step = std::sync::Mutex::new((0, None::<Value>));
    worker.backend = Some(Backend::stub(move |name, args| {
        let mut step = step.lock().unwrap();
        let index = step.0;
        step.0 += 1;
        if index < 2 {
            assert_eq!(name, "login");
            assert_eq!(args["qr"], true);
            let saved = ClientState::load(&state_file).unwrap();
            assert!(saved.login.as_ref().unwrap().qr);
            assert!(saved.login.as_ref().unwrap().operation.is_none());
            if index == 0 {
                step.1 = Some(args["key"].clone());
            }
            assert_eq!(Some(args["key"].clone()), step.1);
            if index == 0 {
                bail!("Simulated interrupted admission");
            }
        } else {
            assert_eq!(name, "operation");
            assert_eq!(args["id"], "login-one");
        }
        Ok(
            json!({"id":"login-one","accountId":"test-account","kind":"login","state":if index == 3 {"expired"} else {"awaiting_approval"},"result":{}}),
        )
    }));
    assert!(worker.begin_login(true).is_err());
    worker.view.local = ClientState::load(&worker.settings.state_file).unwrap();
    worker.begin_login(false).unwrap(); // Lost response keeps the original QR strategy.
    assert_eq!(
        worker.view.login.operation.as_ref().unwrap().state,
        "awaiting_approval"
    );
    worker.view.local = ClientState::load(&worker.settings.state_file).unwrap();
    worker.poll_login().unwrap();
    assert!(worker.view.local.login.is_none());
    assert_eq!(
        worker.view.login.operation.as_ref().unwrap().state,
        "expired"
    );
    assert!(worker.view.login.qr.is_none());
    fs::remove_dir_all(directory).unwrap();
}

fn history_page() -> Value {
    json!({"items":[{"id":"fresh","body":"Latest","direction":"incoming","createdAt":"2026-12-01T10:00:00Z","type":1}],"nextCursor":null})
}

#[test]
fn incoming_arrivals_distinguish_live_refreshes_from_history_even_with_delayed_timestamps() {
    let (mut worker, directory) = submission(Some(r#"{"state":"accepted"}"#));
    worker.view.local.outbox.clear();
    worker.view.selected = Some("test-chat".into());
    let baseline =
        json!({"id":"baseline","type":1,"direction":"incoming","createdAt":"2026-12-01T10:00:00Z"});
    let live = json!({"items":[
        {"id":"outgoing","type":1,"direction":"outgoing","createdAt":"2026-12-01T12:00:00Z"},
        {"id":"incoming","type":1,"direction":"incoming","createdAt":"2026-12-01T11:00:00Z"},
        baseline.clone(),
        {"id":"delayed","type":1,"direction":"incoming","createdAt":"2026-12-01T09:00:00Z"}
    ],"nextCursor":"older"});
    let latest_call =
        || call!("catalog", {"kind":"messages","subject":"test-chat","limit":50,"cursor":null});
    let (backend, peer) = scripted_backend(vec![
        (
            latest_call(),
            200,
            json!({"items":[baseline],"nextCursor":"older"}),
        ),
        (latest_call(), 200, live.clone()),
        (latest_call(), 200, live.clone()),
        (
            call!("catalog", {"kind":"messages","subject":"test-chat","limit":50,"cursor":"older"}),
            200,
            json!({"items":[{"id":"historical","type":1,"direction":"incoming","createdAt":"2026-12-01T08:00:00Z"}],"nextCursor":null}),
        ),
        (latest_call(), 200, live),
    ]);
    worker.backend = Some(backend);
    worker.latest(true).unwrap();
    assert_eq!(worker.view.incoming_arrivals, 0);
    worker.latest(false).unwrap();
    assert_eq!(worker.view.incoming_arrivals, 2);
    assert_eq!(worker.view.messages[0].id, "delayed");
    worker.latest(false).unwrap();
    assert_eq!(worker.view.incoming_arrivals, 2);
    worker
        .command(Command::Older {
            account: "test-account".into(),
            thread: "test-chat".into(),
            before: "delayed".into(),
        })
        .unwrap();
    assert_eq!(worker.view.messages[0].id, "historical");
    assert_eq!(worker.view.incoming_arrivals, 2);
    worker.latest(true).unwrap();
    assert_eq!(worker.view.incoming_arrivals, 2);
    peer.join().unwrap();
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn quote_pages_acknowledge_one_page_and_discard_cancelled_or_stale_work() {
    let (mut worker, directory) = submission(Some(r#"{"state":"accepted"}"#));
    worker.view.selected = Some("test-chat".into());
    worker.view.messages = Arc::new(vec![
        serde_json::from_value(json!({"id":"newest","type":1})).unwrap(),
    ]);
    worker.cursor = Some("older".into());
    let (backend, peer) = scripted_backend(vec![(
        call!("catalog", {"kind":"messages","subject":"test-chat","limit":50,"cursor":"older"}),
        200,
        json!({"items":[{"id":"original","type":1,"serverId":"123"}],"nextCursor":"even-older"}),
    )]);
    worker.backend = Some(backend);
    let request = |name: &str, active: Arc<std::sync::atomic::AtomicBool>| Command::QuotePage {
        account: "test-account".into(),
        thread: "test-chat".into(),
        before: "newest".into(),
        request: name.into(),
        active,
    };
    worker
        .command(request(
            "cancelled",
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        ))
        .unwrap();
    assert_eq!(worker.view.messages.len(), 1);
    worker
        .command(request(
            "loaded",
            Arc::new(std::sync::atomic::AtomicBool::new(true)),
        ))
        .unwrap();
    assert_eq!(worker.view.quote_page, Some(("loaded".into(), None)));
    assert_eq!(worker.view.messages.len(), 2);
    assert_eq!(worker.cursor.as_deref(), Some("even-older"));
    peer.join().unwrap();

    // Cancel while the synchronous request is in flight. Its bytes may arrive,
    // but neither the cursor nor displayed history may be replaced.
    let active = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let cancelling = active.clone();
    worker.backend = Some(Backend::stub(move |name, _| {
        assert_eq!(name, "catalog");
        cancelling.store(false, std::sync::atomic::Ordering::Release);
        Ok(json!({"items":[{"id":"discard","type":1}],"nextCursor":null}))
    }));
    worker.command(request("in-flight", active)).unwrap();
    assert_eq!(worker.view.messages.len(), 2);
    assert_eq!(worker.cursor.as_deref(), Some("even-older"));

    worker.backend = Some(Backend::stub(|_, _| {
        panic!("Stale quote lookup must not perform I/O")
    }));
    worker.view.selected = Some("another-chat".into());
    worker
        .command(request(
            "stale",
            Arc::new(std::sync::atomic::AtomicBool::new(true)),
        ))
        .unwrap();
    assert_eq!(worker.view.quote_page, Some(("stale".into(), None)));
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn expired_history_cursor_reloads_authoritative_history_and_keeps_drafts() {
    let (mut worker, directory) = submission(Some(r#"{"state":"accepted"}"#));
    worker.view.selected = Some("test-chat".into());
    worker
        .view
        .local
        .drafts
        .insert("test-chat".into(), "unsent draft".into());
    worker.view.messages = Arc::new(vec![
        serde_json::from_value(json!({"id":"old","body":"Old","type":1})).unwrap(),
    ]);
    worker.cursor = Some("expired".into());
    let (backend, peer) = scripted_backend(vec![
        (
            call!("catalog", {"kind":"messages","subject":"test-chat","limit":50,"cursor":"expired"}),
            409,
            json!({"error":{"code":"pagination_cursor_expired"}}),
        ),
        (
            call!("catalog", {"kind":"messages","subject":"test-chat","limit":50,"cursor":null}),
            200,
            history_page(),
        ),
    ]);
    worker.backend = Some(backend);
    worker
        .command(Command::Older {
            account: worker.view.account.as_ref().unwrap().id.clone(),
            thread: worker.view.selected.clone().unwrap(),
            before: worker.view.messages.first().unwrap().id.clone(),
        })
        .unwrap();
    assert_eq!(worker.view.messages[0].id, "fresh");
    assert!(!worker.view.older);
    assert_eq!(worker.view.local.drafts["test-chat"], "unsent draft");
    peer.join().unwrap();
    fs::remove_dir_all(directory).unwrap();
}
#[test]
fn expired_event_cursor_reloads_history_without_leaving_recovery_stuck() {
    let (mut worker, directory) =
        submission(Some(r#"{"state":"accepted","localMessageId":"fresh"}"#));
    worker.initialized = true;
    worker.view.selected = Some("test-chat".into());
    worker.events = Some("expired".into());
    worker.history.push_back(CachedHistory {
        thread: "inactive".into(),
        messages: Arc::new(vec![cached_message("stale")]),
        cursor: None,
    });
    let (backend, peer) = scripted_backend(vec![
        (
            call!("accounts", {}),
            200,
            json!({"items":[{"id":"test-account","authenticated":true,"connection":"online"}]}),
        ),
        (
            call!("catalog", {"kind":"threads","limit":200}),
            200,
            json!({"items":[]}),
        ),
        (
            call!("events", {"limit":100,"after":"expired"}),
            409,
            json!({"error":{"code":"event_cursor_expired"}}),
        ),
        (
            call!("events", {"after":null}),
            200,
            json!({"items":[],"nextCursor":"81"}),
        ),
        (
            call!("catalog", {"kind":"threads"}),
            200,
            json!({"items":[]}),
        ),
        (
            call!("catalog", {"kind":"messages","subject":"test-chat","limit":50,"cursor":null}),
            200,
            history_page(),
        ),
        (
            call!("events", {"after":"81"}),
            200,
            json!({"items":[],"nextCursor":"82"}),
        ),
    ]);
    worker.backend = Some(backend);
    worker.poll().unwrap();
    assert_eq!(worker.events.as_deref(), Some("82"));
    assert!(worker.history.is_empty());
    assert!(!worker.view.local.outbox[0].awaiting_history);
    assert_eq!(worker.view.messages[0].id, "fresh");
    peer.join().unwrap();
    fs::remove_dir_all(directory).unwrap();
}
#[test]
fn sole_account_is_selected_without_a_runtime_override() {
    let (mut worker, directory) = submission(Some(r#"{"state":"accepted"}"#));
    let (backend, peer) = scripted_backend(vec![(
        call!("accounts", {}),
        200,
        json!({"items":[{"id":"test-account","connection":"offline"}]}),
    )]);
    worker.backend = Some(backend);
    worker.view.account = None;
    worker.view.local.account = None;
    worker.poll().unwrap();
    assert_eq!(worker.view.account.as_ref().unwrap().id, "test-account");
    assert_eq!(worker.view.local.account.as_deref(), Some("test-account"));
    peer.join().unwrap();
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn multiple_accounts_are_rejected_even_with_a_saved_selection() {
    for next_cursor in [None, Some("more")] {
        let (mut worker, directory) = submission(Some(r#"{"state":"accepted"}"#));
        worker.view.local.account = Some("test-account".into());
        let mut items = vec![json!({"id":"test-account","connection":"offline"})];
        if next_cursor.is_none() {
            items.push(json!({"id":"other-account","connection":"offline"}));
        }
        let (backend, peer) = scripted_backend(vec![(
            call!("accounts", {}),
            200,
            json!({"items":items,"nextCursor":next_cursor}),
        )]);
        worker.backend = Some(backend);
        assert!(matches!(worker.poll(), Err(Error::MultipleAccounts)));
        peer.join().unwrap();
        fs::remove_dir_all(directory).unwrap();
    }
}

#[test]
fn sole_account_cannot_reuse_another_accounts_journal() {
    let (mut worker, directory) = submission(Some(r#"{"state":"accepted"}"#));
    worker.view.local.account = Some("other-account".into());
    let (backend, peer) = scripted_backend(vec![(
        call!("accounts", {}),
        200,
        json!({"items":[{"id":"test-account","connection":"offline"}]}),
    )]);
    worker.backend = Some(backend);
    assert!(matches!(worker.poll(), Err(Error::JournalAccountMismatch)));
    assert_eq!(worker.view.local.account.as_deref(), Some("other-account"));
    peer.join().unwrap();
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn persistence_errors_remain_until_an_atomic_save_succeeds() {
    let (mut worker, directory) = submission(Some(r#"{"state":"accepted"}"#));
    let good_path = worker.settings.state_file.clone();
    worker.settings.state_file = good_path.join("impossible.json");
    assert!(worker.save().is_err());
    assert!(worker.view.persistence_error.is_some());
    let (backend, peer) = scripted_backend(vec![(
        call!("accounts", {}),
        200,
        json!({"items":[{"id":"test-account","authenticated":false,"connection":"offline"}]}),
    )]);
    worker.backend = Some(backend);
    worker.poll().unwrap();
    peer.join().unwrap();
    assert!(worker.view.persistence_error.is_some());
    worker.settings.state_file = good_path;
    worker.save().unwrap();
    assert!(worker.view.persistence_error.is_none());
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn nullable_sticker_messages_and_unnamed_chats_do_not_break_history() {
    let page: Page<Message> = serde_json::from_value(json!({"items":[{"id":"sticker","body":null,"direction":null,"createdAt":null,"senderId":null,"type":47}]})).unwrap();
    assert_eq!(page.items[0].display_body(), "Sticker");
    assert_eq!(page.items[0].time(), "");
    let chat: Chat =
        serde_json::from_value(json!({"id":"fallback-name","displayName":null,"unreadCount":null}))
            .unwrap();
    assert_eq!(chat.title(), "fallback-name");
    assert_eq!(chat.unread_count, 0);
}

#[test]
fn a_missing_login_operation_cannot_block_a_future_sign_in_or_chat_load() {
    let (mut worker, directory) = submission(Some(r#"{"state":"accepted"}"#));
    worker.view.local.login = Some(crate::login::Attempt {
        account: "test-account".into(),
        key: "original-login-key".into(),
        qr: true,
        operation: Some("old-login".into()),
    });
    let (backend, peer) = scripted_backend(vec![(
        call!("operation", {"id":"old-login"}),
        404,
        json!({"error":{"code":"not_found"}}),
    )]);
    worker.backend = Some(backend);
    worker.poll_login().unwrap();
    assert!(worker.view.local.login.is_none());
    assert!(
        ClientState::load(&worker.settings.state_file)
            .unwrap()
            .login
            .is_none()
    );
    peer.join().unwrap();
    fs::remove_dir_all(directory).unwrap();
}
#[test]
fn cancelling_a_login_targets_only_the_journaled_operation_then_follows_its_status() {
    let (mut worker, directory) = submission(Some(r#"{"state":"accepted"}"#));
    worker.view.local.login = Some(crate::login::Attempt {
        account: "test-account".into(),
        key: "login-key".into(),
        qr: true,
        operation: Some("active-login".into()),
    });
    let cancelled = json!({"id":"active-login","accountId":"test-account","kind":"login","state":"cancelled","result":{}});
    let (backend, peer) = scripted_backend(vec![
        (
            call!("cancel_login", {"id":"active-login"}),
            200,
            cancelled.clone(),
        ),
        (call!("operation", {"id":"active-login"}), 200, cancelled),
    ]);
    worker.backend = Some(backend);
    worker.cancel_login().unwrap();
    assert!(worker.view.local.login.is_none());
    assert_eq!(
        worker.view.login.operation.as_ref().unwrap().state,
        "cancelled"
    );
    peer.join().unwrap();
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn accepted_receipt_can_acquire_its_history_identity_on_a_later_lookup() {
    let (mut worker, directory) = submission(Some(r#"{"state":"accepted"}"#));
    let (backend, peer) = scripted_backend(vec![(
        call!("send_by_key", {"key":"retained-key"}),
        200,
        json!({"state":"accepted","localMessageId":"projected-message"}),
    )]);
    worker.backend = Some(backend);
    worker.lookup("retained-key").unwrap();
    let persisted = ClientState::load(&worker.settings.state_file).unwrap();
    assert_eq!(
        persisted.outbox[0].message_id.as_deref(),
        Some("projected-message")
    );
    assert_eq!(persisted.outbox[0].stage, SendStage::Accepted);
    peer.join().unwrap();
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn history_committed_between_receipt_reads_reconciles_before_the_snapshot_is_published() {
    let (mut worker, directory) = submission(Some(r#"{"id":"send-1","state":"queued"}"#));
    worker.view.selected = Some("test-chat".into());
    let (backend, peer) = scripted_backend(vec![
        (
            call!("send_by_key", {"key":"retained-key"}),
            200,
            json!({"id":"send-1","state":"submitting"}),
        ),
        (
            call!("catalog", {"kind":"messages","subject":"test-chat","limit":50,"cursor":null}),
            200,
            json!({"items":[{"id":"committed","type":1,"body":"hello","direction":"outgoing","serverId":"123"}]}),
        ),
        (
            call!("send_by_key", {"key":"retained-key"}),
            200,
            // Profile projection can precede localMessageId appearing in a receipt.
            json!({"id":"send-1","state":"accepted","serverId":"123"}),
        ),
    ]);
    worker.backend = Some(backend);
    worker.follow_pending();
    worker.latest(false).unwrap();
    assert_eq!(worker.view.local.outbox[0].stage, SendStage::Accepted);
    assert_eq!(
        worker.view.local.outbox[0].message_id.as_deref(),
        Some("committed")
    );
    assert!(!worker.view.local.outbox[0].awaiting_history);
    let rows = crate::timeline::rows(
        &worker.view.messages,
        &worker.view.local.outbox,
        &[],
        "test-account",
        "test-chat",
    );
    assert_eq!(rows.len(), 1);
    assert!(matches!(rows[0], crate::timeline::Row::Message(_)));
    peer.join().unwrap();
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn quoted_sends_use_the_durable_send_journal_and_keep_the_exact_quote_identity() {
    let content = SendContent::Reply {
        text: "Answer".into(),
        draft: crate::replies::Draft {
            reference: crate::replies::Reference {
                message_id: "source".into(),
                server_id: "123".into(),
            },
            sender: "Sender".into(),
            preview: "Original".into(),
        },
    };
    let (worker, directory) = submission_content(
        Some(r#"{"state":"accepted","localMessageId":"quoted"}"#),
        content.clone(),
    );
    let recovered = ClientState::load(&worker.settings.state_file).unwrap();
    assert_eq!(recovered.outbox[0].content, content);
    assert_eq!(recovered.outbox[0].message_id.as_deref(), Some("quoted"));
    assert_eq!(recovered.outbox[0].stage, SendStage::Accepted);
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn dismissing_an_uncertain_send_requires_no_backend_and_preserves_its_recovery_key() {
    let (mut worker, directory) = submission(None);
    worker.backend = None;
    worker
        .command(Command::DismissSend("retained-key".into()))
        .unwrap();
    let recovered = ClientState::load(&worker.settings.state_file).unwrap();
    assert!(recovered.outbox[0].dismissed);
    assert_eq!(recovered.outbox[0].key, "retained-key");
    assert!(matches!(recovered.outbox[0].stage, SendStage::Uncertain(_)));
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn image_send_persists_uploaded_source_and_follows_job_without_clearing_draft() {
    let content = SendContent::Image {
        reply: None,
        source_id: "owned-source".into(),
        filename: "holiday.png".into(),
        local_path: None,
    };
    let (mut worker, directory) = submission_content(
        Some(r#"{"id":"photo-job","state":"queued"}"#),
        content.clone(),
    );
    let persisted = ClientState::load(&worker.settings.state_file).unwrap();
    assert_eq!(persisted.outbox[0].content, content);
    let (backend, peer) = scripted_backend(vec![(
        call!("job", {"id":"photo-job"}),
        200,
        json!({"state":"accepted","serverMessageId":"photo-server-id","result":{"messageIds":["photo-history"]}}),
    )]);
    worker.view.local = persisted;
    worker.backend = Some(backend);
    worker.recover().unwrap();
    assert_eq!(worker.view.local.outbox[0].stage, SendStage::Accepted);
    assert_eq!(
        worker.view.local.outbox[0].message_id.as_deref(),
        Some("photo-history")
    );
    assert_eq!(worker.view.local.drafts["test-chat"], "hello");
    peer.join().unwrap();
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn invalid_photo_fails_locally_without_an_upload_or_send() {
    let (mut worker, directory) = submission(Some(r#"{"state":"accepted"}"#));
    worker.view.local.outbox.clear();
    worker
        .view
        .local
        .drafts
        .insert("test-chat".into(), "keep this draft".into());
    worker.backend = None;
    fs::write(directory.join("not-photo.png"), b"not an image").unwrap();
    worker
        .send_image(
            "test-chat".into(),
            directory.join("not-photo.png"),
            None,
            "invalid-photo-key".into(),
            None,
        )
        .unwrap();
    assert!(matches!(
        worker.view.local.outbox[0].stage,
        SendStage::Failed(_)
    ));
    assert_eq!(worker.view.local.drafts["test-chat"], "keep this draft");
    assert!(matches!(
        ClientState::load(&worker.settings.state_file)
            .unwrap()
            .outbox[0]
            .stage,
        SendStage::Failed(_)
    ));
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn failed_send_can_be_dismissed_without_network_and_unknown_outcomes_cannot_retry() {
    let (mut worker, directory) = submission(Some(r#"{"state":"failed"}"#));
    worker.backend = None;
    worker
        .command(Command::DismissSend("retained-key".into()))
        .unwrap();
    let state = ClientState::load(&worker.settings.state_file).unwrap();
    assert!(state.outbox[0].dismissed);
    assert!(matches!(state.outbox[0].stage, SendStage::Failed(_)));
    assert!(
        worker
            .retry_send("retained-key", "retry-dismissed".into(), None)
            .is_err()
    );
    worker.view.local.outbox[0].dismissed = false;
    worker
        .view
        .local
        .resolve("retained-key", SendStage::Uncertain("unknown".into()));
    assert!(
        worker
            .retry_send("retained-key", "retry-uncertain".into(), None)
            .is_err()
    );
    worker
        .view
        .local
        .resolve("retained-key", SendStage::Accepted);
    assert!(
        worker
            .retry_send("retained-key", "retry-accepted".into(), None)
            .is_err()
    );
    assert_eq!(worker.view.local.outbox.len(), 1);
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn retry_failed_text_journals_a_new_key_and_replaces_only_the_failed_bubble() {
    let (mut worker, directory) = submission(Some(r#"{"state":"failed"}"#));
    let inspected = worker.settings.state_file.clone();
    worker.backend = Some(Backend::stub(move |name, args| {
        assert_eq!(name, "send");
        assert_eq!(args["key"], "retry-key");
        assert_eq!(args["body"]["text"], "hello");
        let state = ClientState::load(&inspected).unwrap();
        assert!(state.outbox[0].dismissed);
        assert_eq!(state.outbox[1].key, "retry-key");
        assert!(matches!(state.outbox[1].stage, SendStage::Uncertain(_)));
        Ok(json!({"state":"accepted","localMessageId":"retried-history"}))
    }));
    worker
        .retry_send("retained-key", "retry-key".into(), None)
        .unwrap();
    assert!(worker.view.local.outbox[0].dismissed);
    assert_eq!(worker.view.local.outbox[1].stage, SendStage::Accepted);
    assert_eq!(
        worker.view.local.outbox[1].message_id.as_deref(),
        Some("retried-history")
    );
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn completed_sticker_receipt_is_accepted_but_a_download_is_not_a_sent_message() {
    let (worker, directory) = submission_content(
        Some(
            r#"{"kind":"sticker_send","state":"available","result":{"serverAcceptance":"accepted","serverMessageId":"sticker-server","messageId":"sticker-history"}}"#,
        ),
        SendContent::Sticker {
            reply: None,
            draft: crate::stickers::StickerDraft {
                source: crate::stickers::StickerSource::Saved {
                    sticker_id: "saved-one".into(),
                },
                label: "Hello".into(),
            },
        },
    );
    let send = &worker.view.local.outbox[0];
    assert_eq!(send.stage, SendStage::Accepted);
    assert_eq!(send.message_id.as_deref(), Some("sticker-history"));
    assert_eq!(send.server_id.as_deref(), Some("sticker-server"));
    assert!(matches!(
        stage(&json!({"kind":"download","state":"available"})),
        SendStage::Uncertain(_)
    ));
    assert!(matches!(
        stage(
            &json!({"kind":"sticker_send","state":"available","result":{"serverAcceptance":"pending"}})
        ),
        SendStage::Uncertain(_)
    ));
    assert!(matches!(
        stage(&json!({"kind":"sticker_send","state":"unsupported","reason":"unsupported_media"})),
        SendStage::Failed(_)
    ));
    assert_eq!(worker.view.local.drafts["test-chat"], "hello");
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn queued_view_requests_cannot_mark_another_account_or_fetch_another_chat() {
    let (mut worker, directory) = submission(Some(r#"{"state":"accepted"}"#));
    worker.backend = None;
    worker.view.selected = Some("test-chat".into());
    worker.view.messages = Arc::new(vec![
        serde_json::from_value(json!({"id":"oldest","type":1})).unwrap(),
    ]);
    worker.cursor = Some("page".into());
    worker
        .command(Command::MarkRead {
            account: "other-account".into(),
            thread: "test-chat".into(),
            version: "version".into(),
        })
        .unwrap();
    for (account, thread, before) in [
        ("other-account", "test-chat", "oldest"),
        ("test-account", "other-chat", "oldest"),
        ("test-account", "test-chat", "stale-oldest"),
    ] {
        worker
            .command(Command::Older {
                account: account.into(),
                thread: thread.into(),
                before: before.into(),
            })
            .unwrap();
    }
    assert_eq!(worker.cursor.as_deref(), Some("page"));
    assert_eq!(worker.view.messages[0].id, "oldest");
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn closing_session_joins_workers_and_flushes_pending_drafts() {
    let directory = tempfile::tempdir().unwrap();
    let state_file = directory.path().join("client.json");
    let (entered_tx, entered_rx) = mpsc::sync_channel(1);
    let (release_tx, release_rx) = mpsc::sync_channel(1);
    let release_rx = std::sync::Mutex::new(release_rx);
    let backend = Backend::stub(move |name, _| {
        if name == "accounts" {
            entered_tx.send(()).unwrap();
            release_rx
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(3))
                .unwrap();
            return Ok(
                json!({"items":[{"id":"test-account","authenticated":true,"connection":"online"}]}),
            );
        }
        anyhow::ensure!(
            name == "catalog",
            "Unexpected submission while closing: {name}"
        );
        bail!("Synthetic slow read ended");
    });
    let (connection, session) = start(Settings {
        backend,
        state_file: state_file.clone(),
    })
    .unwrap();
    entered_rx.recv_timeout(Duration::from_secs(3)).unwrap();
    connection
        .commands
        .send(Command::Draft {
            thread: "queued".into(),
            text: "queued edit".into(),
        })
        .unwrap();
    connection
        .commands
        .send(Command::Send {
            thread: "queued".into(),
            text: "do not send".into(),
            key: "queued-send".into(),
            created_at: None,
        })
        .unwrap();
    connection
        .drafts
        .push(crate::drafts::Update::Text {
            thread: "chat".into(),
            text: "last edit".into(),
        })
        .unwrap();
    session
        .stopped
        .store(true, std::sync::atomic::Ordering::Release);
    release_tx.send(()).unwrap();
    drop(session);
    assert_eq!(
        ClientState::load(&state_file).unwrap().drafts["chat"],
        "last edit"
    );
    let state = ClientState::load(&state_file).unwrap();
    assert_eq!(state.drafts["queued"], "queued edit");
    assert!(state.outbox.is_empty());
    assert!(connection.commands.send(Command::Refresh).is_err());
    // The state lease must be released before the embedded engine is stopped.
    let _lease = crate::state::lease(&state_file).unwrap();
}

#[test]
fn video_send_persists_uploaded_source_and_follows_job_without_clearing_draft() {
    let content = SendContent::Video {
        reply: None,
        source_id: "owned-source".into(),
        filename: "holiday.mp4".into(),
        quality: crate::model::VideoSendQuality::Original,
        local_path: None,
    };
    let (mut worker, directory) = submission_content(
        Some(r#"{"id":"photo-job","state":"queued"}"#),
        content.clone(),
    );
    let persisted = ClientState::load(&worker.settings.state_file).unwrap();
    assert_eq!(persisted.outbox[0].content, content);
    let (backend, peer) = scripted_backend(vec![(
        call!("job", {"id":"photo-job"}),
        200,
        json!({"state":"accepted","serverMessageId":"photo-server-id","result":{"messageIds":["photo-history"]}}),
    )]);
    worker.view.local = persisted;
    worker.backend = Some(backend);
    worker.recover().unwrap();
    assert_eq!(worker.view.local.outbox[0].stage, SendStage::Accepted);
    assert_eq!(
        worker.view.local.outbox[0].message_id.as_deref(),
        Some("photo-history")
    );
    assert_eq!(worker.view.local.drafts["test-chat"], "hello");
    peer.join().unwrap();
    fs::remove_dir_all(directory).unwrap();
}

fn cached_message(id: &str) -> Message {
    serde_json::from_value(json!({"id":id,"body":id,"type":1})).unwrap()
}

#[test]
fn switching_back_restores_loaded_history_and_cursor_before_refresh() {
    let (mut worker, directory) = submission(Some(r#"{"state":"accepted"}"#));
    worker.view.local.outbox.clear();
    worker.view.selected = Some("first".into());
    let loaded = Arc::new(vec![cached_message("old"), cached_message("recent")]);
    worker.view.messages = loaded.clone();
    worker.cursor = Some("older-first".into());
    let (backend, peer) = scripted_backend(vec![(
        call!("catalog", {"kind":"messages","subject":"second","limit":50}),
        200,
        json!({"items":[{"id":"second-message","type":1}]}),
    )]);
    worker.backend = Some(backend);
    worker.select("second".into()).unwrap();
    let (wake, _rx) = mpsc::sync_channel(2);
    worker.reader = Some(foreground::Reader::start(wake).unwrap());
    worker.select("first".into()).unwrap();
    assert!(Arc::ptr_eq(&loaded, &worker.view.messages));
    assert_eq!(worker.cursor.as_deref(), Some("older-first"));
    assert!(worker.view.older);
    assert!(worker.dirty.contains("first"));
    // Selecting the active conversation is a no-op, without another fetch.
    worker.select("first".into()).unwrap();
    assert_eq!(worker.history.len(), 1);
    assert_eq!(worker.history[0].thread, "second");
    peer.join().unwrap();
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn history_cache_evicts_least_recently_visited_and_obeys_message_budget() {
    let (mut worker, directory) = submission(Some(r#"{"state":"accepted"}"#));
    for index in 0..59 {
        worker.view.selected = Some(index.to_string());
        worker.cache_current();
    }
    assert_eq!(worker.history.len(), HISTORY_CONVERSATIONS - 1);
    assert_eq!(worker.history.front().unwrap().thread, "10");
    worker.view.selected = Some("59".into());
    // Restoring an entry promotes it; the former active entry becomes newest.
    let (wake, _rx) = mpsc::sync_channel(2);
    worker.reader = Some(foreground::Reader::start(wake).unwrap());
    worker.select("10".into()).unwrap();
    assert_eq!(worker.history.front().unwrap().thread, "11");
    assert_eq!(worker.history.back().unwrap().thread, "59");
    worker.view.messages = Arc::new(vec![cached_message("large"); HISTORY_MESSAGES + 1]);
    worker.cache_current();
    assert!(worker.history.is_empty());
    assert_eq!(worker.view.messages.len(), HISTORY_MESSAGES + 1);
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn refreshing_cached_history_bridges_new_pages_and_preserves_older_pagination() {
    let (mut worker, directory) = submission(Some(r#"{"state":"accepted"}"#));
    worker.view.local.outbox.clear();
    worker.view.selected = Some("test-chat".into());
    worker.view.messages = Arc::new(vec![cached_message("a"), cached_message("b")]);
    worker.cursor = Some("older-than-a".into());
    let (backend, peer) = scripted_backend(vec![
        (
            call!("catalog", {"kind":"messages","subject":"test-chat","cursor":null}),
            200,
            json!({"items":[{"id":"d","type":1}],"nextCursor":"gap"}),
        ),
        (
            call!("catalog", {"kind":"messages","subject":"test-chat","cursor":"gap"}),
            200,
            json!({"items":[{"id":"c","type":1},{"id":"b","body":"updated","type":1}],"nextCursor":"unused"}),
        ),
    ]);
    worker.backend = Some(backend);
    worker.latest(false).unwrap();
    assert_eq!(
        worker
            .view
            .messages
            .iter()
            .map(|m| m.id.as_str())
            .collect::<Vec<_>>(),
        vec!["a", "b", "c", "d"]
    );
    assert_eq!(worker.view.messages[1].body, "updated");
    assert_eq!(worker.cursor.as_deref(), Some("older-than-a"));
    peer.join().unwrap();
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn failed_background_refresh_keeps_cached_history_and_cursor() {
    let (mut worker, directory) = submission(Some(r#"{"state":"accepted"}"#));
    worker.view.selected = Some("test-chat".into());
    let loaded = Arc::new(vec![cached_message("saved")]);
    worker.view.messages = loaded.clone();
    worker.cursor = Some("saved-cursor".into());
    let (backend, peer) = scripted_backend(vec![(
        call!("catalog", {"kind":"messages"}),
        503,
        json!({"error":{"code":"unavailable"}}),
    )]);
    worker.backend = Some(backend);
    assert!(worker.latest(false).is_err());
    assert!(Arc::ptr_eq(&loaded, &worker.view.messages));
    assert_eq!(worker.cursor.as_deref(), Some("saved-cursor"));
    peer.join().unwrap();
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn events_update_recalled_messages_in_inactive_history() {
    let (mut worker, directory) = submission(Some(r#"{"state":"accepted"}"#));
    worker.view.local.outbox.clear();
    worker.initialized = true;
    worker.history.push_back(CachedHistory {
        thread: "inactive".into(),
        messages: Arc::new(vec![cached_message("recalled")]),
        cursor: None,
    });
    let (backend, peer) = scripted_backend(vec![
        (
            call!("accounts", {}),
            200,
            json!({"items":[{"id":"test-account","authenticated":true,"connection":"online"}]}),
        ),
        (
            call!("catalog", {"kind":"threads"}),
            200,
            json!({"items":[]}),
        ),
        (
            call!("events", {}),
            200,
            json!({"items":[{"data":{"messageId":"recalled"}}],"nextCursor":"event-next"}),
        ),
        (
            call!("message", {"id":"recalled"}),
            200,
            json!({"id":"recalled","type":1,"body":"","recall":{"state":"recalled"}}),
        ),
    ]);
    worker.backend = Some(backend);
    worker.poll().unwrap();
    assert!(worker.history[0].messages[0].recall.is_some());
    assert!(worker.history[0].messages[0].body.is_empty());
    peer.join().unwrap();
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn notification_commit_summary_race_retries_after_failure_without_losing_or_replaying_the_notice() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let (mut worker, directory) = submission(Some(r#"{"state":"accepted"}"#));
    worker.view.local.outbox.clear();
    worker.view.selected = None;
    worker.initialized = true;
    worker.events = Some("baseline".into());
    worker
        .notification_events
        .observe("test-account", false, &[]);
    let summaries = Arc::new(AtomicUsize::new(0));
    let count = summaries.clone();
    worker.backend = Some(Backend::stub(move |name, args| match name {
        "accounts" => {
            Ok(json!({"items":[{"id":"test-account","authenticated":true,"connection":"online"}]}))
        }
        "catalog" => {
            assert_eq!(args["kind"], "threads");
            match count.fetch_add(1, Ordering::SeqCst) {
                0 => Ok(json!({"items":[{"id":"chat","unreadCount":0}]})),
                1 => anyhow::bail!("summary refresh failed"),
                _ => Ok(
                    json!({"items":[{"id":"chat","unreadCount":1,"lastMessage":{"id":"new","direction":"incoming","text":"Hello"}}]}),
                ),
            }
        }
        "events" => Ok(
            json!({"items":[{"kind":"message.committed","data":{"direction":"incoming","origin":"live","threadId":"chat","messageId":"new"}}],"nextCursor":"next"}),
        ),
        _ => panic!("notifications must not fetch individual messages: {name}"),
    }));
    assert!(worker.poll().is_err());
    assert!(worker.view.notices.is_empty());
    assert_eq!(worker.events.as_deref(), Some("baseline"));
    worker.poll().unwrap();
    assert_eq!(worker.view.notices.len(), 1);
    assert_eq!(worker.view.notices[0].message, "new");
    assert_eq!(worker.view.chats[0].unread_count, 1);
    assert_eq!(worker.events.as_deref(), Some("next"));
    assert_eq!(summaries.load(Ordering::SeqCst), 3);
    worker.poll().unwrap();
    assert_eq!(worker.view.notices.len(), 1);
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn previously_empty_conversation_acquires_pagination_when_messages_arrive() {
    let (mut worker, directory) = submission(Some(r#"{"state":"accepted"}"#));
    worker.view.local.outbox.clear();
    worker.view.selected = Some("empty".into());
    let (backend, peer) = scripted_backend(vec![(
        call!("catalog", {"kind":"messages","subject":"empty"}),
        200,
        json!({"items":[{"id":"arrived","type":1}],"nextCursor":"older-arrivals"}),
    )]);
    worker.backend = Some(backend);
    worker.latest(false).unwrap();
    assert_eq!(worker.cursor.as_deref(), Some("older-arrivals"));
    assert!(worker.view.older);
    peer.join().unwrap();
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn ui_can_switch_cached_conversations_before_worker_processes_commands() {
    let (mut worker, directory) = submission(Some(r#"{"state":"accepted"}"#));
    let first = Arc::new(vec![cached_message("first-message")]);
    let second = Arc::new(vec![cached_message("second-message")]);
    worker.view.selected = Some("first".into());
    worker.view.messages = first.clone();
    worker.history.push_back(CachedHistory {
        thread: "second".into(),
        messages: second.clone(),
        cursor: Some("second-older".into()),
    });
    worker.snapshot_history();
    let mut displayed = worker.view.clone();
    assert!(displayed.select_cached("second"));
    assert_eq!(displayed.selected.as_deref(), Some("second"));
    assert!(Arc::ptr_eq(&displayed.messages, &second));
    assert!(displayed.older);
    // Rapidly returning to the worker's still-active conversation is cached, too.
    assert!(displayed.select_cached("first"));
    assert!(Arc::ptr_eq(&displayed.messages, &first));
    assert_eq!(worker.view.selected.as_deref(), Some("first"));
    assert!(!displayed.select_cached("never-loaded"));
    assert_eq!(displayed.selected.as_deref(), Some("first"));
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn queued_snapshots_do_not_replace_a_displayed_cache_hit_with_loading() {
    let (mut worker, directory) = submission(Some(r#"{"state":"accepted"}"#));
    worker.view.selected = Some("first".into());
    let cached = Arc::new(vec![cached_message("cached")]);
    worker.history.push_back(CachedHistory {
        thread: "second".into(),
        messages: cached.clone(),
        cursor: None,
    });
    // A snapshot can have been queued before the target entered the cache.
    let mut queued = worker.view.clone();
    worker.snapshot_history();
    let mut displayed = worker.view.clone();
    assert!(displayed.select_cached("second"));
    displayed.incoming_arrivals = 7;
    queued.retain_selection("second", &displayed);
    assert_eq!(queued.selected.as_deref(), Some("second"));
    assert!(Arc::ptr_eq(&queued.messages, &cached));
    assert_eq!(queued.incoming_arrivals, 7);
    let mut cached_snapshot = worker.view.clone();
    cached_snapshot.retain_selection("second", &displayed);
    assert_eq!(cached_snapshot.incoming_arrivals, 7);
    // Fresh worker data still replaces the cached copy normally.
    worker.view.selected = Some("second".into());
    worker.view.messages = Arc::new(vec![cached_message("fresh")]);
    worker.view.incoming_arrivals = 8;
    let mut fresh = worker.view.clone();
    fresh.retain_selection("second", &queued);
    assert_eq!(fresh.messages[0].id, "fresh");
    assert_eq!(fresh.incoming_arrivals, 8);
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn queued_snapshots_use_updated_inactive_history_and_respect_account_changes() {
    let (mut worker, directory) = submission(Some(r#"{"state":"accepted"}"#));
    let previous = worker.view.clone();
    worker.view.selected = Some("first".into());
    worker.history.push_back(CachedHistory {
        thread: "second".into(),
        messages: Arc::new(vec![cached_message("updated")]),
        cursor: None,
    });
    worker.snapshot_history();
    let mut queued = worker.view.clone();
    queued.retain_selection("second", &previous);
    assert_eq!(queued.selected.as_deref(), Some("second"));
    assert_eq!(queued.messages[0].id, "updated");
    let mut other_account = Snapshot::default();
    other_account.retain_selection("second", &queued);
    assert!(other_account.selected.is_none());
    assert!(other_account.messages.is_empty());
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn automatic_login_waits_for_reconnection_then_starts_if_disconnected() {
    let (mut worker, directory) = submission(None);
    worker.automatic_login_started = false;
    let operation = json!({"id":"automatic-login","accountId":"test-account","kind":"login","state":"resuming","result":{}});
    let (backend, script) = scripted_backend(vec![
        (
            call!("accounts", {}),
            200,
            json!({"items":[{"id":"test-account","authenticated":false,"connection":"reconnecting"}]}),
        ),
        (
            call!("accounts", {}),
            200,
            json!({"items":[{"id":"test-account","authenticated":false,"connection":"reconnecting"}]}),
        ),
        (
            call!("accounts", {}),
            200,
            json!({"items":[{"id":"test-account","authenticated":false,"connection":"disconnected"}]}),
        ),
        (call!("login", {"qr":false}), 200, operation.clone()),
        (call!("operation", {"id":"automatic-login"}), 200, operation),
    ]);
    worker.backend = Some(backend);
    for _ in 0..2 {
        worker.poll().unwrap();
        assert!(!worker.automatic_login_started);
        assert!(worker.view.local.login.is_none());
        assert_eq!(
            worker.view.account.as_ref().unwrap().connection,
            "reconnecting"
        );
    }
    worker.poll().unwrap();
    assert!(worker.automatic_login_started);
    assert!(
        worker
            .view
            .local
            .login
            .as_ref()
            .unwrap()
            .operation
            .is_some()
    );
    script.join().unwrap();
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn automatic_login_contention_retries_the_original_request_without_a_poll_error() {
    let (mut worker, directory) = submission(None);
    worker.automatic_login_started = false;
    let account =
        json!({"items":[{"id":"test-account","authenticated":false,"connection":"disconnected"}]});
    let operation = json!({"id":"automatic-login","accountId":"test-account","kind":"login","state":"resuming","result":{}});
    let (backend, script) = scripted_backend(vec![
        (call!("accounts", {}), 200, account.clone()),
        (
            call!("login", {"qr":false}),
            409,
            json!({"error":{"code":"operation_in_progress"}}),
        ),
    ]);
    worker.backend = Some(backend);
    worker.poll().unwrap();
    assert!(!worker.automatic_login_started);
    let attempt = worker.view.local.login.clone().unwrap();
    assert!(attempt.operation.is_none());
    script.join().unwrap();
    let (backend, script) = scripted_backend(vec![
        (call!("accounts", {}), 200, account),
        (
            call!("login", {"qr":false,"key":attempt.key}),
            200,
            operation.clone(),
        ),
        (call!("operation", {"id":"automatic-login"}), 200, operation),
    ]);
    worker.backend = Some(backend);
    worker.poll().unwrap();
    assert!(worker.automatic_login_started);
    script.join().unwrap();
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn automatic_login_is_admitted_once_and_network_failure_does_not_force_qr() {
    let (mut worker, directory) = submission(Some(r#"{"state":"accepted"}"#));
    worker.view.account.as_mut().unwrap().authenticated = false;
    worker.automatic_login_started = false;
    let (backend, script) = scripted_backend(vec![(
        call!("login", {"qr":false}),
        503,
        json!({"error":{"code":"network_unavailable"}}),
    )]);
    worker.backend = Some(backend);
    assert!(worker.sign_in_automatically().is_err());
    let attempt = worker.view.local.login.clone().unwrap();
    assert!(!attempt.qr);
    assert!(attempt.operation.is_none());
    worker.sign_in_automatically().unwrap();
    assert_eq!(worker.view.local.login.as_ref().unwrap().key, attempt.key);
    script.join().unwrap();
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn empty_store_creates_its_account_and_starts_login_without_a_ui_command() {
    let (mut worker, directory) = submission(Some(r#"{"state":"accepted"}"#));
    worker.view.local.account = Some("test-account".into());
    worker.automatic_login_started = false;
    let operation = json!({"id":"automatic-login","accountId":"test-account","kind":"login","state":"resuming","result":{}});
    let (backend, script) = scripted_backend(vec![
        (call!("accounts", {}), 200, json!({"items":[]})),
        (call!("create_account", {}), 200, Value::Null),
        (
            call!("accounts", {}),
            200,
            json!({"items":[{"id":"test-account","authenticated":false,"connection":"disconnected"}]}),
        ),
        (call!("login", {"qr":false}), 200, operation.clone()),
        (
            call!("operation", {"id":"automatic-login"}),
            200,
            operation.clone(),
        ),
        (
            call!("accounts", {}),
            200,
            json!({"items":[{"id":"test-account","authenticated":false,"connection":"disconnected"}]}),
        ),
        (call!("operation", {"id":"automatic-login"}), 200, operation),
    ]);
    worker.backend = Some(backend);
    worker.poll().unwrap();
    worker.poll().unwrap();
    assert!(!worker.view.needs_profile);
    assert_eq!(
        worker.view.login.operation.as_ref().unwrap().state,
        "resuming"
    );
    assert!(
        ClientState::load(&worker.settings.state_file)
            .unwrap()
            .login
            .is_some()
    );
    script.join().unwrap();
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn deferred_backend_initialization_does_not_block_the_caller_and_reports_failure() {
    let (release, wait) = mpsc::channel();
    let (connection, session) = start_with(move || {
        wait.recv().unwrap();
        Err::<(Settings, ()), _>(anyhow::anyhow!("initialization failed"))
    })
    .unwrap();
    assert!(matches!(
        connection.updates.try_recv(),
        Err(mpsc::TryRecvError::Empty)
    ));
    release.send(()).unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let snapshot = runtime.block_on(async {
        tokio::time::timeout(Duration::from_secs(5), connection.updates.recv())
            .await
            .unwrap()
            .unwrap()
    });
    assert!(snapshot.error.unwrap().contains("initialization failed"));
    drop(session);
}

#[test]
fn qr_conversion_is_cached_per_generation_with_png_fallback_and_stale_code_cleanup() {
    use image::{GrayImage, ImageFormat, Luma};
    use qrcodegen::{QrCode, QrCodeEcc};
    let (mut worker, directory) = submission(Some(r#"{"state":"accepted"}"#));
    worker.view.local.login = Some(crate::login::Attempt {
        account: "test-account".into(),
        key: "test-login".into(),
        qr: true,
        operation: Some("qr-login".into()),
    });
    let code = QrCode::encode_text("dummy-login-payload", QrCodeEcc::High).unwrap();
    let edge = (code.size() + 8) * 6;
    let valid = GrayImage::from_fn(edge as u32, edge as u32, |x, y| {
        Luma([if code.get_module(x as i32 / 6 - 4, y as i32 / 6 - 4) {
            0
        } else {
            255
        }])
    });
    let blank = GrayImage::from_pixel(64, 64, Luma([255]));
    let png = |image: GrayImage| {
        let mut bytes = std::io::Cursor::new(Vec::new());
        image.write_to(&mut bytes, ImageFormat::Png).unwrap();
        serde_json::to_value(bytes.into_inner()).unwrap()
    };
    let operation = |state: &str, generation: u64| json!({"id":"qr-login","accountId":"test-account","kind":"login","state":state,"result":{"qrGeneration":generation,"qrAvailable":true}});
    let (backend, script) = scripted_backend(vec![
        (
            call!("operation", {"id":"qr-login"}),
            200,
            operation("awaiting_scan", 1),
        ),
        (
            call!("qr", {"id":"qr-login","generation":1}),
            200,
            png(blank),
        ),
        (
            call!("operation", {"id":"qr-login"}),
            200,
            operation("awaiting_scan", 1),
        ),
        (
            call!("operation", {"id":"qr-login"}),
            200,
            operation("awaiting_scan", 2),
        ),
        (
            call!("qr", {"id":"qr-login","generation":2}),
            200,
            png(valid),
        ),
        (
            call!("operation", {"id":"qr-login"}),
            200,
            operation("awaiting_scan", 2),
        ),
        (
            call!("operation", {"id":"qr-login"}),
            200,
            operation("awaiting_scan", 3),
        ),
        (
            call!("qr", {"id":"qr-login","generation":3}),
            503,
            json!({"error":{"code":"unavailable"}}),
        ),
        (
            call!("operation", {"id":"qr-login"}),
            200,
            operation("awaiting_approval", 3),
        ),
        (
            call!("operation", {"id":"qr-login"}),
            200,
            operation("expired", 2),
        ),
    ]);
    worker.backend = Some(backend);
    worker.poll_login().unwrap();
    assert!(worker.view.login.qr_matrix.is_none());
    let fallback = worker.view.login.qr.clone().expect("fallback PNG retained");
    worker.poll_login().unwrap();
    assert!(Arc::ptr_eq(
        &fallback,
        worker.view.login.qr.as_ref().unwrap()
    ));
    worker.poll_login().unwrap();
    let native = worker
        .view
        .login
        .qr_matrix
        .clone()
        .expect("native QR prepared");
    assert_eq!(worker.view.login.generation, Some(2));
    worker.poll_login().unwrap();
    assert!(Arc::ptr_eq(
        &native,
        worker.view.login.qr_matrix.as_ref().unwrap()
    ));
    assert!(worker.poll_login().is_err());
    assert!(worker.view.login.qr_matrix.is_none());
    assert!(worker.view.login.qr.is_none());
    worker.poll_login().unwrap();
    assert!(worker.view.login.qr_matrix.is_none());
    assert!(worker.view.login.qr.is_none());
    worker.poll_login().unwrap();
    assert!(worker.view.login.qr_matrix.is_none());
    assert!(worker.view.local.login.is_none());
    script.join().unwrap();
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn clipboard_photo_is_journaled_before_upload_and_retained_through_restart_and_retry() {
    let (mut worker, directory) = submission(None);
    worker.view.local.outbox.clear();
    let staged = crate::attachments::StagedImage::from_bytes_in(
        &crate::attachments::tests::clipboard_png(),
        &directory,
    )
    .unwrap();
    let path = staged.path().to_owned();
    let inspected = worker.settings.state_file.clone();
    let owned_path = path.clone();
    worker.backend = Some(Backend::stub(move |name, _| {
        assert_eq!(name, "upload_image");
        let journal = ClientState::load(&inspected).unwrap();
        assert_eq!(journal.outbox[0].staged_image.as_ref(), Some(&owned_path));
        assert!(matches!(journal.outbox[0].stage, SendStage::Failed(_)));
        bail!("upload interrupted")
    }));
    let timestamp = Some("2026-12-01T23:59:59Z".to_owned());
    worker
        .command(Command::SendClipboardImage {
            reply: Some(crate::replies::Draft {
                reference: crate::replies::Reference {
                    message_id: "source".into(),
                    server_id: "123".into(),
                },
                sender: "Sender".into(),
                preview: "Original".into(),
            }),
            thread: "test-chat".into(),
            image: staged,
            key: "photo-key".into(),
            created_at: timestamp.clone(),
        })
        .unwrap();
    assert!(path.exists());
    worker.view.local = ClientState::load(&worker.settings.state_file).unwrap();
    assert_eq!(worker.view.local.outbox[0].created_at, timestamp);
    let inspected = worker.settings.state_file.clone();
    let owned_path = path.clone();
    worker.backend = Some(Backend::stub(move |name, args| {
        assert!(owned_path.exists());
        let journal = ClientState::load(&inspected).unwrap();
        assert!(journal.outbox[0].dismissed);
        match name {
            "upload_image" => Ok(json!({"id":"uploaded-photo"})),
            "send" => {
                assert_eq!(args["key"], "retry-photo");
                assert_eq!(
                    args["body"]["quote"],
                    json!({"messageId":"source","serverId":"123"})
                );
                assert!(
                    matches!(&journal.outbox[1].content, SendContent::Image { source_id, .. } if source_id == "uploaded-photo")
                );
                Ok(json!({"state":"accepted","localMessageId":"photo-message"}))
            }
            // Post-send history refresh is optional and cannot change acceptance.
            _ => bail!("no history fixture"),
        }
    }));
    worker
        .retry_send("photo-key", "retry-photo".into(), timestamp.clone())
        .unwrap();
    assert_eq!(worker.view.local.outbox[1].created_at, timestamp);
    assert_eq!(worker.view.local.outbox[1].stage, SendStage::Accepted);
    assert!(!path.exists());
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn staged_cleanup_preserves_uncertain_consumers_and_external_files() {
    let (mut worker, directory) = submission(None);
    worker.view.local.outbox.clear();
    let external = directory.join("picked.png");
    fs::write(&external, b"external").unwrap();
    let staged = crate::attachments::StagedImage::from_bytes_in(
        &crate::attachments::tests::clipboard_png(),
        &directory,
    )
    .unwrap();
    let path = staged.path().to_owned();
    staged.retain_for_recovery();
    worker
        .view
        .local
        .begin_content_at(
            "test-account",
            "test-chat",
            SendContent::Image {
                reply: None,
                source_id: "uploaded".into(),
                filename: "screenshot.png".into(),
                local_path: Some(path.clone()),
            },
            "owned".into(),
            None,
        )
        .unwrap();
    worker.view.local.outbox[0].staged_image = Some(path.clone());
    worker
        .view
        .local
        .resolve("owned", SendStage::Uncertain("unknown".into()));
    worker.view.local.dismiss_unsent("owned").unwrap();
    worker.save().unwrap();
    assert!(path.exists());
    worker.view.local.resolve("owned", SendStage::Accepted);
    worker.save().unwrap();
    assert!(!path.exists());
    assert!(external.exists());
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn clipboard_save_failure_prevents_upload_and_keeps_bytes_until_dismissed() {
    let (mut worker, directory) = submission(None);
    worker.view.local.outbox.clear();
    let image = crate::attachments::StagedImage::from_bytes_in(
        &crate::attachments::tests::clipboard_png(),
        &directory,
    )
    .unwrap();
    let path = image.path().to_owned();
    let state_file = worker.settings.state_file.clone();
    let blocked = directory.join("blocked");
    fs::write(&blocked, b"not a directory").unwrap();
    worker.settings.state_file = blocked.join("client.json");
    worker.backend = Some(Backend::stub(|_, _| {
        panic!("must not upload before journaling")
    }));
    assert!(
        worker
            .command(Command::SendClipboardImage {
                reply: None,
                thread: "test-chat".into(),
                image,
                key: "photo".into(),
                created_at: None,
            })
            .is_err()
    );
    assert!(path.exists());
    assert!(worker.view.persistence_error.is_some());
    worker.settings.state_file = state_file;
    worker.save().unwrap();
    assert_eq!(
        ClientState::load(&worker.settings.state_file)
            .unwrap()
            .outbox[0]
            .staged_image
            .as_ref(),
        Some(&path)
    );
    worker.view.local.dismiss_unsent("photo").unwrap();
    worker.save().unwrap();
    assert!(!path.exists());
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn confirmed_media_export_survives_conversation_switch_and_finishes_in_snapshot() {
    use crate::stickers::{
        ImageTarget,
        save::{Original, Phase, Save},
    };
    use std::{io::Write, sync::atomic::AtomicBool};
    let (mut worker, directory) = submission(Some(r#"{"state":"accepted"}"#));
    let output = directory.join("received.wxgf");
    let mut file = tempfile::NamedTempFile::new().unwrap();
    file.write_all(b"original media").unwrap();
    let artifact = Arc::new(Original {
        file,
        filename: "received.wxgf".into(),
    });
    worker.view.selected = Some("another-chat".into());
    worker.view.media_save = Some(Save {
        id: "export".into(),
        key: ImageKey {
            account: "test-account".into(),
            target: ImageTarget::Photo {
                message: "message".into(),
                expanded: true,
            },
            animated: false,
        },
        thread: "test-chat".into(),
        phase: Phase::Choosing(artifact),
    });
    let (reply, replies) = mpsc::sync_channel(8);
    worker.media = Some(stickers::Pool::new(reply, Arc::new(AtomicBool::new(false))).unwrap());
    worker
        .command(Command::SaveTo {
            id: "export".into(),
            path: output.clone(),
        })
        .unwrap();
    assert!(matches!(
        worker.view.media_save.as_ref().unwrap().phase,
        Phase::Saving
    ));
    worker
        .command(replies.recv_timeout(Duration::from_secs(5)).unwrap())
        .unwrap();
    assert!(
        matches!(&worker.view.media_save.as_ref().unwrap().phase, Phase::Saved(path) if path == &output)
    );
    assert_eq!(fs::read(output).unwrap(), b"original media");
    worker.media.take();
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn sticker_tabs_survive_loading_and_only_latest_selection_is_loaded() {
    let (mut worker, directory) = submission(None);
    let tabs = Arc::new(vec![
        stickers::Collection {
            id: "saved".into(),
            title: "Saved".into(),
            pack_id: None,
        },
        stickers::Collection {
            id: "other".into(),
            title: "Other".into(),
            pack_id: Some("pack".into()),
        },
    ]);
    worker.view.stickers = Library::Ready {
        collections: tabs.clone(),
        collection: "saved".into(),
        items: Arc::new(vec![]),
    };
    let (started, starts) = mpsc::sync_channel(1);
    let (release, released) = mpsc::sync_channel(1);
    let released = std::sync::Mutex::new(released);
    let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
    let observed = calls.clone();
    worker.backend = Some(Backend::stub(move |name, args| {
        assert_eq!(name, "sticker_items");
        let mut calls = observed.lock().unwrap();
        calls.push(args["pack"].clone());
        if calls.len() == 1 {
            started.send(()).unwrap();
            released
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
            bail!("obsolete request failed");
        }
        Ok(json!({"items": []}))
    }));
    let (wake, ready) = mpsc::sync_channel(2);
    worker.collection_loader = media::CollectionLoader::new(wake);
    worker.sticker_collection("other".into()).unwrap();
    starts.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(worker.view.stickers.collections().len(), 2);
    worker.sticker_collection("other".into()).unwrap();
    worker.sticker_collection("saved".into()).unwrap();
    assert_eq!(worker.view.stickers.collections().len(), 2);
    release.send(()).unwrap();
    for _ in 0..2 {
        assert!(matches!(
            ready.recv_timeout(Duration::from_secs(5)).unwrap(),
            Command::CollectionReady
        ));
        worker.finish_collection();
    }
    assert_eq!(worker.view.stickers.collection(), Some("saved"));
    assert!(matches!(worker.view.stickers, Library::Ready { .. }));
    assert_eq!(
        calls.lock().unwrap().len(),
        2,
        "intermediate selection must be skipped"
    );
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn idle_worker_has_no_refresh_deadline() {
    let (mut worker, directory) = submission(Some(r#"{"state":"accepted"}"#));
    worker.view.error = None;
    worker.initialized = true;
    worker.events = Some("42".into());
    worker.view.local.outbox.clear();
    assert_eq!(worker.retry_delay(), None);
    worker.view.error = Some("offline".into());
    assert_eq!(worker.retry_delay(), Some(Duration::from_secs(5)));
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn stream_hint_drains_bursts_without_reloading_unaffected_history_or_summaries() {
    let (mut worker, directory) = submission(Some(r#"{"state":"accepted"}"#));
    worker.view.error = None;
    worker.initialized = true;
    worker.events = Some("42".into());
    worker.view.local.outbox.clear();
    worker.view.selected = Some("test-chat".into());
    let (backend, peer) = scripted_backend(vec![
        (
            call!("accounts", {}),
            200,
            json!({"items":[{"id":"test-account","authenticated":true,"connection":"online"}]}),
        ),
        (
            call!("events", {"after":"42"}),
            200,
            json!({"items":vec![json!({"kind":"diagnostic","data":{}});100],"nextCursor":"142"}),
        ),
        (
            call!("events", {"after":"142"}),
            200,
            json!({"items":[{"kind":"diagnostic","data":{}}],"nextCursor":"143"}),
        ),
    ]);
    worker.backend = Some(backend);
    worker.poll_mode(false).unwrap();
    assert_eq!(worker.events.as_deref(), Some("143"));
    assert_eq!(worker.retry_delay(), None);
    peer.join().unwrap();
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn streamed_recalls_remove_deleted_rows_and_retry_failed_canonical_reads() {
    for removed in [false, true] {
        let (mut worker, directory) = submission(Some(r#"{"state":"accepted"}"#));
        worker.initialized = true;
        worker.events = Some("42".into());
        worker.view.local.outbox.clear();
        worker.history.push_back(CachedHistory {
            thread: "inactive".into(),
            messages: Arc::new(vec![cached_message("recalled")]),
            cursor: None,
        });
        let mut script = vec![
            (
                call!("accounts", {}),
                200,
                json!({"items":[{"id":"test-account","authenticated":true,"connection":"online"}]}),
            ),
            (
                call!("events", {"after":"42"}),
                200,
                json!({"items":[{"kind":"message.recalled","data":{"threadId":"inactive","messageId":"recalled","removed":removed}}],"nextCursor":"43"}),
            ),
            (
                call!("catalog", {"kind":"threads"}),
                200,
                json!({"items":[]}),
            ),
        ];
        if !removed {
            script.push((
                call!("message", {"id":"recalled"}),
                503,
                json!({"error":{"code":"unavailable"}}),
            ));
        }
        let (backend, peer) = scripted_backend(script);
        worker.backend = Some(backend);
        let result = worker.poll_mode(false);
        if removed {
            result.unwrap();
            assert!(worker.history[0].messages.is_empty());
            assert_eq!(worker.events.as_deref(), Some("43"));
        } else {
            assert!(result.is_err());
            assert_eq!(worker.events.as_deref(), Some("42"));
        }
        peer.join().unwrap();
        fs::remove_dir_all(directory).unwrap();
    }
}

#[test]
fn accepted_sends_outside_loaded_history_do_not_schedule_polling() {
    let (mut worker, directory) = submission(Some(
        r#"{"state":"accepted","localMessageId":"old-message"}"#,
    ));
    worker.view.error = None;
    worker.initialized = true;
    worker.events = Some("42".into());
    worker.view.selected = Some("another-chat".into());
    let accepted = worker.view.local.outbox[0].clone();
    assert_eq!(accepted.stage, SendStage::Accepted);
    assert!(accepted.awaiting_history);
    worker.view.local.outbox = vec![accepted; 100];
    assert_eq!(worker.retry_delay(), None);

    // Missing canonical identities still do not make an accepted send pending.
    for send in &mut worker.view.local.outbox {
        send.message_id = None;
    }
    assert_eq!(worker.retry_delay(), None);

    worker.view.local.outbox[0].stage = SendStage::Pending("receipt".into());
    assert_eq!(worker.operation_delay(), Some(Duration::from_secs(1)));
    assert_eq!(worker.retry_delay(), None);
    worker.view.local.outbox[0].dismissed = true;
    assert_eq!(worker.operation_delay(), None);
    worker.view.local.outbox[0].dismissed = false;
    worker.view.local.outbox[0].account = "another-account".into();
    assert_eq!(worker.operation_delay(), None);
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn authenticated_account_clears_unadmitted_login_without_scheduling_refreshes() {
    let (mut worker, directory) =
        submission(Some(r#"{"state":"accepted","localMessageId":"old"}"#));
    worker.view.error = None;
    worker.initialized = true;
    worker.events = Some("42".into());
    worker.view.local.outbox = vec![worker.view.local.outbox[0].clone(); 100];
    worker.view.local.login = Some(crate::login::Attempt {
        account: "test-account".into(),
        key: "lost-login-admission".into(),
        qr: false,
        operation: None,
    });
    // Even before cleanup, an unadmitted login cannot schedule status polling.
    assert_eq!(worker.retry_delay(), None);
    assert_eq!(worker.operation_delay(), None);
    let (backend, peer) = scripted_backend(vec![
        (
            call!("accounts", {}),
            200,
            json!({"items":[{"id":"test-account","authenticated":true,"connection":"online"}]}),
        ),
        (
            call!("events", {"after":"42"}),
            200,
            json!({"items":[],"nextCursor":"42"}),
        ),
    ]);
    worker.backend = Some(backend);
    worker.poll_mode(false).unwrap();
    assert!(worker.view.local.login.is_none());
    assert!(
        ClientState::load(&worker.settings.state_file)
            .unwrap()
            .login
            .is_none()
    );
    assert_eq!(worker.retry_delay(), None);
    assert_eq!(worker.operation_delay(), None);
    peer.join().unwrap();
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn pending_send_timer_only_reads_its_receipt_and_stops_when_accepted() {
    let (mut worker, directory) = submission(Some(r#"{"id":"receipt","state":"queued"}"#));
    worker.view.error = None;
    worker.initialized = true;
    worker.events = Some("42".into());
    let (backend, peer) = scripted_backend(vec![
        (
            call!("send_by_key", {"key":"retained-key"}),
            200,
            json!({"id":"receipt","state":"queued"}),
        ),
        (
            call!("send_by_key", {"key":"retained-key"}),
            200,
            json!({"id":"receipt","state":"accepted","localMessageId":"new"}),
        ),
    ]);
    worker.backend = Some(backend);
    assert_eq!(worker.retry_delay(), None);
    assert_eq!(worker.operation_delay(), Some(Duration::from_secs(1)));
    assert!(!worker.poll_operations().unwrap());
    assert_eq!(worker.retry_delay(), None);
    assert_eq!(worker.operation_delay(), Some(Duration::from_secs(1)));
    assert!(!worker.poll_operations().unwrap());
    assert_eq!(worker.view.local.outbox[0].stage, SendStage::Accepted);
    assert!(worker.view.local.outbox[0].awaiting_history);
    assert_eq!(worker.retry_delay(), None);
    assert_eq!(worker.operation_delay(), None);
    peer.join().unwrap();
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn admitted_login_timer_only_reads_operation_until_account_refresh_is_needed() {
    let (mut worker, directory) = submission(Some(r#"{"state":"accepted"}"#));
    worker.view.error = None;
    worker.initialized = true;
    worker.events = Some("42".into());
    worker.view.local.outbox.clear();
    worker.view.account.as_mut().unwrap().authenticated = false;
    worker.view.local.login = Some(crate::login::Attempt {
        account: "test-account".into(),
        key: "login-key".into(),
        qr: false,
        operation: Some("login-one".into()),
    });
    let (backend, peer) = scripted_backend(vec![
        (
            call!("operation", {"id":"login-one"}),
            200,
            json!({"id":"login-one","accountId":"test-account","kind":"login","state":"awaiting_approval","result":{}}),
        ),
        (
            call!("operation", {"id":"login-one"}),
            200,
            json!({"id":"login-one","accountId":"test-account","kind":"login","state":"succeeded","result":{}}),
        ),
    ]);
    worker.backend = Some(backend);
    assert_eq!(worker.retry_delay(), None);
    assert_eq!(worker.operation_delay(), Some(Duration::from_secs(1)));
    assert!(!worker.poll_operations().unwrap());
    assert!(worker.poll_operations().unwrap());
    assert!(worker.view.local.login.is_none());
    worker.view.account.as_mut().unwrap().authenticated = true;
    assert_eq!(worker.retry_delay(), None);
    assert_eq!(worker.operation_delay(), None);
    peer.join().unwrap();
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn streamed_message_updates_read_only_affected_projections_and_ignore_replays() {
    let (mut worker, directory) = submission(Some(r#"{"state":"accepted"}"#));
    worker.initialized = true;
    worker.events = Some("42".into());
    worker.view.local.outbox.clear();
    worker.view.selected = Some("test-chat".into());
    let (backend, peer) = scripted_backend(vec![
        (
            call!("catalog", {"kind":"threads"}),
            200,
            json!({"items":[{"id":"test-chat"}]}),
        ),
        (
            call!("catalog", {"kind":"messages","subject":"test-chat"}),
            200,
            json!({"items":[{"id":"new","type":1,"body":"new","direction":"incoming"}]}),
        ),
    ]);
    worker.backend = Some(backend);
    let event = json!({"cursor":"43","kind":"message.updated","data":{"messageId":"new","threadId":"test-chat"}});
    worker.consume_stream(vec![event.clone()]).unwrap();
    assert_eq!(worker.events.as_deref(), Some("43"));
    assert_eq!(worker.view.messages[0].id, "new");
    worker.consume_stream(vec![event]).unwrap();
    worker
        .consume_stream(vec![json!({"cursor":"44","kind":"diagnostic","data":{}})])
        .unwrap();
    assert_eq!(worker.events.as_deref(), Some("44"));
    peer.join().unwrap();
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn failed_stream_application_keeps_checkpoint_for_replay() {
    let (mut worker, directory) = submission(Some(r#"{"state":"accepted"}"#));
    worker.initialized = true;
    worker.events = Some("42".into());
    worker.view.local.outbox.clear();
    let (backend, peer) = scripted_backend(vec![
        (
            call!("catalog", {"kind":"threads"}),
            503,
            json!({"error":{"code":"unavailable"}}),
        ),
        (
            call!("catalog", {"kind":"threads"}),
            200,
            json!({"items":[]}),
        ),
    ]);
    worker.backend = Some(backend);
    let event = json!({"cursor":"43","kind":"thread.updated","data":{"threadId":"test-chat"}});
    assert!(worker.consume_stream(vec![event.clone()]).is_err());
    assert_eq!(worker.events.as_deref(), Some("42"));
    worker.consume_stream(vec![event]).unwrap();
    assert_eq!(worker.events.as_deref(), Some("43"));
    peer.join().unwrap();
    fs::remove_dir_all(directory).unwrap();
}

#[cfg(feature = "simulator")]
mod cache_probe {
    use super::*;
    use crate::backend::Engine;

    fn sample<T>(name: &str, mut read: impl FnMut() -> T) {
        let mut times = Vec::new();
        for _ in 0..31 {
            let start = Instant::now();
            std::hint::black_box(read());
            times.push(start.elapsed());
        }
        times.sort();
        eprintln!(
            "{name} (31 samples) median={:?} p95={:?}",
            times[15], times[29]
        );
    }

    #[test]
    #[ignore = "requires wx-dev v4.13.0 and loopback sockets"]
    fn switch_workload() {
        let engine = Engine::preview(None).unwrap();
        let backend = engine.backend();
        let dir = tempfile::tempdir().unwrap();
        let mut worker = test_worker(backend.clone(), dir.path().join("client.json"));
        worker.view = Snapshot::default();
        let ready = with_reader(&mut worker);
        engine.inbound_preview("sim_daniel", "second conversation".into());
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            worker.poll().unwrap();
            if worker
                .view
                .chats
                .iter()
                .any(|c| c.id == "sim_daniel" && c.last_message.is_some())
            {
                break;
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(100));
        }
        let wait = |worker: &mut Worker| {
            worker.drive_history().unwrap();
            finish_read(worker, &ready);
            assert!(worker.reader.as_ref().unwrap().error.is_none());
        };
        for thread in ["sim_mei", "sim_daniel"] {
            let start = Instant::now();
            let requests = backend.request_count();
            worker.select(thread.into()).unwrap();
            wait(&mut worker);
            assert!(!worker.view.messages.is_empty());
            assert!(worker.history_current(thread));
            eprintln!(
                "cold selection {:?}, requests={}",
                start.elapsed(),
                backend.request_count() - requests
            );
            assert_eq!(backend.request_count() - requests, 1);
        }
        let requests = backend.request_count();
        let account = worker.view.account.as_ref().unwrap().id.clone();
        for n in 0..100 {
            let thread = if n % 2 == 0 { "sim_mei" } else { "sim_daniel" };
            let mut send = crate::state::PendingSend::new(
                &account,
                thread,
                SendContent::Text {
                    text: "prior".into(),
                },
                format!("prior-{n}"),
            );
            send.stage = SendStage::Accepted;
            send.message_id = Some(format!("older-{n}"));
            worker.view.local.outbox.push(send);
        }
        sample(
            "warm switch with snapshot and 100 retained sends, deferred save",
            || {
                let target = if worker.view.selected.as_deref() == Some("sim_mei") {
                    "sim_daniel"
                } else {
                    "sim_mei"
                };
                worker.command(Command::Select(target.into())).unwrap();
                worker.drive_history().unwrap();
                worker.snapshot_history();
                assert!(worker.history_current(target));
            },
        );
        eprintln!(
            "31 warm switches, backend requests={}",
            backend.request_count() - requests
        );
        assert_eq!(backend.request_count(), requests);
        assert!(worker.journal_due.is_some());
        worker.save().unwrap();
        assert!(worker.journal_due.is_none());
        assert_eq!(
            ClientState::load(&worker.settings.state_file)
                .unwrap()
                .selected,
            worker.view.selected
        );
        worker.invalidate_history();
        worker.select("sim_daniel".into()).unwrap();
        assert!(!worker.view.messages.is_empty());
        wait(&mut worker);
        assert_eq!(backend.request_count() - requests, 1);
    }

    #[test]
    #[ignore = "requires wx-dev v4.13.0 and loopback sockets"]
    fn cache_workload() {
        let start = Instant::now();
        let engine = Engine::preview(None).unwrap();
        eprintln!("simulator start including login {:?}", start.elapsed());
        let backend = engine.backend();
        let dir = tempfile::tempdir().unwrap();
        let mut worker = test_worker(backend.clone(), dir.path().join("client.json"));
        worker.view = Snapshot::default();
        worker.view.local.selected = Some("sim_mei".into());
        let ready = with_reader(&mut worker);
        let wait = |worker: &mut Worker| {
            worker.drive_history().unwrap();
            finish_read(worker, &ready);
            assert!(worker.reader.as_ref().unwrap().error.is_none());
        };
        let messages = |cursor| -> Page<Message> {
            backend
                .catalog(
                    "preview",
                    "messages",
                    Some("sim_mei"),
                    CatalogQuery {
                        limit: Some(50),
                        cursor,
                    },
                )
                .unwrap()
        };
        let start = Instant::now();
        let first = messages(None);
        eprintln!(
            "first messages {:?}, count={}",
            start.elapsed(),
            first.items.len()
        );
        sample("small history", || messages(None));
        let start = Instant::now();
        worker.poll().unwrap();
        wait(&mut worker);
        eprintln!("initial worker poll {:?}", start.elapsed());
        assert_eq!(worker.view.messages.len(), first.items.len());
        let original = worker.view.messages.clone();
        let after = worker.events.clone().unwrap();
        for n in 0..205 {
            engine.inbound_preview("sim_mei", format!("probe {n}"));
        }
        let deadline = Instant::now() + Duration::from_secs(90);
        let mut page = loop {
            let p = messages(None);
            if p.items.iter().any(|m| m.body == "probe 204") {
                break p;
            }
            assert!(Instant::now() < deadline, "burst did not sync");
            std::thread::sleep(Duration::from_millis(200));
        };
        let mut ids = std::collections::HashSet::new();
        let mut pages = 0;
        loop {
            pages += 1;
            for m in page.items {
                assert!(ids.insert(m.id));
            }
            let Some(cursor) = page.next_cursor else {
                break;
            };
            page = messages(Some(cursor));
        }
        eprintln!("history pages={pages} distinct={}", ids.len());
        assert_eq!(ids.len(), first.items.len() + 205);
        let start = Instant::now();
        worker.poll_mode(false).unwrap();
        eprintln!("burst event drain before history {:?}", start.elapsed());
        wait(&mut worker);
        eprintln!(
            "burst event drain and history reconciliation {:?}",
            start.elapsed()
        );
        assert_eq!(worker.view.messages.len(), ids.len());
        assert!(worker.view.messages.iter().all(|m| ids.remove(&m.id)));
        assert!(ids.is_empty());
        let expected = worker.view.messages.clone();
        worker.latest(true).unwrap();
        wait(&mut worker);
        let start = Instant::now();
        while worker.view.older {
            worker
                .older(
                    "preview".into(),
                    "sim_mei".into(),
                    worker.view.messages[0].id.clone(),
                    None,
                )
                .unwrap();
            wait(&mut worker);
        }
        eprintln!("scroll through remaining pages {:?}", start.elapsed());
        assert_eq!(worker.view.messages, expected);
        worker.snapshot_history();
        let mut snapshot = worker.view.clone();
        sample("memory restore", || {
            snapshot.selected = None;
            assert!(snapshot.select_cached("sim_mei"));
        });
        sample("warm worker refresh", || {
            worker.latest(false).unwrap();
            wait(&mut worker);
        });
        sample("threads", || {
            backend
                .catalog::<Page<Chat>>(
                    "preview",
                    "threads",
                    None,
                    CatalogQuery {
                        limit: Some(200),
                        cursor: None,
                    },
                )
                .unwrap()
        });
        sample("burst history", || messages(None));
        sample("individual message", || {
            backend
                .message::<Message>("preview", &first.items[0].id)
                .unwrap()
        });
        sample("event replay page", || {
            backend
                .events::<Page<Value>>("preview", Some(&after), 100)
                .unwrap()
        });
        let avatar = backend.avatar("preview", "sim_mei").unwrap();
        sample("warm avatar read", || {
            backend.avatar("preview", "sim_mei").unwrap()
        });
        sample("avatar decode", || {
            crate::stickers::decode(&avatar, false).unwrap()
        });

        // Simulate reopening the original one-message snapshot after more
        // changes than the foreground bridge can cover.
        for n in 205..315 {
            engine.inbound_preview("sim_mei", format!("probe {n}"));
        }
        let deadline = Instant::now() + Duration::from_secs(90);
        while !messages(None).items.iter().any(|m| m.body == "probe 314") {
            assert!(Instant::now() < deadline, "second burst did not sync");
            std::thread::sleep(Duration::from_millis(200));
        }
        worker.view.messages = original;
        worker.cursor = None;
        let start = Instant::now();
        worker.latest(false).unwrap();
        eprintln!("capped foreground dispatch {:?}", start.elapsed());
        wait(&mut worker);
        eprintln!(
            "capped foreground refresh {:?}, loaded={}",
            start.elapsed(),
            worker.view.messages.len()
        );
        assert_eq!(worker.view.messages.len(), 300);
        assert!(worker.view.older);
        assert!(
            !worker
                .view
                .messages
                .iter()
                .any(|m| m.id == first.items[0].id)
        );
        worker
            .older(
                "preview".into(),
                "sim_mei".into(),
                worker.view.messages[0].id.clone(),
                None,
            )
            .unwrap();
        wait(&mut worker);
        assert_eq!(worker.view.messages.len(), 316);
        assert!(!worker.view.older);
        assert_eq!(&worker.view.messages[..expected.len()], expected.as_slice());
    }
}

#[test]
fn startup_replays_events_from_before_catalog_and_ignores_deleted_threads() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, script) = scripted_backend(vec![
        (
            call!("accounts", {}),
            200,
            json!({"items":[{"id":"test-account","authenticated":true,"connection":"online"}]}),
        ),
        (
            call!("events",{"after":null}),
            200,
            json!({"items":[],"nextCursor":"10"}),
        ),
        (
            call!("catalog",{"kind":"threads"}),
            200,
            json!({"items":[],"asOfEventCursor":"11"}),
        ),
        (
            call!("events",{"after":"10"}),
            200,
            json!({"items":[{"kind":"thread.updated","cursor":"11"}],"nextCursor":"11"}),
        ),
        (
            call!("catalog",{"kind":"threads"}),
            200,
            json!({"items":[{"id":"gone","deleted":true,"version":"2"},{"id":"new"}]}),
        ),
    ]);
    let mut worker = test_worker(backend, dir.path().join("client.json"));
    worker.poll().unwrap();
    assert_eq!(worker.events.as_deref(), Some("11"));
    assert_eq!(worker.view.chats.len(), 1);
    assert_eq!(worker.view.chats[0].id, "new");
    script.join().unwrap();
}

#[test]
fn disjoint_history_replaces_both_range_and_cursor_unless_read_is_partial() {
    for partial in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let backend = Backend::stub(move |_, _| {
            Ok(json!({"items":[{"id":"fresh","type":1}],"coverage":{"partial":partial}}))
        });
        let mut worker = test_worker(backend, dir.path().join("client.json"));
        worker.view.selected = Some("test-chat".into());
        worker.view.messages = Arc::new(vec![cached_message("old")]);
        worker.cursor = Some("old-view".into());
        assert_eq!(worker.latest(false).is_err(), partial);
        assert_eq!(worker.view.messages.len(), 1);
        assert_eq!(
            worker.view.messages[0].id,
            if partial { "old" } else { "fresh" }
        );
        assert_eq!(worker.cursor.as_deref(), partial.then_some("old-view"));
    }
}

#[test]
fn expired_view_walks_past_anchor_and_preserves_catalog_order_across_ties() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, script) = scripted_backend(vec![
        (
            call!("catalog",{"cursor":"expired"}),
            409,
            json!({"error":{"code":"pagination_cursor_expired"}}),
        ),
        (
            call!("catalog",{"cursor":null}),
            200,
            json!({"items":[{"id":"z","type":1},{"id":"a","type":1}],"nextCursor":"second"}),
        ),
        (
            call!("catalog",{"cursor":"second"}),
            200,
            json!({"items":[{"id":"removed","deleted":true,"version":"2"},{"id":"x","type":1}],"nextCursor":"third"}),
        ),
        (
            call!("catalog",{"cursor":"third"}),
            200,
            json!({"items":[{"id":"d","type":1},{"id":"b","type":1}],"nextCursor":"fourth"}),
        ),
    ]);
    let mut worker = test_worker(backend, dir.path().join("client.json"));
    worker.view.selected = Some("test-chat".into());
    worker.view.messages = Arc::new(vec![
        cached_message("x"),
        cached_message("removed"),
        cached_message("a"),
    ]);
    worker.cursor = Some("expired".into());
    worker
        .older("test-account".into(), "test-chat".into(), "x".into(), None)
        .unwrap();
    assert_eq!(
        worker
            .view
            .messages
            .iter()
            .map(|m| m.id.as_str())
            .collect::<Vec<_>>(),
        ["b", "d", "x", "a", "z"]
    );
    assert_eq!(worker.cursor.as_deref(), Some("fourth"));
    script.join().unwrap();
}

#[test]
fn catalog_metadata_and_tombstones_survive_deserialization() {
    let page: CatalogPage<Chat> = serde_json::from_value(json!({
        "items":[{"id":"live","deleted":false,"version":"1"},{"id":"gone","deleted":true,"version":"2"}],
        "asOfEventCursor":"37","viewExpiresAt":1234567890,"sourceGeneration":"p2",
        "coverage":{"partial":true},"nextCursor":"older"
    })).unwrap();
    assert!(matches!(&page.items[0],CatalogItem::Resource(chat) if chat.id=="live"));
    assert!(matches!(&page.items[1],CatalogItem::Removed{id,..} if id=="gone"));
    assert!(page.partial());
    assert_eq!(page.as_of_event_cursor.as_deref(), Some("37"));
    assert_eq!(page.view_expires_at, Some(1234567890));
    assert_eq!(page.source_generation.as_deref(), Some("p2"));
    assert_eq!(page.next_cursor.as_deref(), Some("older"));
}

#[test]
fn foreground_bridge_has_a_limit_and_resumes_from_its_own_cursor() {
    let dir = tempfile::tempdir().unwrap();
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = calls.clone();
    let backend = Backend::stub(move |_, args| {
        let n = count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        assert!(n < 6);
        if n > 0 {
            assert_eq!(args["cursor"], n.to_string());
        }
        Ok(json!({"items":[{"id":n.to_string(),"type":1}],"nextCursor":(n+1).to_string()}))
    });
    let mut worker = test_worker(backend, dir.path().join("client.json"));
    worker.view.selected = Some("test-chat".into());
    worker.view.messages = Arc::new(vec![cached_message("stale")]);
    worker.cursor = Some("stale-view".into());
    worker.latest(false).unwrap();
    assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 6);
    assert_eq!(worker.view.messages.len(), 6);
    assert_eq!(worker.view.messages[0].id, "5");
    assert_eq!(worker.cursor.as_deref(), Some("6"));
}

fn with_reader(worker: &mut Worker) -> Receiver<Command> {
    let (wake, ready) = mpsc::sync_channel(4);
    worker.reader = Some(foreground::Reader::start(wake).unwrap());
    ready
}
fn finish_read(worker: &mut Worker, ready: &Receiver<Command>) {
    assert!(matches!(
        ready.recv_timeout(Duration::from_secs(5)).unwrap(),
        Command::HistoryReady
    ));
    worker.drive_history().unwrap();
}

#[test]
fn slow_history_does_not_block_selection_or_cross_conversations() {
    let dir = tempfile::tempdir().unwrap();
    let (started, waiting) = mpsc::channel();
    let (resume, paused) = mpsc::channel();
    let paused = std::sync::Mutex::new(paused);
    let backend = Backend::stub(move |name, args| {
        assert_eq!(name, "catalog");
        assert_eq!(args["kind"], "messages");
        if args["subject"] == "slow" {
            started.send(()).unwrap();
            paused
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
        }
        Ok(json!({"items":[{"id":args["subject"],"type":1}]}))
    });
    let mut worker = test_worker(backend, dir.path().join("client.json"));
    let ready = with_reader(&mut worker);
    worker.select("slow".into()).unwrap();
    worker.drive_history().unwrap();
    waiting.recv_timeout(Duration::from_secs(5)).unwrap();
    worker.select("other".into()).unwrap();
    worker.drive_history().unwrap();
    assert_eq!(worker.view.selected.as_deref(), Some("other"));
    resume.send(()).unwrap();
    finish_read(&mut worker, &ready);
    assert!(worker.view.messages.is_empty());
    finish_read(&mut worker, &ready);
    assert_eq!(worker.view.messages[0].id, "other");
    assert!(worker.dirty.contains("slow"));
    assert!(!worker.dirty.contains("other"));
}

#[test]
fn warm_switch_requires_matching_preview_and_no_intervening_commit() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, script) = scripted_backend(vec![
        (
            call!("catalog",{"kind":"threads"}),
            200,
            json!({"items":[{"id":"a","lastMessage":{"id":"last"}},{"id":"b","lastMessage":{"id":"b1"}}]}),
        ),
        (
            call!("catalog",{"kind":"messages","subject":"a"}),
            200,
            json!({"items":[{"id":"last","type":1},{"id":"late","type":1}]}),
        ),
    ]);
    let mut worker = test_worker(backend, dir.path().join("client.json"));
    worker.initialized = true;
    worker.events = Some("10".into());
    worker.view.selected = Some("a".into());
    worker.view.messages = Arc::new(vec![cached_message("last")]);
    worker.history.push_back(CachedHistory {
        thread: "b".into(),
        messages: Arc::new(vec![cached_message("b1")]),
        cursor: None,
    });
    worker.view.chats = serde_json::from_value(
        json!([{"id":"a","lastMessage":{"id":"last"}},{"id":"b","lastMessage":{"id":"b1"}}]),
    )
    .unwrap();
    let ready = with_reader(&mut worker);
    worker.select("b".into()).unwrap();
    worker.drive_history().unwrap();
    assert!(worker.history_current("b"));
    worker.consume_stream(vec![json!({"cursor":"11","kind":"message.committed","data":{"threadId":"a","messageId":"late","origin":"history"}})]).unwrap();
    worker.select("a".into()).unwrap();
    assert_eq!(worker.view.messages.len(), 1);
    worker.drive_history().unwrap();
    finish_read(&mut worker, &ready);
    assert_eq!(worker.view.messages[0].id, "late");
    assert!(worker.history_current("a"));
    worker.view.chats[0].last_message.as_mut().unwrap().id = Some("new".into());
    assert!(!worker.history_current("a"));
    script.join().unwrap();
}

#[test]
fn edit_burst_refreshes_summary_and_message_once_without_reloading_history() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, script) = scripted_backend(vec![
        (
            call!("catalog",{"kind":"threads"}),
            200,
            json!({"items":[]}),
        ),
        (
            call!("message",{"id":"m"}),
            200,
            json!({"id":"m","type":1,"body":"edited"}),
        ),
    ]);
    let mut worker = test_worker(backend, dir.path().join("client.json"));
    worker.initialized = true;
    worker.events = Some("42".into());
    worker.view.selected = Some("a".into());
    worker.view.messages = Arc::new(vec![cached_message("m")]);
    worker.consume_stream((43..=92).map(|id|json!({"cursor":id.to_string(),"kind":"message.updated","data":{"threadId":"a","messageId":"m"}})).collect()).unwrap();
    assert_eq!(worker.events.as_deref(), Some("92"));
    assert_eq!(worker.view.messages[0].body, "edited");
    script.join().unwrap();
}

#[test]
fn recall_during_history_read_discards_stale_result_and_coalesces_followups() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, script) = scripted_backend(vec![
        (
            call!("catalog",{"kind":"messages"}),
            200,
            json!({"items":[{"id":"gone","type":1},{"id":"kept","type":1}]}),
        ),
        (
            call!("catalog",{"kind":"threads"}),
            200,
            json!({"items":[]}),
        ),
        (
            call!("catalog",{"kind":"messages"}),
            200,
            json!({"items":[{"id":"kept","type":1}]}),
        ),
    ]);
    let mut worker = test_worker(backend, dir.path().join("client.json"));
    worker.initialized = true;
    worker.events = Some("10".into());
    worker.view.selected = Some("a".into());
    worker.view.messages = Arc::new(vec![cached_message("kept"), cached_message("gone")]);
    let ready = with_reader(&mut worker);
    worker.latest(false).unwrap();
    worker.drive_history().unwrap();
    ready.recv_timeout(Duration::from_secs(5)).unwrap();
    worker.consume_stream(vec![json!({"cursor":"11","kind":"message.recalled","data":{"threadId":"a","messageId":"gone","removed":true}})]).unwrap();
    for _ in 0..10 {
        worker.latest(false).unwrap();
    }
    worker.drive_history().unwrap();
    assert_eq!(worker.view.messages.len(), 1);
    finish_read(&mut worker, &ready);
    assert_eq!(worker.view.messages.len(), 1);
    assert_eq!(worker.view.messages[0].id, "kept");
    assert!(!worker.dirty.contains("a"));
    script.join().unwrap();
}

#[test]
fn failed_history_retries_in_isolation_and_keeps_displayed_messages() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, script) = scripted_backend(vec![
        (
            call!("catalog",{"kind":"messages"}),
            503,
            json!({"error":{"code":"unavailable"}}),
        ),
        (
            call!("catalog",{"kind":"messages"}),
            200,
            json!({"items":[{"id":"new","type":1},{"id":"old","type":1}]}),
        ),
    ]);
    let mut worker = test_worker(backend, dir.path().join("client.json"));
    let ready = with_reader(&mut worker);
    worker.view.selected = Some("a".into());
    worker.view.messages = Arc::new(vec![cached_message("old")]);
    worker.latest(false).unwrap();
    worker.drive_history().unwrap();
    finish_read(&mut worker, &ready);
    let reader = worker.reader.as_mut().unwrap();
    assert!(reader.deadline().is_some());
    assert!(reader.error.is_some());
    assert!(worker.dirty.contains("a"));
    assert_eq!(worker.view.messages[0].id, "old");
    reader.retry = Some(Instant::now());
    worker.drive_history().unwrap();
    finish_read(&mut worker, &ready);
    assert_eq!(worker.view.messages.len(), 2);
    assert!(!worker.dirty.contains("a"));
    assert!(worker.reader.as_ref().unwrap().error.is_none());
    script.join().unwrap();
}

#[test]
fn local_read_and_following_summary_events_share_one_list_read() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, script) = scripted_backend(vec![
        (
            call!("mark_read",{"thread":"a","version":"v"}),
            200,
            Value::Null,
        ),
        (
            call!("catalog",{"kind":"threads"}),
            200,
            json!({"items":[{"id":"a","unreadCount":0}]}),
        ),
    ]);
    let mut worker = test_worker(backend, dir.path().join("client.json"));
    let (wake, ready) = mpsc::sync_channel(1);
    worker.acks = ack::Acks::start(wake).unwrap();
    worker.initialized = true;
    worker.events = Some("42".into());
    worker
        .command(Command::MarkRead {
            account: "test-account".into(),
            thread: "a".into(),
            version: "v".into(),
        })
        .unwrap();
    worker.drive_acks().unwrap();
    assert!(matches!(
        ready.recv_timeout(Duration::from_secs(5)).unwrap(),
        Command::ReadAckReady
    ));
    worker.drive_acks().unwrap();
    assert!(worker.view.chats.is_empty());
    worker
        .consume_stream(vec![
            json!({"cursor":"43","kind":"thread.read-state","data":{"threadId":"a"}}),
            json!({"cursor":"44","kind":"thread.updated","data":{"threadId":"a"}}),
        ])
        .unwrap();
    assert_eq!(worker.view.chats[0].unread_count, 0);
    script.join().unwrap();
}

#[test]
fn retained_sends_do_not_force_reads_and_switches_defer_persistence() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, script) = scripted_backend(vec![]);
    let path = dir.path().join("client.json");
    let mut worker = test_worker(backend, path.clone());
    worker.initialized = true;
    worker.events = Some("20".into());
    worker.view.selected = Some("a".into());
    worker.view.local.selected = Some("a".into());
    worker.view.messages = Arc::new(vec![cached_message("a1")]);
    worker.view.chats = serde_json::from_value(
        json!([{"id":"a","lastMessage":{"id":"a1"}},{"id":"b","lastMessage":{"id":"b1"}}]),
    )
    .unwrap();
    worker.history.push_back(CachedHistory {
        thread: "b".into(),
        messages: Arc::new(vec![cached_message("b1")]),
        cursor: None,
    });
    let mut send = crate::state::PendingSend::new(
        "test-account",
        "b",
        SendContent::Text {
            text: "prior".into(),
        },
        "old".into(),
    );
    send.stage = SendStage::Accepted;
    worker.view.local.outbox.push(send);
    worker.save().unwrap();
    worker.select("b".into()).unwrap();
    assert_eq!(
        ClientState::load(&path).unwrap().selected.as_deref(),
        Some("a")
    );
    assert!(worker.journal_due.is_some());
    worker
        .consume_stream(vec![
            json!({"cursor":"21","kind":"job.updated","data":{"id":"download","assetId":"asset"}}),
        ])
        .unwrap();
    for stage in [
        SendStage::Failed("failed".into()),
        SendStage::Uncertain("unknown".into()),
    ] {
        worker.view.local.outbox[0].stage = stage;
        assert!(worker.history_current("b"));
    }
    worker.view.local.outbox[0].stage = SendStage::Pending("receipt".into());
    assert_eq!(worker.history_refresh_reason("b"), Some("send_in_progress"));
    worker
        .consume_stream(vec![
            json!({"cursor":"22","kind":"send.updated","data":{"id":"other","destination":"b"}}),
        ])
        .unwrap();
    worker.save().unwrap();
    assert!(worker.journal_due.is_none());
    assert_eq!(
        ClientState::load(&path).unwrap().selected.as_deref(),
        Some("b")
    );
    script.join().unwrap();
}

#[test]
fn failed_avatar_refresh_keeps_the_preview() {
    let dir = tempfile::tempdir().unwrap();
    let mut worker = test_worker(
        Backend::stub(|_, _| panic!()),
        dir.path().join("client.json"),
    );
    let key = ImageKey {
        account: "test-account".into(),
        target: stickers::ImageTarget::Avatar("peer".into()),
        animated: false,
    };
    let pixels = Arc::new(Pixels::from_frames(
        vec![image::Frame::new(image::RgbaImage::new(1, 1))],
        false,
    ));
    worker.sticker_image_finished(key.clone(), Ok(pixels.clone()));
    worker.sticker_image_finished(key.clone(), Err("offline".into()));
    assert!(
        matches!(worker.view.sticker_images.get(&key), Some(ImageLoad::Ready(image)) if Arc::ptr_eq(&image.pixels, &pixels))
    );
}

#[test]
fn browsing_stickers_isolated_from_avatars_and_conversations() {
    use stickers::{ImageTarget::*, StickerSource};
    let dir = tempfile::tempdir().unwrap();
    let mut w = test_worker(
        Backend::stub(|_, _| panic!()),
        dir.path().join("client.json"),
    );
    let key = |target, animated| ImageKey {
        account: "test-account".into(),
        target,
        animated,
    };
    let tile = |i, animated| {
        key(
            Sticker(StickerSource::Saved {
                sticker_id: format!("{i}"),
            }),
            animated,
        )
    };
    let insert = |w: &mut Worker, k, bytes| {
        w.sticker_image_finished(
            k,
            Ok(Arc::new(Pixels {
                frames: vec![],
                bytes,
                still_only: false,
            })),
        )
    };
    for i in 0..4 {
        insert(&mut w, key(Avatar(i.to_string()), false), 96 * 96 * 4);
    }
    let message = key(Message("chat".into()), true);
    insert(&mut w, message.clone(), 20 << 20);
    for i in 0..156 {
        insert(&mut w, tile(i, false), 112 * 112 * 4);
        insert(&mut w, tile(i, true), 9 << 20);
    }
    let images = &w.view.sticker_images;
    assert_eq!(images.len(), 4 + 1 + 156 + 3);
    assert!(images.contains_key(&message));
    for i in 0..4 {
        assert!(images.contains_key(&key(Avatar(i.to_string()), false)));
    }
    for i in 0..156 {
        assert!(images.contains_key(&tile(i, false)));
    }
    assert!(!images.contains_key(&tile(152, true)));
    assert!(images.contains_key(&tile(153, true)));
    // A render via an older snapshot promotes the reference without a command.
    let snapshot = w.view.clone();
    let Some(ImageLoad::Ready(image)) = snapshot.sticker_images.get(&tile(153, true)) else {
        panic!()
    };
    image.touch();
    insert(&mut w, tile(156, true), 9 << 20);
    assert!(w.view.sticker_images.contains_key(&tile(153, true)));
    assert!(!w.view.sticker_images.contains_key(&tile(154, true)));
}

#[test]
fn aliases_share_pixel_budget_and_pending_loads_do_not_evict() {
    let dir = tempfile::tempdir().unwrap();
    let mut w = test_worker(
        Backend::stub(|_, _| panic!()),
        dir.path().join("client.json"),
    );
    let key = |i: usize| ImageKey {
        account: "test-account".into(),
        target: stickers::ImageTarget::Message(i.to_string()),
        animated: true,
    };
    let shared = Arc::new(Pixels {
        frames: vec![],
        bytes: 30 << 20,
        still_only: false,
    });
    for i in 0..128 {
        w.sticker_image_finished(key(i), Ok(shared.clone()));
    }
    assert_eq!(w.view.sticker_images.len(), 128);
    Arc::make_mut(&mut w.view.sticker_images).insert(key(129), ImageLoad::Loading);
    w.sticker_image(key(0)).unwrap();
    w.sticker_image_finished(key(128), Ok(shared));
    assert_eq!(w.view.sticker_images.len(), 129);
    assert!(w.view.sticker_images.contains_key(&key(0)));
    assert!(!w.view.sticker_images.contains_key(&key(1)));
    assert!(matches!(
        w.view.sticker_images.get(&key(129)),
        Some(ImageLoad::Loading)
    ));
}

#[test]
fn stalled_read_ack_allows_cached_selection_and_preserves_versions() {
    let dir = tempfile::tempdir().unwrap();
    let (release, blocked) = mpsc::sync_channel(1);
    let blocked = std::sync::Mutex::new(blocked);
    let (seen, calls) = mpsc::channel();
    let backend = Backend::stub(move |name, args| {
        assert_eq!(name, "mark_read");
        assert_eq!(args["thread"], "a");
        seen.send(args["version"].clone()).unwrap();
        if args["version"] == "v1" {
            blocked
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
        }
        Ok(Value::Null)
    });
    let mut worker = test_worker(backend, dir.path().join("client.json"));
    let (wake, ready) = mpsc::sync_channel(2);
    worker.acks = ack::Acks::start(wake).unwrap();
    worker.initialized = true;
    worker.events = Some("10".into());
    worker.view.selected = Some("a".into());
    worker.view.chats =
        serde_json::from_value(json!([{"id":"b","lastMessage":{"id":"b1"}}])).unwrap();
    worker.history.push_back(CachedHistory {
        thread: "b".into(),
        messages: Arc::new(vec![cached_message("b1")]),
        cursor: None,
    });
    let timeout = Duration::from_secs(5);
    for version in ["v1", "v1", "v2"] {
        worker
            .command(Command::MarkRead {
                account: "test-account".into(),
                thread: "a".into(),
                version: version.into(),
            })
            .unwrap();
        worker.drive_acks().unwrap();
    }
    assert_eq!(calls.recv_timeout(timeout).unwrap(), "v1");
    worker.command(Command::Select("b".into())).unwrap();
    assert_eq!(worker.view.messages[0].id, "b1");
    assert!(calls.try_recv().is_err());
    release.send(()).unwrap();
    for _ in 0..2 {
        assert!(matches!(
            ready.recv_timeout(timeout).unwrap(),
            Command::ReadAckReady
        ));
        worker.drive_acks().unwrap();
    }
    assert_eq!(calls.recv_timeout(timeout).unwrap(), "v2");
    assert!(calls.try_recv().is_err());
}

#[test]
fn read_ack_failure_reconciles_summary_and_reports_error() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, script) = scripted_backend(vec![
        (
            call!("mark_read",{"thread":"a","version":"stale"}),
            409,
            json!({"error":{"code":"conflict"}}),
        ),
        (
            call!("catalog",{"kind":"threads"}),
            200,
            json!({"items":[{"id":"a","unreadCount":2}]}),
        ),
    ]);
    let mut worker = test_worker(backend, dir.path().join("client.json"));
    let (wake, ready) = mpsc::sync_channel(1);
    worker.acks = ack::Acks::start(wake).unwrap();
    worker.events = Some("10".into());
    worker
        .command(Command::MarkRead {
            account: "test-account".into(),
            thread: "a".into(),
            version: "stale".into(),
        })
        .unwrap();
    worker.drive_acks().unwrap();
    ready.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(worker.drive_acks().is_err());
    assert_eq!(worker.view.chats[0].unread_count, 2);
    script.join().unwrap();
}

#[test]
fn restart_restores_cached_conversations_and_replays_changes_made_while_closed() {
    let cache = tempfile::tempdir().unwrap();
    let directory = tempfile::tempdir().unwrap();
    let state_file = directory.path().join("client.json");
    let message = |id: &str, body: &str| -> Message {
        serde_json::from_value(json!({"id":id,"body":body,"direction":"incoming","type":1}))
            .unwrap()
    };
    let chats = json!({"items":[
        {"id":"test-chat","displayName":"Test","lastMessage":{"id":"m2","text":"two"}},
        {"id":"inactive","displayName":"Other","lastMessage":{"id":"i2","text":"b"}}
    ]});

    // First session: one open conversation, one cached in the background.
    let (backend, _) = scripted_backend(vec![]);
    let mut first = test_worker(backend, state_file.clone());
    first.store = store::Store::new(Some(cache.path().into()));
    first.initialized = true;
    first.events = Some("41".into());
    first.view.chats = serde_json::from_value(chats["items"].clone()).unwrap();
    first.store.chats_changed();
    first.view.selected = Some("test-chat".into());
    first.view.messages = Arc::new(vec![message("m1", "one"), message("m2", "two")]);
    first.cursor = Some("older".into());
    first.history.push_back(CachedHistory {
        thread: "inactive".into(),
        messages: Arc::new(vec![message("i1", "a"), message("i2", "b")]),
        cursor: None,
    });
    first.persist();
    drop(first);

    // Second session resumes from cursor 41: no new event baseline, and the
    // edit made while closed reaches the cached background conversation.
    let (backend, peer) = scripted_backend(vec![
        (
            call!("accounts", {}),
            200,
            json!({"items":[{"id":"test-account","authenticated":true,"connection":"online"}]}),
        ),
        // The restored cursor is checked against the backend's newest event.
        (
            call!("events", {"after":null}),
            200,
            json!({"items":[],"nextCursor":"45"}),
        ),
        (call!("catalog", {"kind":"threads"}), 200, chats.clone()),
        (
            call!("catalog", {"kind":"messages","subject":"test-chat","limit":50,"cursor":null}),
            200,
            json!({"items":[
                {"id":"m2","body":"two","direction":"incoming","type":1},
                {"id":"m1","body":"one","direction":"incoming","type":1}
            ],"nextCursor":"older"}),
        ),
        (
            call!("events", {"after":"41","limit":100}),
            200,
            json!({"items":[{"cursor":"42","kind":"message.updated",
                "data":{"threadId":"inactive","messageId":"i1"}}],"nextCursor":"42"}),
        ),
        (call!("catalog", {"kind":"threads"}), 200, chats),
        (
            call!("message", {"id":"i1"}),
            200,
            json!({"id":"i1","body":"edited","direction":"incoming","type":1}),
        ),
    ]);
    let registry = directory.path().join("registry.sqlite");
    fs::write(&registry, []).unwrap();
    let mut local = ClientState {
        selected: Some("test-chat".into()),
        account: Some("test-account".into()),
        signed_out: true,
        ..Default::default()
    };
    local.save(&state_file).unwrap();
    let mut startup = Startup::load(&state_file, Some(cache.path().into())).unwrap();
    assert!(!startup.preview(directory.path()).unwrap().cached_startup);
    startup.local.signed_out = false;
    assert!(startup.preview(directory.path()).is_none());
    startup
        .verify(directory.path(), backend.cache_namespace())
        .unwrap();
    local = startup.local;
    local.save(&state_file).unwrap();
    let mut startup = Startup::load(&state_file, Some(cache.path().into())).unwrap();
    let mut preview = startup.preview(directory.path()).unwrap();

    startup
        .verify(directory.path(), backend.cache_namespace())
        .unwrap();
    let mut second = test_worker(backend, state_file);
    second.view.account = None;
    second.view.local = startup.local;
    second.store = startup.store;
    second.startup = startup.restored;
    assert!(preview.cached_startup);
    assert!(!preview.account.as_ref().unwrap().authenticated);
    assert_eq!(preview.messages[1].body, "two");
    assert!(preview.select_cached("inactive"));
    assert_eq!(preview.messages[0].body, "a");
    assert!(second.events.is_none());
    second.poll().unwrap();
    peer.join().unwrap();
    assert_eq!(second.events.as_deref(), Some("42"));
    assert_eq!(second.view.selected.as_deref(), Some("test-chat"));
    assert_eq!(second.cursor.as_deref(), Some("older"));
    let inactive = second
        .history
        .iter()
        .find(|h| h.thread == "inactive")
        .unwrap();
    assert_eq!(inactive.messages[0].body, "edited");
    second.persist();
    drop(second);

    let restored = store::Store::new(Some(cache.path().into()))
        .restore(
            Backend::stub(|_, _| unreachable!()).cache_namespace(),
            "test-account",
        )
        .unwrap();
    assert_eq!(restored.events.as_deref(), Some("42"));
    let inactive = restored
        .histories
        .iter()
        .find(|h| h.thread == "inactive")
        .unwrap();
    assert_eq!(inactive.messages[0].body, "edited");
    assert_eq!(restored.chats.len(), 2);
}

fn numbered(range: std::ops::RangeInclusive<usize>) -> Vec<Message> {
    range.map(|n| cached_message(&format!("m{n}"))).collect()
}

#[test]
fn a_late_commit_below_the_fresh_pages_drops_the_cached_prefix_instead_of_hiding_a_gap() {
    let page = || {
        let items: Vec<_> = (71..=120)
            .rev()
            .map(|n| json!({"id":format!("m{n}"),"body":format!("m{n}"),"type":1}))
            .collect();
        json!({"items":items,"nextCursor":"p2"})
    };
    let latest =
        || call!("catalog", {"kind":"messages","subject":"test-chat","limit":50,"cursor":null});
    let (backend, peer) = scripted_backend(vec![(latest(), 200, page()), (latest(), 200, page())]);
    let directory = tempfile::tempdir().unwrap();
    let mut worker = test_worker(backend, directory.path().join("client.json"));
    worker.view.selected = Some("test-chat".into());
    worker.view.messages = Arc::new(numbered(1..=120));
    worker.cursor = Some("p0".into());
    // A commit already in the cached stretch keeps the prefix.
    worker
        .unconfirmed
        .insert("test-chat".into(), ["m40".to_owned()].into());
    worker.latest(false).unwrap();
    assert_eq!(worker.view.messages.len(), 120);
    assert_eq!(worker.cursor.as_deref(), Some("p0"));
    assert!(worker.unconfirmed.is_empty());
    // A commit that is neither fetched nor cached sorts somewhere below the
    // fresh pages: keep only those pages and page back from them.
    worker
        .unconfirmed
        .insert("test-chat".into(), ["late".to_owned()].into());
    worker.latest(false).unwrap();
    assert_eq!(worker.view.messages.len(), 50);
    assert_eq!(worker.view.messages[0].id, "m71");
    assert_eq!(worker.cursor.as_deref(), Some("p2"));
    assert!(worker.view.older);
    assert!(worker.unconfirmed.is_empty());
    peer.join().unwrap();
}

#[test]
fn commits_for_cached_conversations_are_tracked_until_read_and_survive_restart() {
    let cache = tempfile::tempdir().unwrap();
    let directory = tempfile::tempdir().unwrap();
    let (backend, peer) = scripted_backend(vec![]);
    let mut worker = test_worker(backend, directory.path().join("client.json"));
    worker.store = store::Store::new(Some(cache.path().into()));
    worker.initialized = true;
    worker.history.push_back(CachedHistory {
        thread: "inactive".into(),
        messages: Arc::new(numbered(1..=3)),
        cursor: None,
    });
    let commit = |thread: &str, id: &str, cursor: &str| {
        json!({"cursor":cursor,"kind":"message.committed",
            "data":{"threadId":thread,"messageId":id,"origin":"sync"}})
    };
    worker
        .apply_events(
            "test-account",
            &[
                commit("inactive", "late", "5"),
                commit("uncached", "x", "6"),
            ],
            Some("6".into()),
            true,
        )
        .unwrap();
    assert_eq!(worker.unconfirmed.len(), 1);
    assert!(worker.unconfirmed["inactive"].contains("late"));
    assert!(worker.dirty.contains("inactive"));
    worker.persist();
    peer.join().unwrap();
    let restored = store::Store::new(Some(cache.path().into()))
        .restore(
            Backend::stub(|_, _| unreachable!()).cache_namespace(),
            "test-account",
        )
        .unwrap();
    assert_eq!(restored.events.as_deref(), Some("6"));
    assert_eq!(restored.stale, ["inactive"]);
    assert_eq!(restored.unconfirmed.len(), 1);
    assert!(restored.unconfirmed[0].1.contains("late"));
}

#[test]
fn a_restored_cursor_ahead_of_the_backend_discards_the_cached_copy() {
    let cache = tempfile::tempdir().unwrap();
    let directory = tempfile::tempdir().unwrap();
    let state_file = directory.path().join("client.json");
    let (backend, _) = scripted_backend(vec![]);
    let mut first = test_worker(backend, state_file.clone());
    first.store = store::Store::new(Some(cache.path().into()));
    first.initialized = true;
    first.events = Some("90".into());
    first.history.push_back(CachedHistory {
        thread: "inactive".into(),
        messages: Arc::new(numbered(1..=2)),
        cursor: None,
    });
    first.persist();
    drop(first);
    let (backend, peer) = scripted_backend(vec![
        (
            call!("accounts", {}),
            200,
            json!({"items":[{"id":"test-account","authenticated":true,"connection":"online"}]}),
        ),
        (
            call!("events", {"after":null}),
            200,
            json!({"items":[],"nextCursor":"12"}),
        ),
        (
            call!("catalog", {"kind":"threads"}),
            200,
            json!({"items":[]}),
        ),
        (
            call!("events", {"after":"12"}),
            200,
            json!({"items":[],"nextCursor":"12"}),
        ),
    ]);
    let mut second = test_worker(backend, state_file);
    second.store = store::Store::new(Some(cache.path().into()));
    second.poll().unwrap();
    peer.join().unwrap();
    assert!(second.history.is_empty());
    assert_eq!(second.events.as_deref(), Some("12"));
}

#[test]
fn logout_keeps_drafts_and_requires_explicit_sign_in_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("client.json");
    let (backend, script) = scripted_backend(vec![
        (
            call!("logout", {}),
            202,
            json!({"id":"out","accountId":"test-account","kind":"logout","state":"queued","result":{}}),
        ),
        (
            call!("operation", {"id":"out"}),
            200,
            json!({"id":"out","accountId":"test-account","kind":"logout","state":"needs_review","result":{"remoteOutcome":"unknown"}}),
        ),
        (
            call!("accounts", {}),
            200,
            json!({"items":[{"id":"test-account","authenticated":false,"connection":"disconnected"}]}),
        ),
    ]);
    let mut worker = test_worker(backend.clone(), path.clone());
    worker.view.local.account = Some("test-account".into());
    worker
        .view
        .local
        .drafts
        .insert("chat".into(), "draft".into());
    worker.logout("another-account").unwrap();
    assert!(!worker.view.local.signed_out);
    worker.logout("test-account").unwrap();
    worker.logout("test-account").unwrap();
    assert!(!worker.view.account.as_ref().unwrap().authenticated);
    assert!(worker.operation_delay().is_some());
    worker.poll_operations().unwrap();
    assert!(worker.view.logout_unconfirmed);
    assert!(worker.operation_delay().is_none());

    let mut restarted = test_worker(backend, path.clone());
    restarted.automatic_login_started = false;
    restarted.view.local = ClientState::load(&path).unwrap();
    restarted.poll().unwrap();
    assert!(restarted.view.local.signed_out);
    assert_eq!(restarted.view.local.drafts["chat"], "draft");
    assert!(restarted.retry_delay().is_none());
    script.join().unwrap();
}

#[cfg(feature = "simulator")]
#[test]
#[ignore = "requires wx-dev v4.13.0 (make simulator-tools); set WHOCHATS_WX_DEV"]
fn deleting_profile_returns_to_sign_in_in_the_same_session() -> anyhow::Result<()> {
    let (connection, _session) = start_embedded(|| {
        let engine = crate::backend::Engine::preview(None)?;
        let state_file = engine
            .simulator_directory()
            .unwrap()
            .join("frontend-state.json");
        Ok((
            Settings {
                backend: engine.backend(),
                state_file,
            },
            engine,
        ))
    })?;
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut requested = false;
    loop {
        anyhow::ensure!(
            Instant::now() < deadline,
            "timed out waiting for clean sign-in"
        );
        let snapshot = match connection.updates.try_recv() {
            Ok(view) => view,
            Err(mpsc::TryRecvError::Empty) => {
                thread::sleep(Duration::from_millis(50));
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        if let Some(error) = snapshot.error {
            bail!("{error}")
        }
        let Some(account) = snapshot.account else {
            continue;
        };
        if !requested && account.authenticated {
            connection
                .commands
                .send(Command::Logout {
                    account: account.id,
                    delete_local: true,
                })
                .unwrap();
            requested = true;
        } else if snapshot.generation > 0 {
            assert!(requested && snapshot.local.signed_out && !account.authenticated);
            assert!(snapshot.chats.is_empty() && snapshot.messages.is_empty());
            assert!(snapshot.local.login.is_none() && snapshot.logout_operation.is_none());
            return Ok(());
        }
    }
}
