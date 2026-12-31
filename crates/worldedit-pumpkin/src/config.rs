//! The plugin's `config.yml`, and the settings read out of it.

use pumpkin_plugin_api::{Context, permissions};

use crate::queue::Kind;

/// The settings that change behaviour.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// How many edits a player can undo.
    pub history_size: usize,
    /// How many blocks one edit may change before it is refused.
    ///
    /// This is `worldedit.edit.block-limit`. Counted in blocks actually changed,
    /// not positions visited, so a `//replace` over a huge selection with few
    /// matches still succeeds.
    pub block_limit: Option<i64>,
    /// How many blocks a single `//set`-style command may change per tick.
    ///
    /// FAWE spreads an edit over time rather than blocking the server tick. A Wasm
    /// guest cannot reach Pumpkin's worker threads, so the same idea is expressed
    /// as a per-tick budget driven by the plugin scheduler.
    ///
    /// Shared by everything running that tick. The three speeds below default to it.
    pub blocks_per_tick: usize,
    /// Blocks per tick for pastes, stacks and the second half of a move.
    pub paste_blocks_per_tick: Option<usize>,
    /// Blocks per tick for undo and redo.
    pub history_blocks_per_tick: Option<usize>,
    /// Positions per tick for `//setbiome`.
    pub biome_blocks_per_tick: Option<usize>,
    /// How long the queue may work in one tick before it waits for the next.
    pub max_tick_millis: Option<u64>,
    /// How many server ticks pass between two turns of the queue.
    pub run_every_ticks: u64,
    /// Whether players take turns, rather than the oldest edit running to its end.
    pub fair_queue: bool,
    /// How many edits may be queued on the whole server.
    pub max_queued_edits: Option<usize>,
    /// How many edits one player may have queued.
    pub max_queued_edits_per_player: Option<usize>,
    /// How many changed blocks one player's undo history may hold.
    pub history_block_limit: Option<usize>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            history_size: 15,
            block_limit: Some(0),
            blocks_per_tick: 10_000,
            paste_blocks_per_tick: None,
            history_blocks_per_tick: None,
            biome_blocks_per_tick: None,
            max_tick_millis: Some(15),
            run_every_ticks: 1,
            fair_queue: true,
            max_queued_edits: None,
            max_queued_edits_per_player: None,
            history_block_limit: None,
        }
    }
}

/// Reads a setting where 0 means "not set".
///
/// Leaves `target` alone and returns what is wrong when the value is not a number.
fn optional<T: std::str::FromStr + PartialEq + Default>(
    value: &str,
    target: &mut Option<T>,
) -> Option<String> {
    let Ok(number) = value.parse::<T>() else {
        return Some(format!("'{value}' is not a number"));
    };
    *target = (number != T::default()).then_some(number);
    None
}

impl Config {
    /// Reads the settings from the data folder, falling back to the defaults.
    ///
    /// A malformed file is not fatal: the plugin loads with the defaults and says
    /// so. Refusing to load would leave an admin with no WorldEdit at all because
    /// of one bad line, which is worse than a logged warning.
    #[must_use]
    pub fn load(folder: &str) -> (Self, Vec<String>) {
        let mut config = Self::default();
        let mut problems = Vec::new();

        let path = format!("{folder}/config.yml");
        let Ok(text) = std::fs::read_to_string(&path) else {
            return (config, problems);
        };

        for (number, line) in text.lines().enumerate() {
            let line = line.split('#').next().unwrap_or("").trim();
            if line.is_empty() {
                continue;
            }
            let Some((key, value)) = line.split_once(':') else {
                problems.push(format!("line {}: expected `key: value`", number + 1));
                continue;
            };
            let key = key.trim();
            let value = value.trim();

            let problem = match key {
                "paste-blocks-per-tick" => optional(value, &mut config.paste_blocks_per_tick),
                "history-blocks-per-tick" => optional(value, &mut config.history_blocks_per_tick),
                "biome-blocks-per-tick" => optional(value, &mut config.biome_blocks_per_tick),
                "max-tick-millis" => optional(value, &mut config.max_tick_millis),
                "max-queued-edits" => optional(value, &mut config.max_queued_edits),
                "max-queued-edits-per-player" => {
                    optional(value, &mut config.max_queued_edits_per_player)
                }
                "history-block-limit" => optional(value, &mut config.history_block_limit),
                _ => None,
            };
            if let Some(problem) = problem {
                problems.push(format!("line {}: {problem}", number + 1));
            }

            match key {
                "paste-blocks-per-tick"
                | "history-blocks-per-tick"
                | "biome-blocks-per-tick"
                | "max-tick-millis"
                | "max-queued-edits"
                | "max-queued-edits-per-player"
                | "history-block-limit" => {}
                "run-every-ticks" => match value.parse() {
                    Ok(ticks) if ticks > 0 => config.run_every_ticks = ticks,
                    _ => problems.push(format!(
                        "line {}: '{value}' is not a positive number of ticks",
                        number + 1
                    )),
                },
                "fair-queue" => match value.parse() {
                    Ok(fair) => config.fair_queue = fair,
                    Err(_) => problems.push(format!(
                        "line {}: '{value}' is not true or false",
                        number + 1
                    )),
                },
                "history-size" => match value.parse() {
                    Ok(size) => config.history_size = size,
                    Err(_) => {
                        problems.push(format!("line {}: '{value}' is not a number", number + 1))
                    }
                },
                "block-limit" => match value.parse() {
                    // Zero means unlimited, which is `//limit 0`.
                    Ok(limit) => config.block_limit = Some(limit),
                    Err(_) => {
                        problems.push(format!("line {}: '{value}' is not a number", number + 1))
                    }
                },
                "blocks-per-tick" => match value.parse() {
                    Ok(budget) if budget > 0 => config.blocks_per_tick = budget,
                    _ => problems.push(format!(
                        "line {}: '{value}' is not a positive number of blocks",
                        number + 1
                    )),
                },
                // Written by earlier versions. The height now comes from the server, so
                // an existing file keeps loading without a warning.
                "world-height" => {}
                other => problems.push(format!("line {}: unknown setting '{other}'", number + 1)),
            }
        }

        (config, problems)
    }

