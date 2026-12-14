//! Persistent mirror of the worker's conversation state: the chat list, each
//! cached conversation's unbroken stretch of messages with its older-page
//! cursor, and the event cursor those records reflect. Everything changed
//! since the last write commits in one transaction, so the event cursor never
//! runs ahead of the records it covers. This is a rebuildable copy: errors are
//! logged without content and disable it for the profile until restart.
use super::*;
use crate::cache::{self, Database, Kind, Protection};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use sha2::{Digest, Sha256};
use std::{collections::HashSet, path::Path};

const SCHEMA: &str = "
CREATE TABLE stored(key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE threads(
    id TEXT PRIMARY KEY, older TEXT, stale INTEGER NOT NULL, recency INTEGER NOT NULL);
CREATE TABLE messages(
    id INTEGER PRIMARY KEY,
    thread TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    message TEXT NOT NULL, position INTEGER NOT NULL, hash INTEGER NOT NULL,
    payload BLOB NOT NULL, UNIQUE(thread, message));
CREATE TABLE chats(
    id INTEGER PRIMARY KEY, chat TEXT NOT NULL UNIQUE, position INTEGER NOT NULL,
    hash INTEGER NOT NULL, payload BLOB NOT NULL);";
const EVENTS: &str = "events";

/// One conversation as the worker currently holds it.
pub(super) struct Entry<'a> {
    pub thread: &'a str,
    pub messages: &'a Arc<Vec<Message>>,
    pub older: Option<&'a str>,
    pub stale: bool,
}

pub(super) struct Restored {
    /// Oldest visited first, like the worker's in-memory history.
    pub histories: Vec<CachedHistory>,
    pub stale: Vec<String>,
    pub chats: Vec<Chat>,
    pub events: Option<String>,
}

struct Written {
    messages: Arc<Vec<Message>>,
    older: Option<String>,
    stale: bool,
    recency: usize,
}

struct Open {
    scope: String,
    db: Database,
    written: HashMap<String, Written>,
    events: Option<String>,
}

#[derive(Default)]
pub(super) struct Store {
    root: Option<PathBuf>,
    open: Option<Open>,
    failed: Option<String>,
    chats_changed: bool,
}

fn digest(payload: &[u8]) -> i64 {
    i64::from_le_bytes(Sha256::digest(payload)[..8].try_into().unwrap())
}

impl Store {
    pub fn new(root: Option<PathBuf>) -> Self {
        Self {
            root,
            ..Self::default()
        }
    }

    pub fn chats_changed(&mut self) {
        self.chats_changed = true;
    }

    fn profile(&mut self, namespace: &str, account: &str) -> Option<&mut Open> {
        let scope = cache::profile(namespace, account);
        if self.failed.as_ref() == Some(&scope) {
            return None;
        }
        if self.open.as_ref().is_none_or(|open| open.scope != scope) {
            self.open = None;
            let root = self.root.as_deref()?;
            match open(root, &scope, cache::PLAINTEXT) {
                Ok(db) => {
                    self.chats_changed = true;
                    self.open = Some(Open {
                        scope,
                        db,
                        written: HashMap::new(),
                        events: None,
                    });
                }
                Err(error) => {
                    log::warn!("Conversation cache unavailable: {error:#}");
                    self.failed = Some(scope);
                    return None;
                }
            }
        }
        self.open.as_mut()
    }

    fn disable(&mut self, error: &anyhow::Error) {
        log::warn!("Conversation cache disabled after error: {error:#}");
        self.failed = self.open.take().map(|open| open.scope);
    }

    /// Load what an earlier session stored for this profile. A record that no
    /// longer parses discards the whole copy rather than restoring a gap.
    pub fn restore(&mut self, namespace: &str, account: &str) -> Option<Restored> {
        let started = Instant::now();
        let open = self.profile(namespace, account)?;
        match read(&open.db) {
            Ok((restored, written)) => {
                open.written = written;
                open.events = restored.events.clone();
                self.chats_changed = false;
                log::debug!(
                    "conversation cache restored threads={} messages={} chats={} resumable={} elapsed_us={}",
                    restored.histories.len(),
                    restored
                        .histories
                        .iter()
                        .map(|h| h.messages.len())
                        .sum::<usize>(),
                    restored.chats.len(),
                    restored.events.is_some(),
                    started.elapsed().as_micros()
                );
                Some(restored)
            }
            Err(error) => {
                log::warn!("Discarding unreadable conversation cache: {error:#}");
                if let Err(error) = clear(&mut open.db) {
                    self.disable(&error);
                }
                None
            }
        }
    }

