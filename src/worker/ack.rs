//! Serialize versioned read acknowledgements independently of history and UI commands.
//! Keep the backlog on the worker so account changes can discard unsent requests.
use super::*;

#[derive(Clone, PartialEq)]
struct Request {
    account: String,
    thread: String,
    version: String,
}

pub(super) struct Acks {
    jobs: Option<SyncSender<(Backend, Request)>>,
    results: Receiver<crate::backend::Result<()>>,
    handle: Option<thread::JoinHandle<()>>,
    // The front remains queued until its result arrives, for duplicate suppression.
    queue: VecDeque<Request>,
    running: bool,
}

impl Acks {
    pub(super) fn start(wake: SyncSender<Command>) -> std::io::Result<Self> {
        let (jobs, input) = mpsc::sync_channel::<(Backend, Request)>(1);
        let (output, results) = mpsc::sync_channel(1);
        let handle = thread::Builder::new()
            .name("whochats-read-acks".into())
            .spawn(move || {
                while let Ok((backend, request)) = input.recv() {
                    let started = Instant::now();
                    let result =
                        backend.mark_read(&request.account, &request.thread, &request.version);
                    log::debug!(
                        "read acknowledgement ok={} elapsed_ms={}",
                        result.is_ok(),
                        started.elapsed().as_millis()
                    );
                    if output.send(result).is_err() {
                        break;
                    }
                    // A full command queue already guarantees the worker will poll.
                    let _ = wake.try_send(Command::ReadAckReady);
                }
            })?;
        Ok(Self {
            jobs: Some(jobs),
            results,
            handle: Some(handle),
            queue: VecDeque::new(),
            running: false,
        })
    }

    pub(super) fn enqueue(&mut self, account: String, thread: String, version: String) {
        let request = Request {
            account,
            thread,
            version,
        };
        if !self.queue.contains(&request) {
            self.queue.push_back(request);
        }
    }
}

impl Drop for Acks {
    fn drop(&mut self) {
        self.jobs.take();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Worker {
    pub(super) fn drive_acks(&mut self) -> Result<()> {
        let mut completed = None;
        if self.acks.running {
            let result = match self.acks.results.try_recv() {
                Ok(result) => result,
                Err(mpsc::TryRecvError::Empty) => return Ok(()),
                Err(mpsc::TryRecvError::Disconnected) => return Err(Error::BackendUnavailable),
            };
            self.acks.running = false;
            completed = self
                .acks
                .queue
                .pop_front()
                .map(|request| (request.account, result));
        }
        let Some(account) = self.view.account.as_ref() else {
            self.acks.queue.clear();
            return Ok(());
        };
        self.acks
            .queue
            .retain(|request| request.account == account.id);
        if let Some(request) = self.acks.queue.front() {
            self.acks
                .jobs
                .as_ref()
                .ok_or(Error::BackendUnavailable)?
                .try_send((self.backend()?.clone(), request.clone()))
                .map_err(|_| Error::BackendUnavailable)?;
            self.acks.running = true;
        }
        if let Some((id, result)) = completed
            && id == account.id
        {
            // Online success emits thread.read-state. Only reconcile directly
            // when that event cannot be relied on or the version was rejected.
            if result.is_err() || self.events.is_none() || account.connection != "online" {
                self.chats()?;
            }
            result?;
        }
        Ok(())
    }
}
