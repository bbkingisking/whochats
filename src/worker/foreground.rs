//! One foreground reader. Only the worker commits results. Pending requests
//! refer to the current selection and pick up its latest snapshot at dispatch.
use super::*;
use std::sync::atomic::{AtomicBool, Ordering};

struct Job {
    account: String,
    base: CachedHistory,
    /// Unconfirmed commits at dispatch; all are placed once this succeeds.
    required: std::collections::HashSet<String>,
    backend: Backend,
    request: Request,
    cancelled: Arc<AtomicBool>,
}

struct Older {
    before: String,
    quote: Option<(String, Arc<AtomicBool>)>,
}

enum Request {
    Latest { reset: bool },
    Older(Older),
}

impl Job {
    fn cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
            || matches!(&self.request, Request::Older(Older {quote:Some((_,active)),..}) if !active.load(Ordering::Acquire))
    }

    fn run(&self) -> Result<Option<CachedHistory>> {
        let mode = match self.request {
            Request::Latest { .. } => history::Read::Latest,
            Request::Older(_) => history::Read::Older,
        };
        let none = Default::default();
        let required = match self.request {
            Request::Latest { .. } => &self.required,
            Request::Older(_) => &none,
        };
        let current = if matches!(self.request, Request::Latest { reset: true }) {
            &[][..]
        } else {
            self.base.messages.as_slice()
        };
        history::read(
            &self.backend,
            &self.account,
            &self.base.thread,
            current,
            self.base.cursor.as_deref(),
            mode,
            required,
            || self.cancelled(),
        )
    }
}

struct Finished {
    job: Job,
    result: Result<Option<CachedHistory>>,
}

pub(super) struct Reader {
    jobs: Option<SyncSender<Job>>,
    results: Receiver<Finished>,
    handle: Option<thread::JoinHandle<()>>,
    running: Option<Arc<AtomicBool>>,
    latest: Option<bool>,
    older: Option<Older>,
    invalidated: bool,
    pub(super) retry: Option<Instant>,
    pub(super) error: Option<String>,
}

impl Reader {
    pub(super) fn start(wake: SyncSender<Command>) -> std::io::Result<Self> {
        let (jobs, input) = mpsc::sync_channel::<Job>(1);
        let (output, results) = mpsc::sync_channel(1);
        let handle = thread::Builder::new()
            .name("whochats-history".into())
            .spawn(move || {
                while let Ok(job) = input.recv() {
                    let result = job.run();
                    if output.send(Finished { job, result }).is_err() {
                        break;
                    }
                    // A full command queue already guarantees a wakeup.
                    let _ = wake.try_send(Command::HistoryReady);
                }
            })?;
        Ok(Self {
            jobs: Some(jobs),
            results,
            handle: Some(handle),
            running: None,
            latest: None,
            older: None,
            invalidated: false,
            retry: None,
            error: None,
        })
    }

    pub(super) fn cancel(&mut self) {
        if let Some(flag) = &self.running {
            flag.store(true, Ordering::Release);
        }
        self.latest = None;
        self.older = None;
        self.retry = None;
        self.error = None;
    }

    pub(super) fn latest(&mut self, reset: bool) {
        self.retry = None;
        self.latest = Some(reset || self.latest == Some(true));
    }

    pub(super) fn older(&mut self, before: String, quote: Option<(String, Arc<AtomicBool>)>) {
        if quote.is_some() || self.older.is_none() {
            self.older = Some(Older { before, quote });
        }
    }
    pub(super) fn invalidate(&mut self) {
        // Even a message outside the loaded range may be in flight.
        self.invalidated = self.running.is_some();
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        self.retry.filter(|_| self.running.is_none())
    }

