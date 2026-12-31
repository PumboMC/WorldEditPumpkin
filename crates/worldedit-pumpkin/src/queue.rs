//! How queued work is ordered and how one tick is shared out.
//!
//! No host calls, so the scheduling rules can be tested without a server. What the
//! work actually does is in [`jobs`](crate::jobs).

/// The kinds of work that can be given a speed of their own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A pattern written over positions, such as `//set`.
    Edit,
    /// Captured blocks written back, such as `//paste` and `//stack`.
    Paste,
    /// `//setbiome`.
    Biome,
    /// `//undo` and `//redo`.
    History,
}

impl Kind {
    /// The word used for this kind in chat.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Edit => "edit",
            Self::Paste => "paste",
            Self::Biome => "biome change",
            Self::History => "undo/redo",
        }
    }
}

/// The most blocks one job advances before the next player gets a turn.
///
/// Also how often the time limit is checked, so it bounds how far a tick can overrun
/// even when writes fall back to the host's async path or WorldGuard IPC.
const SLICE: usize = 128;

/// A whole tick, in the units [`TickBudget`] counts.
const WHOLE_TICK: u128 = 1 << 60;

/// What is left of one tick.
///
/// Held as a share of the tick rather than as blocks, because each kind of work has
/// its own speed: 1000 blocks of a paste limited to 2000 a tick use up half of it,
/// whatever the speed of the edit that takes the other half.
pub struct TickBudget {
    left: u128,
}

impl TickBudget {
    /// An unused tick.
    #[must_use]
    pub fn new() -> Self {
        Self { left: WHOLE_TICK }
    }

    /// How many blocks work running at `rate` blocks per tick may do next.
    ///
    /// Zero means the tick is used up for work at that speed.
    #[must_use]
    pub fn slice(&self, rate: usize) -> usize {
        let left = self.left.saturating_mul(rate as u128) / WHOLE_TICK;
        usize::try_from(left).unwrap_or(usize::MAX).min(SLICE)
    }

    /// Uses up the share of the tick that `blocks` take at `rate` blocks per tick.
    pub fn spend(&mut self, blocks: usize, rate: usize) {
        let cost = blocks as u128 * WHOLE_TICK / rate.max(1) as u128;
        self.left = self.left.saturating_sub(cost);
    }
}

impl Default for TickBudget {
    fn default() -> Self {
        Self::new()
    }
}

/// One queued job and whose it is.
pub struct Entry<T> {
    id: u64,
    /// The player who asked for it.
    pub player: String,
    /// The work itself.
    pub job: T,
}

/// Queued jobs, oldest first.
///
/// A player's own jobs always run in the order they were asked for, because later
/// ones can depend on earlier ones: `//move` is a clear followed by a paste.
pub struct Queue<T> {
    entries: Vec<Entry<T>>,
    next_id: u64,
    /// The player whose job is out of the queue being advanced.
    running: Option<String>,
    /// For each player who cancelled, the first id their cancel does not cover.
    cancelled: Vec<(String, u64)>,
}

