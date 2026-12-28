//! The server's biomes, by the namespaced ids WorldEdit and schematics use.

use pumpkin_plugin_api::host::biomes::Biome;
use worldedit_core::biome::{BiomeId, BiomeResolver};

/// Every biome the plugin API knows, in the API's own order, with its vanilla id.
///
/// The order matters: a biome's position here is its [BiomeId], which is the enum's
/// discriminant. The host keeps the enum in the same alphabetical order as the server's
/// biome registry.
pub const ALL: [(Biome, &str); 68] = [
    (Biome::Badlands, "minecraft:badlands"),
    (Biome::BambooJungle, "minecraft:bamboo_jungle"),
    (Biome::BasaltDeltas, "minecraft:basalt_deltas"),
    (Biome::Beach, "minecraft:beach"),
    (Biome::BirchForest, "minecraft:birch_forest"),
    (Biome::CherryGrove, "minecraft:cherry_grove"),
    (Biome::ColdOcean, "minecraft:cold_ocean"),
    (Biome::CrimsonForest, "minecraft:crimson_forest"),
    (Biome::DappledForest, "minecraft:dappled_forest"),
    (Biome::DarkForest, "minecraft:dark_forest"),
    (Biome::DeepColdOcean, "minecraft:deep_cold_ocean"),
    (Biome::DeepDark, "minecraft:deep_dark"),
    (Biome::DeepFrozenOcean, "minecraft:deep_frozen_ocean"),
    (Biome::DeepLukewarmOcean, "minecraft:deep_lukewarm_ocean"),
    (Biome::DeepOcean, "minecraft:deep_ocean"),
    (Biome::Desert, "minecraft:desert"),
    (Biome::DripstoneCaves, "minecraft:dripstone_caves"),
    (Biome::EndBarrens, "minecraft:end_barrens"),
    (Biome::EndHighlands, "minecraft:end_highlands"),
    (Biome::EndMidlands, "minecraft:end_midlands"),
    (Biome::ErodedBadlands, "minecraft:eroded_badlands"),
    (Biome::FlowerForest, "minecraft:flower_forest"),
    (Biome::Forest, "minecraft:forest"),
    (Biome::FrozenOcean, "minecraft:frozen_ocean"),
    (Biome::FrozenPeaks, "minecraft:frozen_peaks"),
    (Biome::FrozenRiver, "minecraft:frozen_river"),
    (Biome::Grove, "minecraft:grove"),
    (Biome::IceCaves, "minecraft:ice_caves"),
    (Biome::IceSpikes, "minecraft:ice_spikes"),
    (Biome::JaggedPeaks, "minecraft:jagged_peaks"),
    (Biome::Jungle, "minecraft:jungle"),
    (Biome::LukewarmOcean, "minecraft:lukewarm_ocean"),
    (Biome::LushCaves, "minecraft:lush_caves"),
    (Biome::MangroveSwamp, "minecraft:mangrove_swamp"),
    (Biome::Meadow, "minecraft:meadow"),
    (Biome::MushroomFields, "minecraft:mushroom_fields"),
    (Biome::NetherWastes, "minecraft:nether_wastes"),
    (Biome::Ocean, "minecraft:ocean"),
    (
        Biome::OldGrowthBirchForest,
        "minecraft:old_growth_birch_forest",
    ),
    (Biome::OldGrowthPineTaiga, "minecraft:old_growth_pine_taiga"),
    (
        Biome::OldGrowthSpruceTaiga,
        "minecraft:old_growth_spruce_taiga",
    ),
    (Biome::PaleGarden, "minecraft:pale_garden"),
    (Biome::Plains, "minecraft:plains"),
    (Biome::River, "minecraft:river"),
    (Biome::Savanna, "minecraft:savanna"),
    (Biome::SavannaPlateau, "minecraft:savanna_plateau"),
    (Biome::SmallEndIslands, "minecraft:small_end_islands"),
    (Biome::SnowyBeach, "minecraft:snowy_beach"),
    (Biome::SnowyPlains, "minecraft:snowy_plains"),
    (Biome::SnowySlopes, "minecraft:snowy_slopes"),
    (Biome::SnowyTaiga, "minecraft:snowy_taiga"),
    (Biome::SoulSandValley, "minecraft:soul_sand_valley"),
    (Biome::SparseJungle, "minecraft:sparse_jungle"),
    (Biome::StonyPeaks, "minecraft:stony_peaks"),
    (Biome::StonyShore, "minecraft:stony_shore"),
    (Biome::SulfurCaves, "minecraft:sulfur_caves"),
    (Biome::SunflowerPlains, "minecraft:sunflower_plains"),
    (Biome::Swamp, "minecraft:swamp"),
    (Biome::Taiga, "minecraft:taiga"),
    (Biome::TheEnd, "minecraft:the_end"),
    (Biome::TheVoid, "minecraft:the_void"),
    (Biome::WarmOcean, "minecraft:warm_ocean"),
    (Biome::WarpedForest, "minecraft:warped_forest"),
    (Biome::WindsweptForest, "minecraft:windswept_forest"),
    (
        Biome::WindsweptGravellyHills,
        "minecraft:windswept_gravelly_hills",
    ),
    (Biome::WindsweptHills, "minecraft:windswept_hills"),
    (Biome::WindsweptSavanna, "minecraft:windswept_savanna"),
    (Biome::WoodedBadlands, "minecraft:wooded_badlands"),
];

