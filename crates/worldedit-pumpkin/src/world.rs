//! The Pumpkin side of the engine: a world the engine can read and write.

use std::cell::RefCell;

use pumpkin_plugin_api::{
    World as PumpkinWorld,
    world::{
        BlockFlags, BlockPos as WitBlockPos, Chunk, block_state_to_info, get_all_blocks,
        get_block_state_by_id, get_blocks_in_tag, resolve_block_state,
    },
};
// `Registry` needs no world handle, so a name can be resolved without one.
use worldedit_core::{
    biome::BiomeId,
    block::{BlockResolver, BlockStateInfo, BlockValue},
    extent::{Extent, WritableExtent},
    math::BlockPos,
    schematic,
    shape::Bounds,
};

/// A block in a Pumpkin world, as the engine's [`Extent`] sees it.
pub struct PumpkinExtent {
    world: PumpkinWorld,
    min_y: i32,
    max_y: i32,
    air: u16,
    /// Block name lookups, kept alongside the world so a command has one thing to
    /// carry rather than two that have to be kept in step.
    registry: Registry,
    actor: Option<String>,
    level: String,
    dimension: String,
    denied: usize,
    /// Single-entry cache of the last loaded chunk handle, avoiding repeated
    /// `get_chunk` lookups while walking positions in YZX order.
    cached_chunk: RefCell<Option<(i32, i32, Chunk)>>,
}

/// Block name lookup against the server's block registry.
///
/// Separate from [`PumpkinExtent`] because resolving a name does not touch the world
/// at all — the host's functions are module-level — and because an edit needs the
/// world mutably and the resolver immutably at the same time, which one value holding
/// both cannot lend out.
#[derive(Clone, Default)]
pub struct Registry {
    /// Block names resolved while parsing, memoised for the duration of one command.
    ///
    /// A pattern is resolved once while parsing, so this only ever serves the
    /// handful of blocks one command names. `RefCell` rather than a lock because a
    /// Wasm guest is single-threaded and the engine never re-enters it.
    resolved: RefCell<Vec<(String, Option<u16>)>>,
}

/// Every block name the server has, enumerated once for the whole process.
///
/// A cache on [Registry] would be useless: a tab-completion builds a fresh one per
/// keystroke and throws it away, so the thousand-block walk would happen on every key
/// press. The block list cannot change while the server is running, so it belongs here
/// rather than on a value that dies with the request.
static ALL_BLOCK_NAMES: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();

/// Block names by state id, looked up at most once per distinct state.
///
/// A mask tests one block per position in the selection, so this is the hottest lookup in
/// the plugin: `//gmask stone` over a million blocks asks for the same few names a million
/// times. The host builds a fresh `String` for every answer, so each one has to be kept
/// rather than handed straight back — but kept *once*, not once per call, or the heap grows
/// by a million strings for the life of the process.
///
/// The signature hands back a borrowed `&str`, which cannot come out of a lock guard, so
/// what is stored is `&'static str`. One leaked allocation per block state — a couple of
/// thousand for the whole server, bounded by the registry rather than by the size of the
/// edit — is what buys a `&str` the caller can hold.
static BLOCK_NAMES: std::sync::OnceLock<std::sync::Mutex<Vec<Option<&'static str>>>> =
    std::sync::OnceLock::new();

/// The block name for `state`, from the host the first time and from memory after that.
fn block_name(state: u16) -> Option<&'static str> {
    let cache = BLOCK_NAMES.get_or_init(|| std::sync::Mutex::new(Vec::new()));
    let mut names = cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let index = state as usize;
    if names.len() <= index {
        names.resize(index + 1, None);
    }
    if names[index].is_none() {
        names[index] = block_state_to_info(state)
            .map(|info| &*Box::leak(info.name.into_boxed_str()) as &'static str);
    }
    names[index]
}

/// Block-state strings by state id, cached the way [`block_name`] is.
///
/// A separate cache because the two spellings are asked for by different work and neither
/// pass wants the other's: a mask tests block types, a save names whole states. Both go
/// through the host's one `block_state_to_info`, which builds both halves and a `Vec` of
/// properties to do it.
static BLOCK_STATE_STRINGS: std::sync::OnceLock<std::sync::Mutex<Vec<Option<&'static str>>>> =
    std::sync::OnceLock::new();

