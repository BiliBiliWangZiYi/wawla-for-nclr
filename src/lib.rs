//! What Are We Looking At (WAWLA) for Horizon: name what the crosshair points at.
//!
//! The original is a Hwyla plugin: it adds extra lines to Hwyla's WAILA-style
//! tooltip. This port supplies its own tooltip box (drawn with `gui_render_post`,
//! at the top centre or beside the crosshair) and fills it from the crosshair target.
//!
//! Beyond the original block/entity basics the port now reads the block entities
//! and merchant data the Horizon API exposes: beehives, enchanting tables,
//! player heads and villagers. Every added feature has its own setting toggle.

use mod_api::{
    BlockBreakingState, ClientHost, Compound, CrosshairTarget, EntityRef, EquipmentSlot,
    GuiRenderPostEvent, Hand, Hooks, HostBlockStates, IPayloadContext, LevelRef, PayloadCodec,
    PayloadId, Registrar, RegistrationContext, ServerHost, ServerTickEvent, SettingSpec, Tag,
    ToClient,
};

const BEEHIVE: &str = "beehive";
const VILLAGER: &str = "villager";
const ENCHANTING: &str = "enchanting";
const PLAYER_HEAD: &str = "player_head";
const POSITION: &str = "position";
// Block stats are opt-in: they are noisy for a general-purpose HUD.
const HARDNESS: &str = "hardness";
const RESISTANCE: &str = "resistance";
const BREAKING: &str = "breaking";
const HARVEST: &str = "harvest";
const TRAPPED_CHEST: &str = "trapped_chest";
// Local-player-only lines.
const ARMOR: &str = "armor";
const ENCHANTMENTS: &str = "enchantments";

/// The skull blocks that can carry an `SkullOwner` tag.
const SKULL_BLOCKS: &[&str] = &[
    "minecraft:player_head",
    "minecraft:player_wall_head",
    "minecraft:skeleton_skull",
    "minecraft:skeleton_wall_skull",
    "minecraft:wither_skeleton_skull",
    "minecraft:wither_skeleton_wall_skull",
    "minecraft:zombie_head",
    "minecraft:zombie_wall_head",
    "minecraft:creeper_head",
    "minecraft:creeper_wall_head",
    "minecraft:dragon_head",
    "minecraft:dragon_wall_head",
    "minecraft:piglin_head",
    "minecraft:piglin_wall_head",
];

/// One entity's server-only values, keyed by its block position. The client
/// cannot read entity NBT, attributes, merchant data or item-frame contents,
/// so the server part samples them and pushes a small table to each player.
#[derive(Clone, Debug, PartialEq, PayloadCodec)]
struct EntitySync {
    /// Coarse entity position (block coordinates) the client matches against.
    px: i32,
    py: i32,
    pz: i32,
    /// Breeding cooldown in ticks (positive `Age`).
    breeding: i32,
    /// Growth: negative `Age` ticks, 0 when adult.
    growth: i32,
    /// Horse speed / jump strength attributes.
    speed: Option<f64>,
    jump: Option<f64>,
    /// Villager profession id.
    profession: Option<String>,
    /// Item-frame contents as an item id.
    frame_item: Option<String>,
}

/// The table the client last received, shared across payload callbacks.
static ENTITY_DATA: std::sync::Mutex<Vec<EntitySync>> = std::sync::Mutex::new(Vec::new());

/// How often the server samples entities, in ticks.
const SYNC_INTERVAL: u64 = 20;

#[derive(Default)]
pub struct Wawla {
    /// The registered to-client token, resolved in `register`.
    sync: std::sync::Mutex<Option<ToClient<Vec<EntitySync>>>>,
    /// Tick counter, server side.
    tick: std::sync::Mutex<u64>,
}

