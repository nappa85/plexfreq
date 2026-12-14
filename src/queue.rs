use crate::{model::Item, Error, Result};
use rand::seq::SliceRandom;
use serde::{Deserialize, Serialize};

#[derive(
    Default,
    Clone,
    Copy,
    Deserialize,
    Serialize,
    PartialEq,
    Debug,
    strum::Display,
    strum::EnumString,
    strum::IntoStaticStr,
    strum::EnumIter,
)]
#[serde(rename_all = "lowercase")]
#[strum(serialize_all = "lowercase")]
pub enum Repeat {
    #[default]
    Off,
    All,
    One,
}

pub const MAX_QUEUE: usize = 10_000;

/// What a queue needs from its entries. Public because the public `Queue<T>`
/// names it in its bounds; the program uses `Item`, verification a small type.
pub trait QueueEntry: Clone {
    /// Only tracks can be queued.
    fn is_track(&self) -> bool;
}
impl QueueEntry for Item {
    fn is_track(&self) -> bool {
        self.kind == crate::model::ItemKind::Track
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Queue<T = Item> {
    items: Vec<T>,
    current: Option<usize>,
    repeat: Repeat,
    shuffled: bool,
    order: Vec<usize>,
    cursor: usize,
    /// Identity of this queue's content, replaced by every mutation. Random
    /// rather than counted so two independent queues (a cleared queue, a
    /// deserialized one) can never share a revision with different content.
    /// Persistence uses it to skip rewriting an unchanged queue.
    #[serde(skip, default = "fresh_revision")]
    revision: u64,
}

fn fresh_revision() -> u64 {
    rand::random()
}

/// Whether `order` holds each of `0..len` exactly once.
fn is_permutation(order: &[usize], len: usize) -> bool {
    let mut seen = vec![false; len];
    order.len() == len
        && order
            .iter()
            .all(|&i| i < len && !std::mem::replace(&mut seen[i], true))
}

/// Random playback order. Separate so verification can model the randomness.
fn shuffle_order(order: &mut [usize]) {
    order.shuffle(&mut rand::rng());
}

impl<T> Default for Queue<T> {
    fn default() -> Self {
        Self {
            items: Vec::new(),
            current: None,
            repeat: Repeat::default(),
            shuffled: false,
            order: Vec::new(),
            cursor: 0,
            revision: fresh_revision(),
        }
    }
}

impl<T: QueueEntry> Queue<T> {
    pub fn items(&self) -> &[T] {
        &self.items
    }
    pub fn current(&self) -> Option<usize> {
        self.current
    }
    pub fn repeat(&self) -> Repeat {
        self.repeat
    }
    pub fn shuffled(&self) -> bool {
        self.shuffled
    }
    pub fn revision(&self) -> u64 {
        self.revision
    }
    /// Re-attach the revision a persisted queue was saved under.
    pub(crate) fn restore_revision(&mut self, revision: u64) {
        self.revision = revision;
    }
    fn touch(&mut self) {
        self.revision = fresh_revision();
    }
    pub fn set_repeat(&mut self, repeat: Repeat) {
        if self.repeat != repeat {
            self.repeat = repeat;
            self.touch();
        }
    }
    /// Replace the current track's metadata (e.g. with its cached or resolved
    /// form). Returns the replaced item, or None without a current track.
    pub fn replace_track(&mut self, item: T) -> Option<T> {
        let index = self.current?;
        let slot = self.items.get_mut(index)?;
        let old = std::mem::replace(slot, item);
        self.touch();
        Some(old)
    }
    /// Edit item metadata in place (e.g. ratings, stripped artwork).
    pub fn update_items(&mut self, mut edit: impl FnMut(&mut T)) {
        self.items.iter_mut().for_each(&mut edit);
        self.touch();
    }
    pub fn validate(&self) -> Result<()> {
        if self.items.len() > MAX_QUEUE
            || self.items.iter().any(|i| !i.is_track())
            || !is_permutation(&self.order, self.items.len())
            || self
                .current
                .is_some_and(|i| self.order.get(self.cursor) != Some(&i))
        {
            return Err(Error::Input("Saved queue is invalid"));
        }
        // Cursor must always address a live playback slot, even after natural
        // end (current == None retains the last slot for previous()). Without
        // this a corrupt persisted cursor survives restarts.
        if self.order.is_empty() {
            if self.cursor != 0 {
                return Err(Error::Input("Saved queue is invalid"));
            }
        } else if self.cursor >= self.order.len() {
            return Err(Error::Input("Saved queue is invalid"));
        }
        Ok(())
    }
    pub fn insert(&mut self, items: Vec<T>, next: bool) -> Result<()> {
        if items.is_empty()
            || self.items.len() + items.len() > MAX_QUEUE
            || items.iter().any(|i| !i.is_track())
        {
            return Err(Error::Input("Choose tracks for the queue (maximum 10000)"));
        }
        let first = self.items.len();
        let count = items.len();
        let at = if next && self.current.is_some() {
            if self.cursor >= self.order.len() {
                return Err(Error::Input("Saved queue is invalid"));
            }
            self.cursor + 1
        } else {
            self.order.len()
        };
        self.items.extend(items);
        self.order.splice(at..at, first..first + count);
        self.touch();
        Ok(())
    }
    pub fn remove(&mut self, index: usize) -> Result<bool> {
        if index >= self.items.len() {
            return Err(Error::Input("Invalid queue index"));
        }
        let active = self.current == Some(index);
        let position = self
            .order
            .iter()
            .position(|i| *i == index)
            .ok_or(Error::Input("Invalid queue order"))?;
        self.touch();
        self.items.remove(index);
        self.order.remove(position);
        for i in &mut self.order {
            if *i > index {
                *i -= 1;
            }
        }
        if active {
            self.cursor = position.min(self.order.len().saturating_sub(1));
            self.current = self.order.get(position).copied();
        } else {
            if position < self.cursor {
                self.cursor = self.cursor.saturating_sub(1);
            }
            self.current = self.current.map(|i| if i > index { i - 1 } else { i });
        }
        self.cursor = self.cursor.min(self.order.len().saturating_sub(1));
        Ok(active)
    }
    pub fn move_item(&mut self, from: usize, to: usize) -> Result<()> {
        // Manual reorder exits shuffle: the displayed (playback) order becomes
        // the new physical order. Covered by queue_edit regression.
        if from >= self.items.len() || to >= self.items.len() {
            return Err(Error::Input("Invalid queue index"));
        }
        if from == to {
            return Ok(());
        }
        self.touch();
        let remap = |i| {
            if i == from {
                to
            } else if from < to && i > from && i <= to {
                i - 1
            } else if to < from && i >= to && i < from {
                i + 1
            } else {
                i
            }
        };
        let current = self.current.map(remap);
        if self.current.is_none() {
            if let Some(last) = self.order.get_mut(self.cursor) {
                *last = remap(*last);
            }
        }
        let item = self.items.remove(from);
        self.items.insert(to, item);
        self.current = current;
        self.shuffled = false;
        self.reorder();
        Ok(())
    }
    pub fn presentation(&self) -> Self {
        let mut q = Self {
            repeat: self.repeat,
            ..Self::default()
        };
        // This editable copy has materialized playback order, not shuffle policy.
        // UI snapshots must read the policy from the original queue.
        // Never panic on corrupt persisted order: keep only addressable items
        // and clamp the playback slot. Worker threads must survive bad state.
        // A dangling current (pointing outside items/order) must not be
        // invented as a valid selection pointing at the wrong track.
        q.items = self
            .order
            .iter()
            .filter_map(|i| self.items.get(*i).cloned())
            .collect();
        if q.items.is_empty() {
            q.current = None;
            q.cursor = 0;
            q.order = Vec::new();
        } else {
            // Map the physical current index through the (filtered) old order
            // so a corrupt cursor cannot invent a selection pointing at the
            // wrong track. q.items preserves old order; its index of the
            // current physical id is the correct new cursor.
            let filtered: Vec<usize> = self
                .order
                .iter()
                .filter(|i| self.items.get(**i).is_some())
                .copied()
                .collect();
            let pos = self
                .current
                .and_then(|current| filtered.iter().position(|i| *i == current));
            if let Some(pos) = pos {
                q.cursor = pos.min(q.items.len().saturating_sub(1));
                q.current = Some(q.cursor);
            } else {
                q.cursor = self.cursor.min(q.items.len().saturating_sub(1));
                q.current = None;
            }
            q.order = (0..q.items.len()).collect();
        }
        q
    }
    pub fn physical_index(&self, index: usize) -> Result<usize> {
        self.order
            .get(index)
            .copied()
            .ok_or(Error::Input("Invalid queue index"))
    }
    pub fn replace(&mut self, items: Vec<T>, start: usize) -> Result<()> {
        if start >= items.len() || items.len() > MAX_QUEUE || items.iter().any(|i| !i.is_track()) {
            return Err(Error::Input(
                "Queue requires tracks and a valid start index",
            ));
        }
        self.items = items;
        self.current = Some(start);
        self.reorder();
        self.touch();
        Ok(())
    }

    fn reorder(&mut self) {
        if self.current.is_some_and(|index| index >= self.items.len()) {
            self.current = None;
        }
        let ended = if self.current.is_none() {
            self.order.get(self.cursor).copied()
        } else {
            None
        };
        self.order = (0..self.items.len()).collect();
        if self.shuffled {
            shuffle_order(&mut self.order);
            if let Some(current) = self.current {
                if let Some(p) = self.order.iter().position(|i| *i == current) {
                    self.order.swap(0, p);
                } else {
                    // Corrupt persisted order: drop the dangling selection
                    // instead of panicking the worker thread.
                    self.current = None;
                }
            } else if let Some(last) = ended {
                if let Some(p) = self.order.iter().position(|i| *i == last) {
                    let slot = self.cursor.min(self.order.len().saturating_sub(1));
                    self.order.swap(slot, p);
                }
            }
        }
        // Preserve the natural-end slot (current == None retains the last
        // audible position for previous()). Resetting to 0 here would make a
        // shuffle/move at queue end resume the first row instead of the last.
        let preserved = ended
            .and_then(|last| self.order.iter().position(|i| *i == last))
            .unwrap_or(self.cursor);
        self.cursor = match self.current {
            Some(c) => self.order.iter().position(|i| *i == c).unwrap_or(preserved),
            None => preserved,
        };
        if self.order.is_empty() {
            self.cursor = 0;
        } else {
            self.cursor = self.cursor.min(self.order.len().saturating_sub(1));
        }
    }

    pub fn shuffle(&mut self, enabled: bool) {
        self.touch();
        self.shuffled = enabled;
        self.reorder();
    }

    pub fn select(&mut self, index: usize) -> Result<()> {
        if index >= self.items.len() {
            return Err(Error::Input("Invalid queue index"));
        }
        let position = self
            .order
            .iter()
            .position(|i| *i == index)
            .ok_or(Error::Input("Invalid queue order"))?;
        self.current = Some(index);
        self.cursor = position;
        self.touch();
        Ok(())
    }

    pub fn advance(&mut self, automatic: bool) -> Option<&T> {
        self.touch();
        if self.current.is_none() {
            // Natural end retains the last slot for previous(). Tracks
            // enqueued afterwards sit past that slot (upcoming() lists them),
            // so advance into them first. Otherwise enabling repeat-all
            // afterwards must allow a restart instead of staying stuck; both
            // manual and automatic advancement wrap.
            if self.cursor.saturating_add(1) < self.order.len() {
                self.cursor += 1;
                self.current = self.order.get(self.cursor).copied();
                return self.track();
            }
            if self.repeat == Repeat::All && !self.order.is_empty() {
                self.cursor = 0;
                self.current = self.order.first().copied();
                return self.track();
            }
            return None;
        }
        if self.order.is_empty() {
            self.current = None;
            self.cursor = 0;
            return None;
        }
        if automatic && self.repeat == Repeat::One {
            return self.track();
        }
        if self.cursor.saturating_add(1) < self.order.len() {
            self.cursor = self.cursor.saturating_add(1);
        } else if self.repeat == Repeat::All {
            self.cursor = 0;
        } else {
            self.current = None;
            return None;
        }
        self.current = self.order.get(self.cursor).copied();
        self.track()
    }

    pub fn previous(&mut self) -> Option<&T> {
        self.touch();
        if self.order.is_empty() {
            return None;
        }
        if self.current.is_none() {
            // Natural end of queue: resume the last audible entry instead of
            // skipping it. `cursor` still points at the final playback slot.
            self.cursor = self.cursor.min(self.order.len().saturating_sub(1));
            self.current = Some(self.order[self.cursor]);
            return self.track();
        }
        self.cursor = self.cursor.min(self.order.len().saturating_sub(1));
        self.cursor = if self.cursor == 0 && self.repeat == Repeat::All {
            self.order.len() - 1
        } else {
            self.cursor.saturating_sub(1)
        };
        self.current = Some(self.order[self.cursor]);
        self.track()
    }

    /// Playback slot in `order`, retained across a natural end.
    pub fn cursor(&self) -> usize {
        self.cursor
    }
    /// End playback as a natural end does, with the cursor on `cursor` (the
    /// last audible slot) so that `previous()` and `upcoming()` keep their
    /// meaning.
    pub fn finish_at(&mut self, cursor: usize) {
        self.cursor = cursor.min(self.order.len().saturating_sub(1));
        self.current = None;
        self.touch();
    }
    pub fn track(&self) -> Option<&T> {
        self.current.and_then(|i| self.items.get(i))
    }

    pub fn at_end(&self) -> bool {
        self.current.is_some() && self.cursor.saturating_add(1) >= self.order.len()
    }
    pub fn upcoming(&self, count: usize) -> Vec<T> {
        // After natural end (current == None) newly enqueued tracks sit past
        // the last audible slot. Returning [] here leaves them unreachable for
        // prefetch and UI; list the suffix past the retained cursor instead.
        // With no new tracks the suffix is empty, preserving old behavior.
        let skip = if self.current.is_none() {
            self.cursor.saturating_add(1)
        } else {
            self.cursor
        };
        self.order
            .iter()
            .skip(skip)
            .take(count)
            .filter_map(|i| self.items.get(*i).cloned())
            .collect()
    }

    pub fn append(&mut self, items: Vec<T>) -> Result<()> {
        if items.is_empty() || items.iter().any(|i| !i.is_track()) {
            return Err(Error::Input("Radio returned no playable tracks"));
        }
        if self.items.len() + items.len() > MAX_QUEUE {
            return Err(Error::Input("Choose tracks for the queue (maximum 10000)"));
        }
        self.order
            .extend(self.items.len()..self.items.len() + items.len());
        self.items.extend(items);
        self.touch();
        Ok(())
    }

    pub fn trim_history(&mut self, keep: usize) {
        if self.order.is_empty() {
            return;
        }
        // Any change below (even clamping a corrupt cursor) is a new revision.
        self.touch();
        self.cursor = self.cursor.min(self.order.len().saturating_sub(1));
        let drop = self.cursor.saturating_sub(keep);
        if drop == 0 {
            return;
        }
        // Drop the oldest playback-order prefix. Works for both linear and
        // shuffled orders; the old linear-only path leaked memory for radio.
        let dropped: std::collections::BTreeSet<usize> =
            self.order.iter().take(drop).copied().collect();
        let mut mapping = vec![usize::MAX; self.items.len()];
        let mut items = Vec::with_capacity(self.items.len().saturating_sub(dropped.len()));
        for (old, item) in self.items.drain(..).enumerate() {
            if !dropped.contains(&old) {
                mapping[old] = items.len();
                items.push(item);
            }
        }
        self.items = items;
        let mut order = Vec::with_capacity(self.order.len().saturating_sub(drop));
        for old in self.order.iter().skip(drop) {
            let mapped = mapping.get(*old).copied().unwrap_or(usize::MAX);
            if mapped != usize::MAX {
                order.push(mapped);
            }
        }
        self.order = order;
        self.cursor = self.cursor.saturating_sub(drop);
        if let Some(current) = self.current {
            self.current = match mapping.get(current).copied() {
                Some(mapped) if mapped != usize::MAX => Some(mapped),
                // Current is never in the dropped prefix, but never panic on
                // corrupt state: stop instead of pointing out of bounds.
                _ => None,
            };
        }
        if self.order.is_empty() {
            self.cursor = 0;
            self.current = None;
        } else {
            self.cursor = self.cursor.min(self.order.len().saturating_sub(1));
        }
    }

    /// Step forward (as a manual next) over entries `skip` rejects, at most once
    /// around the queue. Returns whether it stepped at all.
    pub(crate) fn skip_forward(&mut self, mut skip: impl FnMut(&T) -> bool) -> bool {
        let mut hopped = false;
        for _ in 0..self.items.len() {
            match self.track() {
                Some(track) if skip(track) => {
                    hopped = true;
                    self.advance(false);
                }
                _ => break,
            }
        }
        hopped
    }
    /// Step back over entries `skip` rejects, at most once around the queue.
    /// Fails when nothing behind can be played.
    pub(crate) fn skip_back(&mut self, mut skip: impl FnMut(&T) -> bool) -> Result<()> {
        for _ in 0..self.items.len() {
            match self.track() {
                Some(track) if skip(track) => {
                    let cursor = self.cursor;
                    self.previous();
                    if self.cursor == cursor {
                        return Err(Error::Input("This track is no longer on the server"));
                    }
                }
                _ => return Ok(()),
            }
        }
        Err(Error::Input("This track is no longer on the server"))
    }
}

#[cfg(test)]
mod permutation_tests {
    use super::is_permutation;

    #[test]
    fn permutations_hold_each_slot_exactly_once() {
        assert!(is_permutation(&[], 0));
        assert!(is_permutation(&[2, 0, 1], 3));
        assert!(!is_permutation(&[0, 0, 1], 3));
        assert!(!is_permutation(&[0, 1], 3));
        assert!(!is_permutation(&[0, 1, 3], 3));
        assert!(!is_permutation(&[0, 1, 2, 0], 3));
    }
}

#[cfg(test)]
mod revision_tests {
    use super::*;

    fn track(id: &str) -> Item {
        Item {
            rating_key: id.into(),
            kind: crate::model::ItemKind::Track,
            ..Default::default()
        }
    }

    fn queue() -> Queue {
        let mut q = Queue::default();
        q.replace(vec![track("0"), track("1"), track("2")], 0)
            .unwrap();
        q
    }

    #[test]
    fn every_mutation_replaces_the_revision_and_reads_keep_it() {
        type Edit = fn(&mut Queue);
        let edits: [(&str, Edit); 11] = [
            ("insert", |q| q.insert(vec![track("3")], true).unwrap()),
            ("append", |q| q.append(vec![track("3")]).unwrap()),
            ("remove", |q| {
                q.remove(2).unwrap();
            }),
            ("move", |q| q.move_item(0, 2).unwrap()),
            ("shuffle", |q| q.shuffle(true)),
            ("select", |q| q.select(2).unwrap()),
            ("advance", |q| {
                q.advance(false);
            }),
            ("previous", |q| {
                q.previous();
            }),
            ("repeat", |q| q.set_repeat(Repeat::All)),
            ("replace_track", |q| {
                q.replace_track(track("9"));
            }),
            ("update_items", |q| q.update_items(|i| i.user_rating = 10.)),
        ];
        for (name, edit) in edits {
            let mut q = queue();
            let before = q.revision();
            edit(&mut q);
            assert_ne!(before, q.revision(), "{name} kept the revision");
        }
        let q = queue();
        let before = q.revision();
        let _ = (
            q.items(),
            q.current(),
            q.track(),
            q.upcoming(5),
            q.presentation(),
        );
        assert_eq!(before, q.revision());
        assert_eq!(before, q.clone().revision(), "clones share content");
        let mut same = q.clone();
        same.set_repeat(Repeat::Off);
        same.move_item(1, 1).unwrap();
        assert_eq!(before, same.revision(), "no-op edits keep the revision");
    }

    #[test]
    fn independent_queues_never_share_a_revision() {
        let restored: Queue =
            serde_json::from_value(serde_json::to_value(queue()).unwrap()).unwrap();
        assert_ne!(
            Queue::<Item>::default().revision(),
            Queue::<Item>::default().revision()
        );
        assert_ne!(queue().revision(), restored.revision());
    }
}

#[cfg(kani)]
mod proofs {
    //! Kani proofs. Queue sizes are concrete per harness (1..=3 tracks):
    //! with a symbolic length, CBMC unrolls every queue loop to the bound and
    //! even a one-track `replace` takes minutes; with concrete sizes each
    //! harness takes seconds. Track ids, positions, shuffle, repeat and
    //! natural-end state stay symbolic.
    use super::*;

    /// A tiny entry: an id and whether it is a track.
    #[derive(Clone, Copy, PartialEq, Debug)]
    struct Entry {
        id: u8,
        track: bool,
    }
    impl QueueEntry for Entry {
        fn is_track(&self) -> bool {
            self.track
        }
    }

    fn fake_revision() -> u64 {
        kani::any()
    }

    /// Any permutation of up to 3 slots is a possible shuffle.
    fn fake_shuffle(order: &mut [usize]) {
        for _ in 0..2 {
            let (a, b): (usize, usize) = (kani::any(), kani::any());
            if a < order.len() && b < order.len() {
                order.swap(a, b);
            }
        }
    }

    fn any_repeat() -> Repeat {
        match kani::any::<u8>() % 3 {
            0 => Repeat::Off,
            1 => Repeat::All,
            _ => Repeat::One,
        }
    }

    /// Exactly `N` tracks with any ids.
    fn tracks<const N: usize>() -> Vec<Entry> {
        let ids: [u8; N] = kani::any();
        ids.iter().map(|&id| Entry { id, track: true }).collect()
    }

    /// Exactly `N` entries, each a track or not.
    fn entries<const N: usize>() -> Vec<Entry> {
        let picks: [(u8, bool); N] = kani::any();
        picks
            .iter()
            .map(|&(id, track)| Entry { id, track })
            .collect()
    }

    /// A queue of `N` tracks as the program reaches it: a new queue from a
    /// listing (`replace`, any start), in any shuffle and repeat state, then
    /// optionally a track picked from the list (`select`, which reaches
    /// shuffled mid-queue states) and optionally a natural end at any slot.
    /// Sequence depth: `set_repeat`, `shuffle`, `replace`, `select`?,
    /// `finish_at`?.
    fn reachable_queue<const N: usize>() -> Queue<Entry> {
        let mut q = Queue::<Entry>::default();
        q.set_repeat(any_repeat());
        q.shuffle(kani::any());
        assert!(q.replace(tracks::<N>(), kani::any::<usize>() % N).is_ok());
        if kani::any() {
            let _ = q.select(kani::any::<usize>() % N);
        }
        if kani::any() {
            q.finish_at(kani::any());
        }
        assert!(q.validate().is_ok());
        q
    }

    /// A queue of `N` tracks with an order of `M` slots holding any indices
    /// 0..5 (missing, repeated or out of range), any cursor and any current:
    /// corrupt persisted state.
    fn corrupt_queue<const N: usize, const M: usize>() -> Queue<Entry> {
        let slots: [u8; M] = kani::any();
        kani::assume(slots.iter().all(|s| *s < 5));
        // An empty order is built directly: a symbolic zero-length array
        // collected into a Vec made CBMC run out of memory.
        let order = if M == 0 {
            Vec::new()
        } else {
            slots.iter().map(|s| usize::from(*s)).collect()
        };
        Queue {
            items: tracks::<N>(),
            current: kani::any(),
            repeat: any_repeat(),
            shuffled: kani::any(),
            order,
            cursor: kani::any(),
            revision: 0,
        }
    }

    /// For each mutation, one harness per listed queue size: from any
    /// reachable queue of that size the mutation (with any arguments) leaves a
    /// valid queue.
    ///
    /// Sizes are limited where CBMC exceeds the 600 s / memory budget:
    /// `insert` (`Vec::splice`), `move_item` (`Vec::remove` + `Vec::insert`
    /// at symbolic indices) and `trim_history` (`BTreeSet`) run out of memory
    /// or time at every size; `append` and `shuffle` beyond one track. Those
    /// cases are covered by the unit tests in this file and `tests/`.
    macro_rules! preserves_validity {
        ($($name:ident [$($size:ident = $n:literal),*]: |$q:ident| $mutate:expr;)*) => {$(
            mod $name {
                use super::*;
                fn check<const N: usize>() {
                    let mut $q = reachable_queue::<N>();
                    let _ = $mutate;
                    assert!($q.validate().is_ok());
                }
                $(
                    #[kani::proof]
                    #[kani::unwind(6)]
                    #[kani::stub(fresh_revision, fake_revision)]
                    #[kani::stub(shuffle_order, fake_shuffle)]
                    fn $size() {
                        check::<$n>();
                    }
                )*
            }
        )*};
    }

    preserves_validity! {
        insert_last [with_1_track = 1]: |q| q.insert(entries::<1>(), false);
        append [with_1_track = 1]: |q| q.append(entries::<1>());
        remove [with_1_track = 1, with_2_tracks = 2, with_3_tracks = 3]: |q| q.remove(kani::any());
        replace [with_1_track = 1, with_2_tracks = 2, with_3_tracks = 3]: |q| q.replace(entries::<2>(), kani::any());
        shuffle [with_1_track = 1]: |q| q.shuffle(kani::any());
        select [with_1_track = 1, with_2_tracks = 2, with_3_tracks = 3]: |q| q.select(kani::any());
        advance [with_1_track = 1, with_2_tracks = 2, with_3_tracks = 3]: |q| q.advance(kani::any()).is_some();
        previous [with_1_track = 1, with_2_tracks = 2, with_3_tracks = 3]: |q| q.previous().is_some();
        finish_at [with_1_track = 1, with_2_tracks = 2, with_3_tracks = 3]: |q| q.finish_at(kani::any());
        set_repeat [with_1_track = 1, with_2_tracks = 2, with_3_tracks = 3]: |q| q.set_repeat(any_repeat());
    }

    /// Repeat-one keeps the current track on an automatic advance.
    #[kani::proof]
    #[kani::unwind(6)]
    #[kani::stub(fresh_revision, fake_revision)]
    #[kani::stub(shuffle_order, fake_shuffle)]
    fn repeat_one_keeps_the_track_on_automatic_advance() {
        let mut q = reachable_queue::<3>();
        kani::assume(q.repeat == Repeat::One && q.current.is_some());
        kani::cover!(q.cursor > 0);
        let before = q.current;
        q.advance(true);
        assert_eq!(q.current, before);
    }

    /// On a corrupt persisted queue the reads and `previous` never panic.
    /// One harness per number of tracks (0..=3) and order slots (0..=3).
    macro_rules! corrupt_reads {
        ($($name:ident = $n:literal, $m:literal;)*) => {$(
            #[kani::proof]
            #[kani::unwind(6)]
            #[kani::stub(fresh_revision, fake_revision)]
            fn $name() {
                let mut q = corrupt_queue::<$n, $m>();
                let _ = q.upcoming(kani::any::<usize>() % 4);
                let _ = q.track();
                let _ = q.at_end();
                let _ = q.previous();
            }
        )*};
    }
    corrupt_reads! {
        corrupt_reads_never_panic_0_tracks_0_slots = 0, 0;
        corrupt_reads_never_panic_0_tracks_1_slots = 0, 1;
        corrupt_reads_never_panic_0_tracks_2_slots = 0, 2;
        corrupt_reads_never_panic_0_tracks_3_slots = 0, 3;
        corrupt_reads_never_panic_1_tracks_0_slots = 1, 0;
        corrupt_reads_never_panic_1_tracks_1_slots = 1, 1;
        corrupt_reads_never_panic_1_tracks_2_slots = 1, 2;
        corrupt_reads_never_panic_1_tracks_3_slots = 1, 3;
        corrupt_reads_never_panic_2_tracks_0_slots = 2, 0;
        corrupt_reads_never_panic_2_tracks_1_slots = 2, 1;
        corrupt_reads_never_panic_2_tracks_2_slots = 2, 2;
        corrupt_reads_never_panic_2_tracks_3_slots = 2, 3;
        corrupt_reads_never_panic_3_tracks_0_slots = 3, 0;
        corrupt_reads_never_panic_3_tracks_1_slots = 3, 1;
        corrupt_reads_never_panic_3_tracks_2_slots = 3, 2;
        corrupt_reads_never_panic_3_tracks_3_slots = 3, 3;
    }

    /// The presentation of a corrupt persisted queue is a valid queue. Order
    /// slots are limited to 0..=1: with 2 or more, CBMC exceeds the budget
    /// (the filter/collect/position chain of `presentation`); unit tests cover
    /// longer corrupt orders.
    macro_rules! corrupt_presentation {
        ($($name:ident = $n:literal, $m:literal;)*) => {$(
            #[kani::proof]
            #[kani::unwind(6)]
            #[kani::stub(fresh_revision, fake_revision)]
            fn $name() {
                let q = corrupt_queue::<$n, $m>();
                assert!(q.presentation().validate().is_ok());
            }
        )*};
    }
    corrupt_presentation! {
        corrupt_presentation_is_valid_0_tracks_0_slots = 0, 0;
        corrupt_presentation_is_valid_0_tracks_1_slots = 0, 1;
        corrupt_presentation_is_valid_1_tracks_0_slots = 1, 0;
        corrupt_presentation_is_valid_1_tracks_1_slots = 1, 1;
        corrupt_presentation_is_valid_2_tracks_0_slots = 2, 0;
        corrupt_presentation_is_valid_2_tracks_1_slots = 2, 1;
        corrupt_presentation_is_valid_3_tracks_0_slots = 3, 0;
        corrupt_presentation_is_valid_3_tracks_1_slots = 3, 1;
    }

    /// A skip predicate over entry ids: any subset of ids 0..8 (by id % 8).
    fn skip_set() -> impl Fn(&Entry) -> bool {
        let mask: u8 = kani::any();
        move |entry: &Entry| mask & (1 << (entry.id % 8)) != 0
    }

    /// From any reachable queue, stepping forward over skipped entries leaves a
    /// valid queue, and stops on a playable entry, at the end, or only after a
    /// full round in which every entry was skipped.
    macro_rules! skip_forward_harnesses {
        ($($name:ident = $n:literal;)*) => {$(
            #[kani::proof]
            #[kani::unwind(6)]
            #[kani::stub(fresh_revision, fake_revision)]
            #[kani::stub(shuffle_order, fake_shuffle)]
            fn $name() {
                let mut q = reachable_queue::<$n>();
                let skip = skip_set();
                let hopped = q.skip_forward(&skip);
                assert!(q.validate().is_ok());
                if q.track().is_some_and(|t| skip(t)) {
                    assert!(q.items.iter().all(|e| skip(e)));
                }
                kani::cover!(hopped && q.track().is_some());
            }
        )*};
    }
    skip_forward_harnesses! {
        skip_forward_with_1_track = 1;
        skip_forward_with_2_tracks = 2;
        skip_forward_with_3_tracks = 3;
    }

    /// From any reachable queue, stepping back over skipped entries leaves a
    /// valid queue and, when it succeeds, stops on a playable entry or none.
    macro_rules! skip_back_harnesses {
        ($($name:ident = $n:literal;)*) => {$(
            #[kani::proof]
            #[kani::unwind(6)]
            #[kani::stub(fresh_revision, fake_revision)]
            #[kani::stub(shuffle_order, fake_shuffle)]
            fn $name() {
                let mut q = reachable_queue::<$n>();
                let skip = skip_set();
                let result = q.skip_back(&skip);
                assert!(q.validate().is_ok());
                if result.is_ok() {
                    assert!(!q.track().is_some_and(|t| skip(t)));
                } else {
                    // Stopped on a skipped track: at the first slot without
                    // repeat-all, or after a full round of skipped tracks.
                    assert!(q.track().is_some_and(|t| skip(t)));
                    assert!(
                        (q.cursor == 0 && q.repeat != Repeat::All)
                            || q.items.iter().all(|e| skip(e))
                    );
                }
                kani::cover!(result.is_ok());
                kani::cover!(result.is_err());
            }
        )*};
    }
    skip_back_harnesses! {
        skip_back_with_1_track = 1;
        skip_back_with_2_tracks = 2;
        skip_back_with_3_tracks = 3;
    }
}
