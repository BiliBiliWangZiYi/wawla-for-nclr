# What Are We Looking At for NCLR

Port of [What Are We Looking At](https://github.com/Darkhax-Minecraft/WAWLA) to the Horizon mod API, built for the current NCLR engine (`69ab572` + NCLR's 45 iOS patches + NclRf's engine series).

- Mod id: `wawla`
- Version: `0.1.0`
- License: `LGPL-2.1-only` — the upstream license file is included verbatim in this repository.
- Credits: Original WAWLA by Darkhax; ported to Horizon.

Shows what the crosshair is looking at: block name, hardness and blast resistance (opt-in), break progress, harvest hint, beehives, enchanting power, player head owners, villager details, armour durability and held enchantments. A port of Darkhax's WAWLA to the Horizon mod API.

## Build

Place this directory at `sdk-tree/mods/wawla/` in a Horizon SDK checkout, then:

```sh
cargo-horizon-mod build --wasm
```

The relative path dependency in `Cargo.toml` expects the SDK's `crates/horizon-mod-api`.