    /// Persist the given state if any part of it changed since the last write.
    /// Returns the rows written, or None when nothing was written.
    pub fn sync(
        &mut self,
        namespace: &str,
        account: &str,
        entries: &[Entry<'_>],
        chats: &[Chat],
        events: &str,
    ) -> Option<usize> {
        self.profile(namespace, account)?;
        let chats_changed = self.chats_changed;
        let open = self.open.as_mut()?;
        let started = Instant::now();
        let wanted: HashSet<&str> = entries
            .iter()
            .filter(|e| !e.messages.is_empty())
            .map(|e| e.thread)
            .collect();
        let changed: Vec<(usize, &Entry<'_>)> = entries
            .iter()
            .enumerate()
            .filter(|(_, e)| !e.messages.is_empty())
            .filter(|(recency, e)| {
                open.written.get(e.thread).is_none_or(|w| {
                    !Arc::ptr_eq(&w.messages, e.messages)
                        || w.older.as_deref() != e.older
                        || w.stale != e.stale
                        || w.recency != *recency
                })
            })
            .collect();
        let removed: Vec<String> = open
            .written
            .keys()
            .filter(|thread| !wanted.contains(thread.as_str()))
            .cloned()
            .collect();
        let events_changed = open.events.as_deref() != Some(events);
        if changed.is_empty() && removed.is_empty() && !events_changed && !chats_changed {
            return None;
        }
        let result = (|| -> anyhow::Result<usize> {
            let tx = open
                .db
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            let mut rows = 0;
            for thread in &removed {
                tx.execute("DELETE FROM threads WHERE id=?1", [thread])?;
            }
            for (recency, entry) in &changed {
                tx.execute(
                    "INSERT INTO threads(id,older,stale,recency) VALUES(?1,?2,?3,?4)
                     ON CONFLICT(id) DO UPDATE SET
                     older=excluded.older,stale=excluded.stale,recency=excluded.recency",
                    params![entry.thread, entry.older, entry.stale, *recency as i64],
                )?;
                if open
                    .written
                    .get(entry.thread)
                    .is_none_or(|w| !Arc::ptr_eq(&w.messages, entry.messages))
                {
                    rows += write_messages(&tx, entry.thread, entry.messages)?;
                }
            }
            if chats_changed {
                rows += write_chats(&tx, chats)?;
            }
            tx.execute(
                "INSERT OR REPLACE INTO stored(key,value) VALUES(?1,?2)",
                params![EVENTS, events],
            )?;
            tx.commit()?;
            Ok(rows)
        })();
        match result {
            Ok(rows) => {
                for thread in &removed {
                    open.written.remove(thread);
                }
                for (recency, entry) in changed {
                    open.written.insert(
                        entry.thread.to_owned(),
                        Written {
                            messages: entry.messages.clone(),
                            older: entry.older.map(str::to_owned),
                            stale: entry.stale,
                            recency,
                        },
                    );
                }
                open.events = Some(events.to_owned());
                self.chats_changed = false;
                log::debug!(
                    "conversation cache write threads={} removed={} rows={rows} elapsed_us={}",
                    open.written.len(),
                    removed.len(),
                    started.elapsed().as_micros()
                );
                Some(rows)
            }
            Err(error) => {
                self.disable(&error);
                None
            }
        }
    }
}

fn open(root: &Path, scope: &str, protection: Protection<'_>) -> anyhow::Result<Database> {
    Database::open(root, scope, Kind::Conversations, protection, SCHEMA)
}

fn clear(db: &mut Database) -> anyhow::Result<()> {
    db.conn.execute_batch(
        "BEGIN IMMEDIATE; DELETE FROM threads; DELETE FROM messages; DELETE FROM chats;
         DELETE FROM stored; COMMIT;",
    )?;
    Ok(())
}

/// Upsert changed and moved rows, delete vanished ones. Returns rows written.
fn write_messages(
    tx: &Transaction<'_>,
    thread: &str,
    messages: &[Message],
) -> anyhow::Result<usize> {
    let mut stored: HashMap<String, (i64, i64)> = tx
        .prepare_cached("SELECT message,position,hash FROM messages WHERE thread=?1")?
        .query_map([thread], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?))))?
        .collect::<rusqlite::Result<_>>()?;
    let mut upsert = tx.prepare_cached(
        "INSERT INTO messages(thread,message,position,hash,payload) VALUES(?1,?2,?3,?4,?5)
         ON CONFLICT(thread,message) DO UPDATE SET
         position=excluded.position,hash=excluded.hash,payload=excluded.payload",
    )?;
    let mut moved =
        tx.prepare_cached("UPDATE messages SET position=?3 WHERE thread=?1 AND message=?2")?;
    let mut rows = 0;
    for (position, message) in messages.iter().enumerate() {
        let position = position as i64;
        let payload = serde_json::to_vec(message)?;
        let hash = digest(&payload);
        match stored.remove(&message.id) {
            Some((at, same)) if same == hash => {
                if at != position {
                    moved.execute(params![thread, message.id, position])?;
                    rows += 1;
                }
            }
            _ => {
                upsert.execute(params![thread, message.id, position, hash, payload])?;
                rows += 1;
            }
        }
    }
    let mut delete = tx.prepare_cached("DELETE FROM messages WHERE thread=?1 AND message=?2")?;
    for id in stored.keys() {
        delete.execute(params![thread, id])?;
        rows += 1;
    }
    Ok(rows)
}