impl Registry {
    /// A registry with nothing resolved yet.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Every block type the server has, by namespaced name.
    ///
    /// Sorted so a suggestion filter can be a simple prefix scan, and de-duplicated
    /// because the host's list is one entry per block type with no promise that they are
    /// distinct as written.
    #[must_use]
    pub fn all_block_names(&self) -> Vec<String> {
        ALL_BLOCK_NAMES
            .get_or_init(|| {
                let mut names: Vec<String> = get_all_blocks()
                    .iter()
                    .map(|block| block.name.clone())
                    .collect();
                names.sort();
                names.dedup();
                names
            })
            .clone()
    }

    /// A block state spelled the way a schematic's palette spells it.
    ///
    /// The id *with* its properties — `minecraft:oak_stairs[facing=east,half=top,…]` —
    /// which is `BlockStateHolder.getAsString()` (`BlockStateHolder.java:216-227`), what
    /// `SpongeSchematicV3Writer.java:186` writes into the palette and what
    /// `ReaderUtil.java:136-149` reads it back with. [`schematic::state_string`] does the
    /// spelling; this asks the host for the state and keeps the answer, for the same
    /// reason [`block_name`] does — saving a build asks for the same few states once per
    /// block, and the host builds a fresh answer every time.
    ///
    /// Deliberately *not* what [`BlockResolver::block_name`] returns. That one answers
    /// with the block type, which is what a mask matches and what `//info` prints; a
    /// schematic needs the whole state, or every stair, log, door and sign in a saved
    /// build comes back as its default.
    #[must_use]
    pub fn state_string(&self, state: u16) -> Option<&'static str> {
        let cache = BLOCK_STATE_STRINGS.get_or_init(|| std::sync::Mutex::new(Vec::new()));
        let mut strings = cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let index = state as usize;
        if strings.len() <= index {
            strings.resize(index + 1, None);
        }
        if strings[index].is_none() {
            strings[index] = self.info(state).map(|info| {
                &*Box::leak(schematic::state_string(&info).into_boxed_str()) as &'static str
            });
        }
        strings[index]
    }
}

impl BlockResolver for Registry {
    /// Resolves a block name plus properties to the server's state id.
    ///
    /// An unknown block, or a state the server does not have, returns `None` so
    /// the caller reports it. Silently falling back to the property-less state
    /// would let `//set oak_log[facing=sideways]` place a default log instead of
    /// failing.
    fn resolve(&self, name: &str, properties: &[(String, String)]) -> Option<u16> {
        let rendered = render_properties(properties);
        let key = format!("{name}[{}]", render_key(properties));
        if let Some((_, state)) = self
            .resolved
            .borrow()
            .iter()
            .find(|(cached, _)| *cached == key)
        {
            return *state;
        }
        let state = resolve_block_state(name, &rendered);
        self.resolved.borrow_mut().push((key, state));
        state
    }

    fn info(&self, state: u16) -> Option<BlockStateInfo> {
        block_state_to_info(state).map(|info| BlockStateInfo {
            name: info.name,
            properties: info.properties,
        })
    }

    fn is_air(&self, state: u16) -> bool {
        block_facts(state).is_air
    }

    fn is_solid(&self, state: u16) -> bool {
        block_facts(state).is_solid
    }

    fn is_liquid(&self, state: u16) -> bool {
        block_facts(state).is_liquid
    }

    fn block_name(&self, state: u16) -> Option<&str> {
        block_name(state)
    }

    /// The host answers an unknown tag with an empty list, so empty means unknown.
    fn blocks_in_tag(&self, tag: &str) -> Option<Vec<String>> {
        let blocks = get_blocks_in_tag(tag);
        (!blocks.is_empty()).then_some(blocks)
    }
}

