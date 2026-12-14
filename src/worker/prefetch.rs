//! One disposable read lane. The primary worker owns the queue and cache commits.
use super::*;
use std::sync::atomic::{AtomicBool, Ordering};

const QUEUE: usize = 16;

struct Job {
    thread: String,
    account: String,
    backend: Backend,
    cached: Option<CachedHistory>,
    required: std::collections::HashSet<String>,
    cancelled: Arc<AtomicBool>,
}
struct Finished {
    job: Job,
    history: Option<CachedHistory>,
    images: Vec<(ImageKey, Arc<Pixels>)>,
}
#[derive(Default)]
pub(super) struct Prefetch {
    pending: VecDeque<String>,
    running: Option<(String, Arc<AtomicBool>)>,
    lane: Option<(SyncSender<Job>, Receiver<Finished>, thread::JoinHandle<()>)>,
}
impl Drop for Prefetch {
    fn drop(&mut self) {
        self.reset();
        if let Some((tx, _, handle)) = self.lane.take() {
            drop(tx);
            let _ = handle.join();
        }
    }
}
impl Prefetch {
    pub(super) fn reset(&mut self) {
        self.pending.clear();
        if let Some((_, cancelled)) = &self.running {
            cancelled.store(true, Ordering::Release);
        }
    }
    pub(super) fn invalidate(&mut self, thread: &str) {
        self.pending.retain(|id| id != thread);
        if let Some((id, cancelled)) = &self.running
            && id == thread
        {
            cancelled.store(true, Ordering::Release);
        }
    }
    fn enqueue(&mut self, thread: String) {
        log::debug!(
            "Queueing conversation prefetch (pending={})",
            self.pending.len()
        );
        self.invalidate(&thread);
        self.pending.push_back(thread);
        while self.pending.len() > QUEUE {
            self.pending.pop_front();
        }
    }
    pub(super) fn busy(&self) -> bool {
        self.running.is_some() || !self.pending.is_empty()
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
                    let history = fetch(&job);
                    let mut images = Vec::new();
                    if let Some(history) = &history {
                        let mut attempts = 0;
                        for message in history.messages.iter().rev().take(12) {
                            if job.cancelled.load(Ordering::Acquire) || attempts == 2 {
                                break;
                            }
                            let target = match message.kind {
                                43 | 62 => {
                                    stickers::ImageTarget::VideoThumbnail(message.id.clone())
                                }
                                49 => stickers::ImageTarget::LinkThumbnail(message.id.clone()),
                                _ => continue,
                            };
                            attempts += 1;
                            let key = ImageKey {
                                account: job.account.clone(),
                                target,
                                animated: false,
                            };
                            if let Ok(pixels) =
                                stickers::prefetch_thumbnail(&job.backend, &key, &mut media)
                            {
                                images.push((key, pixels));
                            }
                        }
                    }
                    if finished
                        .send(Finished {
                            job,
                            history,
                            images,
                        })
                        .is_err()
                    {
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
                self.prefetch.invalidate(&thread);
                if event["kind"] == "message.committed"
                    && event["data"]["origin"] == "live"
                    && self.view.selected.as_deref() != Some(&thread)
                {
                    self.prefetch.enqueue(thread);
                }
            } else if event.pointer("/data/messageId").is_some() {
                // An unidentified recall must not race any speculative snapshot.
                self.prefetch.reset();
            }
        }
    }
    pub(super) fn prefetch_idle(&mut self) {
        if let Some((_, results, _)) = &self.prefetch.lane
            && let Ok(finished) = results.try_recv()
        {
            log::debug!(
                "Prefetch result received (cancelled={}, history={}, images={})",
                finished.job.cancelled.load(Ordering::Acquire),
                finished.history.is_some(),
                finished.images.len()
            );
            self.prefetch.running = None;
            if !finished.job.cancelled.load(Ordering::Acquire)
                && self.view.account.as_ref().is_some_and(|a| {
                    a.id == finished.job.account && a.authenticated && a.connection == "online"
                })
                && self.view.selected.as_deref() != Some(&finished.job.thread)
            {
                if let Some(history) = finished.history {
                    self.dirty.remove(&history.thread);
                    self.confirm(&history.thread, &finished.job.required);
                    self.history.retain(|h| h.thread != history.thread);
                    self.history.push_back(history);
                    self.trim_history();
                    for (key, pixels) in finished.images {
                        self.admit_thumbnail(key, pixels);
                    }
                }
            }
        }
        if self.prefetch.running.is_some() {
            return;
        }
        let Some(thread) = self.prefetch.pending.pop_back() else {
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
        let (results, rx) = mpsc::sync_channel(1);
        results
            .send(Finished {
                job,
                history: Some(CachedHistory {
                    thread: "chat".into(),
                    messages: Arc::new(vec![message("new")]),
                    cursor: None,
                }),
                images,
            })
            .unwrap_or_else(|_| panic!("result channel"));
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
            worker.prefetch_idle();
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
        worker.prefetch_idle();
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
        worker.prefetch_idle();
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
        worker.prefetch_idle();
        assert_eq!(worker.history.len(), 1);
        assert_eq!(worker.history.back().unwrap().thread, "chat");
    }
    #[test]
    fn queue_coalesces_bounds_and_invalidates_inflight() {
        let mut lane = Prefetch::default();
        let cancelled = Arc::new(AtomicBool::new(false));
        lane.running = Some(("chat".into(), cancelled.clone()));
        lane.enqueue("chat".into());
        lane.enqueue("chat".into());
        assert_eq!(lane.pending.len(), 1);
        assert!(cancelled.load(Ordering::Acquire));
        for id in 0..100 {
            lane.enqueue(id.to_string());
        }
        assert_eq!(lane.pending.len(), QUEUE);
        lane.reset();
        assert!(lane.pending.is_empty());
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
        worker.prefetch_idle();
        assert_eq!(worker.view.sticker_images.len(), 128);
        assert!(!worker.view.sticker_images.contains_key(&key));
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