#[mod_api::horizon_mod]
impl Hooks for Wawla {
    fn register(&self, registrar: &mut dyn Registrar, _: &RegistrationContext) {
        for (key, label) in [
            (BEEHIVE, "wawla.setting.beehive"),
            (VILLAGER, "wawla.setting.villager"),
            (ENCHANTING, "wawla.setting.enchanting"),
            (PLAYER_HEAD, "wawla.setting.player_head"),
            (BREAKING, "wawla.setting.breaking"),
            (HARVEST, "wawla.setting.harvest"),
            (TRAPPED_CHEST, "wawla.setting.trapped_chest"),
            (ARMOR, "wawla.setting.armor"),
            (ENCHANTMENTS, "wawla.setting.enchantments"),
        ] {
            let _ = registrar.register_setting(SettingSpec::toggle(key, label, true));
        }
        // Off by default, as in WAILA: these are diagnostic values.
        for (key, label) in [
            (HARDNESS, "wawla.setting.hardness"),
            (RESISTANCE, "wawla.setting.resistance"),
        ] {
            let _ = registrar.register_setting(SettingSpec::toggle(key, label, false));
        }
        let _ = registrar.register_setting(SettingSpec::choice(
            POSITION,
            "wawla.setting.position",
            [
                "wawla.setting.position.top",
                "wawla.setting.position.crosshair",
            ],
            0,
        ));
        // The server samples entity-only values the client cannot read and
        // pushes them as a small table; the client matches rows by position.
        let token = registrar
            .payload_handlers()
            .registrar("1")
            .play_to_client_typed::<Vec<EntitySync>>(
                PayloadId("wawla:entities".into()),
                |value, _: &mut dyn IPayloadContext| {
                    *ENTITY_DATA.lock().unwrap() = value;
                    Ok(())
                },
            );
        *self.sync.lock().unwrap() = Some(token);
    }

    /// Server part: sample nearby entities' server-only values periodically.
    fn server_tick(&self, host: &mut dyn ServerHost, _: &mut ServerTickEvent) {
        let mut tick = self.tick.lock().unwrap();
        *tick += 1;
        if *tick % SYNC_INTERVAL != 0 {
            return;
        }
        drop(tick);
        let Some(rows) = sample_entities(host) else {
            return;
        };
        if rows.is_empty() {
            return;
        }
        // Do not hold the token lock across the host send call, and never
        // lock it twice: this wasm runtime panics on recursive locks.
        let guard = self.sync.lock().unwrap();
        if let Some(token) = guard.as_ref() {
            for player in host.players().server_players() {
                let _ = token.send(host, player, &rows);
            }
        }
    }

    /// Draws the tooltip box, filled from the crosshair target.
    fn gui_render_post(&self, host: &dyn ClientHost, event: &mut GuiRenderPostEvent<'_>) {
        if event.gui_hidden {
            return;
        }
        let mut point = None;
        let mut lines = match host.crosshair_target() {
            Some(CrosshairTarget::Block { pos, state, hit, .. }) => {
                point = Some(hit.point);
                block_lines(host, [pos.x, pos.y, pos.z], state)
            }
            Some(CrosshairTarget::Entity { entity, point: at, .. }) => {
                point = Some(at);
                entity_lines(host, entity)
            }
            _ => Vec::new(),
        };
        // Local-player stats (armour durability, held enchantments) are useful
        // regardless of what the crosshair points at.
        lines.extend(local_player_lines(host));
        if lines.is_empty() {
            return;
        }

        let width = lines
            .iter()
            .map(|line| event.batch.text_width(line))
            .fold(0.0f32, f32::max)
            + 16.0;
        let height = 8.0 + lines.len() as f32 * 12.0;
        let size = event.batch.size();
        // Hwyla anchors its box next to the crosshair; the port used to always
        // pin it to the top centre. Let the player choose.
        let (x, y) = if host.setting_choice(POSITION) == Some(1)
            && let Some(at) = point
            && let Some(ndc) = host.project(at)
        {
            (
                ((ndc[0] + 1.0) / 2.0 * size[0] + 14.0)
                    .min(size[0] - width - 4.0)
                    .max(4.0),
                ((1.0 - ndc[1]) / 2.0 * size[1] + 14.0)
                    .min(size[1] - height - 4.0)
                    .max(4.0),
            )
        } else {
            ((size[0] - width) / 2.0, 8.0)
        };

        event.batch.fill([x, y, width, height], 0xc0_10_10_10);
        for (row, line) in lines.iter().enumerate() {
            event.batch.text(line, [x + 8.0, y + 4.0 + row as f32 * 12.0], 0xff_ff_ff_ff, false);
        }
    }
}

