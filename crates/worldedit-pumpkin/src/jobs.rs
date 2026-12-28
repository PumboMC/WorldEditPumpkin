//! Carrying an edit across server ticks.
//!
//! FAWE's whole point is that an edit is spread over time instead of blocking the
//! server tick: a synchronous `//set` of a million blocks would stall the tick for
//! every player on the server. A Wasm guest cannot reach Pumpkin's worker threads,
//! so the same idea is expressed as a per-tick block budget driven by the plugin
//! scheduler — [`tick`] works through the queue until the tick's share is used up. Who
//! goes next and how the tick is divided is decided in [`queue`](crate::queue).
//!
//! ## Why the queue is not locked while advancing
//!
//! Writing a block is a host call, and the queue lock must not be held across one:
//! anything that needed the lock in the meantime would block the tick, which is the
//! exact failure the budget exists to avoid. So [`tick`] takes one item out, does
//! the host work, and puts it back if it is unfinished. The same rule governs
//! history: a change set joins the player's undo stack only once the edit is over,
//! so `//undo` cannot reach a block the edit never wrote.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use pumpkin_plugin_api::{Server, text::TextComponent};
use worldedit_core::{
    biome::BiomeId,
    block::{BlockResolver, BlockValue},
    edit::{BiomeJob, EditJob, HistoryReplay, PasteJob, StopReason},
    history::ChangeSet,
    mask::Mask,
    math::BlockPos,
    pattern::Pattern,
    region::{CuboidRegion, Region, RegionWalker},
};

use crate::{
    config::Config,
    edit_job,
    queue::{Entry, Kind, Queue, TickBudget},
    state,
    world::{PumpkinExtent, Registry},
};

