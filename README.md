# WorldEdit for Pumpkin

A WorldEdit-style plugin for Pumpkin, modeled on [FastAsyncWorldEdit](https://github.com/Intellectualsites/FastAsyncWorldEdit).

## Installation

Built for Pumpkin **0.3.0+26.4-26.70**. Install `worldedit_pumpkin.wasm` in the server's plugin directory.

## Features

- Select regions with `//wand`, `//pos1` and `//pos2`.
- Edit blocks with commands such as `//set`, `//replace`, `//walls`, `//move` and `//stack`.
- Use shapes, masks, patterns, brushes, clipboard operations, undo and redo.
- Match or place the blocks of a block tag with `##tag`, such as `//set ##wool`, `//count ##logs` or `//gmask ##logs`.

A pattern or mask that is not the last argument has to be quoted when it contains `:`, `#` or `[`, as in `//replace "##logs" stone` or `//sphere "minecraft:oak_log[axis=y]" 5`.
- Load Sponge schematic v2 and v3 files and save Sponge v3 files, including biomes.
- Set and inspect biomes, and copy and paste them with the clipboard.
- Share selections and check edits against compatible WorldGuard for Pumpkin builds.

Commands use `WorldEdit:` permission nodes and default to operator access. Edits run through a tick-budgeted queue.

## Biomes

| Command | Permission | Description |
| --- | --- | --- |
| `/biomelist [-p <page>]` | `WorldEdit:biome.list` | Lists the biome ids, eight per page. Aliases: `/biomels`, `/listbiomes`. |
| `/biomeinfo [-t\|-p]` | `WorldEdit:biome.info` | Reports the biomes in the selection, at the block in your line of sight (`-t`) or at your position (`-p`). |
| `//setbiome [-p] <biome>` | `WorldEdit:biome.set` | Sets the biome of the selection, or of your position with `-p`. Respects `//gmask` and can be undone. |

`//copy -b` and `//cut -b` copy biomes with the blocks, and `//paste -b` pastes them. `//move -b` and `//stack -b` carry the biomes along. `//schem save` stores the selection's biomes, and `//schem load` keeps a schematic's biomes for `//paste -b`; `//schem paste` writes blocks only, so load the file and use `//paste -b` to bring its biomes. Biome ids can be written with or without the `minecraft:` prefix.

Minecraft stores one biome per 4x4x4 block cell, so a biome change covers every cell the selection touches. Players may have to rejoin to see changed biomes. WorldGuard checks are made at one block of each changed cell.

When upgrading from `WorldEditPumpkin`, stop the server and copy `plugins/data/WorldEditPumpkin` to `plugins/data/WorldEdit` to preserve configuration and schematics. Update permission grants and plugin overrides to use `WorldEdit`, and upgrade WorldGuard to a build that supports the renamed plugin.

## Limitations

The command and brush selection is a subset of FastAsyncWorldEdit. Copy and paste do not include entities, and rotation is limited to the Y axis. FAWE-specific compressed schematics are not supported. Test edits, schematics and protection in a scratch world before relying on them.

## Build

```sh
cargo fetch --locked
cargo test --locked --offline --workspace
cargo build --locked --offline --release --target wasm32-wasip3 -p worldedit-pumpkin
```

The Rust 1.100.0 toolchain and WASIp3 target are pinned in `rust-toolchain.toml`.
The manifest pins the plugin API 0.2 SDK to the Pumpkin 0.3.0 release.