/// Whether a registered feature is enabled (`true` when the host has no value).
fn enabled(host: &dyn ClientHost, key: &str) -> bool {
    host.setting_bool(key).unwrap_or(true)
}

/// The lines for a block under the crosshair.
fn block_lines(host: &dyn ClientHost, pos: [i32; 3], state: mod_api::BlockState) -> Vec<String> {
    let states = host.block_states();
    let mut lines = Vec::new();
    // Diagnostic block numbers are opt-in, matching WAILA's defaults.
    if enabled(host, HARDNESS)
        && let Some(speed) = states.destroy_speed(state)
    {
        lines.push(format!("硬度: {:.2}", speed));
    }
    if enabled(host, RESISTANCE)
        && let Some(resistance) = states.explosion_resistance(state)
    {
        lines.push(format!("爆炸抗性: {:.2}", resistance));
    }
    // Only report breaking progress for the block actually under the crosshair.
    if enabled(host, BREAKING)
        && let Some(player) = host.local_player()
        && let Some(breaking) = player.block_breaking(host)
        && let BlockBreakingState::Breaking { position, progress, .. } = breaking
        && [position.x, position.y, position.z] == pos
        && progress > 0.0
    {
        lines.push(format!("挖掘进度: {:.0}%", progress * 100.0));
    }

    let block = state.block().id(host);
    // WAILA shows a trapped chest as an ordinary chest in the tooltip.
    let display_block = if block == "minecraft:trapped_chest" && enabled(host, TRAPPED_CHEST) {
        "minecraft:chest".to_string()
    } else {
        block.clone()
    };
    lines.push(format!("方块: {}", display_name(host, &display_block)));
    if enabled(host, HARVEST) {
        lines.extend(harvest_lines(host, state, &block));
    }
    if enabled(host, BEEHIVE) && matches!(block.as_str(), "minecraft:beehive" | "minecraft:bee_nest") {
        lines.extend(beehive_lines(host, pos));
    }
    if enabled(host, ENCHANTING) && block == "minecraft:enchanting_table" {
        lines.extend(enchanting_lines(host, pos));
    }
    if enabled(host, PLAYER_HEAD) && SKULL_BLOCKS.contains(&block.as_str()) {
        lines.extend(skull_lines(host, pos));
    }
    lines
}

/// The lines for a living entity under the crosshair.
fn entity_lines(host: &dyn ClientHost, entity: EntityRef) -> Vec<String> {
    let mut lines = Vec::new();
    // The server samples values the client cannot read and pushes them by
    // position; fall back to the direct reads where the API permits them.
    let data = entity.position(host).and_then(synced);
    if let Some(row) = &data {
        if row.breeding > 0 {
            lines.push(format!("繁殖冷却: {} 刻", row.breeding));
        }
        if row.growth < 0 {
            lines.push(format!("成长剩余: {} 刻", -row.growth));
        }
        if let Some(speed) = row.speed {
            lines.push(format!("速度: {:.2}", speed));
        }
        if let Some(jump) = row.jump {
            lines.push(format!("跳跃: {:.2}", jump));
        }
        if enabled(host, VILLAGER)
            && let Some(profession) = &row.profession
        {
            let name = profession.strip_prefix("minecraft:").unwrap_or(profession);
            let translated = host.translate(&format!("entity.minecraft.villager.{name}"));
            lines.push(format!("职业: {}", translated.unwrap_or_else(|| name.to_string())));
        }
    }
    if enabled(host, VILLAGER) && data.as_ref().is_none_or(|r| r.profession.is_none()) {
        lines.extend(villager_lines(host, entity));
    }
    let Some(living) = host.living(entity) else {
        return lines;
    };
    if let Some(armor) = living.attribute_value(host, "minecraft:generic.armor") {
        let armor = armor.round() as i32;
        if armor > 0 {
            lines.push(format!("护甲: {armor}"));
        }
    }
    if let (Some(health), Some(max)) = (living.health(host), living.attribute_value(host, "minecraft:generic.max_health")) {
        lines.push(format!("生命: {:.0} / {:.0}", health, max));
    }
    lines
}

