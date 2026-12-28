//! The edit job: applying a pattern over positions, recording what it changed.
//!
//! FAWE's whole point is that an edit is queued and spread over time rather than
//! blocking the server tick, so [`EditJob`] is resumable. A command hands it a
//! position source and a block budget; each tick it spends up to the budget and
//! returns whether it is finished. Undo and redo run through the same job, which
//! is what keeps their block-change limits identical.

use crate::{
    biome::{BiomeId, CellSet},
    block::{BlockResolver, BlockValue},
    extent::WritableExtent,
    history::{BiomeChange, Change, ChangeSet},
    mask::{Mask, MaskContext},
    math::BlockPos,
    pattern::Pattern,
};

/// Why a job stopped before the world ran out of positions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    /// The job covered every position.
    Finished,
    /// The caller's block budget ran out. Call again to continue.
    Budget,
    /// The edit would have changed more blocks than the caller allows.
    TooManyBlocks,
}

/// A resumable history replay that retains refused changes for retry.
pub struct HistoryReplay {
    pending: std::vec::IntoIter<Change>,
    pending_biomes: std::vec::IntoIter<BiomeChange>,
    undo: bool,
    refused: ChangeSet,
    applied: ChangeSet,
}

impl HistoryReplay {
    /// Prepare one history entry for replay.
    pub fn new(changes: ChangeSet, undo: bool) -> Self {
        let mut refused = ChangeSet::new();
        let mut applied = ChangeSet::new();
        if let Some((level, dimension)) = changes.world() {
            refused.set_world(level.to_owned(), dimension.to_owned());
            applied.set_world(level.to_owned(), dimension.to_owned());
        }
        Self {
            pending: changes.changes().to_vec().into_iter(),
            pending_biomes: changes.biome_changes().to_vec().into_iter(),
            undo,
            refused,
            applied,
        }
    }

    /// Process at most `budget` changes, including refusals and no-ops.
    ///
    /// Blocks are replayed before biomes, each in the order they were recorded.
    pub async fn step(&mut self, extent: &mut impl WritableExtent, budget: usize) -> StopReason {
        let mut spent = 0;
        for change in self.pending.by_ref().take(budget) {
            spent += 1;
            let target = if self.undo {
                change.original.clone()
            } else {
                change
                    .replacement
                    .clone()
                    .unwrap_or_else(|| BlockValue::new(extent.air_state()))
            };
            let before = extent.get_block(change.position);
            if before == target {
                continue;
            }
            if !extent.try_set_block(change.position, &target).await {
                self.refused.push_change(change);
            } else if self.undo {
                self.applied.push(change.position, target, before);
            } else {
                self.applied.push(change.position, before, target);
            }
        }
        for change in self.pending_biomes.by_ref().take(budget - spent) {
            spent += 1;
            let (target, other) = if self.undo {
                (change.original, change.replacement)
            } else {
                (change.replacement, change.original)
            };
            let before = extent.get_biome(change.position).unwrap_or(other);
            if before == target {
                continue;
            }
            if !extent.try_set_biome(change.position, target).await {
                self.refused.push_biome_change(change);
            } else if self.undo {
                self.applied.push_biome(change.position, target, before);
            } else {
                self.applied.push_biome(change.position, before, target);
            }
        }
        if spent == budget {
            StopReason::Budget
        } else {
            StopReason::Finished
        }
    }

    /// Gives up on what is left, so that [`into_results`](Self::into_results) hands it
    /// back with the refused changes and it can still be replayed later.
    pub fn stop(&mut self) {
        for change in self.pending.by_ref() {
            self.refused.push_change(change);
        }
        for change in self.pending_biomes.by_ref() {
            self.refused.push_biome_change(change);
        }
    }

    /// How many blocks and biome cells were written so far.
    #[must_use]
    pub fn applied(&self) -> usize {
        self.applied.recorded()
    }

    /// Return changes that could not be applied and the inverse of successful writes.
    pub fn into_results(self) -> (ChangeSet, ChangeSet) {
        (self.refused, self.applied)
    }
}

/// An edit in progress.
pub struct EditJob<'a> {
    positions: Box<dyn Iterator<Item = BlockPos> + Send + 'a>,
    pattern: Pattern,
    /// When set, only positions this accepts are edited. This is the difference
    /// between `//set` and `//replace`.
    mask: Option<Mask>,
    changes: ChangeSet,
    air: BlockValue,
    /// The most blocks this job may change before giving up.
    limit: Option<usize>,
}

impl<'a> EditJob<'a> {
    /// A job that writes `pattern` at every position `positions` yields.
    ///
    /// The iterator is `Send` because a budgeted edit outlives the call that started
    /// it: the caller keeps the job in a queue shared across threads and steps it a
    /// tick at a time.
    pub fn new(
        positions: Box<dyn Iterator<Item = BlockPos> + Send + 'a>,
        pattern: Pattern,
    ) -> Self {
        Self {
            positions,
            pattern,
            mask: None,
            changes: ChangeSet::new(),
            air: BlockValue::default(),
            limit: None,
        }
    }

    /// Restricts the edit to positions `mask` accepts, which makes this a
    /// `//replace`.
    #[must_use]
    pub fn with_mask(mut self, mask: Mask) -> Self {
        self.mask = Some(mask);
        self
    }

    /// Refuses to change more than `limit` blocks.
    ///
    /// The limit counts blocks actually changed, not positions visited, so
    /// `//replace stone,dirt 100` on a selection of a million with 50 dirt blocks
    /// succeeds. That is the `worldedit.edit.block-limit` behaviour.
    #[must_use]
    pub fn with_limit(mut self, limit: usize) -> Self {
        self.limit = Some(limit);
        self
    }

    /// Runs the job to completion.
    ///
    /// One `step` with an unlimited budget is enough: the position source is
    /// finite, so the step ends on [`StopReason::Finished`] rather than
    /// [`StopReason::Budget`]. Looping here would spin forever, because calling
    /// `step` again over an exhausted iterator also reports `Finished`.
    ///
    /// Only for positions that are already in memory, such as a shape command's
    /// positions. A selection-sized edit has to be driven by [`EditJob::step`]
    /// instead.
    pub async fn run(
        mut self,
        extent: &mut impl WritableExtent,
        resolver: &dyn BlockResolver,
    ) -> ChangeSet {
        self.step(extent, resolver, usize::MAX).await;
        self.changes
    }