    fn next(&mut self, view: &mut Snapshot) -> Option<Request> {
        if let Some(older) = self.older.take() {
            if view.older && view.messages.first().is_some_and(|m| m.id == older.before) {
                return Some(Request::Older(older));
            }
            if let Some((id, _)) = older.quote {
                view.quote_page = Some((id, None));
            }
        }
        if self.retry.is_some_and(|t| t > Instant::now()) {
            return None;
        }
        let reset = self.latest.take()? || view.messages.is_empty();
        self.retry = None;
        Some(Request::Latest { reset })
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        self.cancel();
        self.jobs.take();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Worker {
    pub(super) fn cancel_reads(&mut self) {
        if let Some(reader) = &mut self.reader {
            reader.cancel();
        }
    }

    pub(super) fn drive_history(&mut self) -> Result<()> {
        let Some(reader) = self.reader.as_mut() else {
            return Ok(());
        };
        let finished = reader.results.try_recv().ok();
        let result = if let Some(finished) = finished {
            reader.running = None;
            self.finish_history(finished)
        } else {
            Ok(())
        };
        // A queued refresh must run even when a previous scroll failed.
        self.start_history()?;
        result
    }

    fn finish_history(&mut self, Finished { job, result }: Finished) -> Result<()> {
        if job.cancelled()
            || self.view.selected.as_ref() != Some(&job.base.thread)
            || !self
                .view
                .account
                .as_ref()
                .is_some_and(|a| a.authenticated && a.id == job.account)
        {
            log::debug!("Discarding obsolete history read");
            return Ok(());
        }
        let reader = self.reader.as_mut().unwrap();
        if reader.invalidated || !Arc::ptr_eq(&job.base.messages, &self.view.messages) {
            match job.request {
                Request::Latest { reset } => reader.latest(reset),
                Request::Older(older) => reader.older(older.before, older.quote),
            }
            return Ok(());
        }
        match job.request {
            Request::Latest { reset } => match result {
                Ok(Some(history)) => {
                    reader.error = None;
                    let pending = reader.latest.is_some();
                    self.commit_latest(history, reset)?;
                    self.confirm(&job.base.thread, &job.required);
                    if pending {
                        self.dirty.insert(job.base.thread);
                    }
                }
                Err(error) => {
                    log::warn!("History refresh failed ({})", error.kind());
                    reader.error = Some(error.to_string());
                    if reader.latest.is_none() {
                        reader.retry = Some(Instant::now() + Duration::from_secs(5));
                        reader.latest = Some(reset);
                    }
                }
                Ok(None) => {}
            },
            Request::Older(older) => {
                if let Some((request, _)) = older.quote {
                    self.view.quote_page =
                        Some((request, result.as_ref().err().map(ToString::to_string)));
                    if result.is_err() {
                        return Ok(());
                    }
                }
                if let Some(history) = result? {
                    self.commit_older(history);
                }
            }
        }
        Ok(())
    }

    fn start_history(&mut self) -> Result<()> {
        let reader = self.reader.as_mut().unwrap();
        if reader.running.is_some() {
            return Ok(());
        }
        let Some(request) = reader.next(&mut self.view) else {
            return Ok(());
        };
        let Some(account) = self.view.account.as_ref().filter(|a| a.authenticated) else {
            reader.cancel();
            return Ok(());
        };
        let thread = self.view.selected.clone().ok_or(Error::NoChat)?;
        let required = self.unconfirmed.get(&thread).cloned().unwrap_or_default();
        reader.invalidated = false;
        let cancelled = Arc::new(AtomicBool::new(false));
        let job = Job {
            account: account.id.clone(),
            backend: self.backend.clone().ok_or(Error::BackendUnavailable)?,
            base: CachedHistory {
                thread,
                messages: self.view.messages.clone(),
                cursor: self.cursor.clone(),
            },
            required,
            request,
            cancelled: cancelled.clone(),
        };
        reader
            .jobs
            .as_ref()
            .unwrap()
            .try_send(job)
            .map_err(|_| Error::BackendUnavailable)?;
        reader.running = Some(cancelled);
        Ok(())
    }
}