impl PumpkinExtent {
    /// Wraps a world, taking its floor and height from the dimension.
    ///
    /// The height is the dimension's own, so the nether's 256 and a datapack's custom
    /// height both clip edits at the real ceiling.
    #[must_use]
    pub fn new(world: PumpkinWorld) -> Self {
        let min_y = world.get_min_y();
        let height = i32::try_from(world.get_height()).unwrap_or(i32::MAX);
        let level = world.get_name();
        let dimension = world.get_dimension();
        Self {
            world,
            min_y,
            max_y: min_y.saturating_add(height).saturating_sub(1),
            air: 0,
            registry: Registry::new(),
            actor: None,
            level,
            dimension,
            denied: 0,
            cached_chunk: RefCell::new(None),
        }
    }

    /// Runs `f` with the loaded `Chunk` holding `position`, or returns `None` when
    /// that chunk is not currently loaded.
    fn with_loaded_chunk<R>(&self, position: BlockPos, f: impl FnOnce(&Chunk) -> R) -> Option<R> {
        let cx = position.x.div_euclid(16);
        let cz = position.z.div_euclid(16);
        {
            let cache = self.cached_chunk.borrow();
            if let Some((cached_x, cached_z, chunk)) = cache.as_ref()
                && *cached_x == cx
                && *cached_z == cz
                && chunk.is_loaded()
            {
                return Some(f(chunk));
            }
        }
        let chunk = self.world.get_chunk(cx, cz)?;
        if !chunk.is_loaded() {
            *self.cached_chunk.borrow_mut() = None;
            return None;
        }
        let result = f(&chunk);
        *self.cached_chunk.borrow_mut() = Some((cx, cz, chunk));
        Some(result)
    }

    pub fn with_actor(mut self, player: &str) -> Self {
        self.actor = Some(player.to_string());
        self
    }

    pub fn denied_blocks(&self) -> usize {
        self.denied
    }

    async fn write_block(&mut self, position: BlockPos, block: &BlockValue) -> bool {
        let entity = match block
            .entity
            .as_deref()
            .map(crate::block_entity::to_host)
            .transpose()
        {
            Ok(entity) => entity,
            Err(error) => {
                tracing::error!(?position, error, "could not restore block entity");
                return false;
            }
        };
        let current_state = self
            .with_loaded_chunk(position, |chunk| {
                chunk.get_block_state_id(local_wit(position))
            })
            .unwrap_or_else(|| self.world.get_block_state_id(wit(position)));
        let old_facts = block_facts(current_state);
        let new_facts = block_facts(block.state);

        // Synchronous chunk fast path: skips Pumpkin's per-block `run_blocking`
        // threadpool hop while still marking the chunk dirty and calling
        // `world.register_block_change` so `flush_block_updates()` batches Java
        // `CMultiBlockUpdate` packets once per tick.
        if position.y >= self.min_y
            && position.y <= self.max_y
            && can_use_chunk_fast_path(old_facts, new_facts, entity.is_some())
            && self
                .with_loaded_chunk(position, |chunk| {
                    chunk.set_block_state(local_wit(position), block.state);
                })
                .is_some()
        {
            return true;
        }

        if old_facts.has_block_entity() && self.world.get_block_entity_nbt(wit(position)).is_some()
        {
            self.world
                .set_block_state(wit(position), self.air, update_flags())
                .await;
        }
        self.world
            .set_block_state(wit(position), block.state, update_flags())
            .await;
        if let Some(entity) = entity
            && let Err(error) = self.world.set_block_entity_nbt(wit(position), &entity)
        {
            tracing::error!(?position, error, "could not restore block entity");
        }
        true
    }

    /// The world's inclusive Y range, which is what a generated shape is clipped to.
    #[must_use]
    pub fn bounds(&self) -> Bounds {
        Bounds {
            min_y: self.min_y,
            max_y: self.max_y,
        }
    }

    /// The name of the world, for a message that has to name it.
    #[must_use]
    pub fn name(&self) -> String {
        self.world.get_name()
    }

    /// The exact level and dimension this extent writes.
    pub fn identity(&self) -> (&str, &str) {
        (&self.level, &self.dimension)
    }

    /// The block registry, for resolving a pattern or a mask.
    #[must_use]
    pub fn registry(&self) -> &Registry {
        &self.registry
    }
}