    /// The block limit as the engine wants it, where `None` means no limit.
    #[must_use]
    pub fn block_limit(&self) -> Option<usize> {
        match self.block_limit {
            Some(limit) if limit > 0 => usize::try_from(limit).ok(),
            _ => None,
        }
    }

    /// The blocks per tick for one kind of work.
    #[must_use]
    pub fn rate(&self, kind: Kind) -> usize {
        match kind {
            Kind::Edit => None,
            Kind::Paste => self.paste_blocks_per_tick,
            Kind::Biome => self.biome_blocks_per_tick,
            Kind::History => self.history_blocks_per_tick,
        }
        .unwrap_or(self.blocks_per_tick)
    }

    /// The default config file, written on first run.
    #[must_use]
    pub fn template() -> &'static str {
        "\
# WorldEdit for Pumpkin

# How many edits a player can undo. Counts edits, not blocks, so a player who
# fills a world twice loses the first fill rather than losing undo entirely.
history-size: 15

# The most changed blocks one player's undo history may hold, to cap memory use.
# The latest edit is always kept. 0 means no limit.
history-block-limit: 0

# The most blocks one command may change. 0 means no limit.
block-limit: 0

# How many blocks the queue works through per server tick. Lower this if edits
# make the server stutter; raise it to finish a large selection sooner.
blocks-per-tick: 10000

# Separate speeds for pastes, undo/redo and biome changes. 0 uses blocks-per-tick.
paste-blocks-per-tick: 0
history-blocks-per-tick: 0
biome-blocks-per-tick: 0

# Stop for this tick once this many milliseconds are used, even if blocks are left
# in the budget. 0 means no time limit.
max-tick-millis: 15

# Work on every Nth server tick. 2 halves the load and the speed.
run-every-ticks: 1

# true: players with queued edits take turns within each tick.
# false: the oldest edit runs to its end before the next one starts.
fair-queue: true

# How many edits may wait at once, on the whole server and per player. New edits
# are refused above this. Undo and redo are always accepted. 0 means no limit.
max-queued-edits: 0
max-queued-edits-per-player: 0
"
    }
}

/// Writes the default config if it is not already there, and says whether it did.
///
/// Returns `Err` with the reason rather than panicking, so `on_load` can report a
/// filesystem problem the admin can actually act on.
pub fn write_default(folder: &str) -> Result<bool, String> {
    let path = format!("{folder}/config.yml");
    if std::path::Path::new(&path).exists() {
        return Ok(false);
    }
    std::fs::write(&path, Config::template())
        .map_err(|error| format!("could not write {path}: {error}"))?;
    Ok(true)
}

/// The capability list this plugin needs.
///
/// `fs.read.data` and `fs.write.data` are the data folder, which is where the
/// config lives. Nothing else is requested: the plugin opens no sockets and reads
/// no environment.
#[must_use]
pub fn capabilities() -> Vec<String> {
    vec![
        permissions::FS_READ_DATA.to_string(),
        permissions::FS_WRITE_DATA.to_string(),
    ]
}

