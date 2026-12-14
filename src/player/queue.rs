//! Pure playback-queue logic (PLAN.md Phase 4): insertion modes, shuffle,
//! repeat, next/prev history. No I/O — everything here is unit-testable.

use std::collections::HashMap;

use crate::jellyfin::models::Track;

pub type EntryId = u64;

#[derive(Debug, Clone, PartialEq)]
pub struct QueueEntry {
    pub id: EntryId,
    pub track: Track,
}

/// Where an enqueue lands relative to the cursor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnqueueMode {
    /// Back of the queue.
    End,
    /// Immediately after the current track.
    Next,
    /// Becomes the current track at once (previous current shifts back one).
    Now,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RepeatMode {
    #[default]
    Off,
    /// Replay the current track forever.
    One,
    /// Wrap around at the end.
    All,
}

/// The queue plus its modes. `order` holds `EntryId`s in playback sequence;
/// `entries` is the id-keyed store (a map: lookups on the publish path are
/// O(1), #24). The cursor indexes `order`.
#[derive(Debug, Clone)]
pub struct PlayQueue {
    entries: HashMap<EntryId, QueueEntry>,
    next_id: EntryId,
    order: Vec<EntryId>,
    cursor: usize,
    shuffle: bool,
    repeat: RepeatMode,
    /// xorshift64* state so tests are deterministic.
    rng: u64,
    /// Entries visited via skip/back (for `prev`), stored as ids so queue
    /// reorders and shuffle toggles cannot invalidate them.
    history: Vec<EntryId>,
}

impl PlayQueue {
    pub fn new(seed: u64) -> Self {
        Self {
            entries: HashMap::new(),
            next_id: 1,
            order: Vec::new(),
            cursor: 0,
            shuffle: false,
            repeat: RepeatMode::Off,
            rng: seed.max(1),
            history: Vec::new(),
        }
    }

