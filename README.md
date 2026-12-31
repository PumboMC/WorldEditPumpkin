# WorldEdit for Pumpkin

A world editor built from the ground up for Pumpkin, with its own editing engine in Rust. Its commands, behavior and messages are modeled on [FastAsyncWorldEdit](https://github.com/Intellectualsites/FastAsyncWorldEdit), so most of what you know from there works the same. See [Differences from FastAsyncWorldEdit](#differences-from-fastasyncworldedit) for what does not.

## Installation

Built for Pumpkin **0.3.0+26.4-26.70**. Install `worldedit_pumpkin.wasm` in the server's plugin directory.

## Features

- Select regions with `//wand`, `//pos1`, `//pos2`, `//hpos1`, `//hpos2` and `//chunk`, and resize them with `//expand`, `//contract`, `//outset` and `//inset`.
- Edit blocks with commands such as `//set`, `//replace`, `//walls`, `//move` and `//stack`.
- Use shapes, masks, patterns, brushes and clipboard operations.
- Undo and redo edits with container inventories and both sides of signs intact.
- Tune how fast edits run, share the queue fairly between players, and stop an edit with `//cancel`.
- Use any block, block state or block tag the running server has. Names, properties and tags are looked up in its registry.
- Match or place the blocks of a block tag with `##tag`, such as `//set ##wool`, `//count ##logs` or `//gmask ##logs`.
- Load Sponge schematic v2 and v3 files and save Sponge v3 files, including biomes.
- Set and inspect biomes, and copy and paste them with the clipboard.
- Share selections and check edits against compatible WorldGuard for Pumpkin builds.

Commands use `WorldEdit:` permission nodes and default to operator access.

A mask with properties matches every state that has them: `oak_stairs[facing=east]` matches all oak stairs facing east. A property or value the block does not have is reported as an error.

A pattern or mask that is not the last argument has to be quoted when it contains `:`, `#` or `[`, as in `//replace "##logs" stone` or `//sphere "minecraft:oak_log[axis=y]" 5`.

## Edit queue

Edits are spread over server ticks. Settings are in `plugins/data/WorldEdit/config.yml`; `/worldedit reload` applies changes, including to edits already running. Settings missing from an older file use the defaults below.

| Setting | Default | Description |
| --- | --- | --- |
| `blocks-per-tick` | `10000` | Blocks the queue works through per tick. |
| `paste-blocks-per-tick` | `0` | Separate speed for pastes, stacks and moved blocks. `0` uses `blocks-per-tick`. |
| `history-blocks-per-tick` | `0` | Separate speed for undo and redo. `0` uses `blocks-per-tick`. |
| `biome-blocks-per-tick` | `0` | Separate speed for `//setbiome`. `0` uses `blocks-per-tick`. |
| `max-tick-millis` | `15` | Stops for the tick after this many milliseconds. Checked every 128 blocks. `0` is no limit. |
| `run-every-ticks` | `1` | Works on every Nth tick. |
| `fair-queue` | `true` | Players take turns within each tick. `false` finishes the oldest edit first. |
| `max-queued-edits` | `0` | Edits that may wait on the whole server. `0` is no limit. |
| `max-queued-edits-per-player` | `0` | Edits one player may have waiting. `0` is no limit. |
| `block-limit` | `0` | Blocks one command may change. `0` is no limit. |
| `history-size` | `15` | Edits a player can undo. |
| `history-block-limit` | `0` | Changed blocks one player's undo history may hold. The latest edit is always kept. `0` is no limit. |

`//move` counts as two queued edits. A command with more parts than the limit still runs when nothing else is waiting.

| Command | Permission | Description |
| --- | --- | --- |
| `//cancel` | `WorldEdit:history` | Stops your running and waiting edits. Blocks already changed can be undone. |
| `//cancel <player>` | `WorldEdit:admin` | Stops another player's edits. |
| `/worldedit queue` | `WorldEdit:use` | Lists your queued edits and their progress, or everyone's with `WorldEdit:admin`. |
| `/worldedit reload` | `WorldEdit:admin` | Reloads `config.yml`. A file with mistakes is refused and the current settings stay. |
| `/worldedit version` | `WorldEdit:use` | Shows the plugin version. |

## Biomes

| Command | Permission | Description |
| --- | --- | --- |
| `/biomelist [-p <page>]` | `WorldEdit:biome.list` | Lists the biome ids, eight per page. Aliases: `/biomels`, `/listbiomes`. |
| `/biomeinfo [-t\|-p]` | `WorldEdit:biome.info` | Reports the biomes in the selection, at the block in your line of sight (`-t`) or at your position (`-p`). |
| `//setbiome [-p] <biome>` | `WorldEdit:biome.set` | Sets the biome of the selection, or of your position with `-p`. Respects `//gmask` and can be undone. |

`//copy -b` and `//cut -b` copy biomes with the blocks, and `//paste -b` pastes them. `//move -b` and `//stack -b` carry the biomes along. `//schem save` stores the selection's biomes, and `//schem load` keeps a schematic's biomes for `//paste -b`; `//schem paste` writes blocks only, so load the file and use `//paste -b` to bring its biomes. Biome ids can be written with or without the `minecraft:` prefix.

Minecraft stores one biome per 4x4x4 block cell, so a biome change covers every cell the selection touches. Players may have to rejoin to see changed biomes. WorldGuard checks are made at one block of each changed cell.

When upgrading from `WorldEditPumpkin`, stop the server and copy `plugins/data/WorldEditPumpkin` to `plugins/data/WorldEdit` to preserve configuration and schematics. Update permission grants and plugin overrides to use `WorldEdit`, and upgrade WorldGuard to a build that supports the renamed plugin.

## Differences from FastAsyncWorldEdit

- The commands and brushes are a subset. Selections are cuboids only.
- Entities such as item frames, armor stands and mobs are not copied, pasted or restored by undo.
- Clipboards rotate around the Y axis only.
- FAWE-specific compressed schematics are not supported.
- Edits run on the server's plugin scheduler with a budget per tick, not on worker threads.
- Edits do not trigger neighbor updates, so water, sand and redstone react only when something next to them changes.
- `//expand`, `//outset` and similar commands take their options after the amount, without `-h` style flags.
- Undo history is kept in memory. It is cleared when the player leaves or the server stops. Leaving during an edit stops it, and the blocks it already changed cannot be undone.

Test edits, schematics and protection in a scratch world before relying on them.

## Build

```sh
cargo fetch --locked
cargo test --locked --offline --workspace
cargo build --locked --offline --release --target wasm32-wasip3 -p worldedit-pumpkin
```

The Rust 1.100.0 toolchain and WASIp3 target are pinned in `rust-toolchain.toml`.
The manifest pins the plugin API 0.2 SDK to the Pumpkin 0.3.0 release.

## License

WorldEdit for Pumpkin is licensed under the [GNU General Public License v3.0](LICENSE) or later.
