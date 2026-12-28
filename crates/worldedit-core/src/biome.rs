//! Biomes, and the 4x4x4 cells the server stores them in.
//!
//! Minecraft keeps one biome per cell of 4x4x4 blocks, so setting the biome at a block
//! sets it for its whole cell. Java WorldEdit sets a biome per block position and lets
//! the server widen it the same way, which is why the engine works in block positions
//! and only folds them into cells to avoid writing one cell 64 times.

use std::collections::HashSet;

use crate::{math::BlockPos, region::CuboidRegion};

/// The platform's id for a biome.
///
/// Opaque to the engine: only a [`BiomeResolver`] turns it into a name.
pub type BiomeId = u8;

/// The edge length of a biome cell, in blocks.
pub const CELL_SIZE: i32 = 4;

/// What the engine needs from the server's biome registry.
pub trait BiomeResolver {
    /// The biome a namespaced id such as `minecraft:plains` names, if the server has it.
    fn resolve_biome(&self, name: &str) -> Option<BiomeId>;

    /// The namespaced id of a biome.
    fn biome_name(&self, biome: BiomeId) -> Option<&str>;
}

/// The cell `position` belongs to, as cell coordinates.
#[must_use]
pub fn cell_of(position: BlockPos) -> BlockPos {
    BlockPos::new(
        position.x.div_euclid(CELL_SIZE),
        position.y.div_euclid(CELL_SIZE),
        position.z.div_euclid(CELL_SIZE),
    )
}

/// One position inside `region` for every biome cell the region touches.
///
/// Each position is the lowest corner of the cell's overlap with the region, so it is
/// always inside the region: a protection check made there is made on a block the
/// player selected. Ordered Y, then Z, then X, like every other walk in the engine.
pub fn cells(region: CuboidRegion) -> impl Iterator<Item = BlockPos> + Send + 'static {
    let minimum = region.minimum();
    let first = cell_of(minimum);
    let last = cell_of(region.maximum());
    (first.y..=last.y).flat_map(move |y| {
        (first.z..=last.z).flat_map(move |z| {
            (first.x..=last.x).map(move |x| {
                BlockPos::new(x * CELL_SIZE, y * CELL_SIZE, z * CELL_SIZE).max(minimum)
            })
        })
    })
}

/// Keeps the last biome written to each cell, in the order the cells were first reached.
///
/// A paste writes a biome per block, and 64 of them land in each cell. Only the last
/// one would survive in the world, so only that one is written.
#[must_use]
pub fn last_per_cell(
    writes: impl IntoIterator<Item = (BlockPos, BiomeId)>,
) -> Vec<(BlockPos, BiomeId)> {
    let mut slots: std::collections::HashMap<BlockPos, usize> = std::collections::HashMap::new();
    let mut out: Vec<(BlockPos, BiomeId)> = Vec::new();
    for (position, biome) in writes {
        match slots.get(&cell_of(position)) {
            Some(&slot) => out[slot] = (position, biome),
            None => {
                slots.insert(cell_of(position), out.len());
                out.push((position, biome));
            }
        }
    }
    out
}

/// Tracks which cells of the current layer an operation has already handled.
///
/// Only one horizontal layer of cells is remembered, because a region walk visits Y
/// outermost and never returns to a layer it has left. That keeps a selection the
/// height of the world from holding millions of cells. A walk in another order is
/// still correct, it only visits a cell more than once.
#[derive(Debug, Default)]
pub struct CellSet {
    layer: Option<i32>,
    seen: HashSet<BlockPos>,
}

impl CellSet {
    /// Records the cell `position` belongs to, and returns whether it was new.
    pub fn insert(&mut self, position: BlockPos) -> bool {
        let cell = cell_of(position);
        if self.layer != Some(cell.y) {
            self.layer = Some(cell.y);
            self.seen.clear();
        }
        self.seen.insert(cell)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::region::Region;

    #[test]
    fn negative_positions_fall_into_the_cell_below() {
        assert_eq!(cell_of(BlockPos::new(0, 0, 0)), BlockPos::new(0, 0, 0));
        assert_eq!(cell_of(BlockPos::new(3, 3, 3)), BlockPos::new(0, 0, 0));
        assert_eq!(cell_of(BlockPos::new(4, -1, -4)), BlockPos::new(1, -1, -1));
        assert_eq!(
            cell_of(BlockPos::new(-5, -64, -1)),
            BlockPos::new(-2, -16, -1)
        );
    }

    /// A selection that straddles a cell boundary touches both cells, and the position
    /// chosen for each stays inside the selection.
    #[test]
    fn every_touched_cell_gets_one_position_inside_the_region() {
        let region = CuboidRegion::new(BlockPos::new(-2, 62, 3), BlockPos::new(5, 64, 3));
        let positions: Vec<BlockPos> = cells(region).collect();
        // X spans cells -1, 0 and 1, Y spans 15 and 16, Z only cell 0.
        assert_eq!(positions.len(), 3 * 2);
        for position in &positions {
            assert!(region.contains(*position), "{position:?} is outside");
        }
        let mut seen: Vec<BlockPos> = positions.iter().map(|p| cell_of(*p)).collect();
        seen.sort();
        seen.dedup();
        assert_eq!(seen.len(), positions.len(), "a cell is listed twice");
        assert_eq!(positions[0], BlockPos::new(-2, 62, 3));
        assert_eq!(positions[1], BlockPos::new(0, 62, 3));
        assert_eq!(positions[2], BlockPos::new(4, 62, 3));
        assert_eq!(positions[3], BlockPos::new(-2, 64, 3));
    }

    #[test]
    fn a_single_block_region_is_a_single_cell() {
        let region = CuboidRegion::new(BlockPos::new(7, 7, 7), BlockPos::new(7, 7, 7));
        assert_eq!(
            cells(region).collect::<Vec<_>>(),
            vec![BlockPos::new(7, 7, 7)]
        );
    }

    /// The world keeps the last biome a cell was given, so the folded writes have to.
    #[test]
    fn the_last_write_to_a_cell_wins() {
        let writes = [
            (BlockPos::new(0, 0, 0), 1),
            (BlockPos::new(4, 0, 0), 2),
            (BlockPos::new(3, 3, 3), 3),
        ];
        assert_eq!(
            last_per_cell(writes),
            vec![(BlockPos::new(3, 3, 3), 3), (BlockPos::new(4, 0, 0), 2)]
        );
    }

    #[test]
    fn a_cell_is_only_new_once() {
        let mut seen = CellSet::default();
        assert!(seen.insert(BlockPos::new(1, 1, 1)));
        assert!(!seen.insert(BlockPos::new(2, 3, 0)));
        assert!(seen.insert(BlockPos::new(4, 3, 0)));
    }
}