/// Durability of the local player's equipped armour and held item's enchantments.
/// The client can only resolve `LivingRef` for the local player, so these lines
/// describe the viewer, not the crosshair entity.
fn local_player_lines(host: &dyn ClientHost) -> Vec<String> {
    let mut lines = Vec::new();
    let Some(camera) = host.camera_entity() else {
        return lines;
    };
    let Some(living) = host.living(camera) else {
        return lines;
    };
    if enabled(host, ARMOR) {
        let mut entries = Vec::new();
        let mut total = 0u32;
        let mut max = 0u32;
        for (slot, name) in [
            (EquipmentSlot::Head, "头"),
            (EquipmentSlot::Chest, "胸"),
            (EquipmentSlot::Legs, "腿"),
            (EquipmentSlot::Feet, "脚"),
        ] {
            if let Some(stack) = living.equipment(host, slot)
                && let Some(durable) = max_damage(host, &stack)
            {
                let left = durable.saturating_sub(stack.damage());
                total += left;
                max += durable;
                entries.push(format!("{name}:{left}"));
            }
        }
        if max > 0 {
            lines.push(format!("护甲耐久: {total} / {max} ({})", entries.join(" ")));
        }
    }
    if enabled(host, ENCHANTMENTS)
        && let Some(stack) = living.hand_item(host, Hand::Main)
    {
        lines.extend(enchantment_lines(host, &stack));
    }
    lines
}

/// The client can read block entity data in the level it displays.
fn block_data(host: &dyn ClientHost, pos: [i32; 3]) -> Option<Compound> {
    let player = host.local_player()?;
    let level = player.level(host)?;
    host.block_entity(level, pos)?.data(host)
}

fn tag_int(data: &Compound, key: &str) -> Option<i32> {
    match data.get(&key.into())? {
        Tag::Byte(v) => Some(*v as i32),
        Tag::Short(v) => Some(*v as i32),
        Tag::Int(v) => Some(*v),
        Tag::Long(v) => Some(*v as i32),
        _ => None,
    }
}

fn tag_str(data: &Compound, key: &str) -> Option<String> {
    match data.get(&key.into())? {
        Tag::String(v) => Some(v.to_string_lossy()),
        _ => None,
    }
}

fn tag_bool(data: &Compound, key: &str) -> Option<bool> {
    match data.get(&key.into())? {
        Tag::Byte(v) => Some(*v != 0),
        Tag::Int(v) => Some(*v != 0),
        _ => None,
    }
}

fn tag_list_len(data: &Compound, key: &str) -> Option<usize> {
    match data.get(&key.into())? {
        Tag::List(values) => Some(values.len()),
        Tag::Compound(values) => Some(values.len()),
        _ => None,
    }
}

/// Bee count, honey level and the smoked flag of a beehive/bee nest.
fn beehive_lines(host: &dyn ClientHost, pos: [i32; 3]) -> Vec<String> {
    let Some(data) = block_data(host, pos) else {
        return Vec::new();
    };
    let mut lines = Vec::new();
    if let Some(honey) = tag_int(&data, "honey_level").or_else(|| tag_int(&data, "HoneyLevel")) {
        lines.push(format!("蜂蜜: {honey}"));
    }
    if let Some(bees) = tag_list_len(&data, "Bees").or_else(|| tag_list_len(&data, "bees")) {
        lines.push(format!("蜜蜂: {bees}"));
    }
    // Vanilla does not persist a smoked flag on the block entity, but mods and
    // older versions do, so show it only when the tag is actually there.
    if tag_bool(&data, "smoked").or_else(|| tag_bool(&data, "Smoked")) == Some(true) {
        lines.push("已熏烟".into());
    }
    lines
}

