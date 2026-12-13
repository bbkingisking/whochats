//! Bounded snapshot delivery with an asynchronous wakeup that does not consume
//! snapshots. Window handoffs can replace listeners without stealing an update.
use super::Snapshot;
use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
};
use tokio::sync::watch;

#[derive(Debug, thiserror::Error)]
#[error("snapshot receiver is closed")]
pub struct Closed;

struct Queue {
    values: Mutex<VecDeque<Snapshot>>,
    capacity: usize,
    receiving: AtomicBool,
}
#[derive(Clone)]
pub struct Sender {
    queue: Arc<Queue>,
    wake: watch::Sender<()>,
}
pub struct Receiver {
    queue: Arc<Queue>,
    wake: watch::Receiver<()>,
}

pub fn channel(capacity: usize) -> (Sender, Receiver) {
    assert!(capacity > 0);
    let queue = Arc::new(Queue {
        values: Mutex::new(VecDeque::new()),
        capacity,
        receiving: AtomicBool::new(true),
    });
    let (wake, listener) = watch::channel(());
    (
        Sender {
            queue: queue.clone(),
            wake,
        },
        Receiver {
            queue,
            wake: listener,
        },
    )
}
impl Sender {
    /// A snapshot supersedes older snapshots; always retain the latest state
    /// when a blocked UI fills the bounded queue.
    pub fn send(&self, value: Snapshot) -> Result<(), Closed> {
        if !self.queue.receiving.load(Ordering::Acquire) {
            return Err(Closed);
        }
        let mut values = self.queue.values.lock().unwrap();
        if values.len() == self.queue.capacity {
            values.pop_front();
        }
        values.push_back(value);
        drop(values);
        self.wake.send_replace(());
        Ok(())
    }
    pub fn try_send(&self, value: Snapshot) -> Result<(), Closed> {
        self.send(value)
    }
}
impl Receiver {
    pub async fn recv(&self) -> Result<Snapshot, mpsc::RecvError> {
        let mut wake = self.listener();
        loop {
            match self.try_recv() {
                Ok(snapshot) => return Ok(snapshot),
                Err(mpsc::TryRecvError::Disconnected) => return Err(mpsc::RecvError),
                Err(mpsc::TryRecvError::Empty) => {
                    let _ = wake.changed().await;
                }
            }
        }
    }
    pub fn listener(&self) -> watch::Receiver<()> {
        self.wake.clone()
    }
    pub fn try_recv(&self) -> Result<Snapshot, mpsc::TryRecvError> {
        if let Some(value) = self.queue.values.lock().unwrap().pop_front() {
            return Ok(value);
        }
        if self.wake.has_changed().is_err() {
            Err(mpsc::TryRecvError::Disconnected)
        } else {
            Err(mpsc::TryRecvError::Empty)
        }
    }
}
impl Drop for Receiver {
    fn drop(&mut self) {
        self.queue.receiving.store(false, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bounded_queue_keeps_final_state_and_drains_before_disconnect() {
        let (sender, receiver) = channel(2);
        let listener = receiver.listener();
        for revision in 1..=4 {
            sender
                .send(Snapshot {
                    revision,
                    ..Default::default()
                })
                .unwrap();
        }
        assert!(listener.has_changed().unwrap());
        drop(sender);
        assert_eq!(receiver.try_recv().unwrap().revision, 3);
        assert_eq!(receiver.try_recv().unwrap().revision, 4);
        assert!(matches!(
            receiver.try_recv(),
            Err(mpsc::TryRecvError::Disconnected)
        ));
    }
    #[test]
    fn listeners_do_not_own_the_snapshot_receiver() {
        let (sender, receiver) = channel(2);
        let _listener = receiver.listener();
        drop(receiver);
        assert!(sender.send(Snapshot::default()).is_err());
    }
}