impl<T> Queue<T> {
    /// An empty queue.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            entries: Vec::new(),
            next_id: 0,
            running: None,
            cancelled: Vec::new(),
        }
    }

    /// Adds a job behind everything already queued.
    pub fn push(&mut self, player: &str, job: T) {
        self.entries.push(Entry {
            id: self.next_id,
            player: player.to_owned(),
            job,
        });
        self.next_id += 1;
    }

    /// Takes the next job out to be advanced.
    ///
    /// Follow with [`put_back`](Self::put_back) or [`finish`](Self::finish).
    pub fn take(&mut self) -> Option<Entry<T>> {
        if self.entries.is_empty() {
            self.running = None;
            self.cancelled.clear();
            return None;
        }
        let entry = self.entries.remove(0);
        self.running = Some(entry.player.clone());
        Some(entry)
    }

    /// Returns an unfinished job to the front, without giving up its turn.
    pub fn put_back(&mut self, entry: Entry<T>) {
        self.running = None;
        self.entries.insert(0, entry);
    }

    /// Marks the taken job as over.
    pub fn finish(&mut self) {
        self.running = None;
    }

    /// Lets every other player go before `player` does again.
    pub fn rotate(&mut self, player: &str) {
        let (theirs, mut others): (Vec<_>, Vec<_>) = self
            .entries
            .drain(..)
            .partition(|entry| entry.player == player);
        others.extend(theirs);
        self.entries = others;
    }

    /// Cancels every job `player` has now, and returns how many that is.
    ///
    /// They are only marked: a half-written edit still has to be filed in the undo
    /// history, which happens when its turn comes.
    pub fn cancel(&mut self, player: &str) -> usize {
        let count = self
            .waiting(player)
            .saturating_sub(self.cancelled_waiting(player));
        self.cancelled.retain(|(name, _)| name != player);
        self.cancelled.push((player.to_owned(), self.next_id));
        count
    }

    /// Whether a taken job was cancelled.
    #[must_use]
    pub fn is_cancelled(&self, entry: &Entry<T>) -> bool {
        self.cancelled
            .iter()
            .any(|(player, before)| *player == entry.player && entry.id < *before)
    }

    fn cancelled_waiting(&self, player: &str) -> usize {
        self.entries
            .iter()
            .filter(|entry| entry.player == player && self.is_cancelled(entry))
            .count()
    }

    /// How many jobs `player` has, including one being advanced.
    #[must_use]
    pub fn waiting(&self, player: &str) -> usize {
        self.entries
            .iter()
            .filter(|entry| entry.player == player)
            .count()
            + usize::from(self.running.as_deref() == Some(player))
    }

    /// How many jobs there are, including one being advanced.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len() + usize::from(self.running.is_some())
    }

    /// Whether there is nothing to do.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The jobs waiting for a turn, next first.
    pub fn entries(&self) -> impl Iterator<Item = &Entry<T>> {
        self.entries.iter()
    }
}

impl<T> Default for Queue<T> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Spends one tick on work at `rate` and says how many blocks it did.
    fn drain(budget: &mut TickBudget, rate: usize) -> usize {
        let mut done = 0;
        loop {
            let slice = budget.slice(rate);
            if slice == 0 {
                return done;
            }
            budget.spend(slice, rate);
            done += slice;
        }
    }

    #[test]
    fn a_tick_does_exactly_the_configured_number_of_blocks() {
        for rate in [1, 3, 511, 512, 513, 10_000, 1_000_003] {
            assert_eq!(drain(&mut TickBudget::new(), rate), rate);
        }
    }

    #[test]
    fn different_speeds_share_one_tick() {
        let mut budget = TickBudget::new();
        budget.spend(500, 1000);
        assert_eq!(drain(&mut budget, 200), 100);
    }

    fn order(queue: &Queue<u32>) -> Vec<u32> {
        queue.entries().map(|entry| entry.job).collect()
    }

    #[test]
    fn players_take_turns_and_keep_their_own_order() {
        let mut queue = Queue::new();
        for (player, job) in [("a", 1), ("a", 2), ("b", 10), ("c", 20), ("b", 11)] {
            queue.push(player, job);
        }
        let mut served = Vec::new();
        for _ in 0..3 {
            let entry = queue.take().unwrap();
            let player = entry.player.clone();
            served.push(entry.job);
            queue.put_back(entry);
            queue.rotate(&player);
        }
        assert_eq!(served, [1, 10, 20]);
        assert_eq!(order(&queue), [1, 2, 10, 11, 20]);
    }

    #[test]
    fn a_job_queued_while_another_runs_stays_behind_it() {
        let mut queue = Queue::new();
        queue.push("a", 1);
        let entry = queue.take().unwrap();
        queue.push("a", 2);
        assert_eq!((queue.len(), queue.waiting("a")), (2, 2));
        queue.put_back(entry);
        queue.rotate("a");
        assert_eq!(order(&queue), [1, 2]);
    }

    #[test]
    fn cancelling_covers_running_and_waiting_jobs_but_not_later_ones() {
        let mut queue = Queue::new();
        queue.push("a", 1);
        queue.push("b", 10);
        queue.push("a", 2);
        let running = queue.take().unwrap();
        assert_eq!(queue.cancel("a"), 2);
        assert!(queue.is_cancelled(&running));
        queue.finish();
        assert_eq!(queue.cancel("a"), 0);

        queue.push("a", 3);
        let other = queue.take().unwrap();
        assert!(!queue.is_cancelled(&other));
        queue.finish();
        assert!(queue.is_cancelled(&queue.entries[0]));
        assert!(!queue.is_cancelled(&queue.entries[1]));
        assert_eq!(queue.cancel("a"), 1);
    }
}
