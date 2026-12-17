//! One disposable read lane. The primary worker owns the queue and cache commits.
use super::*;
use std::sync::atomic::{AtomicBool, Ordering};

const UNREAD_LIMIT: usize = 20;

struct Job {
    thread: String,
    account: String,
    backend: Backend,
    cached: Option<CachedHistory>,
    resident: std::collections::HashSet<ImageKey>,
    required: std::collections::HashSet<String>,
    cancelled: Arc<AtomicBool>,
}
enum Update {
    History(CachedHistory),
    Image(ImageKey, Arc<Pixels>),
    Done,
}
type Progress = (Arc<Job>, Update);

fn image_keys(job: &Job, messages: &[Message]) -> Vec<ImageKey> {
    use stickers::ImageTarget;
    let mut keys = Vec::new();
    let mut thumbnails = 0;
    for message in messages.iter().rev().take(15) {
        if message.recall.is_some() {
            continue;
        }
        let incoming = message.direction == "incoming";
        let target = match message.kind {
            _ if message.is_sticker() => incoming.then(|| ImageTarget::Message(message.id.clone())),
            3 if incoming => Some(ImageTarget::Photo {
                message: message.id.clone(),
                expanded: false,
            }),
            43 | 62 | 49 if thumbnails < 2 => {
                thumbnails += 1;
                Some(if message.kind == 49 {
                    ImageTarget::LinkThumbnail(message.id.clone())
                } else {
                    ImageTarget::VideoThumbnail(message.id.clone())
                })
            }
            _ => None,
        };
        if let Some(target) = target {
            keys.push(ImageKey {
                account: job.account.clone(),
                animated: message.is_sticker(),
                target,
            });
        }
        if incoming && let Some(id) = crate::model::incoming_sender(message, Some(&job.thread)) {
            let key = ImageKey {
                account: job.account.clone(),
                target: ImageTarget::Avatar(id.to_owned()),
                animated: false,
            };
            if !keys.contains(&key) {
                keys.push(key);
            }
        }
    }
    keys.retain(|key| !job.resident.contains(key));
    keys
}