/// Every biome id, for tab completion.
pub const NAMES: [&str; ALL.len()] = {
    let mut names = [""; ALL.len()];
    let mut index = 0;
    while index < ALL.len() {
        names[index] = ALL[index].1;
        index += 1;
    }
    names
};

/// The engine's id for a biome.
#[must_use]
pub fn id_of(biome: Biome) -> BiomeId {
    biome as BiomeId
}

/// The biome behind an engine id.
#[must_use]
pub fn biome_of(id: BiomeId) -> Option<Biome> {
    ALL.get(usize::from(id)).map(|(biome, _)| *biome)
}

/// The namespaced id of a biome, such as minecraft:plains.
#[must_use]
pub fn name_of(id: BiomeId) -> Option<&'static str> {
    ALL.get(usize::from(id)).map(|(_, name)| *name)
}

/// The biome a player typed, with or without its minecraft: namespace.
///
/// Case is ignored, as Java WorldEdit's biome parser lower-cases its input.
#[must_use]
pub fn parse(text: &str) -> Option<BiomeId> {
    let text = text.trim().to_ascii_lowercase();
    let wanted = if text.contains(':') {
        text
    } else {
        format!("minecraft:{text}")
    };
    ALL.iter()
        .position(|(_, name)| *name == wanted)
        .and_then(|index| BiomeId::try_from(index).ok())
}

/// The biome registry, as the engine's schematic reader and writer ask for it.
pub struct Biomes;

impl BiomeResolver for Biomes {
    fn resolve_biome(&self, name: &str) -> Option<BiomeId> {
        parse(name)
    }

    fn biome_name(&self, biome: BiomeId) -> Option<&str> {
        name_of(biome)
    }
}

/// What WorldEdit says about a biome it cannot find.
///
/// `worldedit.error.unknown-biome` (`strings.json:278`).
#[must_use]
pub fn unknown(text: &str) -> String {
    format!("Biome name '{text}' was not recognized.")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A biome's id is its place in [ALL], so the table has to be in the enum's order.
    #[test]
    fn the_table_is_in_the_enums_order() {
        for (index, (biome, _)) in ALL.iter().enumerate() {
            assert_eq!(usize::from(id_of(*biome)), index, "{biome:?}");
            assert_eq!(biome_of(id_of(*biome)), Some(*biome));
        }
        assert_eq!(biome_of(ALL.len() as BiomeId), None);
    }

    /// The host sorts the enum by registry id, so the names have to be sorted too.
    #[test]
    fn the_names_are_sorted_and_distinct() {
        for pair in NAMES.windows(2) {
            assert!(pair[0] < pair[1], "{} then {}", pair[0], pair[1]);
        }
    }

    #[test]
    fn a_biome_parses_with_or_without_its_namespace() {
        let plains = parse("minecraft:plains").expect("plains");
        assert_eq!(parse("plains"), Some(plains));
        assert_eq!(parse("PLAINS"), Some(plains));
        assert_eq!(name_of(plains), Some("minecraft:plains"));
        assert_eq!(biome_of(plains), Some(Biome::Plains));
        assert_eq!(parse("the_end").and_then(biome_of), Some(Biome::TheEnd));
        assert_eq!(parse("plain"), None);
        assert_eq!(parse("example:plains"), None);
    }
}