impl Extent for PumpkinExtent {
    fn get_block(&self, position: BlockPos) -> BlockValue {
        let state = self
            .with_loaded_chunk(position, |chunk| {
                chunk.get_block_state_id(local_wit(position))
            })
            .unwrap_or_else(|| self.world.get_block_state_id(wit(position)));
        if !block_facts(state).has_block_entity() {
            return BlockValue::new(state);
        }
        match self.world.get_block_entity_nbt(wit(position)) {
            Some(bytes) => match crate::block_entity::from_host(&bytes) {
                Ok(entity) => BlockValue::with_entity(state, entity),
                Err(error) => {
                    tracing::error!(?position, error, "could not capture block entity");
                    BlockValue::new(state)
                }
            },
            None => BlockValue::new(state),
        }
    }

    /// The biome at `position`, or `None` when its chunk is not loaded.
    ///
    /// The host answers plains for an unloaded chunk, which cannot be told from a
    /// real plains and would be recorded as the original biome of a cell that was
    /// never read.
    fn get_biome(&self, position: BlockPos) -> Option<BiomeId> {
        if !chunk_loaded(&self.world, position) {
            return None;
        }
        Some(crate::biomes::id_of(self.world.get_biome(wit(position))))
    }

    fn min_y(&self) -> i32 {
        self.min_y
    }

    fn max_y(&self) -> i32 {
        self.max_y
    }

    fn air_state(&self) -> u16 {
        self.air
    }
}

impl WritableExtent for PumpkinExtent {
    async fn try_set_block(&mut self, position: BlockPos, block: &BlockValue) -> bool {
        let old = self.world.get_block_state_id(wit(position));
        self.try_set_block_known(position, block, old).await
    }

    /// The same write, told the state that was just read at `position`.
    ///
    /// The hint is only the state the caller read a moment earlier in the same step,
    /// with no suspension in between, so it is the state the protection check would
    /// read here anyway. The block entity is still read at write time: the
    /// protection check can suspend, and another actor can change the world while it
    /// does.
    async fn try_set_block_known(
        &mut self,
        position: BlockPos,
        block: &BlockValue,
        original: u16,
    ) -> bool {
        let actions = u8::from(!block_facts(original).is_air)
            | (u8::from(!block_facts(block.state).is_air) << 1);
        if !crate::protection::allows(
            self.actor.as_deref(),
            &self.level,
            &self.dimension,
            position,
            if actions == 0 { 3 } else { actions },
        )
        .await
        {
            self.denied += 1;
            return false;
        }
        self.write_block(position, block).await
    }

    /// Protection is asked about `position` alone, though the write changes the
    /// whole 4x4x4 cell holding it.
    ///
    /// Returns `false` for a position the host would silently ignore - an unloaded
    /// chunk or a Y outside the world - so the write is not recorded as a change
    /// that can be undone over a biome that was never set.
    async fn try_set_biome(&mut self, position: BlockPos, biome: BiomeId) -> bool {
        if position.y < self.min_y
            || position.y > self.max_y
            || !chunk_loaded(&self.world, position)
        {
            return false;
        }
        let Some(biome) = crate::biomes::biome_of(biome) else {
            return false;
        };
        if !crate::protection::allows(
            self.actor.as_deref(),
            &self.level,
            &self.dimension,
            position,
            3,
        )
        .await
        {
            self.denied += 1;
            return false;
        }
        self.world.set_biome(wit(position), biome);
        true
    }
}