    /// Changes up to `budget` blocks, then reports why it stopped.
    pub async fn step(
        &mut self,
        extent: &mut impl WritableExtent,
        resolver: &dyn BlockResolver,
        budget: usize,
    ) -> StopReason {
        self.air = BlockValue::new(extent.air_state());
        let mut spent = 0usize;

        for position in self.positions.by_ref().take(budget) {
            spent += 1;
            if let Some(mask) = &self.mask {
                // The context borrows the extent immutably and the write below
                // needs it mutably, so it is scoped to its own statement rather
                // than holding a context across the loop. That is no longer a
                // question of what the mask remembers: `Radius` and `Axis` latch
                // their origin in the mask, as `RadiusMask` and `XAxisMask` do in
                // Java, so the one job's mask keeps one origin from its first
                // position to its last, across every step of every tick.
                let accepted = {
                    let mut context = MaskContext::new(extent, resolver);
                    mask.test(&mut context, position)
                };
                if !accepted {
                    continue;
                }
            }

            // The limit is checked BEFORE the write, not after. Java's `LimitExtent.setBlock`
            // calls `limit.THROW_MAX_CHANGES()` first and `FaweLimit` throws on
            // `decrementAndGet() < 0`, so with a limit of N the writes 1..N succeed and
            // write N+1 is refused before it happens. Testing afterwards wrote one block
            // more than the player asked for, so `//limit 4` changed 5.
            let replacement = self.pattern.next(position);
            let original = extent.get_block(position);
            if original == replacement {
                continue;
            }
            if let Some(limit) = self.limit
                && self.changes.affected() >= limit
            {
                return StopReason::TooManyBlocks;
            }
            if !extent
                .try_set_block_known(position, &replacement, original.state)
                .await
            {
                continue;
            }
            self.changes.push(position, original, replacement.clone());
        }
        if spent == budget {
            StopReason::Budget
        } else {
            StopReason::Finished
        }
    }

    /// How many blocks the job has changed so far.
    #[must_use]
    pub fn affected(&self) -> usize {
        self.changes.affected()
    }

    /// A copy of what the job has recorded so far.
    ///
    /// Copying rather than consuming, because a budgeted edit is stepped over
    /// several ticks and the caller only wants the change set once the job has
    /// actually finished.
    #[must_use]
    pub fn changes(&self) -> ChangeSet {
        self.changes.clone()
    }

    /// Takes the recorded changes, leaving the job empty.
    #[must_use]
    pub fn into_changes(self) -> ChangeSet {
        self.changes
    }

    /// Takes the recorded changes out of the job, for a caller that is done with it.
    ///
    /// The job is stepped by `&mut` and only the last step knows it is over, so the
    /// owned set has to be moved out rather than cloned while the job is still alive.
    pub fn take_changes(&mut self) -> ChangeSet {
        std::mem::take(&mut self.changes)
    }
}

impl StopReason {
    /// Whether the job has nothing left to do.
    #[must_use]
    pub fn finished(&self) -> bool {
        !matches!(self, Self::Budget)
    }
}

/// A paste in progress: writing captured blocks rather than a pattern.
///
/// Separate from [`EditJob`] because the block written at a position is not a
/// function of the position alone — it comes from wherever the transform puts the
/// clipboard's copy. FAWE models this the same way, as `ForwardExtentCopy` beside
/// the pattern-based operations, and keeping the two apart means the block limit
/// and the history recording are implemented once each rather than shared through
/// a flag.
pub struct PasteJob<'a> {
    steps: Box<dyn Iterator<Item = (BlockPos, BlockValue)> + Send + 'a>,
    biomes: std::vec::IntoIter<(BlockPos, BiomeId)>,
    changes: ChangeSet,
    limit: Option<usize>,
}

impl<'a> PasteJob<'a> {
    /// A paste that writes each `(destination, block)` pair in turn.
    ///
    /// `Send` for the same reason as [`EditJob::new`]: a paste can outlive the tick
    /// that started it.
    #[must_use]
    pub fn new(steps: Box<dyn Iterator<Item = (BlockPos, BlockValue)> + Send + 'a>) -> Self {
        Self {
            steps,
            biomes: Vec::new().into_iter(),
            changes: ChangeSet::new(),
            limit: None,
        }
    }

    /// Also writes these `(destination, biome)` pairs once the blocks are down, which is
    /// `//paste -b`.
    ///
    /// The block limit does not count them: a biome is not a block change.
    #[must_use]
    pub fn with_biomes(mut self, biomes: Vec<(BlockPos, BiomeId)>) -> Self {
        self.biomes = biomes.into_iter();
        self
    }

    /// A paste built from a clipboard, its transform and where to put it.
    ///
    /// `shift` moves the clipboard's origin to the new anchor, so pasting at the
    /// position the copy was taken from puts it back where it was.
    #[must_use]
    pub fn from_clipboard(
        clipboard: &crate::clipboard::Clipboard,
        transform: &crate::transform::Transform,
        shift: BlockPos,
    ) -> Self {
        let steps = clipboard.paste_steps(transform, shift).into_iter();
        Self::new(Box::new(steps))
    }

    /// Refuses to change more than `limit` blocks.
    #[must_use]
    pub fn with_limit(mut self, limit: usize) -> Self {
        self.limit = Some(limit);
        self
    }

    /// Writes up to `budget` blocks, then reports why it stopped.
    pub async fn step(&mut self, extent: &mut impl WritableExtent, budget: usize) -> StopReason {
        let mut spent = 0usize;
        for (position, block) in self.steps.by_ref().take(budget) {
            spent += 1;
            // Same rule as `EditJob::step`: the limit is tested before the write, so a
            // paste stops at exactly the limit rather than one block past it.
            let original = extent.get_block(position);
            if original == block {
                continue;
            }
            if let Some(limit) = self.limit
                && self.changes.affected() >= limit
            {
                return StopReason::TooManyBlocks;
            }
            if !extent.try_set_block(position, &block).await {
                continue;
            }
            self.changes.push(position, original, block.clone());
        }
        for (position, biome) in self.biomes.by_ref().take(budget - spent) {
            spent += 1;
            let Some(original) = extent.get_biome(position) else {
                continue;
            };
            if original != biome && extent.try_set_biome(position, biome).await {
                self.changes.push_biome(position, original, biome);
            }
        }
        if spent == budget {
            StopReason::Budget
        } else {
            StopReason::Finished
        }
    }

    /// How many blocks the paste has changed so far.
    #[must_use]
    pub fn affected(&self) -> usize {
        self.changes.affected()
    }

    /// Runs the paste to completion.
    ///
    /// A paste's blocks are all in memory already — they came out of the clipboard
    /// rather than off a walk — so there is nothing to resume and this is always a
    /// single pass.
    pub async fn run(mut self, extent: &mut impl WritableExtent) -> ChangeSet {
        self.step(extent, usize::MAX).await;
        self.changes
    }

    /// A copy of what the paste has recorded so far.
    #[must_use]
    pub fn changes(&self) -> ChangeSet {
        self.changes.clone()
    }

    /// Takes the recorded changes, leaving the job empty.
    #[must_use]
    pub fn into_changes(self) -> ChangeSet {
        self.changes
    }

    /// Takes the recorded changes out of the job, for a caller that is done with it.
    pub fn take_changes(&mut self) -> ChangeSet {
        std::mem::take(&mut self.changes)
    }
}

/// Builds the `(destination, block)` pairs for a paste, without editing anything.
///
/// A thin wrapper over [`Clipboard::paste_steps`](crate::clipboard::Clipboard::paste_steps),
/// which is where the mapping lives and where its tests are. It stays here because
/// the edit module is where a caller reaches for paste behaviour.
#[must_use]
pub fn paste_steps(
    clipboard: &crate::clipboard::Clipboard,
    transform: &crate::transform::Transform,
    shift: BlockPos,
) -> Vec<(BlockPos, BlockValue)> {
    clipboard.paste_steps(transform, shift)
}

/// Replays a recorded change set, for `//undo` and `//redo`.
pub struct ReplayJob<'a> {
    steps: Box<dyn Iterator<Item = (BlockPos, BlockValue, bool)> + 'a>,
    changes: ChangeSet,
    written: usize,
}