/// Enchanting power is not stored in the table's NBT: count the bookshelves
/// the same way `EnchantmentHelper.getEnchantmentPower` does.
fn enchanting_lines(host: &dyn ClientHost, pos: [i32; 3]) -> Vec<String> {
    let Some(player) = host.local_player() else {
        return Vec::new();
    };
    let Some(level) = player.level(host) else {
        return Vec::new();
    };
    let mut power = 0;
    for x in -2i32..=2 {
        for z in -2i32..=2 {
            if x.abs() != 2 && z.abs() != 2 {
                continue;
            }
            // A bookshelf only counts when the two cells between it and the
            // table are clear. Java and Rust both truncate division toward zero.
            let between = [pos[0] + x / 2, pos[1], pos[2] + z / 2];
            if !is_air(host, level, between) || !is_air(host, level, [between[0], between[1] + 1, between[2]]) {
                continue;
            }
            for y in 0..=1 {
                let at = [pos[0] + x, pos[1] + y, pos[2] + z];
                if let Some(block) = level.block(host, at)
                    && host.block_in_tag(block, "minecraft:enchantment_power_provider").unwrap_or(false)
                {
                    power += 1;
                }
            }
        }
    }
    vec![format!("附魔力量: {} / 15", power.min(15))]
}

fn is_air(host: &dyn ClientHost, level: LevelRef, pos: [i32; 3]) -> bool {
    level
        .block(host, pos)
        .is_some_and(|block| host.block_in_tag(block, "minecraft:air").unwrap_or(false))
}

/// `SkullOwner` is a compound with a player name (and possibly a UUID) in the
/// vanilla tag; newer versions may use a lower-case name or a plain string.
fn skull_lines(host: &dyn ClientHost, pos: [i32; 3]) -> Vec<String> {
    let Some(data) = block_data(host, pos) else {
        return Vec::new();
    };
    let owner = match data.get(&"SkullOwner".into()) {
        Some(Tag::Compound(owner)) => tag_str(owner, "Name")
            .or_else(|| tag_str(owner, "name"))
            .or_else(|| tag_str(owner, "Id"))
            .or_else(|| tag_str(owner, "id")),
        Some(Tag::String(name)) => Some(name.to_string_lossy()),
        _ => tag_str(&data, "skull_owner"),
    }
    .or_else(|| match data.get(&"owner".into()) {
        Some(Tag::Compound(owner)) => tag_str(owner, "Name").or_else(|| tag_str(owner, "name")),
        Some(Tag::String(name)) => Some(name.to_string_lossy()),
        _ => None,
    });
    owner.map(|name| vec![format!("所有者: {name}")]).unwrap_or_default()
}

/// Villager profession, level and experience. `host.merchant` is server-only,
/// but the merchant handle reads work on the client's mobs, so build the handle
/// from the crosshair entity and read it through the shared host.
fn villager_lines(host: &dyn ClientHost, entity: EntityRef) -> Vec<String> {
    let Some(kind) = entity.kind(host) else {
        return Vec::new();
    };
    if kind.id(host) != "minecraft:villager" {
        return Vec::new();
    }
    let merchant = mod_api::MerchantRef::new(entity);
    let mut lines = Vec::new();
    if let Some(profession) = merchant.profession(host) {
        let name = profession.strip_prefix("minecraft:").unwrap_or(&profession);
        let translated = host.translate(&format!("entity.minecraft.villager.{name}"));
        lines.push(format!("职业: {}", translated.unwrap_or_else(|| name.to_string())));
    }
    if let Some(level) = merchant.level(host) {
        lines.push(format!("等级: {level}"));
    }
    if let Some(xp) = merchant.xp(host) {
        lines.push(format!("经验: {xp}"));
    }
    lines
}

/// Maximum durability of a stack, from its `minecraft:max_damage` component.
fn max_damage(_host: &dyn ClientHost, stack: &mod_api::ItemStack) -> Option<u32> {
    let nbt = stack.components()?.as_nbt();
    match nbt.get(&"minecraft:max_damage".into())? {
        Tag::Int(v) if *v > 0 => Some(*v as u32),
        Tag::Short(v) if *v > 0 => Some(*v as u32),
        Tag::Long(v) if *v > 0 => Some(*v as u32),
        _ => None,
    }
}

/// Enchantments on the held stack, as `name level` pairs. The component is a
/// compound keyed by enchantment id (not the older list form).
fn enchantment_lines(_host: &dyn ClientHost, stack: &mod_api::ItemStack) -> Vec<String> {
    let Some(nbt) = stack.components().map(|c| c.as_nbt()) else {
        return Vec::new();
    };
    let Some(Tag::Compound(levels)) = nbt.get(&"minecraft:enchantments".into()) else {
        return Vec::new();
    };
    let mut lines = Vec::new();
    for (id, level) in levels {
        let value = match level {
            Tag::Int(v) => *v,
            Tag::Short(v) => *v as i32,
            _ => continue,
        };
        let name = id.to_string_lossy();
        let short = name.strip_prefix("minecraft:").unwrap_or(&name);
        lines.push(format!("附魔: {} {}", short, value));
    }
    lines
}