#[derive(Default)]
pub(super) struct Prefetch {
    pending: VecDeque<String>,
    unread: VecDeque<String>,
    // A cold chat has no history entry yet to track commits during its first read.
    during_read: std::collections::HashSet<String>,
    running: Option<(String, Arc<AtomicBool>)>,
    lane: Option<(SyncSender<Job>, Receiver<Progress>, thread::JoinHandle<()>)>,
}
impl Drop for Prefetch {
    fn drop(&mut self) {
        self.reset();
        if let Some((tx, results, handle)) = self.lane.take() {
            drop(tx);
            drop(results);
            let _ = handle.join();
        }
    }
}
impl Prefetch {
    pub(super) fn reset(&mut self) {
        self.pending.clear();
        self.unread.clear();
        if let Some((_, cancelled)) = &self.running {
            cancelled.store(true, Ordering::Release);
        }
    }
    pub(super) fn invalidate(&mut self, thread: &str) {
        self.unread.retain(|id| id != thread);
        self.pending.retain(|id| id != thread);
        if let Some((id, cancelled)) = &self.running
            && id == thread
        {
            cancelled.store(true, Ordering::Release);
        }
    }
    fn enqueue(&mut self, thread: String) {
        // A running chat may also wait for one more pass. Further commits
        // keep its place behind chats that were already waiting.
        if self.pending.contains(&thread) {
            return;
        }
        self.unread.retain(|id| id != &thread);
        self.pending.push_back(thread);
    }
    pub(super) fn busy(&self) -> bool {
        self.running.is_some() || !self.pending.is_empty() || !self.unread.is_empty()
    }
    fn lane(&mut self) -> std::io::Result<()> {
        if self.lane.is_some() {
            return Ok(());
        }
        let (tx, rx) = mpsc::sync_channel::<Job>(1);
        let (finished, results) = mpsc::sync_channel(1);
        let handle = thread::Builder::new()
            .name("whochats-prefetch".into())
            .spawn(move || {
                let mut media = stickers::MediaCache::default();
                while let Ok(job) = rx.recv() {
                    let job = Arc::new(job);
                    if let Some(history) = fetch(&job) {
                        let keys = image_keys(&job, &history.messages);
                        // Publish the conversation before starting any transfers.
                        if finished
                            .send((job.clone(), Update::History(history)))
                            .is_err()
                        {
                            break;
                        }
                        let deadline = Instant::now() + Duration::from_secs(5);
                        for key in keys {
                            if job.cancelled.load(Ordering::Acquire) || Instant::now() >= deadline {
                                break;
                            }
                            if let Ok(pixels) = stickers::prefetch_image(
                                &job.backend,
                                &key,
                                &mut media,
                                &job.cancelled,
                            ) && finished
                                .send((job.clone(), Update::Image(key, pixels)))
                                .is_err()
                            {
                                return;
                            }
                        }
                    }
                    if finished.send((job, Update::Done)).is_err() {
                        break;
                    }
                }
            })?;
        self.lane = Some((tx, results, handle));
        Ok(())
    }
}
fn fetch(job: &Job) -> Option<CachedHistory> {
    let cached = job.cached.as_ref();
    match history::read(
        &job.backend,
        &job.account,
        &job.thread,
        cached.map_or(&[], |h| h.messages.as_slice()),
        cached.and_then(|h| h.cursor.as_deref()),
        history::Read::Prefetch,
        &job.required,
        || job.cancelled.load(Ordering::Acquire),
    ) {
        Ok(result) => result,
        Err(error) => {
            log::debug!("prefetch failed ({})", error.kind());
            None
        }
    }
}
impl Worker {
    pub(super) fn prefetch_unread(&mut self) {
        self.prefetch.unread.clear();
        if !self
            .view
            .account
            .as_ref()
            .is_some_and(|a| a.authenticated && a.connection == "online")
        {
            return;
        }
        // Keep catalog order, without displacing live commits queued during replay.
        self.prefetch.unread = self
            .view
            .chats
            .iter()
            .filter(|chat| chat.unread_count > 0 && self.view.selected.as_ref() != Some(&chat.id))
            .take(UNREAD_LIMIT)
            .filter(|chat| {
                !self.prefetch.pending.contains(&chat.id)
                    && !self
                        .prefetch
                        .running
                        .as_ref()
                        .is_some_and(|(id, cancelled)| {
                            id == &chat.id && !cancelled.load(Ordering::Acquire)
                        })
            })
            .map(|chat| chat.id.clone())
            .collect();
    }

    fn next_prefetch(&mut self) -> Option<String> {
        self.prefetch.pending.pop_front().or_else(|| {
            while let Some(id) = self.prefetch.unread.pop_front() {
                if self
                    .view
                    .chats
                    .iter()
                    .any(|chat| chat.id == id && chat.unread_count > 0)
                {
                    return Some(id);
                }
            }
            None
        })
    }