fn write_chats(tx: &Transaction<'_>, chats: &[Chat]) -> anyhow::Result<usize> {
    let mut stored: HashMap<String, (i64, i64)> = tx
        .prepare_cached("SELECT chat,position,hash FROM chats")?
        .query_map([], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?))))?
        .collect::<rusqlite::Result<_>>()?;
    let mut upsert = tx.prepare_cached(
        "INSERT INTO chats(chat,position,hash,payload) VALUES(?1,?2,?3,?4)
         ON CONFLICT(chat) DO UPDATE SET
         position=excluded.position,hash=excluded.hash,payload=excluded.payload",
    )?;
    let mut rows = 0;
    for (position, chat) in chats.iter().enumerate() {
        let position = position as i64;
        let payload = serde_json::to_vec(chat)?;
        let hash = digest(&payload);
        if stored
            .remove(&chat.id)
            .is_none_or(|(at, same)| at != position || same != hash)
        {
            upsert.execute(params![chat.id, position, hash, payload])?;
            rows += 1;
        }
    }
    for id in stored.keys() {
        tx.execute("DELETE FROM chats WHERE chat=?1", [id])?;
        rows += 1;
    }
    Ok(rows)
}

fn read(db: &Database) -> anyhow::Result<(Restored, HashMap<String, Written>)> {
    let conn = &db.conn;
    let events: Option<String> = conn
        .query_row("SELECT value FROM stored WHERE key=?1", [EVENTS], |r| {
            r.get(0)
        })
        .optional()?;
    let threads: Vec<(String, Option<String>, bool)> = conn
        .prepare("SELECT id,older,stale FROM threads ORDER BY recency")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut select =
        conn.prepare("SELECT payload FROM messages WHERE thread=?1 ORDER BY position")?;
    let mut histories = Vec::with_capacity(threads.len());
    let mut stale = Vec::new();
    let mut written = HashMap::new();
    for (recency, (thread, older, is_stale)) in threads.into_iter().enumerate() {
        let messages: Vec<Message> = select
            .query_map([&thread], |r| r.get::<_, Vec<u8>>(0))?
            .map(|payload| Ok(serde_json::from_slice(&payload?)?))
            .collect::<anyhow::Result<_>>()?;
        if messages.is_empty() {
            continue;
        }
        let messages = Arc::new(messages);
        if is_stale {
            stale.push(thread.clone());
        }
        written.insert(
            thread.clone(),
            Written {
                messages: messages.clone(),
                older: older.clone(),
                stale: is_stale,
                recency,
            },
        );
        histories.push(CachedHistory {
            thread,
            messages,
            cursor: older,
        });
    }
    let chats = conn
        .prepare("SELECT payload FROM chats ORDER BY position")?
        .query_map([], |r| r.get::<_, Vec<u8>>(0))?
        .map(|payload| Ok(serde_json::from_slice(&payload?)?))
        .collect::<anyhow::Result<_>>()?;
    Ok((
        Restored {
            histories,
            stale,
            chats,
            events,
        },
        written,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(id: &str, body: &str) -> Message {
        serde_json::from_value(serde_json::json!({
            "id": id, "body": body, "direction": "incoming",
            "createdAt": "2026-12-01T10:00:00Z", "type": 1,
            "quote": {"serverId": "7", "senderName": "Ana", "type": 1},
        }))
        .unwrap()
    }

    fn chat(id: &str, preview: &str) -> Chat {
        serde_json::from_value(serde_json::json!({
            "id": id, "displayName": id.to_uppercase(), "unreadCount": 2,
            "lastMessage": {"id": preview, "text": "hi"},
        }))
        .unwrap()
    }

    type Thread<'a> = (&'a str, &'a Arc<Vec<Message>>, Option<&'a str>, bool);

    fn sync(
        store: &mut Store,
        account: &str,
        threads: &[Thread<'_>],
        chats: &[Chat],
        events: &str,
    ) -> Option<usize> {
        let entries: Vec<_> = threads
            .iter()
            .map(|(thread, messages, older, stale)| Entry {
                thread,
                messages,
                older: *older,
                stale: *stale,
            })
            .collect();
        store.sync("server", account, &entries, chats, events)
    }

    #[test]
    fn records_round_trip_incrementally_and_skip_unchanged_state() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::new(Some(dir.path().into()));
        let a = Arc::new(vec![message("a1", "one"), message("a2", "two")]);
        let b = Arc::new(vec![message("b1", "only")]);
        let chats = vec![chat("a", "a2"), chat("b", "b1")];
        store.chats_changed();
        let first = sync(
            &mut store,
            "me",
            &[("b", &b, None, true), ("a", &a, Some("older-a"), false)],
            &chats,
            "41",
        );
        assert_eq!(first, Some(5));
        // Nothing changed: no transaction at all.
        assert_eq!(
            sync(
                &mut store,
                "me",
                &[("b", &b, None, true), ("a", &a, Some("older-a"), false)],
                &chats,
                "41"
            ),
            None
        );
        // Prepend an older page, edit one message, drop the other conversation.
        let mut grown = vec![message("a0", "zero")];
        grown.extend(a.iter().cloned());
        grown[2] = message("a2", "edited");
        let a = Arc::new(grown);
        let rows = sync(&mut store, "me", &[("a", &a, None, false)], &chats, "42");
        // a0 inserted, a1 moved, a2 rewritten (b's rows cascade with its thread).
        assert_eq!(rows, Some(3));
        drop(store);

        let mut store = Store::new(Some(dir.path().into()));
        assert!(
            store
                .restore("server", "someone-else")
                .is_none_or(|r| r.histories.is_empty())
        );
        let restored = store.restore("server", "me").unwrap();
        assert_eq!(restored.events.as_deref(), Some("42"));
        assert_eq!(restored.histories.len(), 1);
        assert_eq!(restored.histories[0].thread, "a");
        assert_eq!(restored.histories[0].cursor, None);
        assert_eq!(*restored.histories[0].messages, *a);
        assert!(restored.stale.is_empty());
        assert_eq!(restored.chats.len(), 2);
        assert_eq!(restored.chats[1].title(), "B");
        assert_eq!(restored.chats[0].unread_count, 2);
        // Restored records count as written: an identical sync is free.
        let a = restored.histories[0].messages.clone();
        assert_eq!(
            sync(
                &mut store,
                "me",
                &[("a", &a, None, false)],
                &restored.chats,
                "42"
            ),
            None
        );
    }

    #[test]
    fn recency_and_stale_marks_survive_and_failed_writes_keep_the_previous_copy() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::new(Some(dir.path().into()));
        let a = Arc::new(vec![message("a1", "one")]);
        let b = Arc::new(vec![message("b1", "two")]);
        sync(
            &mut store,
            "me",
            &[("b", &b, None, true), ("a", &a, None, false)],
            &[],
            "10",
        )
        .unwrap();
        // A failing write must not advance the cursor without its records.
        store
            .open
            .as_ref()
            .unwrap()
            .db
            .conn
            .execute_batch("PRAGMA query_only=ON")
            .unwrap();
        let newer = Arc::new(vec![message("a1", "one"), message("a2", "lost")]);
        assert!(
            sync(
                &mut store,
                "me",
                &[("b", &b, None, false), ("a", &newer, None, false)],
                &[],
                "11"
            )
            .is_none()
        );
        // Disabled for this profile for the rest of the session.
        assert!(sync(&mut store, "me", &[("a", &newer, None, false)], &[], "12").is_none());
        drop(store);
        let restored = Store::new(Some(dir.path().into()))
            .restore("server", "me")
            .unwrap();
        assert_eq!(restored.events.as_deref(), Some("10"));
        let order: Vec<_> = restored
            .histories
            .iter()
            .map(|h| h.thread.as_str())
            .collect();
        assert_eq!(order, ["b", "a"]);
        assert_eq!(restored.stale, ["b"]);
        assert_eq!(restored.histories[1].messages.len(), 1);
    }

    #[test]
    fn unreadable_records_discard_the_copy_and_a_disabled_store_does_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::new(Some(dir.path().into()));
        let a = Arc::new(vec![message("a1", "one")]);
        sync(&mut store, "me", &[("a", &a, None, false)], &[], "5").unwrap();
        store
            .open
            .as_ref()
            .unwrap()
            .db
            .conn
            .execute("UPDATE messages SET payload=x'7b'", [])
            .unwrap();
        drop(store);
        let mut store = Store::new(Some(dir.path().into()));
        assert!(store.restore("server", "me").is_none());
        let restored = store.restore("server", "me").unwrap();
        assert!(restored.histories.is_empty() && restored.events.is_none());

        let mut disabled = Store::default();
        assert!(disabled.restore("server", "me").is_none());
        assert!(sync(&mut disabled, "me", &[("a", &a, None, false)], &[], "5").is_none());
    }
}