impl<'a> ReplayJob<'a> {
    /// A job that writes the given `(position, block, clears_block_entity)` steps.
    #[must_use]
    pub fn new(steps: Box<dyn Iterator<Item = (BlockPos, BlockValue, bool)> + 'a>) -> Self {
        Self {
            steps,
            changes: ChangeSet::new(),
            written: 0,
        }
    }

    /// Runs the replay to completion.
    pub async fn run(mut self, extent: &mut impl WritableExtent) -> ChangeSet {
        self.step(extent, usize::MAX).await;
        self.changes
    }

    /// Writes up to `budget` blocks, then reports why it stopped.
    pub async fn step(&mut self, extent: &mut impl WritableExtent, budget: usize) -> StopReason {
        self.written = 0;
        for (position, block, clears_block_entity) in self.steps.by_ref() {
            let original = extent.get_block(position);
            // A replay clears the block entity when the change it is undoing was a
            // removal, because writing air over a chest does not by itself remove
            // the chest's contents.
            let replacement = if clears_block_entity && block.entity.is_none() {
                BlockValue::new(block.state)
            } else {
                block.clone()
            };
            if !extent.try_set_block(position, &replacement).await {
                self.written += 1;
                if self.written >= budget {
                    return StopReason::Budget;
                }
                continue;
            }
            self.changes.push(position, original, replacement.clone());

            self.written += 1;
            if self.written >= budget {
                return StopReason::Budget;
            }
        }
        StopReason::Finished
    }

    /// Takes the changes the replay itself recorded, which is the set that undoes
    /// it again.
    #[must_use]
    pub fn into_changes(self) -> ChangeSet {
        self.changes
    }
}

/// `//setbiome` in progress: one biome written over positions.
///
/// WorldEdit's `BiomeReplace` sets the biome at every position the region visitor
/// accepts. The world widens each of those to its 4x4x4 cell, so each cell is read and
/// written once, at the first accepted position inside it.
pub struct BiomeJob<'a> {
    positions: Box<dyn Iterator<Item = BlockPos> + Send + 'a>,
    biome: BiomeId,
    mask: Option<Mask>,
    /// `None` when the position source already yields one position per cell.
    seen: Option<CellSet>,
    /// What to report instead of the positions actually visited, for a cell walk.
    reported: Option<usize>,
    visited: usize,
    changes: ChangeSet,
}

impl<'a> BiomeJob<'a> {
    /// A job that sets `biome` at every position `positions` yields.
    #[must_use]
    pub fn new(positions: Box<dyn Iterator<Item = BlockPos> + Send + 'a>, biome: BiomeId) -> Self {
        Self {
            positions,
            biome,
            mask: None,
            seen: Some(CellSet::default()),
            reported: None,
            visited: 0,
            changes: ChangeSet::new(),
        }
    }

    /// Skips cell de-duplication, for a position source that already yields one
    /// position per cell, such as [`crate::biome::cells`].
    #[must_use]
    pub fn without_cell_repeats(mut self) -> Self {
        self.seen = None;
        self
    }

    /// Reports `blocks` as the visited count, for a cell walk whose positions are
    /// cells rather than blocks.
    ///
    /// The caption is about blocks, so counting the cells a 4x4x4 walk yields would
    /// under-report by the cell's size. The caller knows the region's volume and
    /// that every position in it is covered once.
    #[must_use]
    pub fn reporting_blocks(mut self, blocks: usize) -> Self {
        self.reported = Some(blocks);
        self
    }

    /// Restricts the job to positions `mask` accepts, as FAWE does with the global mask.
    #[must_use]
    pub fn with_mask(mut self, mask: Mask) -> Self {
        self.mask = Some(mask);
        self
    }

    /// Spends up to `budget` world reads, then reports why it stopped.
    ///
    /// A position whose cell was already handled costs nothing, so a region without a
    /// mask advances by up to `budget` cells rather than `budget` blocks.
    pub async fn step(
        &mut self,
        extent: &mut impl WritableExtent,
        resolver: &dyn BlockResolver,
        budget: usize,
    ) -> StopReason {
        let mut spent = 0usize;
        while spent < budget {
            let Some(position) = self.positions.next() else {
                return StopReason::Finished;
            };
            if let Some(mask) = &self.mask {
                spent += 1;
                let accepted = {
                    let mut context = MaskContext::new(extent, resolver);
                    mask.test(&mut context, position)
                };
                if !accepted {
                    continue;
                }
            }
            self.visited += 1;
            if let Some(seen) = &mut self.seen
                && !seen.insert(position)
            {
                continue;
            }
            if self.mask.is_none() {
                spent += 1;
            }
            let Some(original) = extent.get_biome(position) else {
                continue;
            };
            if original != self.biome && extent.try_set_biome(position, self.biome).await {
                self.changes.push_biome(position, original, self.biome);
            }
        }
        StopReason::Budget
    }

    /// How many positions the job has set the biome at, which is what WorldEdit's
    /// `visitor.getAffected()` reports.
    #[must_use]
    pub fn visited(&self) -> usize {
        self.reported.unwrap_or(self.visited)
    }

    /// A copy of what the job has recorded so far.
    #[must_use]
    pub fn changes(&self) -> ChangeSet {
        self.changes.clone()
    }