    fn next_rand(&mut self) -> u64 {
        // xorshift64*
        let mut x = self.rng;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.rng = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    pub fn shuffle(&self) -> bool {
        self.shuffle
    }

    pub fn repeat(&self) -> RepeatMode {
        self.repeat
    }

    pub fn set_repeat(&mut self, mode: RepeatMode) {
        self.repeat = mode;
    }

    /// Turn shuffle on/off. Turning it on re-permutes everything *after* the
    /// current track; the current keeps playing.
    pub fn set_shuffle(&mut self, on: bool) {
        self.shuffle = on;
        if !self.order.is_empty() {
            let cur = self.current_id();
            if on {
                self.rebuild_order_keeping_current(cur);
            } else {
                // Restore insertion order, keeping the audible track current.
                // `entries` is a map, so rebuild from ascending ids — they
                // are monotonic and never reused, hence insertion order (#24).
                self.order = (1..self.next_id)
                    .filter(|id| self.entries.contains_key(id))
                    .collect();
                self.cursor = cur.and_then(|c| self.position_of_id(c)).unwrap_or(0);
            }
        }
    }

    pub fn position_of_id(&self, id: EntryId) -> Option<usize> {
        self.order.iter().position(|&x| x == id)
    }

    /// The entry that plays after the current one (no wrap; no mutation).
    /// Repeat::All wrap is handled by `advance_on_finish` at run-out.
    pub fn peek_next(&self) -> Option<EntryId> {
        if self.order.is_empty() {
            return None;
        }
        match self.repeat {
            RepeatMode::One => self.current_id(),
            RepeatMode::All => Some(self.order[(self.cursor + 1) % self.order.len()]),
            RepeatMode::Off => self.order.get(self.cursor + 1).copied(),
        }
    }

    /// Point the cursor at `id` without touching history (backend follow).
    pub fn jump_to_id(&mut self, id: EntryId) -> bool {
        match self.position_of_id(id) {
            Some(pos) => {
                self.cursor = pos;
                true
            }
            None => false,
        }
    }

    fn current_id(&self) -> Option<EntryId> {
        self.order.get(self.cursor).copied()
    }

    fn rebuild_order_keeping_current(&mut self, cur: Option<EntryId>) {
        let mut rest: Vec<EntryId> = self
            .order
            .iter()
            .copied()
            .filter(|id| Some(*id) != cur)
            .collect();
        // Fisher–Yates, excluding the current track (it becomes the head).
        for i in (1..rest.len()).rev() {
            let j = (self.next_rand() % (i as u64 + 1)) as usize;
            rest.swap(i, j);
        }
        self.order = cur.into_iter().chain(rest).collect();
        // Current sits at the head of the remaining order.
        self.cursor = 0;
    }

    fn make_entry(&mut self, track: Track) -> EntryId {
        let id = self.next_id;
        self.next_id += 1;
        self.entries.insert(id, QueueEntry { id, track });
        id
    }

    /// Restore a persisted queue: the saved order becomes the playback
    /// order as-is (no reshuffle), cursor at `current`.
    pub fn restore(
        &mut self,
        tracks: Vec<Track>,
        current: usize,
        shuffle: bool,
        repeat: RepeatMode,
    ) -> Option<EntryId> {
        self.entries.clear();
        self.order.clear();
        self.history.clear();
        self.next_id = 1;
        for t in tracks {
            let id = self.make_entry(t);
            self.order.push(id);
        }
        self.shuffle = shuffle;
        self.repeat = repeat;
        self.cursor = current.min(self.order.len().saturating_sub(1));
        self.current_id()
    }

    /// Append tracks to the back. Returns their ids (insertion order).
    pub fn push_end(&mut self, tracks: Vec<Track>) -> Vec<EntryId> {
        let ids: Vec<_> = tracks
            .into_iter()
            .map(|t| self.make_entry(t))
            .collect();
        for &id in &ids {
            if self.shuffle {
                // Random slot after the cursor.
                let lo = (self.cursor + 1).min(self.order.len());
                let hi = self.order.len().max(lo);
                let pos = if hi > lo {
                    lo + (self.next_rand() % (hi as u64 - lo as u64 + 1)) as usize
                } else {
                    hi
                };
                self.order.insert(pos, id);
            } else {
                self.order.push(id);
            }
        }
        ids
    }

    /// Insert so these play right after the *current* track, in order.
    pub fn insert_next(&mut self, tracks: Vec<Track>) -> Vec<EntryId> {
        let ids: Vec<_> = tracks
            .into_iter()
            .map(|t| self.make_entry(t))
            .collect();
        let at = (self.cursor + 1).min(self.order.len());
        for (k, id) in ids.iter().enumerate() {
            self.order.insert(at + k, *id);
        }
        ids
    }

    /// Insert as the current slot (the old current shifts one later).
    pub fn play_now(&mut self, track: Track) -> EntryId {
        let id = self.make_entry(track);
        if self.order.is_empty() {
            self.order.push(id);
            self.cursor = 0;
        } else {
            self.order.insert(self.cursor, id);
        }
        id
    }

    pub fn current(&self) -> Option<&QueueEntry> {
        let id = self.current_id()?;
        self.entries.get(&id)
    }

    /// One entry by id — direct map lookup, no order scan (#24).
    pub fn entry(&self, id: EntryId) -> Option<&QueueEntry> {
        self.entries.get(&id)
    }

    /// The playback order as ids — borrowed, for cheap structural compares
    /// (#24; the snapshot path still needs the owned [`ordered`]).
    pub fn ids_in_order(&self) -> impl Iterator<Item = EntryId> + '_ {
        self.order.iter().copied()
    }

    /// Entries in playback order (for snapshots). O(n) map hits — the
    /// clones are inherent: [`crate::player::Snapshot`] owns its queue.
    pub fn ordered(&self) -> Vec<QueueEntry> {
        self.order
            .iter()
            .filter_map(|id| self.entries.get(id))
            .cloned()
            .collect()
    }

    pub fn len(&self) -> usize {
        self.order.len()
    }