/// The update flags an edit writes with.
///
/// `notify-listeners` is what pushes the change to players, and it is the whole
/// point of an edit. `notify-neighbors` is deliberately **not** set: a bulk edit
/// should not run a neighbour update per block, which is exactly what makes a
/// large selection stall the tick. FAWE makes neighbour updates a separate,
/// explicitly triggered pass for the same reason.
///
/// `moved` is set because omitting `notify-neighbors` still leaves Pumpkin
/// running neighbour shape updates (and stripping `skip-drops` from them), which
/// breaks and drops plants, flowers, torches and other support-dependent blocks
/// when a block beneath or beside them is replaced first — notably during `//undo`.
/// Plugin API v0.2 does not expose `UPDATE_KNOWN_SHAPE`, so `moved` is the flag
/// that skips those shape updates (and stops beds and doors from breaking their
/// other half).
///
/// `skip-block-added-callback` is set so placing gravity blocks (sand, gravel,
/// anvils) or multi-block/fluid blocks during bulk edits does not immediately
/// trigger `placed()` side effects such as falling; Pumpkin still creates default
/// block entities when this flag is set.
#[must_use]
pub fn update_flags() -> BlockFlags {
    BlockFlags::NOTIFY_LISTENERS
        | BlockFlags::SKIP_DROPS
        | BlockFlags::MOVED
        | BlockFlags::SKIP_BLOCK_ENTITY_REPLACED_CALLBACK
        | BlockFlags::SKIP_BLOCK_ADDED_CALLBACK
}

/// Renders properties as the WIT's `list<tuple<string, string>>`.
///
/// The engine's ordering is preserved rather than sorted, because two patterns that
/// differ only in the order of their properties are still the same block and
/// sorting would make the cache key collide.
#[must_use]
pub fn render_properties(properties: &[(String, String)]) -> Vec<(String, String)> {
    properties.to_vec()
}

/// A cache key for a set of properties.
///
/// The engine keeps properties in the order they were typed, but the server does
/// not care about the order, so `axis=x,waterlogged=false` and
/// `waterlogged=false,axis=x` are one block. Without folding them into one key the
/// cache would hold two entries for the same state and resolve it twice.
#[must_use]
pub fn render_key(properties: &[(String, String)]) -> String {
    let mut sorted: Vec<&(String, String)> = properties.iter().collect();
    sorted.sort();
    sorted
        .iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect::<Vec<_>>()
        .join(",")
}

/// The few facts an edit asks about a block state.
#[derive(Clone, Copy)]
struct BlockFacts {
    known: bool,
    is_air: bool,
    is_solid: bool,
    is_liquid: bool,
    luminance: u8,
    opacity: u8,
    sided_transparency: bool,
    block_entity_type: u16,
    is_poi: bool,
}

impl Default for BlockFacts {
    fn default() -> Self {
        Self {
            known: false,
            is_air: false,
            is_solid: false,
            is_liquid: false,
            luminance: 0,
            opacity: 0,
            sided_transparency: false,
            block_entity_type: u16::MAX,
            is_poi: false,
        }
    }
}

impl BlockFacts {
    #[must_use]
    const fn has_block_entity(self) -> bool {
        !self.known || self.block_entity_type != u16::MAX
    }
}

/// Whether replacing `old` with `new` can safely use the synchronous
/// `chunk.set_block_state` fast path instead of `world.set_block_state`.
///
/// Falls back for unknown states, block entities (old, new, or explicit NBT),
/// POI blocks, light-changing writes (`luminance` or `opacity` differs), and
/// blocks with `sided_transparency` (whose shape can affect light occlusion).
#[must_use]
const fn can_use_chunk_fast_path(old: BlockFacts, new: BlockFacts, has_entity: bool) -> bool {
    !has_entity
        && old.known
        && new.known
        && old.block_entity_type == u16::MAX
        && new.block_entity_type == u16::MAX
        && !old.is_poi
        && !new.is_poi
        && old.luminance == new.luminance
        && old.opacity == new.opacity
        && !old.sided_transparency
        && !new.sided_transparency
}

/// Whether `block_name` matches one of Pumpkin's `PoiType` blocks so
/// `world.set_block_state` keeps `portal_poi` in sync.
#[must_use]
fn is_poi_block(block_name: &str) -> bool {
    let bare = block_name.strip_prefix("minecraft:").unwrap_or(block_name);
    matches!(
        bare,
        "blast_furnace"
            | "smoker"
            | "cartography_table"
            | "brewing_stand"
            | "composter"
            | "barrel"
            | "fletching_table"
            | "cauldron"
            | "water_cauldron"
            | "lava_cauldron"
            | "powder_snow_cauldron"
            | "lectern"
            | "stonecutter"
            | "loom"
            | "smithing_table"
            | "grindstone"
            | "bell"
            | "beehive"
            | "bee_nest"
            | "nether_portal"
            | "lodestone"
            | "test_instance_block"
    ) || bare.ends_with("_bed")
        || bare.ends_with("_lightning_rod")
        || bare == "lightning_rod"
}