/// The plugin's data folder, from the context.
#[must_use]
pub fn data_folder(context: &Context) -> String {
    context.get_data_folder()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A line the file gets wrong has to be reported by line number, so the admin
    /// can find it, rather than silently leaving the default in place.
    #[test]
    fn a_bad_line_is_reported_rather_than_silently_defaulted() {
        let folder = std::env::temp_dir().join("worldedit-config-test");
        std::fs::create_dir_all(&folder).expect("a temp folder");
        let path = folder.join("config.yml");
        std::fs::write(&path, "history-size: not-a-number\n").expect("a config");

        let (_, problems) = Config::load(folder.to_str().expect("a utf-8 path"));
        assert_eq!(problems.len(), 1);
        assert!(problems[0].contains("line 1"), "{problems:?}");
        std::fs::remove_dir_all(&folder).ok();
    }

    /// An unknown key is a typo, and saying so is the whole point of reading the
    /// file at all.
    #[test]
    fn an_unknown_setting_is_reported() {
        let folder = std::env::temp_dir().join("worldedit-config-unknown");
        std::fs::create_dir_all(&folder).expect("a temp folder");
        let path = folder.join("config.yml");
        std::fs::write(&path, "historysize: 5\n").expect("a config");

        let (_, problems) = Config::load(folder.to_str().expect("a utf-8 path"));
        assert_eq!(problems.len(), 1);
        assert!(problems[0].contains("historysize"), "{problems:?}");
        std::fs::remove_dir_all(&folder).ok();
    }

    /// Comments and blank lines are ignored, because the shipped file has both.
    #[test]
    fn comments_and_blank_lines_are_skipped() {
        let folder = std::env::temp_dir().join("worldedit-config-comments");
        std::fs::create_dir_all(&folder).expect("a temp folder");
        let path = folder.join("config.yml");
        std::fs::write(&path, "# a comment\n\nhistory-size: 3\n").expect("a config");

        let (config, problems) = Config::load(folder.to_str().expect("a utf-8 path"));
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(config.history_size, 3);
        std::fs::remove_dir_all(&folder).ok();
    }

    /// A config written by an earlier version still carries `world-height`, and it
    /// must load without a problem now that the height comes from the server.
    #[test]
    fn an_old_world_height_setting_is_accepted() {
        let folder = std::env::temp_dir().join("worldedit-config-world-height");
        std::fs::create_dir_all(&folder).expect("a temp folder");
        std::fs::write(folder.join("config.yml"), "world-height: 384\n").expect("a config");

        let (config, problems) = Config::load(folder.to_str().expect("a utf-8 path"));
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(config, Config::default());
        std::fs::remove_dir_all(&folder).ok();
    }

    /// `block-limit: 0` means unlimited in WorldEdit, and has to mean the same
    /// thing here or `//limit 0` would freeze every admin out of editing.
    #[test]
    fn a_zero_block_limit_means_no_limit() {
        assert_eq!(Config::default().block_limit(), None);
        assert_eq!(
            Config {
                block_limit: Some(1000),
                ..Config::default()
            }
            .block_limit(),
            Some(1000)
        );
    }

    /// Every queue setting is read, and zero leaves the optional ones unset.
    #[test]
    fn the_queue_settings_are_read() {
        let folder = std::env::temp_dir().join("worldedit-config-queue");
        std::fs::create_dir_all(&folder).expect("a temp folder");
        std::fs::write(
            folder.join("config.yml"),
            "blocks-per-tick: 5000\npaste-blocks-per-tick: 2000\n\
             history-blocks-per-tick: 0\nbiome-blocks-per-tick: 300\n\
             max-tick-millis: 20\nrun-every-ticks: 2\nfair-queue: false\n\
             max-queued-edits: 50\nmax-queued-edits-per-player: 5\n\
             history-block-limit: 1000000\n",
        )
        .expect("a config");

        let (config, problems) = Config::load(folder.to_str().expect("a utf-8 path"));
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(config.rate(Kind::Edit), 5000);
        assert_eq!(config.rate(Kind::Paste), 2000);
        assert_eq!(config.rate(Kind::History), 5000);
        assert_eq!(config.rate(Kind::Biome), 300);
        assert_eq!(config.max_tick_millis, Some(20));
        assert_eq!(config.run_every_ticks, 2);
        assert!(!config.fair_queue);
        assert_eq!(config.max_queued_edits, Some(50));
        assert_eq!(config.max_queued_edits_per_player, Some(5));
        assert_eq!(config.history_block_limit, Some(1_000_000));

        std::fs::write(
            folder.join("config.yml"),
            "run-every-ticks: 0\nfair-queue: maybe\nmax-tick-millis: -1\n",
        )
        .expect("a config");
        let (config, problems) = Config::load(folder.to_str().expect("a utf-8 path"));
        assert_eq!(problems.len(), 3, "{problems:?}");
        assert_eq!(config, Config::default());
        std::fs::remove_dir_all(&folder).ok();
    }

    /// The shipped template has to parse back to the defaults, or the file the
    /// plugin writes would immediately disagree with what it just used.
    #[test]
    fn the_template_parses_back_to_the_defaults() {
        let folder = std::env::temp_dir().join("worldedit-config-template");
        std::fs::create_dir_all(&folder).expect("a temp folder");
        std::fs::write(folder.join("config.yml"), Config::template()).expect("a config");

        let (config, problems) = Config::load(folder.to_str().expect("a utf-8 path"));
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(config, Config::default());
        std::fs::remove_dir_all(&folder).ok();
    }
}
