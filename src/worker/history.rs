//! Catalog pages are newest first. Only a shared ID connects a fresh view
//! to an older cached range. Timestamps need not uniquely order messages.
//!
//! A late message can sort inside the cached range, below the pages a
//! refresh reads. Callers pass the IDs of commits seen since the last read;
//! if one is in neither the fresh pages nor the cache, the cached prefix is
//! dropped instead of kept, so the stretch never hides a gap.
use super::*;
use std::collections::HashSet;

const PAGE: usize = 50;
pub(super) const PREFETCH_PAGES: usize = 3;
const BRIDGE_PAGES: usize = 6;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Read {
    Latest,
    Prefetch,
    Older,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn read(
    backend: &Backend,
    account: &str,
    thread: &str,
    current: &[Message],
    older: Option<&str>,
    mode: Read,
    required: &HashSet<String>,
    cancelled: impl Fn() -> bool,
) -> Result<Option<CachedHistory>> {
    let start = Instant::now();
    let mut cursor = if mode == Read::Older {
        older.map(str::to_owned)
    } else {
        None
    };
    let mut recovering = false;
    let mut fresh = Vec::new();
    let mut removed = HashSet::new();
    let mut seen = HashSet::new();
    let mut partial = false;
    let mut pages = 0;
    let limit = match mode {
        Read::Prefetch => PREFETCH_PAGES,
        Read::Latest => BRIDGE_PAGES,
        Read::Older => current.len().div_ceil(PAGE) + BRIDGE_PAGES,
    };
    let positions: HashMap<_, _> = current
        .iter()
        .enumerate()
        .map(|(i, m)| (m.id.as_str(), i))
        .collect();
    let mut overlap = None;
    loop {
        if cancelled() {
            return Ok(None);
        }
        let result = backend.catalog::<CatalogPage<Message>>(
            account,
            "messages",
            Some(thread),
            CatalogQuery {
                limit: Some(PAGE),
                cursor: cursor.clone(),
            },
        );
        let page = match result {
            Err(error)
                if mode == Read::Older
                    && !recovering
                    && pages == 0
                    && (crate::backend::has_code(&error, "pagination_cursor_expired")
                        || crate::backend::has_code(&error, "cursor_expired")) =>
            {
                log::debug!("history pagination expired, rebuilding loaded range");
                recovering = true;
                cursor = None;
                continue;
            }
            result => result?,
        };
        if cancelled() {
            return Ok(None);
        }
        pages += 1;
        partial |= page.partial();
        cursor = page.next_cursor;
        for item in page.items {
            match item {
                CatalogItem::Removed { id, .. } => {
                    removed.insert(id);
                }
                CatalogItem::Resource(m) if seen.insert(m.id.clone()) => {
                    if let Some(&index) = positions.get(m.id.as_str()) {
                        overlap = Some(overlap.map_or(index, |old: usize| old.min(index)));
                    }
                    fresh.push(m);
                }
                _ => {}
            }
        }
        let exhausted = cursor.is_none();
        let capped = pages >= limit;
        let prepend = mode == Read::Older && !recovering;
        if recovering {
            // A new view has its own cursor. Walk to the old anchor and
            // fetch past it even when the anchor ends a page exactly.
            let past_anchor = current.first().is_some_and(|m| {
                seen.contains(&m.id) && fresh.last().is_some_and(|last| last.id != m.id)
            });
            if !past_anchor && !exhausted {
                if capped {
                    return Err(Error::HistoryBoundary);
                }
                continue;
            }
        } else if prepend {
            if fresh.is_empty() && !exhausted && !capped {
                continue;
            }
        } else if !current.is_empty() && overlap.is_none() {
            if !exhausted && !capped {
                continue;
            }
            if mode == Read::Prefetch {
                return Ok(None);
            }
        } else if current.is_empty() && fresh.is_empty() && !exhausted && !capped {
            continue;
        }
        if partial && !current.is_empty() && (recovering || (!prepend && overlap.is_none())) {
            return Err(Error::HistoryBoundary);
        }
        fresh.reverse();
        fresh.retain(|m| !removed.contains(&m.id));
        let keep = |m: &&Message| !removed.contains(&m.id) && !seen.contains(&m.id);
        if prepend {
            fresh.extend(current.iter().filter(keep).cloned());
        } else if !recovering
            && let Some(prefix) = overlap
            && prefix > 0
            && (!exhausted || partial)
            && required
                .iter()
                .all(|id| seen.contains(id) || positions.contains_key(id.as_str()))
        {
            let mut merged: Vec<_> = current[..prefix].iter().filter(keep).cloned().collect();
            merged.extend(fresh);
            fresh = merged;
            cursor = older.map(str::to_owned);
        }
        let unplaced = required
            .iter()
            .filter(|id| !seen.contains(*id) && !positions.contains_key(id.as_str()))
            .count();
        log::debug!(
            "history mode={mode:?} pages={pages} unplaced={unplaced} recovering={recovering} partial={partial} overlap={} loaded={} elapsed_us={}",
            overlap.is_some(),
            fresh.len(),
            start.elapsed().as_micros()
        );
        return Ok(Some(CachedHistory {
            thread: thread.to_owned(),
            messages: Arc::new(fresh),
            cursor,
        }));
    }
}