/// Block facts by state id, looked up at most once per state.
///
/// A mask asks about the same states once per block in the selection, and each
/// `get_block_state_by_id` is a host call. Keeping only the scalar flags keeps
/// the cache small, where caching the whole `BlockState` (properties and both
/// shape lists) would hold far more than is ever read.
static BLOCK_FACTS: std::sync::OnceLock<std::sync::Mutex<Vec<Option<BlockFacts>>>> =
    std::sync::OnceLock::new();

/// The cached scalar facts for `state`.
///
/// An id the host does not know is marked `known: false` (so writes fall back
/// to `world.set_block_state` and reads still check NBT) rather than panicking.
fn block_facts(state: u16) -> BlockFacts {
    let cache = BLOCK_FACTS.get_or_init(|| std::sync::Mutex::new(Vec::new()));
    let mut facts = cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let index = state as usize;
    if facts.len() <= index {
        facts.resize(index + 1, None);
    }
    if facts[index].is_none() {
        facts[index] = Some(get_block_state_by_id(state).map_or_else(
            BlockFacts::default,
            |info| BlockFacts {
                known: true,
                is_air: info.is_air,
                is_solid: info.is_solid,
                is_liquid: info.is_liquid,
                luminance: info.luminance,
                opacity: info.opacity,
                sided_transparency: info.sided_transparency,
                block_entity_type: info.block_entity_type,
                is_poi: is_poi_block(&info.block_name),
            },
        ));
    }
    facts[index].unwrap_or_default()
}

/// Converts an engine position into chunk-local X/Z (`0..16`) with absolute Y,
/// matching `pumpkin-wasm-host`'s `chunk.get-block-state-id` / `set-block-state`.
#[must_use]
pub fn local_wit(position: BlockPos) -> WitBlockPos {
    WitBlockPos {
        x: position.x.rem_euclid(16),
        y: position.y,
        z: position.z.rem_euclid(16),
    }
}

/// Converts an engine position into the WIT's.
#[must_use]
pub fn wit(position: BlockPos) -> WitBlockPos {
    WitBlockPos {
        x: position.x,
        y: position.y,
        z: position.z,
    }
}

/// Converts a WIT block position into an engine position.
#[must_use]
pub fn from_wit(position: WitBlockPos) -> BlockPos {
    BlockPos::new(position.x, position.y, position.z)
}

/// Whether the chunk holding `position` is loaded.
///
/// A biome read or write in an unloaded chunk is not a biome: the host answers
/// plains for the read and ignores the write.
fn chunk_loaded(world: &PumpkinWorld, position: BlockPos) -> bool {
    world.is_chunk_loaded(position.x.div_euclid(16), position.z.div_euclid(16))
}