    pub fn is_empty(&self) -> bool {
        self.order.is_empty()
    }

    /// Natural end of the current track. `Some(id)` = what to play next
    /// (same id for Repeat::One), `None` = queue exhausted.
    pub fn advance_on_finish(&mut self) -> Option<EntryId> {
        match self.repeat {
            RepeatMode::One => self.current_id(),
            _ => self.step_forward(true),
        }
    }

    /// User "next": skips even when Repeat::One is set.
    pub fn advance_manual(&mut self) -> Option<EntryId> {
        self.step_forward(false)
    }

    fn step_forward(&mut self, natural: bool) -> Option<EntryId> {
        if self.order.is_empty() {
            return None;
        }
        if self.cursor + 1 < self.order.len() {
            if let Some(cur) = self.current_id() {
                self.history.push(cur);
            }
            self.cursor += 1;
            Some(self.order[self.cursor])
        } else if self.repeat == RepeatMode::All && !self.order.is_empty() {
            self.history.clear();
            self.cursor = 0;
            if self.shuffle && natural {
                let first = self.order[0];
                self.rebuild_order_keeping_current(Some(first));
            }
            Some(self.order[0])
        } else {
            None
        }
    }

    /// User "prev": restart the current track if it has been playing a while,
    /// else walk the history (or the linear predecessor).
    pub fn back(&mut self) -> Option<EntryId> {
        while let Some(id) = self.history.pop() {
            if let Some(pos) = self.position_of_id(id) {
                self.cursor = pos;
                return Some(self.order[self.cursor]);
            }
            // Entry was removed meanwhile: skip it and try the next history id.
        }
        if self.cursor > 0 {
            self.cursor -= 1;
            Some(self.order[self.cursor])
        } else {
            self.current_id() // restart first track
        }
    }

    /// Jump to a queue position (0-based, playback order).
    pub fn jump(&mut self, pos: usize) -> Option<EntryId> {
        if pos < self.order.len() {
            if pos != self.cursor {
                if let Some(cur) = self.current_id() {
                    self.history.push(cur);
                }
            }
            self.cursor = pos;
            Some(self.order[self.cursor])
        } else {
            None
        }
    }

    /// Remove an entry. If it was the current track, the cursor stays put so
    /// the *following* entry becomes current (or the queue ends).
    /// Returns (was_current, next_to_play).
    pub fn remove(&mut self, id: EntryId) -> (bool, Option<EntryId>) {
        let Some(pos) = self.position_of_id(id) else {
            return (false, None);
        };
        let was_current = pos == self.cursor;
        self.order.remove(pos);
        self.entries.remove(&id);
        self.history.retain(|&h| h != id);
        if pos < self.cursor {
            self.cursor -= 1;
        }
        let next = if was_current {
            if self.cursor >= self.order.len() {
                if self.repeat == RepeatMode::All && !self.order.is_empty() {
                    self.cursor = 0;
                    Some(self.order[0])
                } else {
                    self.cursor = self.cursor.min(self.order.len().saturating_sub(1));
                    None
                }
            } else {
                Some(self.order[self.cursor])
            }
        } else {
            self.current_id()
        };
        (was_current, next)
    }