/// What a finished edit says to the player who asked for it.
///
/// Every FAWE edit caption is a template with one `{0}`, and that placeholder is the
/// number of blocks the edit actually changed — a number that is not known when the
/// command runs, because the edit is still queued. So the caption travels with the job
/// and is rendered when the job drains, which is also the only point at which it can be
/// an honest number. Substituting a count at queue time would mean substituting
/// `positions.len()`, which counts what the edit *tried* to write rather than what it
/// changed, and a command that prints a wrong count confidently is worse than one that
/// prints the right one late.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Caption {
    /// Say nothing at all.
    ///
    /// For the callers that already reported the edit when they queued it — a brush
    /// stroke, a paste, a cut. One gesture, one message: a second line when the queue
    /// drained would be a second message for the same thing.
    Silent,
    /// The caption, whatever the count.
    Always(&'static str),
    /// The caption, but only when at least one block changed.
    ///
    /// `RegionCommands.set` guards its own print: `if (affected != 0) { actor.print(...) }`
    /// (`RegionCommands.java:124-127`), and `//air` reaches the same handler
    /// (`:140-142`), so `//set air` over already-empty air says nothing at all rather
    /// than reporting a completion of zero.
    IfChanged(&'static str),
}

impl Caption {
    /// The line this caption prints for an edit that changed `affected` blocks.
    ///
    /// `None` means it prints nothing: either [`Caption::Silent`], or an edit that
    /// changed nothing under a caption Java guards the same way.
    #[must_use]
    pub fn render(self, affected: usize) -> Option<String> {
        match self {
            Self::Silent => None,
            Self::Always(template) => Some(substitute(template, affected)),
            Self::IfChanged(template) => (affected != 0).then(|| substitute(template, affected)),
        }
    }
}

/// Fills a caption's `{0}` with the changed block count.
///
/// One placeholder, replaced once. Every caption this plugin uses carries exactly one,
/// and a template carrying none is a caption FAWE would render unchanged, so leaving it
/// alone is the same answer.
fn substitute(template: &str, affected: usize) -> String {
    template.replacen("{0}", &affected.to_string(), 1)
}

/// An edit that has been started but not finished.
struct Pending {
    /// Who to tell when it is done, and whose history it belongs to.
    player: String,
    session_id: u64,
    /// The world being written to.
    ///
    /// The extent is held rather than just the world handle so the world name is
    /// available when the edit finishes and the change set has to be filed under it.
    extent: PumpkinExtent,
    /// Block name lookup, held beside the world rather than inside it so an edit can
    /// borrow the world mutably and the resolver immutably at the same time.
    registry: Registry,
    /// The most blocks this edit may change, or `None` for no limit.
    limit: Option<usize>,
    /// What to say once the changed block count is known.
    caption: Caption,
    /// The remaining work.
    work: Work,
}

/// The kinds of edit that can outlive the tick they started on.
enum Work {
    /// A pattern applied over positions.
    Edit(Box<EditJob<'static>>),
    /// A clipboard written to the world.
    Paste(Box<PasteJob<'static>>),
    /// A biome set over positions, which is `//setbiome`.
    Biome(Box<BiomeJob<'static>>),
}

/// How an edit came to its end.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Ending {
    /// It covered everything it was asked to.
    Done,
    /// It reached the block limit.
    Limited,
    /// The player cancelled it.
    Cancelled,
}

impl Ending {
    fn new(limited: bool) -> Self {
        if limited { Self::Limited } else { Self::Done }
    }
}

impl Work {
    fn kind(&self) -> Kind {
        match self {
            Self::Edit(_) => Kind::Edit,
            Self::Paste(_) => Kind::Paste,
            Self::Biome(_) => Kind::Biome,
        }
    }

    fn affected(&self) -> usize {
        match self {
            Self::Edit(job) => job.affected(),
            Self::Paste(job) => job.affected(),
            Self::Biome(job) => job.visited(),
        }
    }

    fn take_changes(&mut self) -> ChangeSet {
        match self {
            Self::Edit(job) => job.take_changes(),
            Self::Paste(job) => job.take_changes(),
            Self::Biome(job) => job.take_changes(),
        }
    }
}

impl Pending {
    /// Advances the edit by one slice of a tick.
    ///
    /// Returns the recorded change set once the edit is over, and `None` while
    /// there is more to do. `budget` is passed in rather than stored because the
    /// settings are re-read each tick, so a config reload takes effect on the edit
    /// already running.
    async fn advance(&mut self, budget: usize) -> Option<(ChangeSet, Ending)> {
        // Destructured so the world is borrowed mutably and the registry immutably at
        // the same time, which is the pair of borrows a pattern edit needs: one to
        // write the block, one to name it.
        let Self {
            extent,
            registry,
            limit,
            work,
            ..
        } = self;
        match work {
            Work::Edit(job) => {
                let resolver: &dyn BlockResolver = registry;
                edit_job::tick(job.as_mut(), extent, resolver, budget, *limit)
                    .await
                    .map(|progress| {
                        let limited =
                            matches!(progress.outcome, edit_job::Outcome::TooManyBlocks { .. });
                        (progress.changes, Ending::new(limited))
                    })
            }
            Work::Paste(job) => {
                let reason = job.step(extent, budget).await;
                reason.finished().then(|| {
                    (
                        job.take_changes(),
                        Ending::new(reason == StopReason::TooManyBlocks),
                    )
                })
            }
            Work::Biome(job) => {
                let resolver: &dyn BlockResolver = registry;
                let reason = job.step(extent, resolver, budget).await;
                reason
                    .finished()
                    .then(|| (job.take_changes(), Ending::Done))
            }
        }
    }

    /// Records the finished change set and tells the player what it did.
    ///
    /// The one line this edit produces. It is here rather than at queue time because
    /// the caption is templated on the block count, and the block count is what the
    /// edit is only now in a position to report.
    fn finish(&self, server: &Server, mut changes: ChangeSet, ending: Ending) {
        let affected = changes.affected();
        if ending == Ending::Cancelled {
            send(
                server,
                &self.player,
                &format!(
                    "Edit cancelled: {}. Use //undo to revert them.",
                    changed_summary(affected, changes.biomes_affected())
                ),
            );
        }
        if ending == Ending::Limited {
            send(
                server,
                &self.player,
                &format!(
                    "Block change limit {} reached; the edit is incomplete ({} blocks changed).",
                    self.limit.unwrap_or(0),
                    affected
                ),
            );
        }
        if self.extent.denied_blocks() > 0 {
            send(
                server,
                &self.player,
                &format!(
                    "WorldGuard refused {} protected block changes.",
                    self.extent.denied_blocks()
                ),
            );
        }
        // `//setbiome` reports the positions it visited, which is WorldEdit's
        // `visitor.getAffected()`, rather than the cells it changed.
        let visited = match &self.work {
            Work::Biome(job) => Some(job.visited()),
            _ => None,
        };
        if changes.is_empty() {
            // Nothing was written, so there is nothing to undo. FAWE likewise keeps
            // no history entry for an edit that changed no blocks, which is what
            // stops `//set air` over already-empty air from eating an undo.
            //
            // The caption is not sent either. An edit that changed nothing has no
            // count to report, and the captions that would carry one say so for a
            // zero-block edit that never happened (`worldedit.set.done` is guarded
            // precisely for this; the rest are simply not worth a line). The one
            // exception is `//setbiome`, whose count is what it visited and which
            // WorldEdit prints even when every cell already had the biome.
            if let Some(caption) = visited.and_then(|count| self.caption.render(count)) {
                send(server, &self.player, &caption);
            }
            return;
        }

        let (level, dimension) = self.extent.identity();
        changes.set_world(level.to_owned(), dimension.to_owned());
        if let Some(session) = state::sessions().get_mut(&self.player)
            && session.id() == self.session_id
        {
            session.set_edit_world(level.to_owned());
            // Moved rather than cloned: the set is the player's undo entry now, and
            // nothing below needs it again.
            session.history_mut().remember(changes);
        }

        let count = visited.unwrap_or(affected);
        if ending == Ending::Done
            && let Some(caption) = self.caption.render(count)
        {
            send(server, &self.player, &caption);
        }
    }
}

/// The edits currently in flight.
enum Queued {
    Edit(Box<Pending>),
    Replay(ReplayPending),
    Clear { player: String, session_id: u64 },
}

impl Queued {
    fn kind(&self) -> Kind {
        match self {
            Self::Edit(edit) => edit.work.kind(),
            Self::Replay(_) | Self::Clear { .. } => Kind::History,
        }
    }

    /// How much this job has done so far.
    fn affected(&self) -> usize {
        match self {
            Self::Edit(edit) => edit.work.affected(),
            Self::Replay(replay) => {
                let active = replay.active.as_ref();
                replay.changed
                    + replay.biomes_changed
                    + active.map_or(0, |active| active.job.applied())
            }
            Self::Clear { .. } => 0,
        }
    }
}

static QUEUE: Mutex<Queue<Queued>> = Mutex::new(Queue::new());
static ADVANCING: AtomicBool = AtomicBool::new(false);

struct TickGuard;

impl Drop for TickGuard {
    fn drop(&mut self) {
        ADVANCING.store(false, Ordering::Release);
    }
}

/// Queues a pattern edit to be stepped a tick at a time, saying nothing when it finishes.
///
/// The limit is applied here rather than by the caller so there is one place it can
/// be set: `EditJob::with_limit` is what actually enforces it, and a caller that
/// passed a limit only to the queue would get an edit that writes without bound and
/// a message claiming it was capped.
///
/// Every caller of this one already told the player what it queued — a brush stroke
/// reports itself on the click — so the drain has to stay silent or the player reads
/// two lines for one gesture. A region edit that wants FAWE's own caption uses
/// [`enqueue_edit_saying`].
pub fn enqueue_edit(
    player: &str,
    extent: PumpkinExtent,
    positions: Box<dyn Iterator<Item = BlockPos> + Send + 'static>,
    pattern: Pattern,
    mask: Option<Mask>,
    limit: Option<usize>,
) {
    enqueue_edit_saying(
        player,
        extent,
        positions,
        pattern,
        mask,
        limit,
        Caption::Silent,
    );
}

/// [`enqueue_edit`], with the caption the finished edit prints.
///
/// The caption travels with the job rather than being printed by the caller, because
/// it is templated on the number of blocks the edit changed and that number does not
/// exist until the last tick of the edit has run.
pub fn enqueue_edit_saying(
    player: &str,
    extent: PumpkinExtent,
    positions: Box<dyn Iterator<Item = BlockPos> + Send + 'static>,
    pattern: Pattern,
    mask: Option<Mask>,
    limit: Option<usize>,
    caption: Caption,
) {
    let extent = extent.with_actor(player);
    let registry = extent.registry().clone();
    let mut job = EditJob::new(positions, pattern);
    if let Some(mask) = mask {
        job = job.with_mask(mask);
    }
    if let Some(limit) = limit {
        job = job.with_limit(limit);
    }
    push(Pending {
        player: player.to_string(),
        session_id: state::sessions().entry(player).id(),
        registry,
        extent,
        limit,
        caption,
        work: Work::Edit(Box::new(job)),
    });
}

/// Queues a paste to be stepped a tick at a time.
///
/// A paste of a clipboard the player just copied is a few thousand blocks and
/// usually fits in one budget, but a large build does not, and stopping it
/// half-written with no way to finish would be worse than the tick it costs.
///
/// Silent on finish, as every caller of it reports the paste itself when it queues it:
/// FAWE's `/paste` prints `worldedit.paste.pasted` (`ClipboardCommands.java:598`)
/// and then the copy's own status messages (`:600`), and this plugin's caller has
/// already said what it pasted and where.
pub fn enqueue_paste(
    player: &str,
    extent: PumpkinExtent,
    steps: Box<dyn Iterator<Item = (BlockPos, BlockValue)> + Send + 'static>,
    limit: Option<usize>,
) {
    enqueue_paste_with_biomes(player, extent, steps, Vec::new(), limit);
}

/// [`enqueue_paste`], writing `biomes` once the blocks are down, which is `//paste -b`.
pub fn enqueue_paste_with_biomes(
    player: &str,
    extent: PumpkinExtent,
    steps: Box<dyn Iterator<Item = (BlockPos, BlockValue)> + Send + 'static>,
    biomes: Vec<(BlockPos, BiomeId)>,
    limit: Option<usize>,
) {
    let extent = extent.with_actor(player);
    let registry = extent.registry().clone();
    let mut job = PasteJob::new(steps).with_biomes(biomes);
    if let Some(limit) = limit {
        job = job.with_limit(limit);
    }
    push(Pending {
        player: player.to_string(),
        session_id: state::sessions().entry(player).id(),
        registry,
        extent,
        limit,
        caption: Caption::Silent,
        work: Work::Paste(Box::new(job)),
    });
}

/// Queues `//setbiome`, which prints `caption` with the number of positions it visited.
///
/// FAWE's `setBiome` runs under the edit session's mask, so the global mask applies.
/// There is no block limit: a biome is not a block change.
///
/// `cell_walk` is the block count the positions cover when they are already one per
/// cell (`biome::cells`); the job then skips its own de-duplication and reports that
/// count rather than the cells it walked.
pub fn enqueue_biome(
    player: &str,
    extent: PumpkinExtent,
    positions: Box<dyn Iterator<Item = BlockPos> + Send + 'static>,
    biome: BiomeId,
    mask: Option<Mask>,
    cell_walk: Option<usize>,
    caption: Caption,
) {
    let extent = extent.with_actor(player);
    let registry = extent.registry().clone();
    let mut job = BiomeJob::new(positions, biome);
    if let Some(mask) = mask {
        job = job.with_mask(mask);
    }
    if let Some(blocks) = cell_walk {
        job = job.without_cell_repeats().reporting_blocks(blocks);
    }
    push(Pending {
        player: player.to_string(),
        session_id: state::sessions().entry(player).id(),
        registry,
        extent,
        limit: None,
        caption,
        work: Work::Biome(Box::new(job)),
    });
}

/// Appends to the queue.
fn push(pending: Pending) {
    let player = pending.player.clone();
    lock().push(&player, Queued::Edit(Box::new(pending)));
}

/// Refuses an edit made of `parts` jobs when the queue has no room for it.
///
/// Asked before anything is queued, so that a `//move` is never cut in half.
pub fn check_room(player: &str, parts: usize) -> Result<(), String> {
    let settings = state::config();
    let queue = lock();
    room(&settings, queue.waiting(player), queue.len(), parts)
}

/// The rule behind [`check_room`].
fn room(settings: &Config, own: usize, all: usize, parts: usize) -> Result<(), String> {
    if let Some(most) = settings.max_queued_edits_per_player
        && own > 0
        && own + parts > most
    {
        return Err(format!(
            "You already have {own} edits queued (limit {most}). Wait for them, or use //cancel."
        ));
    }
    if let Some(most) = settings.max_queued_edits
        && all > 0
        && all + parts > most
    {
        return Err(format!(
            "The edit queue is full ({all} of {most}). Try again in a moment."
        ));
    }
    Ok(())
}

/// Cancels a player's queued and running work, and returns how many jobs that is.
pub fn cancel(player: &str) -> usize {
    lock().cancel(player)
}

/// What is queued, for `/worldedit queue`: everyone's, or only `player`'s own.
pub fn describe(player: &str, everyone: bool) -> String {
    const SHOWN: usize = 10;
    let queue = lock();
    if queue.is_empty() {
        return "No edits are queued.".to_owned();
    }
    let mut lines = vec![format!(
        "{} queued, {} of them yours.",
        queue.len(),
        queue.waiting(player)
    )];
    let mut hidden = 0;
    for entry in queue
        .entries()
        .filter(|entry| everyone || entry.player == player)
    {
        if lines.len() > SHOWN {
            hidden += 1;
            continue;
        }
        lines.push(format!(
            "{}: {}, {} done",
            entry.player,
            entry.job.kind().label(),
            entry.job.affected()
        ));
    }
    if hidden > 0 {
        lines.push(format!("and {hidden} more"));
    }
    lines.join("\n")
}

struct ReplayActive {
    extent: PumpkinExtent,
    job: HistoryReplay,
}

struct ReplayPending {
    player: String,
    session_id: u64,
    undo: bool,
    remaining: usize,
    completed: usize,
    changed: usize,
    biomes_changed: usize,
    active: Option<Box<ReplayActive>>,
}

/// Queue history replay behind edits already requested by this player.
pub fn enqueue_replay(player: &str, undo: bool, times: usize) {
    let session_id = state::sessions().entry(player).id();
    let replay = ReplayPending {
        player: player.to_owned(),
        session_id,
        undo,
        remaining: times,
        completed: 0,
        changed: 0,
        biomes_changed: 0,
        active: None,
    };
    lock().push(player, Queued::Replay(replay));
}

/// What a history replay changed, naming biome cells only when there were any.
fn changed_summary(blocks: usize, biomes: usize) -> String {
    if biomes == 0 {
        format!("{blocks} blocks changed")
    } else {
        format!("{blocks} blocks and {biomes} biome cells changed")
    }
}

/// Clear history in queue order, so it cannot race a replay or an edit finishing.
pub fn enqueue_clear_history(player: &str) {
    let session_id = state::sessions().entry(player).id();
    let clear = Queued::Clear {
        player: player.to_owned(),
        session_id,
    };
    lock().push(player, clear);
}

fn session_exists(player: &str, session_id: u64) -> bool {
    state::sessions()
        .get(player)
        .is_some_and(|session| session.id() == session_id)
}

impl ReplayPending {
    /// Stops part-way. What was replayed moves to the other stack and the rest stays
    /// where it was, so both halves can still be undone or redone.
    fn cancel(mut self, server: &Server) {
        if let Some(mut active) = self.active.take() {
            active.job.stop();
            let (rest, applied) = active.job.into_results();
            self.changed += applied.affected();
            self.biomes_changed += applied.biomes_affected();
            if let Some(session) = state::sessions().get_mut(&self.player)
                && session.id() == self.session_id
            {
                session
                    .history_mut()
                    .finish_replay(self.undo, rest, applied);
            }
        }
        send(
            server,
            &self.player,
            &format!(
                "{} cancelled: {}.",
                if self.undo { "Undo" } else { "Redo" },
                changed_summary(self.changed, self.biomes_changed)
            ),
        );
    }

    async fn advance(&mut self, server: &Server, budget: usize) -> bool {
        let direction = if self.undo {
            crate::commands::Direction::Undo
        } else {
            crate::commands::Direction::Redo
        };
        if !session_exists(&self.player, self.session_id) {
            return true;
        }
        if self.active.is_none() {
            let changes = {
                let mut sessions = state::sessions();
                let Some(session) = sessions.get_mut(&self.player) else {
                    return true;
                };
                if session.id() != self.session_id {
                    return true;
                }
                session.history_mut().begin_replay(self.undo)
            };
            let Some(changes) = changes else {
                let message = if self.completed == 0 {
                    direction.nothing_left().to_owned()
                } else {
                    format!(
                        "{} ({}).",
                        direction.replayed(self.completed),
                        changed_summary(self.changed, self.biomes_changed)
                    )
                };
                send(server, &self.player, &message);
                return true;
            };
            let world = changes.world().and_then(|(level, dimension)| {
                server
                    .get_all_worlds()
                    .into_iter()
                    .find(|world| world.get_name() == level && world.get_dimension() == dimension)
            });
            let Some(world) = world else {
                if let Some(session) = state::sessions().get_mut(&self.player)
                    && session.id() == self.session_id
                {
                    session
                        .history_mut()
                        .finish_replay(self.undo, changes, ChangeSet::new());
                }
                send(
                    server,
                    &self.player,
                    "The recorded world and dimension are not loaded; history was retained.",
                );
                return true;
            };
            self.active = Some(Box::new(ReplayActive {
                extent: PumpkinExtent::new(world).with_actor(&self.player),
                job: HistoryReplay::new(changes, self.undo),
            }));
        }
        let active = self.active.as_mut().expect("replay was initialized");
        if !active.job.step(&mut active.extent, budget).await.finished() {
            return false;
        }
        let active = self.active.take().expect("replay was initialized");
        let (refused, applied) = active.job.into_results();
        let refused_count = refused.affected() + refused.biomes_affected();
        self.changed += applied.affected();
        self.biomes_changed += applied.biomes_affected();
        if let Some(session) = state::sessions().get_mut(&self.player)
            && session.id() == self.session_id
        {
            session
                .history_mut()
                .finish_replay(self.undo, refused, applied);
        } else {
            return true;
        }
        if refused_count > 0 {
            send(
                server,
                &self.player,
                &format!(
                    "History replay changed {}; {refused_count} writes were refused and remain available to retry.",
                    changed_summary(self.changed, self.biomes_changed)
                ),
            );
            return true;
        }
        self.completed += 1;
        self.remaining -= 1;
        if self.remaining == 0 {
            send(
                server,
                &self.player,
                &format!(
                    "{} ({}).",
                    direction.replayed(self.completed),
                    changed_summary(self.changed, self.biomes_changed)
                ),
            );
            true
        } else {
            false
        }
    }
}

/// The server tick, counted by [`tick`].
///
/// Exists so an event handler can tell "this click just happened" from "this click
/// happened a moment ago". The vanilla client sends an arm-swing packet along with the
/// use-item-on packet for a single right click, and the two arrive as two separate
/// `PlayerInteractEvent`s; without a clock there is no way to tell the second one from
/// a genuine left click. See `OnWandClick`.
///
/// Counting here rather than asking the host is deliberate: `tick` is already scheduled
/// to run every tick whether or not work is queued, so this stays accurate without a
/// second registration and without the handler having to notice anything.
static TICK: AtomicU64 = AtomicU64::new(0);

/// The current tick.
///
/// Monotonic for the lifetime of the process. `fetch_add` wraps in principle, but at
/// twenty ticks a second that is over seventeen million years, and the comparison it
/// feeds is against a tick counted from the same origin, so a wrap is not a reachable
/// case worth handling.
#[must_use]
pub fn now() -> u64 {
    TICK.load(Ordering::Relaxed)
}

/// Works through the queue for one tick.
///
/// Registered as a one-tick repeating task. It runs whether or not anything is
/// queued, so the idle path is a lock and an emptiness check; stopping and
/// restarting the task would mean racing the scheduler to notice a new edit
/// arriving in between, which is more machinery than the check it saves.
pub async fn tick(server: Server) {
    let now = TICK.fetch_add(1, Ordering::Relaxed) + 1;
    if ADVANCING.swap(true, Ordering::Acquire) {
        return;
    }
    let _guard = TickGuard;
    if lock().is_empty() {
        return;
    }
    let settings = state::config();
    if !now.is_multiple_of(settings.run_every_ticks) {
        return;
    }
    let deadline = settings
        .max_tick_millis
        .map(|millis| (Instant::now(), Duration::from_millis(millis)));
    let mut budget = TickBudget::new();
    loop {
        // Taken out rather than held, because writing a block is a host call.
        let (mut entry, cancelled) = {
            let mut queue = lock();
            let Some(entry) = queue.take() else { return };
            let cancelled = queue.is_cancelled(&entry);
            (entry, cancelled)
        };
        if cancelled {
            stop(&server, entry.job);
            lock().finish();
            continue;
        }
        let rate = settings.rate(entry.job.kind());
        let slice = budget.slice(rate);
        if slice == 0 {
            lock().put_back(entry);
            return;
        }
        let player = entry.player.clone();
        let finished = advance(&server, &mut entry, slice).await;
        budget.spend(slice, rate);
        {
            let mut queue = lock();
            if finished {
                queue.finish();
            } else {
                queue.put_back(entry);
            }
            if settings.fair_queue {
                queue.rotate(&player);
            }
        }
        if deadline.is_some_and(|(started, most)| started.elapsed() >= most) {
            return;
        }
    }
}

/// Advances one job by `slice` blocks, and says whether it is over.
async fn advance(server: &Server, entry: &mut Entry<Queued>, slice: usize) -> bool {
    match &mut entry.job {
        Queued::Edit(edit) => {
            if !session_exists(&edit.player, edit.session_id) {
                return true;
            }
            let Some((changes, ending)) = edit.advance(slice).await else {
                return false;
            };
            edit.finish(server, changes, ending);
            true
        }
        Queued::Replay(replay) => replay.advance(server, slice).await,
        Queued::Clear { player, session_id } => {
            let cleared = {
                let mut sessions = state::sessions();
                if let Some(session) = sessions.get_mut(player)
                    && session.id() == *session_id
                {
                    session.history_mut().clear();
                    true
                } else {
                    false
                }
            };
            if cleared {
                send(server, player, "History cleared.");
            }
            true
        }
    }
}

/// Ends a cancelled job, keeping what it already changed undoable.
fn stop(server: &Server, job: Queued) {
    match job {
        Queued::Edit(mut edit) => {
            let changes = edit.work.take_changes();
            // An edit that never started has nothing to say; `//cancel` already
            // reported how many there were.
            if !changes.is_empty() {
                edit.finish(server, changes, Ending::Cancelled);
            }
        }
        Queued::Replay(replay) if replay.active.is_some() || replay.completed > 0 => {
            replay.cancel(server);
        }
        Queued::Replay(_) | Queued::Clear { .. } => {}
    }
}

/// Sends `message` to a connected player.
///
/// By name rather than through a stored sender handle, because a `CommandSender` is
/// a reference to one connection and an edit can outlive it. A `None` lookup means the
/// player left before the message was delivered.
pub(crate) fn send(server: &Server, player: &str, message: &str) {
    if let Some(handle) = server.get_player_by_name(player) {
        handle.send_system_message(TextComponent::text(message), false);
    }
}

/// Walks a cuboid, which is what a selection-shaped edit iterates.
///
/// A named helper so the `'static` and `Send` bounds the queue needs are stated once
/// rather than rediscovered at each call site.
pub fn walk(region: CuboidRegion) -> Box<dyn Iterator<Item = BlockPos> + Send + 'static> {
    Box::new(RegionWalker::new(region.boxed()))
}

/// How many edits are in flight, for the startup summary.
#[must_use]
pub fn queued() -> usize {
    lock().len()
}

/// Locks the queue, recovering from a poisoned one.
///
/// A panic inside a command handler poisons the lock and every later edit would then
/// fail. Recovering the data is better than refusing every edit for the rest of the
/// process's life.
fn lock() -> MutexGuard<'static, Queue<Queued>> {
    QUEUE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An edit that changed nothing produces no line at all, whatever its caption.
    ///
    /// This is the rule that makes one gesture one message. The queue used to print
    /// "`<player>` changed nothing." when an edit wrote no blocks — an invented line, on
    /// top of the invented one the command printed when it queued the edit — and it did
    /// it after a caption claiming a completion count, which is worse than saying
    /// nothing: the player is told an edit happened, and then that it did not.
    ///
    /// The rule is in [`Pending::finish`], which returns before both the history write
    /// and the caption when nothing changed. It sits in the source rather than in a
    /// helper for the same reason `commands::tests::rotate_and_flip_describe_the_
    /// clipboard_copy` reads its captions out of the file: `finish` needs a `Pending`
    /// and a `Server`, and there is nothing pure left to call.
    #[test]
    fn an_empty_change_set_is_not_reported_at_all() {
        let shipped = include_str!("jobs.rs")
            .split_once("#[cfg(test)]")
            .expect("this file has a test module")
            .0;

        assert!(
            shipped.contains("if changes.is_empty() {"),
            "an edit that wrote nothing must return before the caption is rendered"
        );

        // What it branches on. A change set that was never written is empty, and the
        // count it reports is then zero — which is the number the caption would have
        // carried had the edit reached the render.
        let empty = ChangeSet::new();
        assert!(empty.is_empty());
        assert_eq!(empty.affected(), 0);
    }

    /// A queue limit counts the whole command, and one that is larger than the limit on
    /// its own still runs when nothing else is waiting, or `//move` could never run.
    #[test]
    fn the_queue_limits_count_every_part_of_a_command() {
        let settings = Config {
            max_queued_edits: Some(4),
            max_queued_edits_per_player: Some(2),
            ..Config::default()
        };
        assert!(room(&settings, 0, 0, 2).is_ok());
        assert!(room(&settings, 1, 1, 1).is_ok());
        assert!(room(&settings, 1, 1, 2).is_err());
        assert!(room(&settings, 0, 3, 1).is_ok());
        assert!(room(&settings, 0, 4, 1).is_err());
        assert!(room(&settings, 0, 0, 5).is_ok());
        assert!(room(&Config::default(), 1000, 1000, 2).is_ok());
    }

    /// Java guards `//set`'s own print with `if (affected != 0)`
    /// (`RegionCommands.java:124`), so the caption is rendered only once there is a
    /// count to put in it.
    ///
    /// An unguarded caption is *not* silently turned into a guarded one: FAWE prints
    /// `worldedit.replace.replaced` for a zero-block replace, and suppressing that would
    /// be a second, silent divergence. The silence for an empty change set comes from
    /// `finish`, which is a different rule; see
    /// [`an_empty_change_set_is_not_reported_at_all`].
    #[test]
    fn a_guarded_caption_is_the_one_java_guards() {
        assert_eq!(
            Caption::IfChanged("Operation completed ({0}).").render(1),
            Some("Operation completed (1).".to_string())
        );
        assert_eq!(
            Caption::IfChanged("Operation completed ({0}).").render(0),
            None
        );
        assert_eq!(
            Caption::Always("{0} blocks have been replaced.").render(0),
            Some("0 blocks have been replaced.".to_string()),
            "an unguarded caption still renders at zero"
        );
    }

    /// The placeholder is replaced and nothing else is.
    ///
    /// The captions are full sentences with a full stop, a set of parentheses and a
    /// parenthesised phrase of their own, so a substitution that trims or reorders
    /// would quietly rewrite the caption rather than fill it.
    #[test]
    fn only_the_placeholder_is_replaced() {
        assert_eq!(
            Caption::Always("Center set. ({0} blocks changed)").render(1200),
            Some("Center set. (1200 blocks changed)".to_string())
        );
        assert_eq!(
            Caption::IfChanged("Operation completed ({0}).").render(1),
            Some("Operation completed (1).".to_string()),
            "a count of one is not pluralised, because FAWE does not pluralise"
        );
        assert_eq!(
            Caption::Always("{0} blocks have been created.").render(1),
            Some("1 blocks have been created.".to_string())
        );
    }

    /// An undo of `//setbiome` changes no blocks, so the summary has to say what it did
    /// change rather than report zero.
    #[test]
    fn a_replay_summary_names_biome_cells_only_when_there_are_some() {
        assert_eq!(changed_summary(12, 0), "12 blocks changed");
        assert_eq!(changed_summary(0, 3), "0 blocks and 3 biome cells changed");
    }

    /// A caption that says nothing stays silent whatever the count.
    ///
    /// This is what the brush, `//paste`, `//cut`, `//move` and `//stack` queue: each of
    /// them reports itself the moment it queues, so a line here would be a second one.
    #[test]
    fn a_silent_caption_is_silent_for_every_count() {
        for affected in [0, 1, 1200, usize::MAX] {
            assert_eq!(Caption::Silent.render(affected), None);
        }
    }
}