/// The world and the registry can be borrowed at the same time, one mutably.
///
/// This is the property `jobs::Pending::advance` depends on: an edit writes through the
/// world while naming blocks through the resolver, so a single value holding both could
/// not lend out the pair.
///
/// It is outside the test module and never called, because the assertion is that it
/// *compiles* rather than what it returns. Every method on either trait reaches a Wasm
/// host function and traps on the host target, so there is nothing to call at run time.
/// Folding `Registry` back into `PumpkinExtent` stops this compiling, which is the
/// regression it guards.
#[allow(dead_code, reason = "the point is that it compiles")]
fn borrows_the_world_and_the_registry_at_once(extent: &mut PumpkinExtent, registry: &Registry) {
    fn takes_both(extent: &mut dyn Extent, resolver: &dyn BlockResolver) -> (i32, u16) {
        (extent.min_y(), resolver.resolve("stone", &[]).unwrap_or(0))
    }
    let _ = takes_both(extent, registry);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The property list has to survive the round trip into the WIT unchanged,
    /// because the resolver keys its cache on the rendered form.
    #[test]
    fn properties_keep_the_order_they_were_written_in() {
        let properties = vec![
            ("facing".to_string(), "north".to_string()),
            ("half".to_string(), "bottom".to_string()),
        ];
        assert_eq!(render_properties(&properties), properties);
    }

    #[test]
    fn a_position_survives_the_conversion_both_ways() {
        let position = BlockPos::new(-3, 64, 4096);
        assert_eq!(from_wit(wit(position)), position);
    }

    /// The cache key folds the property order away, because two patterns that differ
    /// only in the order they wrote their properties are the same block. Without this
    /// the registry would hold two entries for one state and resolve it twice.
    #[test]
    fn the_cache_key_ignores_the_order_the_properties_were_written_in() {
        let one = vec![
            ("axis".to_string(), "y".to_string()),
            ("waterlogged".to_string(), "false".to_string()),
        ];
        let other = vec![
            ("waterlogged".to_string(), "false".to_string()),
            ("axis".to_string(), "y".to_string()),
        ];
        assert_eq!(render_key(&one), render_key(&other));
        // But a different value is a different block.
        let different = vec![
            ("axis".to_string(), "x".to_string()),
            ("waterlogged".to_string(), "false".to_string()),
        ];
        assert_ne!(render_key(&one), render_key(&different));
    }

    #[test]
    fn update_flags_suppresses_shape_updates_and_drops() {
        let flags = update_flags();
        assert_eq!(
            flags,
            BlockFlags::NOTIFY_LISTENERS
                | BlockFlags::SKIP_DROPS
                | BlockFlags::MOVED
                | BlockFlags::SKIP_BLOCK_ENTITY_REPLACED_CALLBACK
                | BlockFlags::SKIP_BLOCK_ADDED_CALLBACK
        );
    }

    #[test]
    fn local_wit_wraps_negative_coordinates_into_chunk_range() {
        assert_eq!(local_wit(BlockPos::new(-1, 64, -17)).x, 15);
        assert_eq!(local_wit(BlockPos::new(-1, 64, -17)).y, 64);
        assert_eq!(local_wit(BlockPos::new(-1, 64, -17)).z, 15);
        assert_eq!(local_wit(BlockPos::new(-16, 10, 32)).x, 0);
        assert_eq!(local_wit(BlockPos::new(-16, 10, 32)).z, 0);
    }

    #[test]
    fn chunk_fast_path_falls_back_when_side_effects_matter() {
        let opaque = BlockFacts {
            known: true,
            is_solid: true,
            opacity: 15,
            ..BlockFacts::default()
        };
        assert!(can_use_chunk_fast_path(opaque, opaque, false));
        assert!(!can_use_chunk_fast_path(opaque, opaque, true));
        assert!(!can_use_chunk_fast_path(
            BlockFacts::default(),
            opaque,
            false
        ));
        assert!(!can_use_chunk_fast_path(
            BlockFacts {
                block_entity_type: 1,
                ..opaque
            },
            opaque,
            false
        ));
        assert!(!can_use_chunk_fast_path(
            opaque,
            BlockFacts {
                luminance: 15,
                ..opaque
            },
            false
        ));
        assert!(!can_use_chunk_fast_path(
            opaque,
            BlockFacts {
                opacity: 0,
                ..opaque
            },
            false
        ));
        assert!(!can_use_chunk_fast_path(
            opaque,
            BlockFacts {
                sided_transparency: true,
                ..opaque
            },
            false
        ));
        assert!(!can_use_chunk_fast_path(
            opaque,
            BlockFacts {
                is_poi: true,
                ..opaque
            },
            false
        ));
    }

    #[test]
    fn poi_blocks_are_recognized_with_or_without_namespace() {
        assert!(is_poi_block("minecraft:bell"));
        assert!(is_poi_block("barrel"));
        assert!(is_poi_block("minecraft:red_bed"));
        assert!(is_poi_block("minecraft:waxed_exposed_lightning_rod"));
        assert!(is_poi_block("minecraft:test_instance_block"));
        assert!(!is_poi_block("minecraft:stone"));
        assert!(!is_poi_block("minecraft:bedrock"));
        assert!(!is_poi_block("minecraft:oak_planks"));
    }
}