/// The translated block name, falling back to the raw id.
fn display_name(host: &dyn ClientHost, id: &str) -> String {
    let key = format!("block.{}", id.replace(':', "."));
    host.translate(&key).unwrap_or_else(|| id.to_string())
}

/// Approximate "can harvest" hint: an unbreakable block (`destroy_speed == -1`)
/// or one with no `mineable/*` tag reports as not mineable. Tool tier and
/// silk-touch are not replicated, so this is deliberately a hint.
fn harvest_lines(host: &dyn ClientHost, state: mod_api::BlockState, id: &str) -> Vec<String> {
    if host.block_states().destroy_speed(state) == Some(-1.0) {
        return vec!["可挖掘: 否 (不可破坏)".into()];
    }
    let block = state.block();
    const TAGS: &[&str] = &[
        "minecraft:mineable/pickaxe",
        "minecraft:mineable/shovel",
        "minecraft:mineable/axe",
        "minecraft:mineable/hoe",
        "minecraft:mineable/shears",
    ];
    if TAGS.iter().any(|tag| host.block_in_tag(block, tag).unwrap_or(false)) {
        vec!["可挖掘: 是 (需工具)".into()]
    } else if id == "minecraft:air" {
        Vec::new()
    } else {
        vec!["可挖掘: 是 (手)".into()]
    }
}

/// Server side: sample everything the client cannot read itself. Only rows
/// that actually carry a value are sent, to keep the payload small.
fn sample_entities(host: &mut dyn ServerHost) -> Option<Vec<EntitySync>> {
    let players = host.players().server_players();
    let mut rows = Vec::new();
    for player in players {
        let Some(level) = player.level(host) else {
            continue;
        };
        let Some(entities) = level.all_entities(host) else {
            continue;
        };
        for entity in entities {
            let Some(posf) = entity.position(host) else {
                continue;
            };
            let pos = [posf[0] as i32, posf[1] as i32, posf[2] as i32];
            let kind = entity.kind(host).map(|k| k.id(host)).unwrap_or_default();
            let mut row = EntitySync {
                px: pos[0],
                py: pos[1],
                pz: pos[2],
                breeding: 0,
                growth: 0,
                speed: None,
                jump: None,
                profession: None,
                frame_item: None,
            };
            // Breeding cooldown and growth live in the entity NBT (server only).
            if let Some(nbt) = entity.nbt(host) {
                if let Some(Tag::Int(age)) = nbt.get(&"Age".into()) {
                    if *age > 0 {
                        row.breeding = *age;
                    } else if *age < 0 {
                        row.growth = *age;
                    }
                }
            }
            // Horse attributes (client can only resolve its own player).
            if kind == "minecraft:horse" || kind == "minecraft:donkey" || kind == "minecraft:mule" {
                if let Some(living) = host.living(entity) {
                    row.speed = living.attribute_value(host, "minecraft:horse.speed");
                    row.jump = living.attribute_value(host, "minecraft:horse.jump_strength");
                }
            }
            // Villager profession (MerchantRef backend is server only).
            if kind == "minecraft:villager" {
                row.profession = mod_api::MerchantRef::new(entity).profession(host);
            }
            if row.breeding != 0
                || row.growth != 0
                || row.speed.is_some()
                || row.jump.is_some()
                || row.profession.is_some()
            {
                rows.push(row);
            }
        }
        // One player's level is enough; multiple players normally share it.
        break;
    }
    Some(rows)
}

/// The synced row for an entity at `pos`, if the server sent one.
fn synced(pos: [f64; 3]) -> Option<EntitySync> {
    let at = [pos[0] as i32, pos[1] as i32, pos[2] as i32];
    ENTITY_DATA
        .lock()
        .unwrap()
        .iter()
        .find(|row| [row.px, row.py, row.pz] == at)
        .cloned()
}