    /// Takes the recorded changes out of the job, for a caller that is done with it.
    pub fn take_changes(&mut self) -> ChangeSet {
        std::mem::take(&mut self.changes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn complete_edit(future: impl std::future::Future<Output = ()>) {
        let mut future = std::pin::pin!(future);
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(std::future::Future::poll(future.as_mut(), &mut context).is_ready());
    }
    use crate::extent::Extent;
    use crate::{
        block::BlockStateInfo,
        region::{CuboidRegion, Region},
        transform::Transform,
    };

    const AIR: u16 = 9;

    /// Container inventories and sign text live in the block entity, so an overwritten
    /// chest has to come back with exactly the data it had, and a redo has to clear it.
    #[test]
    fn block_entity_data_survives_undo_redo_and_undo_again() {
        complete_edit(async {
            let region = CuboidRegion::new(BlockPos::new(0, 0, 0), BlockPos::new(2, 0, 0));
            let mut world = World::air(region);
            let chest = BlockValue::with_entity(5, vec![10, 0, 0, 1, 2, 3, 0].into());
            let sign = BlockValue::with_entity(6, vec![10, 0, 0, 7, 8, 9, 0].into());
            world.set_block(BlockPos::new(0, 0, 0), &chest);
            world.set_block(BlockPos::new(1, 0, 0), &sign);
            let before = world.blocks.clone();

            let steps = (0..3).map(|x| (BlockPos::new(x, 0, 0), BlockValue::new(1)));
            let edit = PasteJob::new(Box::new(steps)).run(&mut world).await;
            assert!(
                world
                    .blocks
                    .iter()
                    .all(|block| *block == BlockValue::new(1))
            );

            let mut undo = HistoryReplay::new(edit, true);
            undo.step(&mut world, 100).await;
            assert_eq!(world.blocks, before);

            let mut redo = HistoryReplay::new(undo.into_results().1, false);
            redo.step(&mut world, 100).await;
            assert!(
                world
                    .blocks
                    .iter()
                    .all(|block| *block == BlockValue::new(1))
            );

            let mut again = HistoryReplay::new(redo.into_results().1, true);
            again.step(&mut world, 100).await;
            assert_eq!(world.blocks, before);
        });
    }

    /// A cancelled undo is split in two, and undoing the rest finishes the job.
    #[test]
    fn a_stopped_replay_hands_back_what_it_did_not_reach() {
        complete_edit(async {
            let region = CuboidRegion::new(BlockPos::new(0, 0, 0), BlockPos::new(3, 0, 0));
            let mut world = World::air(region);
            let steps = (0..4).map(|x| (BlockPos::new(x, 0, 0), BlockValue::new(1)));
            let edit = PasteJob::new(Box::new(steps)).run(&mut world).await;

            let mut undo = HistoryReplay::new(edit, true);
            assert_eq!(undo.step(&mut world, 1).await, StopReason::Budget);
            undo.stop();
            let (rest, applied) = undo.into_results();
            assert_eq!((rest.affected(), applied.affected()), (3, 1));

            let mut undo = HistoryReplay::new(rest, true);
            undo.step(&mut world, 100).await;
            assert_eq!(world.blocks, vec![BlockValue::new(AIR); 4]);
        });
    }

    #[test]
    fn history_replay_preserves_world_and_retries_only_refused_writes() {
        complete_edit(async {
            struct GuardedWorld {
                blocks: [u16; 2],
                deny_second: bool,
            }
            impl Extent for GuardedWorld {
                fn get_block(&self, pos: BlockPos) -> BlockValue {
                    BlockValue::new(self.blocks[pos.x as usize])
                }
                fn min_y(&self) -> i32 {
                    0
                }
                fn max_y(&self) -> i32 {
                    319
                }
                fn air_state(&self) -> u16 {
                    AIR
                }
            }
            let mut history = crate::history::History::new(10);
            let mut first = ChangeSet::new();
            first.set_world("level".into(), "overworld".into());
            first.push(
                BlockPos::new(0, 0, 0),
                BlockValue::new(AIR),
                BlockValue::new(1),
            );
            history.remember(first);
            let mut second = ChangeSet::new();
            second.set_world("level".into(), "nether".into());
            for x in 0..2 {
                second.push(
                    BlockPos::new(x, 0, 0),
                    BlockValue::new(AIR),
                    BlockValue::new(2),
                );
            }
            history.remember(second);
            let entry = history.begin_replay(true).unwrap();
            assert_eq!(entry.world(), Some(("level", "nether")));
            impl WritableExtent for GuardedWorld {
                async fn try_set_block(&mut self, pos: BlockPos, block: &BlockValue) -> bool {
                    if self.deny_second && pos.x == 1 {
                        return false;
                    }
                    self.blocks[pos.x as usize] = block.state;
                    true
                }
            }

            let mut world = GuardedWorld {
                blocks: [2, 2],
                deny_second: true,
            };
            let mut replay = HistoryReplay::new(entry, true);
            assert_eq!(replay.step(&mut world, 1).await, StopReason::Budget);
            assert_eq!(world.blocks, [AIR, 2]);
            assert_eq!(replay.step(&mut world, 1).await, StopReason::Budget);
            assert_eq!(replay.step(&mut world, 1).await, StopReason::Finished);
            let (refused, applied) = replay.into_results();
            assert_eq!((refused.affected(), applied.affected()), (1, 1));
            assert_eq!(refused.world(), Some(("level", "nether")));
            history.finish_replay(true, refused, applied);
            assert_eq!((history.undo_depth(), history.redo_depth()), (2, 1));

            world.deny_second = false;
            let mut retry = HistoryReplay::new(history.begin_replay(true).unwrap(), true);
            assert_eq!(retry.step(&mut world, 10).await, StopReason::Finished);
            let (refused, applied) = retry.into_results();
            assert!(refused.is_empty());
            history.finish_replay(true, refused, applied);
            assert_eq!(world.blocks, [AIR, AIR]);
            let overworld = history.begin_replay(true).unwrap();
            assert_eq!(overworld.world(), Some(("level", "overworld")));
            let mut redo = HistoryReplay::new(history.begin_replay(false).unwrap(), false);
            assert_eq!(redo.step(&mut world, 10).await, StopReason::Finished);
            assert_eq!(world.blocks, [AIR, 2]);
        });
    }

    #[test]
    fn skipped_edit_and_paste_positions_consume_budget() {
        complete_edit(async {
            let region = CuboidRegion::new(BlockPos::new(0, 0, 0), BlockPos::new(4, 0, 0));
            let mut world = World::air(region);
            let mut edit = EditJob::new(selection(region), pattern("air"));
            for _ in 0..5 {
                assert_eq!(
                    edit.step(&mut world, &TestBlocks, 1).await,
                    StopReason::Budget
                );
            }
            assert_eq!(
                edit.step(&mut world, &TestBlocks, 1).await,
                StopReason::Finished
            );

            let mut masked =
                EditJob::new(selection(region), pattern("stone")).with_mask(mask("dirt"));
            for _ in 0..5 {
                assert_eq!(
                    masked.step(&mut world, &TestBlocks, 1).await,
                    StopReason::Budget
                );
            }
            assert_eq!(
                masked.step(&mut world, &TestBlocks, 1).await,
                StopReason::Finished
            );

            let positions = (0..5).map(|x| (BlockPos::new(x, 0, 0), BlockValue::new(AIR)));
            let mut paste = PasteJob::new(Box::new(positions));
            for _ in 0..5 {
                assert_eq!(paste.step(&mut world, 1).await, StopReason::Budget);
            }
            assert_eq!(paste.step(&mut world, 1).await, StopReason::Finished);
        });
    }

    #[test]
    fn refused_writes_never_enter_edit_paste_or_replay_history() {
        complete_edit(async {
            struct Denied;
            impl Extent for Denied {
                fn get_block(&self, _: BlockPos) -> BlockValue {
                    BlockValue::new(AIR)
                }
                fn min_y(&self) -> i32 {
                    0
                }
                fn max_y(&self) -> i32 {
                    319
                }
                fn air_state(&self) -> u16 {
                    AIR
                }
            }
            impl WritableExtent for Denied {
                async fn try_set_block(&mut self, _: BlockPos, _: &BlockValue) -> bool {
                    false
                }
            }

            let position = BlockPos::new(1, 64, 1);
            let pattern = crate::pattern::parse("stone", &TestBlocks).unwrap();
            let changes = EditJob::new(Box::new([position].into_iter()), pattern)
                .run(&mut Denied, &TestBlocks)
                .await;
            assert!(changes.is_empty());
            let changes = PasteJob::new(Box::new([(position, BlockValue::new(1))].into_iter()))
                .run(&mut Denied)
                .await;
            assert!(changes.is_empty());
            let changes = ReplayJob::new(Box::new(
                [(position, BlockValue::new(1), false)].into_iter(),
            ))
            .run(&mut Denied)
            .await;
            assert!(changes.is_empty());
            let pattern = crate::pattern::parse("stone", &TestBlocks).unwrap();
            let mut job = EditJob::new(Box::new([position, position].into_iter()), pattern);
            assert_eq!(
                job.step(&mut Denied, &TestBlocks, 1).await,
                StopReason::Budget
            );
            assert_eq!(
                job.step(&mut Denied, &TestBlocks, 1).await,
                StopReason::Budget
            );
            assert_eq!(
                job.step(&mut Denied, &TestBlocks, 1).await,
                StopReason::Finished
            );
        });
    }

    struct TestBlocks;

    impl BlockResolver for TestBlocks {
        fn resolve(&self, name: &str, _properties: &[(String, String)]) -> Option<u16> {
            Some(match name {
                "stone" => 1,
                "dirt" => 2,
                "air" => AIR,
                _ => return None,
            })
        }

        fn info(&self, _state: u16) -> Option<BlockStateInfo> {
            None
        }

        fn is_air(&self, state: u16) -> bool {
            state == AIR
        }

        fn is_solid(&self, _state: u16) -> bool {
            true
        }

        fn is_liquid(&self, _state: u16) -> bool {
            false
        }

        fn block_name(&self, state: u16) -> Option<&str> {
            Some(match state {
                1 => "stone",
                2 => "dirt",
                AIR => "air",
                _ => "other",
            })
        }
    }

    /// A world holding `air` everywhere, so a test can watch what an edit put in.
    struct World {
        region: CuboidRegion,
        blocks: Vec<BlockValue>,
    }

    impl World {
        fn air(region: CuboidRegion) -> Self {
            Self {
                region,
                blocks: vec![BlockValue::new(AIR); region.dimensions().volume()],
            }
        }

        fn index(&self, position: BlockPos) -> usize {
            let dimensions = self.region.dimensions();
            let minimum = self.region.minimum();
            let offset = position.offset(-minimum.x, -minimum.y, -minimum.z);
            offset.x as usize
                + offset.y as usize * (dimensions.x * dimensions.z) as usize
                + offset.z as usize * dimensions.x as usize
        }
    }

    impl World {
        fn set_block(&mut self, position: BlockPos, block: &BlockValue) {
            let index = self.index(position);
            if let Some(slot) = self.blocks.get_mut(index) {
                *slot = block.clone();
            }
        }
    }

    impl Extent for World {
        fn get_block(&self, position: BlockPos) -> BlockValue {
            self.blocks
                .get(self.index(position))
                .cloned()
                .unwrap_or_default()
        }

        fn min_y(&self) -> i32 {
            self.region.minimum().y
        }

        fn max_y(&self) -> i32 {
            self.region.maximum().y
        }

        fn air_state(&self) -> u16 {
            AIR
        }
    }

    impl WritableExtent for World {
        async fn try_set_block(&mut self, pos: BlockPos, block: &BlockValue) -> bool {
            self.set_block(pos, block);
            true
        }
    }

    fn pattern(text: &str) -> Pattern {
        crate::pattern::parse(text, &TestBlocks).expect("the pattern should parse")
    }

    fn mask(text: &str) -> Mask {
        crate::mask::parse(text, &TestBlocks, (-64, 319)).expect("the mask should parse")
    }

    fn selection(region: CuboidRegion) -> Box<dyn Iterator<Item = BlockPos> + Send> {
        Box::new(crate::region::RegionWalker::new(region.boxed()))
    }

    /// Biome cells keyed by cell coordinates, everything else plains (0). Stone fills
    /// `x < 4` so a block mask has something to accept.
    #[derive(Default)]
    struct BiomeWorld {
        cells: std::collections::HashMap<BlockPos, BiomeId>,
        writes: usize,
        deny_x_from: Option<i32>,
        unloaded_from: Option<i32>,
    }

    impl Extent for BiomeWorld {
        fn get_block(&self, position: BlockPos) -> BlockValue {
            BlockValue::new(if position.x < 4 { 1 } else { AIR })
        }

        fn get_biome(&self, position: BlockPos) -> Option<BiomeId> {
            if self.unloaded_from.is_some_and(|x| position.x >= x) {
                return None;
            }
            Some(
                self.cells
                    .get(&crate::biome::cell_of(position))
                    .copied()
                    .unwrap_or(0),
            )
        }

        fn min_y(&self) -> i32 {
            -64
        }

        fn max_y(&self) -> i32 {
            319
        }

        fn air_state(&self) -> u16 {
            AIR
        }
    }

    impl WritableExtent for BiomeWorld {
        async fn try_set_block(&mut self, _: BlockPos, _: &BlockValue) -> bool {
            false
        }

        async fn try_set_biome(&mut self, position: BlockPos, biome: BiomeId) -> bool {
            if self.deny_x_from.is_some_and(|x| position.x >= x) {
                return false;
            }
            self.writes += 1;
            self.cells.insert(crate::biome::cell_of(position), biome);
            true
        }
    }

    /// A selection eight blocks wide touches two cells along X, so `//setbiome` writes
    /// two cells however many blocks it visits, and undo and redo put them back.
    #[test]
    fn setting_a_biome_writes_each_cell_once_and_undoes() {
        complete_edit(async {
            let region = CuboidRegion::new(BlockPos::new(0, 0, 0), BlockPos::new(7, 3, 3));
            let mut world = BiomeWorld::default();
            let mut job = BiomeJob::new(selection(region), 5);
            assert_eq!(
                job.step(&mut world, &TestBlocks, usize::MAX).await,
                StopReason::Finished
            );
            assert_eq!(job.visited(), 8 * 4 * 4);
            assert_eq!(world.writes, 2);
            let changes = job.changes();
            assert_eq!((changes.affected(), changes.biomes_affected()), (0, 2));
            assert_eq!(world.get_biome(BlockPos::new(6, 1, 1)), Some(5));

            let mut undo = HistoryReplay::new(changes, true);
            assert_eq!(undo.step(&mut world, 10).await, StopReason::Finished);
            let (refused, applied) = undo.into_results();
            assert!(refused.is_empty());
            assert_eq!(world.get_biome(BlockPos::new(6, 1, 1)), Some(0));

            let mut redo = HistoryReplay::new(applied, false);
            assert_eq!(redo.step(&mut world, 10).await, StopReason::Finished);
            assert_eq!(world.get_biome(BlockPos::new(0, 0, 0)), Some(5));
            assert_eq!(world.get_biome(BlockPos::new(6, 1, 1)), Some(5));
        });
    }

    /// Setting the biome a cell already has is not a change, and a refused write is
    /// kept for a retry rather than dropped.
    #[test]
    fn biome_replays_skip_no_ops_and_keep_refusals() {
        complete_edit(async {
            let region = CuboidRegion::new(BlockPos::new(0, 0, 0), BlockPos::new(7, 0, 0));
            let mut world = BiomeWorld::default();
            let mut job = BiomeJob::new(selection(region), 0);
            job.step(&mut world, &TestBlocks, usize::MAX).await;
            assert!(job.changes().is_empty());
            assert_eq!(world.writes, 0);

            let mut job = BiomeJob::new(selection(region), 2);
            job.step(&mut world, &TestBlocks, usize::MAX).await;
            world.deny_x_from = Some(4);
            let mut undo = HistoryReplay::new(job.changes(), true);
            undo.step(&mut world, 10).await;
            let (refused, applied) = undo.into_results();
            assert_eq!(
                (refused.biomes_affected(), applied.biomes_affected()),
                (1, 1)
            );
        });
    }

    /// The global mask narrows `//setbiome` to the cells holding an accepted block, and
    /// each masked position is a world read that counts against the budget.
    #[test]
    fn a_masked_biome_job_only_reaches_accepted_cells() {
        complete_edit(async {
            let region = CuboidRegion::new(BlockPos::new(0, 0, 0), BlockPos::new(7, 0, 0));
            let mut world = BiomeWorld::default();
            let mut job = BiomeJob::new(selection(region), 3).with_mask(mask("stone"));
            for _ in 0..8 {
                assert_eq!(
                    job.step(&mut world, &TestBlocks, 1).await,
                    StopReason::Budget
                );
            }
            assert_eq!(
                job.step(&mut world, &TestBlocks, 1).await,
                StopReason::Finished
            );
            assert_eq!(job.visited(), 4);
            assert_eq!(world.get_biome(BlockPos::new(0, 0, 0)), Some(3));
            assert_eq!(world.get_biome(BlockPos::new(4, 0, 0)), Some(0));
        });
    }

    /// A cell whose biome cannot be read is skipped rather than treated as plains,
    /// and nothing is written or recorded for it.
    #[test]
    fn a_biome_that_cannot_be_read_is_not_written_or_recorded() {
        complete_edit(async {
            let region = CuboidRegion::new(BlockPos::new(0, 0, 0), BlockPos::new(7, 0, 0));
            let mut world = BiomeWorld {
                unloaded_from: Some(4),
                ..BiomeWorld::default()
            };
            let mut job = BiomeJob::new(selection(region), 3);
            assert_eq!(
                job.step(&mut world, &TestBlocks, usize::MAX).await,
                StopReason::Finished
            );
            let changes = job.changes();
            assert_eq!(changes.biomes_affected(), 1);
            assert!(
                changes
                    .biome_changes()
                    .iter()
                    .all(|change| change.position.x < 4),
                "the unloaded cell was recorded as changed"
            );
            assert_eq!(world.writes, 1, "only the loaded cell is written");
        });
    }

    /// A paste writes no biome for a cell it could not read, which is what keeps an
    /// ignored write out of the history that undoes it.
    #[test]
    fn a_paste_skips_a_biome_it_cannot_read() {
        complete_edit(async {
            let mut world = BiomeWorld {
                unloaded_from: Some(4),
                ..BiomeWorld::default()
            };
            let biomes = vec![(BlockPos::new(0, 0, 0), 4), (BlockPos::new(4, 0, 0), 5)];
            let changes = PasteJob::new(Box::new(std::iter::empty()))
                .with_biomes(biomes)
                .run(&mut world)
                .await;
            assert_eq!(changes.biomes_affected(), 1);
            assert_eq!(world.get_biome(BlockPos::new(4, 0, 0)), None);
        });
    }

    /// Walking one position per cell writes the same biome changes as walking every
    /// block, and reports the same block count.
    #[test]
    fn a_cell_walk_writes_the_same_biomes_as_a_block_walk() {
        complete_edit(async {
            let region = CuboidRegion::new(BlockPos::new(0, 0, 0), BlockPos::new(7, 3, 3));
            let mut by_blocks_world = BiomeWorld::default();
            let mut by_blocks = BiomeJob::new(selection(region), 5);
            by_blocks
                .step(&mut by_blocks_world, &TestBlocks, usize::MAX)
                .await;

            let mut by_cells_world = BiomeWorld::default();
            let mut by_cells = BiomeJob::new(Box::new(crate::biome::cells(region)), 5)
                .without_cell_repeats()
                .reporting_blocks(region.dimensions().volume());
            by_cells
                .step(&mut by_cells_world, &TestBlocks, usize::MAX)
                .await;

            assert_eq!(by_blocks.changes(), by_cells.changes());
            assert_eq!(by_blocks_world.cells, by_cells_world.cells);
            assert_eq!(by_blocks.visited(), by_cells.visited());
            assert_eq!(by_blocks.visited(), region.dimensions().volume());
        });
    }

    /// An edit hands the extent the state it just read, so the extent does not have
    /// to cross the host boundary for it a second time.
    #[test]
    fn an_edit_passes_the_state_it_read_to_the_write() {
        complete_edit(async {
            struct Hinted {
                hints: Vec<u16>,
                fallbacks: usize,
            }
            impl Extent for Hinted {
                fn get_block(&self, _position: BlockPos) -> BlockValue {
                    BlockValue::new(7)
                }
                fn min_y(&self) -> i32 {
                    0
                }
                fn max_y(&self) -> i32 {
                    15
                }
                fn air_state(&self) -> u16 {
                    AIR
                }
            }
            impl WritableExtent for Hinted {
                async fn try_set_block(
                    &mut self,
                    _position: BlockPos,
                    _block: &BlockValue,
                ) -> bool {
                    self.fallbacks += 1;
                    true
                }
                async fn try_set_block_known(
                    &mut self,
                    _position: BlockPos,
                    _block: &BlockValue,
                    original: u16,
                ) -> bool {
                    self.hints.push(original);
                    true
                }
            }

            let mut world = Hinted {
                hints: Vec::new(),
                fallbacks: 0,
            };
            let mut job = EditJob::new(
                Box::new([BlockPos::new(0, 0, 0), BlockPos::new(1, 0, 0)].into_iter()),
                pattern("stone"),
            );
            job.step(&mut world, &TestBlocks, usize::MAX).await;
            assert_eq!(world.hints, vec![7, 7]);
            assert_eq!(world.fallbacks, 0, "the write re-read the world");
        });
    }

    #[test]
    fn a_paste_writes_its_biomes_after_its_blocks() {
        complete_edit(async {
            let mut world = BiomeWorld::default();
            let biomes = vec![(BlockPos::new(0, 0, 0), 4), (BlockPos::new(4, 0, 0), 0)];
            let changes = PasteJob::new(Box::new(std::iter::empty()))
                .with_biomes(biomes)
                .run(&mut world)
                .await;
            assert_eq!(
                changes.biomes_affected(),
                1,
                "the second cell was already 0"
            );
            assert_eq!(world.get_biome(BlockPos::new(1, 1, 1)), Some(4));
        });
    }

    #[test]
    fn a_finished_job_reports_every_block_it_changed() {
        complete_edit(async {
            let region = CuboidRegion::new(BlockPos::new(0, 0, 0), BlockPos::new(2, 0, 0));
            let mut world = World::air(region);
            let job = EditJob::new(selection(region), pattern("stone"));
            let changes = job.run(&mut world, &TestBlocks).await;
            assert_eq!(changes.affected(), 3);
            assert_eq!(world.get_block(BlockPos::new(1, 0, 0)).state, 1);
        });
    }

    /// A no-op replacement must not be recorded, or `//undo` on a selection that
    /// was already stone would put blocks back that never moved.
    #[test]
    fn writing_the_block_that_is_already_there_is_not_a_change() {
        complete_edit(async {
            let region = CuboidRegion::new(BlockPos::new(0, 0, 0), BlockPos::new(0, 0, 0));
            let mut world = World::air(region);
            world.set_block(BlockPos::new(0, 0, 0), &BlockValue::new(1));

            let job = EditJob::new(selection(region), pattern("stone"));
            assert_eq!(job.run(&mut world, &TestBlocks).await.affected(), 0);
        });
    }

    /// A mask turns a set into a replace, and the affected count has to reflect
    /// only the positions that passed.
    #[test]
    fn a_mask_limits_which_positions_are_written() {
        complete_edit(async {
            let region = CuboidRegion::new(BlockPos::new(0, 0, 0), BlockPos::new(2, 0, 0));
            let mut world = World::air(region);
            world.set_block(BlockPos::new(1, 0, 0), &BlockValue::new(2));

            let job = EditJob::new(selection(region), pattern("stone")).with_mask(mask("dirt"));
            let changes = job.run(&mut world, &TestBlocks).await;
            assert_eq!(changes.affected(), 1);
            assert_eq!(world.get_block(BlockPos::new(0, 0, 0)).state, AIR);
            assert_eq!(world.get_block(BlockPos::new(1, 0, 0)).state, 1);
        });
    }

    /// `#xaxis` compares every position to one latched coordinate, so a queued edit over
    /// five columns must write one of them and no more.
    ///
    /// The mask is what holds the latch. `EditJob::step` builds a `MaskContext` per
    /// position, because the write it does next needs the extent mutably, so a latch
    /// kept in the context would be empty every time — and a mask comparing each
    /// position to itself accepts all five columns.
    #[test]
    fn an_axis_mask_edits_one_column_not_the_whole_selection() {
        complete_edit(async {
            let region = CuboidRegion::new(BlockPos::new(0, 0, 0), BlockPos::new(4, 0, 0));
            let mut world = World::air(region);

            let mut job =
                EditJob::new(selection(region), pattern("stone")).with_mask(mask("#xaxis"));
            while !job
                .step(&mut world, &TestBlocks, usize::MAX)
                .await
                .finished()
            {}

            assert_eq!(
                job.affected(),
                1,
                "#xaxis must latch one column, not accept every position"
            );
            for x in 0..=4 {
                let position = BlockPos::new(x, 0, 0);
                // The walk starts at the lowest X, so that is the column the mask
                // latched on its first test.
                assert_eq!(
                    world.get_block(position).state == 1,
                    x == 0,
                    "x={x} disagrees with the one column #xaxis latches"
                );
            }
        });
    }

    /// A radius is measured from one latched origin, so a spread-out selection is
    /// edited in the annulus around that origin and nowhere else.
    ///
    /// `{[5][10]}` is this port's spelling of a radius mask. Every position is on one
    /// line starting at X 0, which is where the walk begins and therefore where the
    /// mask latches, so the annulus is the six positions five to ten blocks along it.
    /// A latch in the context instead measures every position against itself, which is
    /// a distance of zero and so matches nothing at all.
    #[test]
    fn a_radius_mask_edits_only_the_annulus_around_its_origin() {
        complete_edit(async {
            let region = CuboidRegion::new(BlockPos::new(0, 0, 0), BlockPos::new(30, 0, 0));
            let mut world = World::air(region);

            let mut job =
                EditJob::new(selection(region), pattern("stone")).with_mask(mask("{[5][10]}"));
            while !job
                .step(&mut world, &TestBlocks, usize::MAX)
                .await
                .finished()
            {}

            assert_eq!(job.affected(), 6, "expected the five-to-ten shell only");
            for x in 0..=30 {
                let position = BlockPos::new(x, 0, 0);
                let in_annulus = (5..=10).contains(&x);
                assert_eq!(
                    world.get_block(position).state == 1,
                    in_annulus,
                    "x={x} is not within five to ten of the latched origin"
                );
            }
        });
    }

    /// A budgeted job has to be resumable and must not skip or repeat a position,
    /// because that would leave a half-edited world.
    #[test]
    fn a_budgeted_job_covers_the_whole_selection_across_several_steps() {
        complete_edit(async {
            let region = CuboidRegion::new(BlockPos::new(0, 0, 0), BlockPos::new(9, 0, 0));
            let mut world = World::air(region);
            let mut job = EditJob::new(selection(region), pattern("stone"));

            let mut steps = 0;
            loop {
                let reason = job.step(&mut world, &TestBlocks, 3).await;
                steps += 1;
                if reason.finished() {
                    break;
                }
                assert_eq!(reason, StopReason::Budget);
                assert!(steps < 20, "the job should not need this many steps");
            }
            assert_eq!(job.affected(), 10);
            for x in 0..=9 {
                assert_eq!(
                    world.get_block(BlockPos::new(x, 0, 0)).state,
                    1,
                    "block at x={x} was skipped"
                );
            }
        });
    }

    /// The block limit is what stops an admin's `//set` from rewriting a whole
    /// world. It must trigger rather than silently truncating.
    #[test]
    fn the_block_limit_stops_the_job() {
        complete_edit(async {
            let region = CuboidRegion::new(BlockPos::new(0, 0, 0), BlockPos::new(9, 0, 0));
            let mut world = World::air(region);
            let mut job = EditJob::new(selection(region), pattern("stone")).with_limit(3);
            assert_eq!(
                job.step(&mut world, &TestBlocks, usize::MAX).await,
                StopReason::TooManyBlocks
            );
        });
    }

    /// The limit counts blocks changed, not positions visited.
    #[test]
    fn the_block_limit_counts_changes_not_positions() {
        complete_edit(async {
            let region = CuboidRegion::new(BlockPos::new(0, 0, 0), BlockPos::new(9, 0, 0));
            let mut world = World::air(region);
            for x in 0..10 {
                world.set_block(BlockPos::new(x, 0, 0), &BlockValue::new(1));
            }
            // Only two of the ten are dirt, so replacing dirt with stone changes two.
            world.set_block(BlockPos::new(0, 0, 0), &BlockValue::new(2));
            world.set_block(BlockPos::new(1, 0, 0), &BlockValue::new(2));

            let job = EditJob::new(selection(region), pattern("stone"))
                .with_mask(mask("dirt"))
                .with_limit(5);
            let changes = job.run(&mut world, &TestBlocks).await;
            assert_eq!(changes.affected(), 2);
        });
    }

    /// Undoing has to put the original blocks back, which is what makes the
    /// recorded change set worth keeping.
    #[test]
    fn replaying_a_change_set_inverts_the_edit() {
        complete_edit(async {
            let region = CuboidRegion::new(BlockPos::new(0, 0, 0), BlockPos::new(2, 0, 0));
            let mut world = World::air(region);
            world.set_block(BlockPos::new(1, 0, 0), &BlockValue::new(2));

            let changes = EditJob::new(selection(region), pattern("stone"))
                .run(&mut world, &TestBlocks)
                .await;
            assert_eq!(world.get_block(BlockPos::new(0, 0, 0)).state, 1);

            let undo = ReplayJob::new(Box::new(
                changes
                    .changes()
                    .iter()
                    .map(|change| (change.position, change.original.clone(), true))
                    .collect::<Vec<_>>()
                    .into_iter(),
            ));
            undo.run(&mut world).await;

            assert_eq!(world.get_block(BlockPos::new(0, 0, 0)).state, AIR);
            assert_eq!(world.get_block(BlockPos::new(1, 0, 0)).state, 2);
        });
    }

    /// A world holding distinct states so a transposed paste is visible.
    fn striped_world() -> World {
        let region = CuboidRegion::new(BlockPos::new(0, 0, 0), BlockPos::new(2, 0, 0));
        let mut world = World::air(region);
        // 1, 2, 1 from west to east, so a paste that transposes X and Z is obvious.
        for (x, state) in [1u16, 2, 1].into_iter().enumerate() {
            world.set_block(BlockPos::new(x as i32, 0, 0), &BlockValue::new(state));
        }
        world
    }

    /// An untransformed paste with no shift has to put every block back where it
    /// was, one for one and in the right order.
    #[test]
    fn an_untransformed_paste_reproduces_the_capture() {
        complete_edit(async {
            let region = CuboidRegion::new(BlockPos::new(0, 0, 0), BlockPos::new(2, 0, 0));
            let world = striped_world();
            let clipboard =
                crate::clipboard::Clipboard::capture(&world, region, BlockPos::new(0, 0, 0));

            let steps = paste_steps(&clipboard, &Transform::Identity, BlockPos::new(0, 0, 0));
            assert_eq!(steps.len(), 3);
            for (destination, block) in steps {
                assert_eq!(destination, BlockPos::new(destination.x, 0, 0));
                assert_eq!(block.state, world.get_block(destination).state);
            }
        });
    }

    /// The shift is what moves a paste to a new anchor, and it has to apply after
    /// the rotation so `//rotate 90` then pasting somewhere else lands sideways of
    /// where the player is standing rather than on top of them.
    #[test]
    fn a_shift_moves_the_whole_paste() {
        complete_edit(async {
            let region = CuboidRegion::new(BlockPos::new(0, 0, 0), BlockPos::new(2, 0, 0));
            let world = striped_world();
            let clipboard =
                crate::clipboard::Clipboard::capture(&world, region, BlockPos::new(0, 0, 0));

            let steps = paste_steps(&clipboard, &Transform::Identity, BlockPos::new(0, 0, 10));
            let mut xs: Vec<i32> = steps.iter().map(|(destination, _)| destination.x).collect();
            xs.sort_unstable();
            assert_eq!(xs, vec![0, 1, 2]);
            for (destination, _) in &steps {
                assert_eq!(destination.z, 10, "the shift should move Z only");
            }
        });
    }

    /// A quarter turn has to rotate the blocks, and because the capture is
    /// asymmetric (1, 2, 1) a rotation that leaves X alone would be caught here.
    #[test]
    fn a_rotated_paste_turns_the_copy_sideways() {
        complete_edit(async {
            let region = CuboidRegion::new(BlockPos::new(0, 0, 0), BlockPos::new(2, 0, 0));
            let world = striped_world();
            let clipboard =
                crate::clipboard::Clipboard::capture(&world, region, BlockPos::new(0, 0, 0));

            let steps = paste_steps(
                &clipboard,
                &Transform::RotateY(-90.0),
                BlockPos::new(0, 0, 0),
            );
            // The strip ran along X, so after a quarter turn it runs along Z.
            for (destination, _) in &steps {
                assert_eq!(
                    destination.x, 0,
                    "the rotated paste should be a column in Z"
                );
            }
            let mut zs: Vec<i32> = steps.iter().map(|(destination, _)| destination.z).collect();
            zs.sort_unstable();
            // Turning X into Z about the origin sends (x, 0, 0) to (0, 0, x), so the
            // column occupies Z 0 through 2 rather than straddling the origin.
            assert_eq!(zs, vec![0, 1, 2]);
        });
    }

    /// A paste writes the captured block at each destination and records what was
    /// there, so `//undo` after a paste restores the world.
    #[test]
    fn a_paste_is_recorded_so_it_can_be_undone() {
        complete_edit(async {
            let source_region = CuboidRegion::new(BlockPos::new(0, 0, 0), BlockPos::new(2, 0, 0));
            let source = striped_world();
            let clipboard = crate::clipboard::Clipboard::capture(
                &source,
                source_region,
                BlockPos::new(0, 0, 0),
            );

            let target_region = CuboidRegion::new(BlockPos::new(0, 0, 20), BlockPos::new(2, 0, 20));
            let mut target = World::air(target_region);
            let job = PasteJob::new(Box::new(
                paste_steps(&clipboard, &Transform::Identity, BlockPos::new(0, 0, 20)).into_iter(),
            ));
            let changes = job.run(&mut target).await;

            assert_eq!(changes.affected(), 3);
            assert_eq!(target.get_block(BlockPos::new(1, 0, 20)).state, 2);

            let undo = ReplayJob::new(Box::new(
                changes
                    .changes()
                    .iter()
                    .map(|change| (change.position, change.original.clone(), true))
                    .collect::<Vec<_>>()
                    .into_iter(),
            ));
            undo.run(&mut target).await;
            assert_eq!(target.get_block(BlockPos::new(1, 0, 20)).state, AIR);
        });
    }
    /// A weighted pattern really does write a mix, and writes the same mix twice.
    ///
    /// This is the whole of `//replace stone 50%air,50%stone`: the weights are resolved
    /// per position rather than once per job, so a "scatter" spreads across the region
    /// instead of filling it with one block. Determinism matters as much as the mix —
    /// re-running the same edit has to give the same result, or a queued edit split
    /// across ticks would change under itself and the undo record would not match.
    #[test]
    fn a_weighted_pattern_writes_a_mix_and_is_repeatable() {
        complete_edit(async {
            let region = CuboidRegion::new(BlockPos::new(0, 0, 0), BlockPos::new(19, 0, 0));
            let pattern = crate::pattern::parse("50%air,50%stone", &TestBlocks).expect("parses");

            let run = || async {
                let mut world = World::air(region);
                let mut job = EditJob::new(selection(region), pattern.clone());
                while !job
                    .step(&mut world, &TestBlocks, usize::MAX)
                    .await
                    .finished()
                {}
                world
            };

            let first = run().await;
            let second = run().await;
            let blocks: Vec<u16> = (0..20)
                .map(|x| first.get_block(BlockPos::new(x, 0, 0)).state)
                .collect();

            assert!(
                blocks.contains(&1) && blocks.contains(&AIR),
                "a 50/50 pattern must write both, got {blocks:?}"
            );
            for x in 0..20 {
                assert_eq!(
                    first.get_block(BlockPos::new(x, 0, 0)),
                    second.get_block(BlockPos::new(x, 0, 0)),
                    "the same position must get the same block every run"
                );
            }
        });
    }

    /// The two arms come out roughly even, not one-dominant.
    ///
    /// Twenty blocks is too few to assert on a proportion, so this is loose on purpose:
    /// it catches a roll that always picks the first arm, which a 50/50 split must not do.
    #[test]
    fn an_even_split_actually_splits() {
        complete_edit(async {
            let region = CuboidRegion::new(BlockPos::new(0, 0, 0), BlockPos::new(99, 0, 0));
            let pattern = crate::pattern::parse("50%air,50%stone", &TestBlocks).expect("parses");
            let mut world = World::air(region);
            let mut job = EditJob::new(selection(region), pattern);
            while !job
                .step(&mut world, &TestBlocks, usize::MAX)
                .await
                .finished()
            {}
            let stone = (0..100)
                .filter(|x| world.get_block(BlockPos::new(*x, 0, 0)).state == 1)
                .count();
            assert!(
                stone > 20 && stone < 80,
                "expected a rough even split, got {stone}/100 stone"
            );
        });
    }
}
