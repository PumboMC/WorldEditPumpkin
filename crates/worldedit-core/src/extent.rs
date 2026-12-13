//! The engine's view of a world, and the place an edit is applied.

use crate::{biome::BiomeId, block::BlockValue, math::BlockPos};

/// Somewhere blocks can be read and written.
///
/// This is the seam between the engine and the server. Everything above it works
/// in block-state ids and knows nothing about Pumpkin; the Pumpkin side implements
/// this over the plugin WIT's `world` resource.
pub trait Extent {
    /// The block at `pos`, with its block entity NBT if it has one.
    fn get_block(&self, pos: BlockPos) -> BlockValue;

    /// The biome at `pos`, or `None` where the extent has no biomes.
    fn get_biome(&self, _pos: BlockPos) -> Option<BiomeId> {
        None
    }

    /// The lowest buildable Y in this world.
    fn min_y(&self) -> i32;

    /// The highest buildable Y in this world, inclusive.
    fn max_y(&self) -> i32;

    /// The block-state id for air, needed by [`Extent::clear_block`] and by the
    /// masks that treat "no block here" as a real state.
    fn air_state(&self) -> u16;
}

/// An extent that can apply writes, including any platform protection checks.
#[allow(
    async_fn_in_trait,
    reason = "Pumpkin guest futures do not need to be Send"
)]
pub trait WritableExtent: Extent {
    /// Writes a block and returns whether the edit was applied.
    async fn try_set_block(&mut self, pos: BlockPos, block: &BlockValue) -> bool;

    /// [`Self::try_set_block`], told the state that was just read at `pos`.
    ///
    /// The hint is only valid when nothing could have changed the world between
    /// the read and the write, which is the case inside one edit step. An extent
    /// that cannot use it reads the world itself, so the default is the plain
    /// write.
    async fn try_set_block_known(
        &mut self,
        pos: BlockPos,
        block: &BlockValue,
        _original: u16,
    ) -> bool {
        self.try_set_block(pos, block).await
    }

    /// Sets the biome of the cell holding `pos`, and returns whether it was applied.
    async fn try_set_biome(&mut self, _pos: BlockPos, _biome: BiomeId) -> bool {
        false
    }
}