    pub(super) fn observe_prefetch(&mut self, events: &[Value]) {
        for event in events {
            // Some edit/recall events carry only a message identity.
            let thread = event
                .pointer("/data/threadId")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or_else(|| {
                    let id = event.pointer("/data/messageId")?.as_str()?;
                    self.history
                        .iter()
                        .find(|h| h.messages.iter().any(|m| m.id == id))
                        .map(|h| h.thread.clone())
                });
            if let Some(thread) = thread {
                let kind = event["kind"].as_str().unwrap_or_default();
                if kind == "message.committed"
                    && event["data"]["origin"] == "live"
                    && self.view.selected.as_deref() != Some(&thread)
                {
                    if self
                        .prefetch
                        .running
                        .as_ref()
                        .is_some_and(|(active, _)| active == &thread)
                    {
                        if let Some(id) = event.pointer("/data/messageId").and_then(Value::as_str) {
                            self.prefetch.during_read.insert(id.to_owned());
                        } else {
                            // Without an ID we cannot detect a gap in the in-flight snapshot.
                            self.prefetch.invalidate(&thread);
                        }
                    }
                    self.prefetch.enqueue(thread);
                } else if !matches!(kind, "thread.updated" | "thread.read-state")
                    || !self.view.chats.iter().any(|chat| chat.id == thread)
                {
                    self.prefetch.invalidate(&thread);
                }
            } else if event.pointer("/data/messageId").is_some() {
                // An unidentified recall must not race any speculative snapshot.
                self.prefetch.reset();
            }
        }
    }
    pub(super) fn drive_prefetch(&mut self) {
        while let Some((_, results, _)) = &self.prefetch.lane
            && let Ok((job, update)) = results.try_recv()
        {
            if matches!(update, Update::Done) {
                self.prefetch.during_read.clear();
                self.prefetch.running = None;
                continue;
            }
            if job.cancelled.load(Ordering::Acquire)
                || !self.view.account.as_ref().is_some_and(|a| {
                    a.id == job.account && a.authenticated && a.connection == "online"
                })
                || self.view.selected.as_deref() == Some(&job.thread)
            {
                job.cancelled.store(true, Ordering::Release);
                continue;
            }
            match update {
                Update::History(history) => {
                    self.confirm(&history.thread, &job.required);
                    if !self.prefetch.during_read.is_empty() {
                        self.unconfirmed
                            .entry(history.thread.clone())
                            .or_default()
                            .extend(self.prefetch.during_read.drain());
                    }
                    if self.unconfirmed.contains_key(&history.thread) {
                        self.dirty.insert(history.thread.clone());
                    } else {
                        self.dirty.remove(&history.thread);
                    }
                    self.history.retain(|h| h.thread != history.thread);
                    self.history.push_back(history);
                    self.trim_history();
                }
                Update::Image(key, pixels) => self.admit_prefetched_image(key, pixels),
                Update::Done => unreachable!(),
            }
        }
        if self.prefetch.running.is_some() {
            return;
        }
        let Some(thread) = self.next_prefetch() else {
            return;
        };
        let Some(account) = self
            .view
            .account
            .as_ref()
            .filter(|a| a.authenticated && a.connection == "online")
        else {
            return;
        };
        if self.view.selected.as_deref() == Some(&thread) {
            return;
        }
        let Some(backend) = &self.backend else {
            return;
        };
        let job = Job {
            thread: thread.clone(),
            account: account.id.clone(),
            backend: backend.background(),
            cached: self.history.iter().find(|h| h.thread == thread).cloned(),
            resident: self
                .view
                .sticker_images
                .iter()
                .filter(|(_, state)| !matches!(state, ImageLoad::Failed(_)))
                .map(|(key, _)| key.clone())
                .collect(),
            required: self.unconfirmed.get(&thread).cloned().unwrap_or_default(),
            cancelled: Arc::new(AtomicBool::new(false)),
        };
        let cancelled = job.cancelled.clone();
        if self.prefetch.lane().is_ok()
            && self.prefetch.lane.as_ref().unwrap().0.try_send(job).is_ok()
        {
            self.prefetch.running = Some((thread, cancelled));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn message(id: &str) -> Message {
        serde_json::from_value(json!({"id":id,"type":1})).unwrap()
    }
    fn job(backend: Backend, cached: Option<CachedHistory>) -> Job {
        Job {
            backend,
            cached,
            thread: "chat".into(),
            account: "account".into(),
            resident: Default::default(),
            required: Default::default(),
            cancelled: Arc::new(AtomicBool::new(false)),
        }
    }
    fn worker(backend: Backend) -> Worker {
        Worker {
            settings: Settings {
                backend: backend.clone(),
                state_file: std::env::temp_dir()
                    .join(format!("prefetch-{}.json", uuid::Uuid::new_v4())),
            },
            backend: Some(backend),
            view: Snapshot {
                account: Some(Account {
                    id: "account".into(),
                    authenticated: true,
                    connection: "online".into(),
                }),
                ..Snapshot::default()
            },
            cursor: None,
            events: None,
            media: None,
            initialized: false,
            automatic_login_started: false,
            history: VecDeque::new(),
            acks: ack::Acks::start(mpsc::sync_channel(1).0).unwrap(),
            reader: None,
            dirty: Default::default(),
            notification_events: notifications::Events::default(),
            prefetch: Prefetch::default(),
            selection_due: None,
            collection_loader: media::CollectionLoader::new(mpsc::sync_channel(1).0),
            store: Default::default(),
            unconfirmed: Default::default(),
        }
    }
    fn completed(worker: &mut Worker, cancelled: Arc<AtomicBool>) {
        completed_images(worker, cancelled, Vec::new());
    }
    fn completed_images(
        worker: &mut Worker,
        cancelled: Arc<AtomicBool>,
        images: Vec<(ImageKey, Arc<Pixels>)>,
    ) {
        let backend = worker.backend.clone().unwrap();
        let mut job = job(backend, None);
        job.cancelled = cancelled.clone();
        let (jobs, _) = mpsc::sync_channel(1);
        let (results, rx) = mpsc::sync_channel(images.len() + 2);
        let job = Arc::new(job);
        results
            .send((
                job.clone(),
                Update::History(CachedHistory {
                    thread: "chat".into(),
                    messages: Arc::new(vec![message("new")]),
                    cursor: None,
                }),
            ))
            .unwrap();
        for (key, pixels) in images {
            results
                .send((job.clone(), Update::Image(key, pixels)))
                .unwrap();
        }
        results.send((job, Update::Done)).unwrap();
        worker.prefetch.running = Some(("chat".into(), cancelled));
        worker.prefetch.lane = Some((jobs, rx, thread::spawn(|| {})));
    }
    #[test]
    fn stale_results_after_selection_account_change_and_live_update_are_ignored() {
        for reason in 0..4 {
            let mut worker = worker(Backend::stub(|_, _| panic!("unexpected read")));
            completed(&mut worker, Arc::new(AtomicBool::new(false)));
            match reason {
                0 => {
                    worker.view.selected = Some("chat".into());
                    worker.prefetch.invalidate("chat");
                }
                1 => worker.view.account.as_mut().unwrap().id = "other".into(),
                2 => worker.observe_prefetch(&[
                    json!({"kind":"message.updated","data":{"threadId":"chat","messageId":"new"}}),
                ]),
                _ => worker.prefetch.reset(),
            }
            worker.drive_prefetch();
            assert!(worker.history.is_empty());
        }
    }
    #[test]
    fn poll_account_mismatch_cancels_pending_result() {
        let backend = Backend::stub(|name, _| {
            assert_eq!(name, "accounts");
            Ok(json!({"items":[{"id":"other","authenticated":true,"connection":"online"}]}))
        });
        let mut worker = worker(backend);
        worker.view.local.account = Some("account".into());
        completed(&mut worker, Arc::new(AtomicBool::new(false)));
        assert!(matches!(worker.poll(), Err(Error::JournalAccountMismatch)));
        worker.drive_prefetch();
        assert!(worker.history.is_empty());
    }
    #[test]
    fn delayed_background_read_does_not_hold_primary_worker() {
        let (started, ready) = mpsc::sync_channel(1);
        let (release, blocked) = mpsc::sync_channel(1);
        let blocked = std::sync::Mutex::new(blocked);
        let backend = Backend::stub(move |_, _| {
            started.send(()).unwrap();
            blocked.lock().unwrap().recv().unwrap();
            Ok(json!({"items":[{"id":"new","type":1}]}))
        });
        let mut worker = worker(backend);
        worker.prefetch.enqueue("chat".into());
        worker.drive_prefetch();
        ready.recv_timeout(Duration::from_secs(2)).unwrap();
        worker
            .command(Command::Draft {
                thread: "foreground".into(),
                text: "typing".into(),
            })
            .unwrap();
        assert_eq!(worker.view.local.drafts["foreground"], "typing");
        worker.prefetch.reset();
        release.send(()).unwrap();
    }
    #[test]
    fn caching_current_counts_its_messages_once() {
        let mut worker = worker(Backend::stub(|_, _| panic!("unexpected read")));
        worker.view.selected = Some("active".into());
        worker.view.messages = Arc::new(vec![message("active"); 4_000]);
        worker.history.push_back(CachedHistory {
            thread: "old".into(),
            messages: Arc::new(vec![message("old"); 3_000]),
            cursor: None,
        });
        worker.cache_current();
        assert_eq!(worker.history.len(), 2);
    }
    #[test]
    fn cache_commit_respects_active_and_inactive_budgets() {
        let mut worker = worker(Backend::stub(|_, _| panic!("unexpected read")));
        worker.view.selected = Some("active".into());
        worker.view.messages = Arc::new(vec![message("active"); HISTORY_MESSAGES - 1]);
        for id in 0..HISTORY_CONVERSATIONS {
            worker.history.push_back(CachedHistory {
                thread: id.to_string(),
                messages: Arc::new(vec![message("old")]),
                cursor: None,
            });
        }
        completed(&mut worker, Arc::new(AtomicBool::new(false)));
        worker.drive_prefetch();
        assert_eq!(worker.history.len(), 1);
        assert_eq!(worker.history.back().unwrap().thread, "chat");
    }
    #[test]
    fn unread_sweep_preserves_catalog_order_and_prioritizes_live_commits() {
        let mut worker = worker(Backend::stub(|_, _| panic!("unexpected read")));
        worker.view.selected = Some("1".into());
        worker.view.chats = (0..30)
            .map(|id| {
                serde_json::from_value(json!({
                    "id":id.to_string(),"unreadCount":if id == 0 {0} else {1}
                }))
                .unwrap()
            })
            .collect();
        worker.prefetch.enqueue("8".into());
        worker.prefetch_unread();
        assert!(worker.prefetch.busy());
        worker.prefetch.enqueue("4".into());
        worker.view.chats[2].unread_count = 0;
        worker.prefetch.invalidate("5");
        assert_eq!(worker.next_prefetch().as_deref(), Some("8"));
        assert_eq!(worker.next_prefetch().as_deref(), Some("4"));
        let rest: Vec<_> = std::iter::from_fn(|| worker.next_prefetch()).collect();
        assert_eq!(
            rest,
            (3..=21)
                .filter(|id| ![4, 5, 8].contains(id))
                .map(|id| id.to_string())
                .collect::<Vec<_>>()
        );
        assert!(!worker.prefetch.busy());
    }

    #[test]
    fn startup_and_reconnection_warm_unread_but_regular_polls_do_not() {
        let backend = Backend::stub(|name, _| match name {
            "accounts" => {
                Ok(json!({"items":[{"id":"account","authenticated":true,"connection":"online"}]}))
            }
            "events" => Ok(json!({"items":[],"nextCursor":"1"})),
            "catalog" => Ok(json!({"items":[{"id":"chat","unreadCount":1}]})),
            _ => panic!("unexpected request {name}"),
        });
        let mut worker = worker(backend);
        worker.poll_mode(false).unwrap();
        assert_eq!(worker.next_prefetch().as_deref(), Some("chat"));
        worker.poll_mode(false).unwrap();
        assert!(!worker.prefetch.busy());
        worker.view.account.as_mut().unwrap().connection = "offline".into();
        worker.view.chats.clear();
        worker.poll_mode_with_events(false, false).unwrap();
        assert_eq!(worker.next_prefetch().as_deref(), Some("chat"));
        worker.prefetch_unread();
        worker.prefetch.reset();
        assert!(!worker.prefetch.busy());
    }

    #[test]
    fn repeated_commits_keep_fifo_position_and_one_followup() {
        let mut worker = worker(Backend::stub(|_, _| panic!("unexpected read")));
        let cancelled = Arc::new(AtomicBool::new(false));
        worker.prefetch.running = Some(("chat".into(), cancelled.clone()));
        worker.prefetch.enqueue("first".into());
        for id in 0..100 {
            worker.observe_prefetch(&[json!({"kind":"message.committed","data":{
                "threadId":"chat","origin":"live","messageId":id.to_string()
            }})]);
            worker.prefetch.enqueue(format!("other-{id}"));
        }
        assert!(!cancelled.load(Ordering::Acquire));
        assert_eq!(worker.next_prefetch().as_deref(), Some("first"));
        assert_eq!(worker.next_prefetch().as_deref(), Some("chat"));
        for id in 0..100 {
            assert_eq!(worker.next_prefetch(), Some(format!("other-{id}")));
        }
        assert_eq!(worker.next_prefetch(), None);
        worker.prefetch.reset();
        assert!(cancelled.load(Ordering::Acquire));
    }

    #[test]
    fn cold_history_stays_stale_until_followup_places_late_commits() {
        let (started, ready) = mpsc::sync_channel(1);
        let (release, blocked) = mpsc::sync_channel(1);
        let blocked = std::sync::Mutex::new(blocked);
        let first = AtomicBool::new(true);
        let mut worker = worker(Backend::stub(move |name, _| {
            assert_eq!(name, "catalog");
            if first.swap(false, Ordering::AcqRel) {
                started.send(()).unwrap();
                blocked
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(3))
                    .unwrap();
                Ok(json!({"items":[{"id":"new","type":1}]}))
            } else {
                Ok(json!({"items":[{"id":"late","type":1},{"id":"new","type":1}]}))
            }
        }));
        worker.prefetch.enqueue("chat".into());
        worker.drive_prefetch();
        ready.recv_timeout(Duration::from_secs(2)).unwrap();
        worker.view.chats = serde_json::from_value(json!([{"id":"chat"}])).unwrap();
        worker.observe_prefetch(&[
            json!({"kind":"message.committed","data":{"threadId":"chat","origin":"live","messageId":"late"}}),
            json!({"kind":"thread.updated","data":{"threadId":"chat"}}),
        ]);
        release.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut saw_stale = false;
        while worker.prefetch.busy() {
            assert!(Instant::now() < deadline);
            worker.drive_prefetch();
            if worker.history.back().is_some_and(|h| h.messages.len() == 1) {
                saw_stale = true;
                assert!(worker.dirty.contains("chat"));
                assert!(worker.unconfirmed["chat"].contains("late"));
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(saw_stale);
        assert_eq!(
            worker.history.back().unwrap().messages.last().unwrap().id,
            "late"
        );
        assert!(!worker.dirty.contains("chat"));
        assert!(!worker.unconfirmed.contains_key("chat"));
    }
    #[test]
    fn overlapping_history_preserves_old_messages_and_cursor() {
        let backend = Backend::stub(|_, _| {
            Ok(
                json!({"items":[{"id":"overlap","type":1},{"id":"new","type":1}],"nextCursor":"new-cursor"}),
            )
        });
        let cached = CachedHistory {
            thread: "chat".into(),
            messages: Arc::new(vec![message("old"), message("overlap")]),
            cursor: Some("older-cursor".into()),
        };
        let history = fetch(&job(backend, Some(cached))).unwrap();
        assert_eq!(history.messages.len(), 3);
        assert_eq!(history.cursor.as_deref(), Some("older-cursor"));
    }
    #[test]
    fn gaps_skip_commit_after_bounded_bridge() {
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls = count.clone();
        let backend = Backend::stub(move |_, _| {
            calls.fetch_add(1, Ordering::AcqRel);
            Ok(json!({"items":[{"id":"new","type":1}],"nextCursor":"more"}))
        });
        let cached = CachedHistory {
            thread: "chat".into(),
            messages: Arc::new(vec![message("old")]),
            cursor: Some("older-cursor".into()),
        };
        assert!(fetch(&job(backend, Some(cached))).is_none());
        assert_eq!(count.load(Ordering::Acquire), history::PREFETCH_PAGES);
    }
    #[test]
    fn cancelled_job_never_reads_backend() {
        let mut job = job(Backend::stub(|_, _| panic!("cancelled read")), None);
        job.cancelled = Arc::new(AtomicBool::new(true));
        assert!(fetch(&job).is_none());
    }
    #[test]
    fn speculative_thumbnail_never_displaces_foreground_images() {
        let mut worker = worker(Backend::stub(|_, _| panic!("unexpected read")));
        let pixels = Arc::new(Pixels {
            frames: Vec::new(),
            bytes: 1,
            still_only: true,
        });
        for id in 0..128 {
            let key = ImageKey {
                account: "account".into(),
                target: stickers::ImageTarget::VideoThumbnail(id.to_string()),
                animated: false,
            };
            worker.sticker_image_finished(key, Ok(pixels.clone()));
        }
        let key = ImageKey {
            account: "account".into(),
            target: stickers::ImageTarget::VideoThumbnail("speculative".into()),
            animated: false,
        };
        completed_images(
            &mut worker,
            Arc::new(AtomicBool::new(false)),
            vec![(key.clone(), pixels)],
        );
        worker.drive_prefetch();
        assert_eq!(worker.view.sticker_images.len(), 128);
        assert!(!worker.view.sticker_images.contains_key(&key));
    }
    #[test]
    fn prefetch_uses_conversation_keys_and_deduplicates_group_speakers() {
        use stickers::ImageTarget::{Avatar, Message as Sticker, Photo};
        let mut job = job(Backend::stub(|_, _| panic!("unexpected read")), None);
        job.thread = "room@chatroom".into();
        let messages: Vec<Message> = serde_json::from_value(json!([
            {"id":"old","type":3,"direction":"incoming","recall":{}},
            {"id":"mine","type":47,"direction":"outgoing"},
            {"id":"a","type":47,"direction":"incoming","senderId":"member"},
            {"id":"b","type":49,"appMessageType":8,"direction":"incoming","senderId":"member"},
            {"id":"c","type":3,"direction":"incoming"}
        ]))
        .unwrap();
        let keys = image_keys(&job, &messages);
        assert!(keys.iter().all(|key| key.account == "account"));
        assert_eq!(
            keys.iter()
                .map(|k| (k.target.clone(), k.animated))
                .collect::<Vec<_>>(),
            vec![
                (
                    Photo {
                        message: "c".into(),
                        expanded: false
                    },
                    false
                ),
                (Sticker("b".into()), true),
                (Avatar("member".into()), false),
                (Sticker("a".into()), true),
            ]
        );
        job.resident.extend(keys);
        assert!(image_keys(&job, &messages).is_empty());
    }

    #[test]
    fn history_arrives_before_photo_transfer_and_avatar() {
        let (started, ready) = mpsc::sync_channel(1);
        let (release, blocked) = mpsc::sync_channel(1);
        let blocked = std::sync::Mutex::new(blocked);
        let downloaded = AtomicBool::new(false);
        let backend = Backend::stub(move |name, args| match name {
            "catalog" => Ok(json!({"items":[{"id":"photo","type":3,"direction":"incoming"}]})),
            "message_media" if !downloaded.load(Ordering::Acquire) => Ok(json!({"items":[]})),
            "download_message_media" => {
                assert_eq!(args["quality"], "standard");
                started.send(()).unwrap();
                blocked
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(3))
                    .unwrap();
                downloaded.store(true, Ordering::Release);
                Ok(json!({"id":"download","state":"available"}))
            }
            "message_media" => {
                Ok(json!({"items":[{"id":"image","state":"available","variant":"standard"}]}))
            }
            "media_content" | "avatar" => Ok(json!(crate::attachments::tests::clipboard_png())),
            _ => panic!("unexpected request {name}"),
        });
        let mut worker = worker(backend);
        worker.prefetch.enqueue("chat".into());
        worker.drive_prefetch();
        ready.recv_timeout(Duration::from_secs(2)).unwrap();
        worker.drive_prefetch();
        assert_eq!(worker.history.back().unwrap().messages[0].id, "photo");
        assert!(worker.view.sticker_images.is_empty());
        release.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while worker.prefetch.busy() {
            assert!(Instant::now() < deadline);
            worker.drive_prefetch();
            thread::sleep(Duration::from_millis(5));
        }
        for target in [
            stickers::ImageTarget::Photo {
                message: "photo".into(),
                expanded: false,
            },
            stickers::ImageTarget::Avatar("chat".into()),
        ] {
            assert!(matches!(
                worker.view.sticker_images.get(&ImageKey {
                    account: "account".into(),
                    target,
                    animated: false
                }),
                Some(ImageLoad::Ready(_))
            ));
        }
    }

    #[test]
    fn thumbnail_rejects_non_thumbnail_before_io() {
        let backend = Backend::stub(|_, _| panic!("original read"));
        for target in [
            stickers::ImageTarget::Message("id".into()),
            stickers::ImageTarget::Photo {
                message: "id".into(),
                expanded: true,
            },
        ] {
            assert!(
                stickers::prefetch_thumbnail(
                    &backend,
                    &ImageKey {
                        account: "account".into(),
                        target,
                        animated: false
                    },
                    &mut stickers::MediaCache::default()
                )
                .is_err()
            );
        }
    }
}