    /// Move the entry with `id` to position `to` in playback order.
    pub fn reposition(&mut self, id: EntryId, to: usize) -> bool {
        let Some(from) = self.position_of_id(id) else {
            return false;
        };
        let to = to.min(self.order.len() - 1);
        if from == to {
            return true;
        }
        let cur = self.current_id();
        self.order.remove(from);
        self.order.insert(to, id);
        if let Some(c) = cur {
            self.cursor = self.position_of_id(c).unwrap_or(self.cursor);
        }
        true
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.cursor = 0;
        self.history.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn track(n: u32) -> Track {
        Track {
            id: format!("t{n}"),
            title: format!("Track {n}"),
            artists: vec!["A".into()],
            artist_ids: vec![],
            album: None,
            album_id: None,
            duration: Duration::from_secs(100 + n as u64),
            cover_item_id: None,
            normalization_gain: None,
            container: Some("flac".into()),
            codec: None,
            size_bytes: None,
        }
    }

    fn ids(q: &PlayQueue) -> Vec<u64> {
        q.ordered().iter().map(|e| e.id).collect()
    }

    #[test]
    fn insert_modes_and_order() {
        let mut q = PlayQueue::new(42);
        let a = q.push_end(vec![track(1), track(2), track(3)]);
        assert_eq!(a, vec![1, 2, 3]);
        q.jump(0); // current = id 1
        q.insert_next(vec![track(9)]);
        assert_eq!(ids(&q), vec![1, 4, 2, 3]);
        q.play_now(track(8));
        assert_eq!(ids(&q), vec![5, 1, 4, 2, 3]);
        assert_eq!(q.current().unwrap().id, 5);
        assert_eq!(q.current().unwrap().track.title, "Track 8");
    }

    #[test]
    fn linear_next_prev_and_history() {
        let mut q = PlayQueue::new(7);
        q.push_end(vec![track(1), track(2), track(3)]);
        assert_eq!(q.current().unwrap().id, 1);
        assert_eq!(q.advance_manual(), Some(2));
        assert_eq!(q.advance_manual(), Some(3));
        assert_eq!(q.advance_manual(), None); // exhausted
        assert_eq!(q.back(), Some(2)); // history
        assert_eq!(q.back(), Some(1));
        assert_eq!(q.back(), Some(1)); // already at first: restart
    }

    #[test]
    fn repeat_all_wraps_repeat_one_stays() {
        let mut q = PlayQueue::new(7);
        q.push_end(vec![track(1), track(2)]);
        q.set_repeat(RepeatMode::All);
        q.jump(1); // last
        assert_eq!(q.advance_on_finish(), Some(1)); // wrapped
        q.set_repeat(RepeatMode::One);
        assert_eq!(q.advance_on_finish(), Some(1)); // same track again
        assert_eq!(q.advance_manual(), Some(2)); // manual next beats One
        q.set_repeat(RepeatMode::Off);
        assert_eq!(q.advance_manual(), None);
    }

    #[test]
    fn shuffle_is_permutation_and_keeps_current() {
        let mut q = PlayQueue::new(1234);
        q.push_end((1..=10).map(track).collect());
        q.jump(4); // current = id 5
        let cur = q.current().unwrap().id;
        q.set_shuffle(true);
        let mut sorted = ids(&q);
        sorted.sort();
        assert_eq!(sorted, (1..=10).collect::<Vec<_>>()); // no loss/dupes
        assert_eq!(q.current().unwrap().id, cur); // current preserved
        assert_eq!(q.order[0], cur); // and at head of remaining order
        // Determinism: same seed -> same order.
        let mut q2 = PlayQueue::new(1234);
        q2.push_end((1..=10).map(track).collect());
        q2.jump(4);
        q2.set_shuffle(true);
        assert_eq!(ids(&q), ids(&q2));
        // Turning shuffle off restores insertion order after current.
        q.set_shuffle(false);
        assert_eq!(ids(&q), (1..=10).collect::<Vec<_>>());
    }

    #[test]
    fn shuffle_push_end_and_next_semantics() {
        let mut q = PlayQueue::new(99);
        q.push_end((1..=6).map(track).collect());
        q.set_shuffle(true);
        let before = q.len();
        q.jump(2);
        let cur = q.current().unwrap().id;
        let added = q.push_end(vec![track(7), track(8)]);
        assert_eq!(q.len(), before + 2);
        assert_eq!(q.current().unwrap().id, cur);
        // insert_next still lands right after current
        let n = q.position_of_id(cur).unwrap();
        q.insert_next(vec![track(9)]);
        assert_eq!(q.order[n + 1], added.last().unwrap() + 1);
        // natural advance follows the shuffled order
        assert_eq!(q.advance_manual(), Some(q.order[n + 1]));
    }

    #[test]
    fn remove_current_and_others() {
        let mut q = PlayQueue::new(5);
        q.push_end(vec![track(1), track(2), track(3)]);
        q.jump(0);
        // remove a later entry: current untouched
        let (was, next) = q.remove(3);
        assert!(!was);
        assert_eq!(next, Some(1));
        assert_eq!(ids(&q), vec![1, 2]);
        // remove current: following becomes current
        let (was, next) = q.remove(1);
        assert!(was);
        assert_eq!(next, Some(2));
        assert_eq!(q.current().unwrap().id, 2);
        // remove last current: queue ends
        let (was, next) = q.remove(2);
        assert!(was);
        assert_eq!(next, None);
        assert!(q.is_empty());
    }

    #[test]
    fn reposition_moves_within_order() {
        let mut q = PlayQueue::new(5);
        q.push_end(vec![track(1), track(2), track(3)]);
        assert!(q.reposition(1, 2));
        assert_eq!(ids(&q), vec![2, 3, 1]);
        // The moved track was the audible one; the cursor follows it.
        assert_eq!(q.current().unwrap().id, 1);
        assert!(!q.reposition(99, 0)); // unknown id
        assert!(q.reposition(1, 999)); // clamps to end (already last)
        // Moving another entry does not disturb the cursor.
        assert!(q.reposition(3, 0));
        assert_eq!(ids(&q), vec![3, 2, 1]);
        assert_eq!(q.current().unwrap().id, 1);
        let next = q.advance_manual();
        assert_eq!(next, None); // already last
    }

    #[test]
    fn clear_resets_everything() {
        let mut q = PlayQueue::new(5);
        q.push_end(vec![track(1), track(2)]);
        q.advance_manual();
        q.clear();
        assert!(q.is_empty());
        assert!(q.current().is_none());
        assert_eq!(q.advance_manual(), None);
        // ids never reused
        let a = q.push_end(vec![track(3)]);
        assert_eq!(a, vec![3]);
    }

    #[test]
    fn prev_survives_reorder_and_shuffle_toggle() {
        // Regression: history stored order positions, so reordering or
        // toggling shuffle made "prev" resume the wrong track.
        let mut q = PlayQueue::new(5);
        q.push_end(vec![track(1), track(2), track(3)]);
        q.advance_manual(); // current 2, history [1]
        assert!(q.reposition(3, 0)); // order [3,1,2]
        assert_eq!(q.back(), Some(1)); // the track actually played before
        assert_eq!(q.current().unwrap().id, 1);
        // Shuffle toggle must not invalidate history either.
        q.advance_manual(); // current 2 again (order [3,1,2] -> cursor 2)
        let cur = q.current().unwrap().id;
        q.set_shuffle(true);
        q.set_shuffle(false);
        assert_eq!(q.current().unwrap().id, cur);
        assert_eq!(q.back(), Some(1));
    }

    #[test]
    fn prev_skips_removed_history_entries() {
        let mut q = PlayQueue::new(5);
        q.push_end(vec![track(1), track(2), track(3)]);
        q.advance_manual(); // 2, history [1]
        q.advance_manual(); // 3, history [1,2]
        q.remove(2); // history entry gone
        assert_eq!(q.back(), Some(1)); // skips removed 2, lands on 1
    }

    #[test]
    fn shuffle_off_restores_insertion_order_after_removals() {
        // `entries` is a HashMap (#24): turning shuffle off must rebuild the
        // order from ascending ids (insertion order), not hash order.
        let mut q = PlayQueue::new(5);
        q.push_end(vec![track(1), track(2), track(3)]);
        q.remove(2);
        q.set_shuffle(true);
        q.set_shuffle(false);
        assert_eq!(ids(&q), vec![1, 3]);
        // Single-entry lookups agree with the ordered view.
        for e in q.ordered() {
            assert_eq!(q.entry(e.id).unwrap().track.title, e.track.title);
        }
        assert!(q.entry(999).is_none());
    }
}
