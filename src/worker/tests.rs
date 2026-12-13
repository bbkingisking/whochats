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
    let mut worker = Worker {
        settings: Settings {
            backend: backend.clone(),
            state_file,
        },
        backend: Some(backend),
        view: Snapshot {
            account: Some(Account {
                id: "test-account".into(),
                authenticated: true,
                connection: "online".into(),
            }),
            ..Snapshot::default()
        },
        cursor: None,
        events: None,
        media: None,
        image_order: VecDeque::new(),
        initialized: false,
        automatic_login_started: true,
        history: VecDeque::new(),
        refresh_selected: false,
        notification_events: notifications::Events::default(),
        prefetch: prefetch::Prefetch::default(),
        collection_loader: media::CollectionLoader::default(),
    };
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
        SendContent::Sticker { draft },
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
            call!("catalog", {"kind":"messages","subject":"test-chat","limit":50,"cursor":null}),
            200,
            history_page(),
        ),
    ]);
    worker.backend = Some(backend);
    worker.poll().unwrap();
    assert!(worker.events.is_none());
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
    worker.select("first".into()).unwrap();
    assert!(Arc::ptr_eq(&loaded, &worker.view.messages));
    assert_eq!(worker.cursor.as_deref(), Some("older-first"));
    assert!(worker.view.older);
    assert!(worker.refresh_selected);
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
            json!({"items":[{"id":"b","body":"updated","type":1},{"id":"c","type":1}],"nextCursor":"unused"}),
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
    worker.sticker_collection("other".into()).unwrap();
    starts.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(worker.view.stickers.collections().len(), 2);
    worker.sticker_collection("other".into()).unwrap();
    worker.sticker_collection("saved".into()).unwrap();
    assert_eq!(worker.view.stickers.collections().len(), 2);
    release.send(()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while worker.view.stickers.collection() != Some("saved") {
        assert!(
            Instant::now() < deadline,
            "latest collection never completed"
        );
        worker.finish_collection();
        thread::yield_now();
    }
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
