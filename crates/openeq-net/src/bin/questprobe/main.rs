//! Headless quest/progression probe: teleport to a named NPC, say phrases, capture the
//! dialogue transcript, and assert expected substrings per step. Exit 0 only if all pass.
use anyhow::{bail, Context};
use openeq_net::{
    classes::Classes,
    gameplay::{ChatChannel, Command, GameplayEvent},
    inventory::{InventoryItem, InventorySlot},
    session::ConnectionConfig,
    tasks::{TaskDescription, TaskEvent, TaskSelector},
    trade::TradeEvent,
    zone::{Position, Spawn, ZoneClient, ZoneEvent},
};
use serde::Deserialize;
use std::{collections::HashMap, path::PathBuf, time::Duration};

mod nms_probe;

#[derive(Deserialize)]
struct Scenario {
    steps: Vec<Step>,
}

#[derive(Deserialize)]
struct Step {
    /// Optional NPC anchor: teleport next to it and target it before saying.
    /// Empty = command-only step (says from wherever we stand).
    #[serde(default)]
    npc: String,
    /// Optional door click: teleport to `door_pos` first, then click `door`.
    #[serde(default)]
    door: Option<u8>,
    #[serde(default)]
    door_pos: Option<Vec<f32>>,
    /// Optional ranged target: acquire this NPC as target WITHOUT teleporting to it
    /// (for #kill steps against bosses whose proximity is lethal).
    #[serde(default)]
    target_npc: String,
    /// Target yourself before saying (for self-directed commands like #damage).
    #[serde(default)]
    self_target: bool,
    /// Optional teleport to fixed coordinates before acting (for bosses whose
    /// static/memory sits outside the spawn-stream radius around the zone-in point).
    #[serde(default)]
    teleport: Option<Vec<f32>>,
    /// Delete the first inventory item whose name contains this substring
    /// (matched case-insensitively against the last received inventory snapshot).
    #[serde(default)]
    delete_item: Option<String>,
    /// Select a death-dialog respawn option whose label contains this keyword
    /// (case-insensitive; requires_resurrection options are skipped).
    #[serde(default)]
    respawn: Option<String>,
    /// Blind-send a respawn-window selection id. The server defaults unknown
    /// options to the bind point and runs the revive path.
    #[serde(default)]
    respawn_id: Option<u32>,
    /// Click a ground item / world object whose spawn name contains this
    /// substring (non-NPC spawn entity in the stream).
    #[serde(default)]
    click_object: Option<String>,
    /// Click an inventory item (matched by name substring) on the NPC anchor target.
    #[serde(default)]
    item_click: Option<String>,
    /// Override the click source slot as [main_slot, bag_index] when the item
    /// packet did not carry the server's bag address (cursor-bag rewards).
    #[serde(default)]
    item_click_slot: Option<Vec<u16>>,
    /// Kill an NPC via #kill and loot its corpse (task kill credit + drops).
    #[serde(default)]
    kill_loot: Option<String>,
    /// Print all non-NPC spawns currently in the spawn map (diagnostic).
    #[serde(default)]
    list_objects: bool,
    /// Destroy the cursor queue. Login deliveries and earlier refunds queue
    /// items on the cursor; a single-slot cursor assumption then moves the
    /// wrong item, so clear it before any summon/stow/hand-in sequence.
    /// `{"keep": ITEM_ID}` stops when that item reaches the head, which is how
    /// a lore item already on the cursor survives the cleanup.
    #[serde(default)]
    clear_cursor: Option<ClearCursorSpec>,
    /// Move items from the front of the cursor queue into free slots. A bare
    /// integer is a count; `{"count": N, "allow_worn": true}` also uses free
    /// worn slots (GM inventory permits it) when the ten general slots are full.
    #[serde(default)]
    stow_cursor: Option<StowSpec>,
    /// NPC item hand-in: open trade with the anchored NPC, move each listed
    /// item (matched by id from the inventory snapshot) into trade slots 0-3,
    /// give, and capture the NPC response/rewards.
    #[serde(default)]
    handin: Option<Vec<HandinItem>>,
    /// Move one inventory item between explicit slots (equip a pole, stow a reward).
    #[serde(default)]
    move_item: Option<MoveSpec>,
    /// Craft one recipe with a real combine: summon missing components, load the
    /// container item, send OP_TradeSkillCombine, report the product.
    #[serde(default)]
    craft: Option<CraftSpec>,
    /// Zone through an advertised zone line: teleport first (optional), then ask
    /// the server to take the exit whose destination zone id matches.
    #[serde(default)]
    zoneline: Option<u16>,
    /// Hold autoattack against the anchored NPC for this many seconds (melee probe).
    #[serde(default)]
    attack: Option<u32>,
    /// Advance a task activity through the server's task system (no GM kill needed).
    #[serde(default)]
    task_update: Option<TaskUpdateSpec>,
    /// Legacy hard-coded accept for a task offered by the anchored NPC. Prefer
    /// `task_select`, which takes the offer and giver id from the selector
    /// window instead of guessing them from the scenario.
    #[serde(default)]
    task_accept: Option<u32>,
    /// Legacy hard-coded shared-task accept (OP_SharedTaskAcceptNew, 0x6646).
    #[serde(default)]
    shared_task_accept: Option<u32>,
    /// Accept an offer from the most recent task selector window. A bare
    /// integer is a 1-based offer index; an object selects by `index`, `id`
    /// or `title` substring. The accept uses the selector's giver entity id,
    /// which the server validates against `ClientTaskState::CanAcceptNewTask`.
    #[serde(default)]
    task_select: Option<TaskSelectSpec>,
    /// Dismiss the most recent selector window (OP_AcceptNewTask with id 0).
    #[serde(default)]
    task_decline: bool,
    /// Toggle the character's GM flag with `#gm on|off` before acting. This is
    /// the supported server path for quest-gated door clicks: while the flag is
    /// set, the client opens the GM `#door edit` window instead of the quest
    /// handler. The flag is restored at scenario end if still off.
    #[serde(default)]
    gm_flag: Option<bool>,
    /// Refresh the zone's cached account status with `#set gm_status` so
    /// commands gated above the stale value work without a zone bounce.
    #[serde(default)]
    refresh_status: bool,
    /// Persist character/task state through the self-targeted `#save` command.
    #[serde(default)]
    save_state: bool,
    /// Claim parcel-merchant parcels: send OP_ShopRetrieveParcel for each
    /// `{slot, item_id}` pair. The server matches the pair against
    /// `character_parcels`, moves the item to inventory and clears the row.
    /// Needs an `npc` anchor in the same zone; the parcel window itself is not
    /// implemented in this client.
    #[serde(default)]
    parcel_claim: Option<Vec<ParcelClaim>>,
    /// Loot a corpse by spawn name (for kills issued in an earlier step).
    #[serde(default)]
    loot_corpse: Option<String>,
    /// Kill the anchored NPC with a client-authored kill so
    /// `HandleUpdateTasksOnKill` and `event_death_complete` run.
    #[serde(default)]
    kill_credit: Option<KillCreditSpec>,
    /// Treat a GM `#door edit` response as an allowed outcome of a door step.
    #[serde(default)]
    door_allow_gm: bool,
    /// Do not fail this step on quest script diagnostics captured from chat.
    #[serde(default)]
    allow_errors: bool,
    /// Wait until an NMS window key/title/widget/canvas text contains this.
    #[serde(default)]
    nms_wait: Option<String>,
    /// Send an NMS key: space, enter, escape, up/down/left/right, or one letter.
    #[serde(default)]
    nms_key: Option<String>,
    /// Click an NMS button/canvas button by its visible label.
    #[serde(default)]
    nms_click: Option<String>,
    /// Send a raw NMS action id (kind 6 = canvas, kind 1 = widget button).
    #[serde(default)]
    nms_action: Option<u16>,
    #[serde(default)]
    nms_kind: Option<u8>,
    /// Fail unless the current NMS window text contains this string.
    #[serde(default)]
    nms_expect: Option<String>,
    #[serde(default)]
    nms_dump: bool,
    #[serde(default)]
    say: Vec<String>,
    #[serde(default)]
    expect: Vec<String>,
    #[serde(default = "default_listen")]
    listen_secs: u64,
}

/// One `character_parcels` row to claim: the slot the parcel sits in and its
/// item id. The server ignores a claim whose pair does not match a row.
#[derive(Deserialize, Clone, Debug)]
struct ParcelClaim {
    slot: u32,
    item_id: u32,
}

#[derive(Deserialize, Clone, Debug)]
struct MoveSpec {
    from_slot: u16,
    /// Inventory type: 0 possessions (default), 1 bank, 2 shared bank, 3 trade.
    #[serde(default)]
    from_kind: u16,
    #[serde(default)]
    from_bag: Option<u16>,
    to_slot: u16,
    #[serde(default)]
    to_kind: u16,
    #[serde(default)]
    to_bag: Option<u16>,
}

#[derive(Deserialize, Clone, Debug)]
struct CraftSpec {
    /// Object name of a world tradeskill container to combine in (preferred:
    /// RoF2 world-container path). Bag inventory combines stay available.
    #[serde(default)]
    object: Option<String>,
    /// Item id of the tradeskill container (bag item) to combine inside.
    #[serde(default)]
    container: u32,
    /// [[item_id, count], ...] components (summoned if missing).
    ingredients: Vec<[u32; 2]>,
    /// Expected product item id (0 = do not assert on inventory).
    #[serde(default)]
    product: u32,
}

#[derive(Deserialize, Clone, Debug)]
struct HandinItem {
    id: u32,
    /// How many distinct copies to offer (each occupies one trade slot).
    #[serde(default = "default_handin_qty")]
    qty: u32,
}

/// Drive the server's `#taskcredit <task> <activity> [count]` command.
///
/// GM `#kill` and `#damage` bypass the normal player-kill path, so they never
/// call `TaskManager::HandleUpdateTasksOnKill`. This step uses a GMAdmin-level
/// helper that calls `Client::UpdateTaskActivity` directly, so the probe can
/// advance prerequisites/rewards without needing real kill credit or a higher
/// account status than the tester carries.
#[derive(Deserialize, Clone, Debug)]
struct TaskUpdateSpec {
    task_id: u32,
    activity_id: u32,
    #[serde(default = "default_task_count")]
    count: u32,
}

fn default_task_count() -> u32 {
    1
}

fn nms_key_value(key: &str) -> u32 {
    match key.to_ascii_lowercase().as_str() {
        "up" => 1,
        "down" => 2,
        "left" => 3,
        "right" => 4,
        "space" => 5,
        "enter" => 6,
        "escape" => 7,
        other => other
            .chars()
            .next()
            .map(|c| c.to_ascii_uppercase() as u32)
            .unwrap_or(0),
    }
}

/// Selector choice accepted by `task_select`.
#[derive(Deserialize, Clone, Debug)]
#[serde(untagged)]
enum TaskSelectSpec {
    /// 1-based position in the offered list.
    Index(u32),
    Named {
        #[serde(default)]
        index: Option<u32>,
        #[serde(default)]
        id: Option<u32>,
        #[serde(default)]
        title: Option<String>,
    },
}

/// `clear_cursor` argument.
#[derive(Deserialize, Clone, Debug)]
#[serde(untagged)]
enum ClearCursorSpec {
    All(bool),
    Keep {
        #[serde(default)]
        keep: Option<u32>,
    },
}

/// `stow_cursor` argument.
#[derive(Deserialize, Clone, Debug)]
#[serde(untagged)]
enum StowSpec {
    Count(u32),
    Options {
        #[serde(default = "default_stow_count")]
        count: u32,
        #[serde(default)]
        allow_worn: bool,
    },
}

fn default_stow_count() -> u32 {
    1
}

/// Client-authored kill so task/death credit behaves like a player kill.
#[derive(Deserialize, Clone, Debug)]
struct KillCreditSpec {
    /// `damage` (default) sends `#damage <amount>` with the client as
    /// attacker; `attack` holds autoattack until the target dies.
    #[serde(default = "default_kill_mode")]
    mode: String,
    /// Damage per `#damage` hit.
    #[serde(default = "default_kill_damage")]
    amount: u64,
    /// Maximum seconds to wait for the death packet.
    #[serde(default = "default_kill_timeout")]
    timeout_secs: u64,
    /// Loot the corpse immediately after the death. Empty NPC corpses decay in
    /// about a second when `NmsLootOffers` strips the loot table, so a separate
    /// step usually arrives too late.
    #[serde(default)]
    loot: bool,
}

fn default_kill_mode() -> String {
    "damage".to_string()
}

fn default_kill_damage() -> u64 {
    1_000_000_000
}

fn default_kill_timeout() -> u64 {
    20
}

/// One server death packet, kept for kill-credit assertions.
#[derive(Clone, Debug)]
struct DeathRecord {
    id: u32,
    killer_id: u32,
    /// EQEmu stores the dying mob's id here, not the new corpse entity id.
    corpse_field: u32,
    name: String,
}

fn default_handin_qty() -> u32 {
    1
}

fn default_listen() -> u64 {
    4
}

/// The server's cursor is a queue: every delivery claims slot 33.
fn is_cursor_slot(slot: &InventorySlot) -> bool {
    slot.kind == 0 && slot.slot == 33 && slot.bag.is_none() && slot.augment.is_none()
}

/// Scenario names and live spawn names differ in case, quest prefixes and
/// numeric suffixes.
fn normalize_name(name: &str) -> String {
    name.trim()
        .trim_start_matches('#')
        .split(['_', ' '])
        .filter(|part| !part.is_empty() && !part.chars().all(|c| c.is_ascii_digit()))
        .collect::<Vec<_>>()
        .join("_")
        .to_ascii_lowercase()
}

/// Death belonging to this kill: match the anchored/prompted name so another
/// entity dying in the zone cannot be mistaken for the target. Falls back to
/// the newest death when the spawn name is unknown.
fn pick_death(deaths: &[DeathRecord], start: usize, name: &str) -> Option<DeathRecord> {
    let deaths = deaths.get(start..)?;
    let needle = normalize_name(name);
    deaths
        .iter()
        .rev()
        .find(|death| {
            let death_name = normalize_name(&death.name);
            !death_name.is_empty()
                && (death_name.contains(&needle) || needle.contains(&death_name))
        })
        .cloned()
        .or_else(|| deaths.last().cloned())
}

/// Quest runtime diagnostics arrive as ordinary chat lines; the probe must not
/// report PASS when a script threw during the step.
fn script_error(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    line.contains("[QuestErrors]")
        || lower.contains("script error")
        || lower.contains("error loading module")
        || lower.contains("lua error")
        || lower.contains("perl runtime error")
}

/// CAuth retry budget: a single shot that races the zone's connect completion
/// leaves the client unauthorized for the rest of the session.
const MAX_CAUTH_TRIES: u32 = 10;
const CAUTH_RETRY: Duration = Duration::from_secs(2);

struct World {
    character: String,
    spawns: HashMap<u32, Spawn>,
    own: Option<u32>,
    /// True once a step has deliberately placed the character; until then the
    /// heartbeat must not push a position, or a zone-in point sitting on a zone
    /// line (e.g. Commonlands -> East Commonlands) bounces the character away.
    position_ready: bool,
    transcript: Vec<String>,
    /// Last class mask reported, so a zone re-push does not repeat the line.
    classes_reported: Option<Classes>,
    /// This zone's entry handshake finished (its 0x5ae2 arrived, so we sent
    /// OP_ClientReady). The zone processes packets from a still-connecting
    /// client against a different table that has no CAuth entry: answering
    /// 0x1338 before this flag is set is silently discarded and used to cost
    /// the whole session its authorization.
    zone_ready: bool,
    /// Bitmask answered most recently in this zone (0x1338 key 1 can change).
    auth_sent_bits: Option<Classes>,
    auth_tries: u32,
    auth_retry_at: Option<tokio::time::Instant>,
    auth_echo: bool,
    auth_key: u32,
    inventory: Vec<InventoryItem>,
    /// Cursor deliveries share one wire slot, so the server's cursor is a queue
    /// that this snapshot has to model separately: head first.
    cursor_items: std::collections::VecDeque<InventoryItem>,
    /// Items moved off the cursor by `stow_cursor`; the inventory snapshot can
    /// be overwritten by resync packets, so hand-ins consult this first.
    stowed: Vec<(u32, InventorySlot)>,
    respawn_options: Vec<(String, bool, u32)>,
    trade_ack: Option<(u32, u32)>,
    trade_finished: bool,
    trade_closed: bool,
    trade_cancelled: Option<u32>,
    ground_items: HashMap<u32, (String, Position)>,
    /// Corpse entity ids seen in the spawn stream (the death packet carries the
    /// dying mob's id, which the server no longer resolves).
    corpse_spawns: HashMap<u32, String>,
    corpses: Vec<u32>,
    deaths: Vec<DeathRecord>,
    loot_items: Vec<InventoryItem>,
    /// True once the server answered the last LootRequest.
    loot_open: bool,
    /// Most recent selector window and its offers.
    task_selector: Option<TaskSelector>,
    /// Server task description records, keyed by task id.
    task_descriptions: HashMap<u32, TaskDescription>,
    /// Task ids the server confirmed with OP_TaskDescription.
    accepted_tasks: Vec<u32>,
    /// Quest/script diagnostics captured this session.
    errors: Vec<String>,
    /// Diagnostics collected only for the current step.
    step_errors: Vec<String>,
    /// A `#gm off` we have not restored yet.
    gm_flag_off: bool,
    /// Headless model of the server's NMS window stream.
    nms: nms_probe::NmsState,
    /// Last NMS HELLO; resent on a 5 s heartbeat so a zone hop cannot leave
    /// the new zone process without capability.
    nms_hello_at: Option<tokio::time::Instant>,
}

impl World {
    fn note(&mut self, line: String) {
        if script_error(&line) {
            self.step_errors.push(line.clone());
            self.errors.push(line.clone());
        }
        println!("chat| {line}");
        self.transcript.push(line);
    }

    /// Merge one inventory item into the snapshot by slot identity (the server
    /// streams inventory in chunks; whole-replacement loses earlier chunks).
    /// Cursor deliveries are routed to the queue: every one of them claims the
    /// same wire slot, so a slot-keyed map would only ever hold the head.
    fn inventory_upsert(&mut self, item: InventoryItem) {
        if is_cursor_slot(&item.slot) {
            self.cursor_upsert(item);
            return;
        }
        // Trade-window slots are an offer, not owned inventory.
        if item.slot.kind == 3 {
            return;
        }
        match self
            .inventory
            .iter_mut()
            .find(|existing| existing.slot.kind == item.slot.kind
                && existing.slot.slot == item.slot.slot
                && existing.slot.bag == item.slot.bag)
        {
            Some(existing) => *existing = item,
            None => self.inventory.push(item),
        }
    }

    fn cursor_upsert(&mut self, item: InventoryItem) {
        if let Some(existing) = self
            .cursor_items
            .iter_mut()
            .find(|queued| queued.instance_id != 0 && queued.instance_id == item.instance_id)
        {
            *existing = item;
        } else if self.cursor_items.len() < 32 {
            self.cursor_items.push_back(item);
        }
    }

    fn inventory_remove(&mut self, slot: &InventorySlot) {
        if is_cursor_slot(slot) {
            self.cursor_items.pop_front();
            return;
        }
        self.inventory.retain(|item| &item.slot != slot);
    }

    fn inventory_take_slot(&mut self, slot: &InventorySlot) {
        if is_cursor_slot(slot) {
            self.cursor_items.pop_front();
            return;
        }
        if let Some(index) = self.inventory.iter().position(|item| &item.slot == slot) {
            self.inventory.remove(index);
        }
    }

    fn inventory_find(&self, id: u32) -> Option<InventoryItem> {
        self.inventory
            .iter()
            .find(|i| i.id == id)
            .or_else(|| self.cursor_items.iter().find(|i| i.id == id))
            .cloned()
    }

    /// Where a hand-in item id currently lives, consulting the snapshot, the
    /// items this session already stowed, and the cursor queue head.
    fn handin_source(&self, id: u32) -> Option<InventorySlot> {
        if let Some(item) = self.inventory.iter().find(|item| item.id == id) {
            return Some(item.slot.clone());
        }
        if let Some((_, slot)) = self.stowed.iter().find(|(stowed, _)| *stowed == id) {
            return Some(slot.clone());
        }
        if self.cursor_items.front().map(|item| item.id) == Some(id) {
            return Some(InventorySlot::CURSOR);
        }
        None
    }

    fn cursor_has(&self, id: u32) -> bool {
        self.cursor_items.iter().any(|item| item.id == id)
    }

    /// Move the cursor queue head into a free main slot and remember it.
    async fn stow_cursor_head(&mut self, zone: &mut ZoneClient, free: u16) -> anyhow::Result<bool> {
        let Some(head) = self.cursor_items.front().cloned() else {
            return Ok(false);
        };
        zone.command(Command::MoveItem {
            from: InventorySlot::CURSOR,
            to: InventorySlot::possessions(free),
            count: 0,
        })
        .await?;
        self.pump(zone, 1).await?;
        self.cursor_items.pop_front();
        let moved = InventoryItem {
            slot: InventorySlot::possessions(free),
            ..head.clone()
        };
        self.inventory_upsert(moved);
        self.stowed.retain(|(id, _)| *id != head.id);
        self.stowed.push((head.id, InventorySlot::possessions(free)));
        println!("stow| cursor item {} '{}' -> slot {free}", head.id, head.name);
        Ok(true)
    }

    /// Make `id` the cursor head by stowing unrelated deliveries ahead of it.
    /// The server only addresses the front of the cursor queue.
    async fn expose_cursor_item(
        &mut self,
        zone: &mut ZoneClient,
        id: u32,
    ) -> anyhow::Result<bool> {
        for _ in 0..40 {
            match self.cursor_items.front() {
                Some(head) if head.id == id => return Ok(true),
                Some(_) => {
                    let Some(free) = self.inventory_free_general() else {
                        return Ok(false);
                    };
                    self.stow_cursor_head(zone, free).await?;
                }
                None => {
                    self.pump(zone, 1).await?;
                    if self.cursor_items.is_empty() {
                        return Ok(false);
                    }
                }
            }
        }
        Ok(false)
    }

    /// Corpse entity the spawn stream announced for a dead mob. The death
    /// packet's corpse field is the dying mob's id, not the new corpse entity.
    fn corpse_spawn_for(&self, name: &str) -> Option<u32> {
        let needle = normalize_name(name);
        self.corpse_spawns
            .iter()
            .find(|(_, corpse)| normalize_name(corpse) == needle)
            .map(|(id, _)| *id)
            .or_else(|| {
                self.corpse_spawns
                    .iter()
                    .find(|(_, corpse)| {
                        let corpse = normalize_name(corpse);
                        corpse.contains(&needle) || needle.contains(&corpse)
                    })
                    .map(|(id, _)| *id)
            })
            .or_else(|| {
                // Only one corpse around: it is the intended target.
                (self.corpse_spawns.len() == 1)
                    .then(|| self.corpse_spawns.keys().next().copied())
                    .flatten()
            })
    }

    /// Corpse spawned by this kill: ignore corpses that already existed, so a
    /// repeated name (three copies of the same mob) cannot loot a stale one.
    fn corpse_spawn_for_new(&self, name: &str, known: &[u32]) -> Option<u32> {
        let needle = normalize_name(name);
        self.corpse_spawns
            .iter()
            .filter(|(id, _)| !known.contains(id))
            .find(|(_, corpse)| {
                let corpse = normalize_name(corpse);
                corpse == needle || corpse.contains(&needle) || needle.contains(&corpse)
            })
            .map(|(id, _)| *id)
    }

    /// Corpse id from the death record. EQEmu reuses the dying mob's id for
    /// the corpse (EntityList::AddCorpse(corpse, GetID())), and `#kill` with no
    /// client killer never creates one, so this is only a candidate to try.
    fn corpse_for_death(&self, name: &str) -> Option<u32> {
        let needle = normalize_name(name);
        self.deaths
            .iter()
            .rev()
            .find(|death| {
                let death_name = normalize_name(&death.name);
                !death_name.is_empty()
                    && (death_name.contains(&needle) || needle.contains(&death_name))
            })
            .map(|death| death.corpse_field)
            .filter(|id| *id != 0)
    }

    /// Wait for the corpse spawn, open it, loot every listed item, and close.
    async fn loot_corpse_entity(
        &mut self,
        zone: &mut ZoneClient,
        corpse: u32,
        label: &str,
    ) -> anyhow::Result<bool> {
        self.loot_open = false;
        self.loot_items.clear();
        for attempt in 0..6 {
            self.loot_open = false;
            let before = self.transcript.len();
            zone.command(Command::LootRequest(corpse)).await?;
            self.pump(zone, 2).await?;
            if self.loot_open {
                break;
            }
            // The server answers an unknown entity with a chat error and an
            // error packet; retry rather than reporting a pass on nothing.
            let text = self.transcript[before..].join("\n").to_ascii_lowercase();
            let unknown = text.contains("corpse not found") || text.contains("not a corpse");
            println!(
                "loot| {label}: corpse {corpse} did not open ({}, attempt {}/{})",
                if unknown {
                    "not resolvable yet"
                } else {
                    "server refused"
                },
                attempt + 1,
                6
            );
            self.pump(zone, 1).await?;
        }
        if !self.loot_open {
            println!("loot| {label}: server never opened corpse {corpse}");
            return Ok(false);
        }
        let Some(own_id) = self.own else {
            return Ok(false);
        };
        let slots: Vec<u16> = self
            .loot_items
            .iter()
            .filter(|item| item.id != 0)
            .map(|item| item.slot.slot)
            .collect();
        println!(
            "loot| {label}: opened corpse {corpse}, {} item(s) {:?}",
            slots.len(),
            slots
        );
        for slot in slots {
            zone.command(Command::LootItem {
                corpse_id: corpse,
                player_id: own_id,
                slot,
                auto_loot: true,
            })
            .await?;
            self.pump(zone, 2).await?;
        }
        zone.command(Command::EndLoot(corpse)).await?;
        self.pump(zone, 1).await?;
        self.loot_open = false;
        Ok(true)
    }

    fn inventory_free_general(&self) -> Option<u16> {
        self.inventory_free_slot(false)
    }

    /// Highest free possessions slot. GM inventory accepts worn placements, so
    /// scripts that only count worn/personal items can use a full inventory.
    fn inventory_free_slot(&self, allow_worn: bool) -> Option<u16> {
        let range = if allow_worn { 0..=32u16 } else { 23..=32u16 };
        range.rev().find(|slot| {
            !self.inventory.iter().any(|i| {
                i.slot.kind == 0 && i.slot.slot == *slot && i.slot.bag.is_none()
            })
        })
    }

    fn inventory_move(&mut self, from: InventorySlot, to: InventorySlot) {
        if let Some(index) = self.inventory.iter().position(|i| i.slot == from) {
            let mut item = self.inventory.remove(index);
            item.slot = to;
            self.inventory.push(item);
        }
    }

    /// Destroy whatever sits in the cursor queue (returned container contents,
    /// stale summons) so the next cursor move is deterministic.
    async fn clear_cursor(
        &mut self,
        zone: &mut ZoneClient,
        keep: Option<u32>,
    ) -> anyhow::Result<()> {
        // The tail keeps arriving for a few seconds after zone-in: require
        // several consecutive empty pumps before calling the queue drained.
        let mut empty_pumps = 0;
        for _ in 0..80 {
            self.pump(zone, 1).await?;
            let Some(head) = self.cursor_items.front().cloned() else {
                empty_pumps += 1;
                if empty_pumps >= 3 {
                    break;
                }
                continue;
            };
            empty_pumps = 0;
            if keep == Some(head.id) {
                // Protected item reached; leave it (and everything behind it).
                break;
            }
            let before = (head.id, head.instance_id, self.cursor_items.len());
            zone.command(Command::DeleteItem {
                slot: InventorySlot::CURSOR,
                count: 0,
            })
            .await?;
            self.pump(zone, 1).await?;
            let front = self
                .cursor_items
                .front()
                .map(|item| (item.id, item.instance_id));
            // Instance ids are often zero; a changed head means the server
            // removed the item even when the new head looks identical.
            if front == Some((before.0, before.1)) && self.cursor_items.len() >= before.2 {
                // Some key/lore items cannot be destroyed; move the head into a
                // free general slot so the queue can drain. Never use worn slots
                // here: a partial zone-in snapshot can make equipped gear look
                // free and displace it.
                match self.inventory_free_slot(false) {
                    Some(free) if self.stow_cursor_head(zone, free).await? => {
                        println!(
                            "cursor| server kept '{}' ({}); stowed it to slot {free}",
                            head.name, head.id
                        );
                        continue;
                    }
                    _ => {
                        println!(
                            "cursor| server kept '{}' ({}) on the cursor",
                            head.name, head.id
                        );
                        break;
                    }
                }
            }
            if front == Some((before.0, before.1)) {
                self.cursor_items.pop_front();
            }
            println!("cursor| destroyed '{}' ({})", head.name, head.id);
        }
        Ok(())
    }

    /// Combine inside a clicked world tradeskill container (static object).
    /// RoF2 addresses the container as type World (4), slot -1; ingredients go
    /// into its world slots (type 4, index 0..9) one unit per slot, because the
    /// server counts components per slot, not per stack.
    async fn craft_world(
        &mut self,
        zone: &mut ZoneClient,
        spec: &CraftSpec,
        object_name: &str,
    ) -> anyhow::Result<bool> {
        let needle = object_name.to_ascii_lowercase();
        let Some((drop_id, name, position)) = self
            .ground_items
            .iter()
            .find(|(_, (name, _))| name.to_ascii_lowercase().contains(&needle))
            .map(|(id, (name, pos))| (*id, name.clone(), *pos))
        else {
            println!(
                "craft| object '{object_name}' not found ({} ground items known)",
                self.ground_items.len()
            );
            return Ok(false);
        };
        let Some(own_id) = self.own else {
            anyhow::bail!("no own spawn");
        };
        if let Some(spawn) = self.spawns.get_mut(&own_id) {
            spawn.position = Position {
                x: position.x + 3.0,
                y: position.y,
                z: position.z,
                ..Default::default()
            };
        }
        if let Some(spawn) = self.spawns.get(&own_id) {
            zone.send_position(own_id, spawn.position).await?;
        }
        self.position_ready = true;
        self.pump(zone, 1).await?;
        zone.click_object(drop_id, own_id).await?;
        println!("craft| opened world container {drop_id} ('{name}')");
        self.pump(zone, 2).await?;

        // Empty the world container first: a failed combine leaves ingredients
        // saved in it, and those slots then break the next combine. Pop every
        // world slot to the cursor and destroy it.
        for index in 0..10u16 {
            let from = InventorySlot {
                kind: 4,
                slot: index,
                bag: None,
                augment: None,
            };
            zone.command(Command::MoveItem {
                from,
                to: InventorySlot::CURSOR,
                count: 0,
            })
            .await?;
            self.pump(zone, 1).await?;
        }
        // Emptying the container pushes its contents onto the cursor queue, and the
        // client only learns about moved items from item packets, so drain the
        // cursor blindly: a DeleteItem on an empty cursor is harmless.
        for _ in 0..20 {
            zone.command(Command::DeleteItem {
                slot: InventorySlot::CURSOR,
                count: 0,
            })
            .await?;
            self.pump(zone, 1).await?;
        }
        self.clear_cursor(zone, None).await?;

        let mut slot_index: u16 = 0;
        for pair in &spec.ingredients {
            let (id, count) = (pair[0], pair[1]);
            for _ in 0..count {
                // Always summon a fresh single unit so it lands on the cursor and
                // is the next item a cursor move will pick up.
                self.say_text(zone, &format!("#summonitem {id}")).await?;
                let mut summoned = None;
                for _ in 0..12 {
                    self.pump(zone, 1).await?;
                    if let Some(item) = self
                        .inventory
                        .iter()
                        .find(|i| i.id == id && i.slot.kind == 0 && i.slot.slot == 33)
                        .cloned()
                    {
                        summoned = Some(item);
                        break;
                    }
                }
                let Some(item) = summoned else {
                    anyhow::bail!("summoned item {id} never reached the cursor");
                };
                let to = InventorySlot {
                    kind: 4,
                    slot: slot_index,
                    bag: None,
                    augment: None,
                };
                zone.command(Command::MoveItem {
                    from: item.slot,
                    to,
                    count: 1,
                })
                .await?;
                self.pump(zone, 1).await?;
                self.inventory_move(item.slot, to);
                slot_index += 1;
            }
        }

        let start = self.transcript.len();
        zone.trade_skill_combine_world().await?;
        self.pump(zone, 4).await?;
        let lines: Vec<String> = self.transcript[start..].to_vec();
        let product_found = spec.product != 0 && self.inventory_find(spec.product).is_some();
        let credited = lines.iter().any(|l| l.contains("Favor of"));
        let built = lines.iter().any(|l| l.to_ascii_lowercase().contains("fashioned"));
        println!(
            "craft| product={} found={product_found} built={built} credited={credited}",
            spec.product
        );
        for line in lines.iter().take(8) {
            println!("craft| msg: {line}");
        }
        Ok(product_found || built || credited)
    }

    async fn say_text(&mut self, zone: &mut ZoneClient, text: &str) -> anyhow::Result<()> {
        zone.command(Command::Chat {
            channel: ChatChannel::Say,
            target: String::new(),
            text: text.to_string(),
            language: 0,
        })
        .await?;
        Ok(())
    }

    async fn summon_item(&mut self, zone: &mut ZoneClient, id: u32) -> anyhow::Result<InventoryItem> {
        self.say_text(zone, &format!("#summonitem {id}")).await?;
        for _ in 0..12 {
            self.pump(zone, 1).await?;
            if !self.cursor_has(id) {
                continue;
            }
            // The cursor is a queue; surface the summoned copy so the caller's
            // cursor move cannot pick up an older delivery.
            self.expose_cursor_item(zone, id).await?;
            if let Some(item) = self
                .cursor_items
                .front()
                .filter(|item| item.id == id)
                .cloned()
            {
                return Ok(item);
            }
        }
        // Servers that place summons directly in a bag never touch the cursor.
        if let Some(item) = self.inventory_find(id) {
            return Ok(item);
        }
        anyhow::bail!("summoned item {id} never appeared")
    }

    async fn stow_general(&mut self, zone: &mut ZoneClient, item: &InventoryItem) -> anyhow::Result<u16> {
        if item.slot.kind == 0
            && item.slot.bag.is_none()
            && (23..=32).contains(&item.slot.slot)
        {
            return Ok(item.slot.slot);
        }
        let Some(free) = self.inventory_free_general() else {
            anyhow::bail!("no free general inventory slot");
        };
        let to = InventorySlot::possessions(free);
        zone.command(Command::MoveItem {
            from: item.slot,
            to,
            count: 0,
        })
        .await?;
        self.pump(zone, 1).await?;
        self.inventory_move(item.slot, to);
        Ok(free)
    }

    async fn craft(&mut self, zone: &mut ZoneClient, spec: &CraftSpec) -> anyhow::Result<bool> {
        if let Some(object_name) = &spec.object {
            return self.craft_world(zone, spec, object_name).await;
        }
        let container_item = match self.inventory_find(spec.container) {
            Some(item) => item,
            None => self.summon_item(zone, spec.container).await?,
        };
        let container_slot = self.stow_general(zone, &container_item).await?;
        println!(
            "craft| container id={} in slot {}",
            spec.container, container_slot
        );

        let mut bag_index: u16 = 0;
        for pair in &spec.ingredients {
            let (id, count) = (pair[0], pair[1]);
            for _ in 0..count {
                let existing = self
                    .inventory_find(id)
                    .filter(|i| !(i.slot.slot == container_slot && i.slot.bag.is_none()));
                let item = match existing {
                    Some(item) => item,
                    None => self.summon_item(zone, id).await?,
                };
                let to = InventorySlot {
                    kind: 0,
                    slot: container_slot,
                    bag: Some(bag_index),
                    augment: None,
                };
                zone.command(Command::MoveItem {
                    from: item.slot,
                    to,
                    count: 0,
                })
                .await?;
                self.pump(zone, 1).await?;
                self.inventory_move(item.slot, to);
                bag_index += 1;
            }
        }

        let start = self.transcript.len();
        zone.trade_skill_combine(container_slot as i16).await?;
        self.pump(zone, 4).await?;
        let lines: Vec<String> = self.transcript[start..].to_vec();
        let product_found = spec.product != 0 && self.inventory_find(spec.product).is_some();
        let credited = lines.iter().any(|l| l.contains("Favor of"));
        let built = lines.iter().any(|l| l.to_ascii_lowercase().contains("fashioned"));
        println!(
            "craft| product={} found={product_found} built={built} credited={credited}",
            spec.product
        );
        for line in lines.iter().take(6) {
            println!("craft| msg: {line}");
        }
        Ok(product_found || built || credited)
    }

    /// Answer OP_ServerAuthStats (0x1338) with OP_CAuth (0x7777).
    ///
    /// The zone pushes 0x1338 while the client is still connecting, but it only
    /// dispatches OP_CAuth to `Handle_OP_CAuth` once the client is connected.
    /// So wait for this zone's entry handshake, then retry until the 0x7777 echo
    /// comes back: the server's authorization flag is set by one accepted
    /// packet, and losing the race used to leave the session unauthorized until
    /// the Bazaar exile timer fired.
    async fn maintain_client_auth(&mut self, zone: &mut ZoneClient) -> anyhow::Result<()> {
        if self.auth_echo || !self.zone_ready || zone.is_zoning() {
            return Ok(());
        }
        let Some(id) = self.own else {
            return Ok(());
        };
        // The zone pushes the mask; a multiclass character must echo all of
        // it, not the profile's single class bit.
        let bits = zone.classes();
        if bits.is_empty() {
            return Ok(());
        }
        if self.auth_tries >= MAX_CAUTH_TRIES {
            return Ok(());
        }
        let now = tokio::time::Instant::now();
        let due = self.auth_retry_at.map(|next| now >= next).unwrap_or(true);
        let bits_changed = self.auth_sent_bits != Some(bits);
        if !due && !bits_changed {
            return Ok(());
        }
        zone.send_client_auth(bits, id, self.auth_key).await?;
        self.auth_tries += 1;
        self.auth_sent_bits = Some(bits);
        self.auth_retry_at = Some(now + CAUTH_RETRY);
        println!(
            "cauth| sent try {}/{} (classes={bits} spawn={id})",
            self.auth_tries, MAX_CAUTH_TRIES
        );
        Ok(())
    }

    async fn pump(&mut self, zone: &mut ZoneClient, secs: u64) -> anyhow::Result<()> {
        self.pump_duration(zone, Duration::from_secs(secs)).await
    }

    /// Sub-second pump for short-lived windows (empty NPC corpses decay in
    /// about a second when NmsLootOffers strips the loot table).
    async fn pump_ms(&mut self, zone: &mut ZoneClient, ms: u64) -> anyhow::Result<()> {
        self.pump_duration(zone, Duration::from_millis(ms)).await
    }

    async fn pump_duration(
        &mut self,
        zone: &mut ZoneClient,
        duration: Duration,
    ) -> anyhow::Result<()> {
        let deadline = tokio::time::Instant::now() + duration;
        let mut heartbeat = tokio::time::interval(Duration::from_millis(700));
        loop {
            tokio::select! {
                _ = tokio::time::sleep_until(deadline) => break,
                _ = heartbeat.tick() => {
                    if self.nms_hello_at.map_or(true, |t| t.elapsed() >= Duration::from_secs(5)) {
                        zone.send_nms_hello().await?;
                        self.nms_hello_at = Some(tokio::time::Instant::now());
                    }
                    self.maintain_client_auth(zone).await?;
                    if self.position_ready
                        && let Some(id) = self.own
                        && let Some(spawn) = self.spawns.get(&id)
                    {
                        let position = spawn.position;
                        zone.send_position(id, position).await?;
                    }
                }
                event = zone.next_event() => match event? {
                    ZoneEvent::Spawn(spawn) => {
                        if spawn.name.eq_ignore_ascii_case(&self.character) {
                            self.own = Some(spawn.id);
                        }
                        if spawn.is_corpse {
                            // The corpse is a NEW entity id; OP_Death only names
                            // the dying mob's id. Loot must use this one.
                            println!(
                                "corpse| spawn {} '{}' at {:.0},{:.0},{:.0}",
                                spawn.id, spawn.name, spawn.position.x, spawn.position.y,
                                spawn.position.z
                            );
                            self.corpse_spawns.insert(spawn.id, spawn.name.clone());
                        }
                        self.spawns.insert(spawn.id, spawn);
                    }
                    ZoneEvent::Movement { id, position } => {
                        if let Some(spawn) = self.spawns.get_mut(&id) {
                            spawn.position = position;
                        }
                    }
                    ZoneEvent::Despawn(id) => {
                        self.spawns.remove(&id);
                    }
                    ZoneEvent::Gameplay(GameplayEvent::Chat(chat)) => {
                        self.note(format!("{}: {}", chat.sender, chat.text));
                    }
                    ZoneEvent::Gameplay(GameplayEvent::Message(message)) => {
                        let text = message
                            .text
                            .clone()
                            .unwrap_or_else(|| message.arguments.join(" "));
                        if !text.is_empty() {
                            self.note(format!("system: {text}"));
                        }
                    }
                    ZoneEvent::Gameplay(GameplayEvent::ZoneTransition { zone_id, instance_id }) => {
                        println!("zone transition -> zone {zone_id} instance {instance_id}");
                        self.spawns.clear();
                        self.inventory.clear();
                        self.cursor_items.clear();
                        self.stowed.clear();
                        self.corpse_spawns.clear();
                        self.corpses.clear();
                        self.loot_items.clear();
                        self.task_selector = None;
                        self.own = None;
                        self.position_ready = false;
                        // CAuth is a once-per-zone-in report; the new zone process
                        // re-pushes 0x1338 and must be answered again, after its
                        // own entry handshake.
                        self.zone_ready = false;
                        self.auth_sent_bits = None;
                        self.auth_tries = 0;
                        self.auth_retry_at = None;
                        self.auth_echo = false;
                        self.classes_reported = None;
                    }
                    ZoneEvent::Gameplay(GameplayEvent::Inventory(items)) => {
                        for item in items {
                            println!(
                                "inv| kind={} slot={} bag={:?} aug={:?} id={} {}",
                                item.slot.kind, item.slot.slot, item.slot.bag,
                                item.slot.augment, item.id, item.name
                            );
                            self.inventory_upsert(item);
                        }
                    }
                    ZoneEvent::Gameplay(GameplayEvent::Item {
                        packet_type, item, ..
                    }) => {
                        // 0x64 merchant stock, 0x66 loot, 0x67/0x69 inventory,
                        // 0x6a limbo/cursor delivery. Merchant and loot views are
                        // not owned items and must not enter the snapshot.
                        println!(
                            "item| type={packet_type:#x} kind={} slot={} bag={:?} id={} {}",
                            item.slot.kind, item.slot.slot, item.slot.bag, item.id, item.name
                        );
                        match packet_type {
                            0x66 => self.loot_items.push(item),
                            0x67 | 0x69 | 0x6a => self.inventory_upsert(item),
                            _ => {}
                        }
                    }
                    ZoneEvent::Gameplay(GameplayEvent::ItemMoved { from, to, .. }) => {
                        // EQEmu sends OP_MoveItem to clear a slot (to = DELETE);
                        // real moves are confirmed by item packets.
                        if to == InventorySlot::DELETE {
                            self.inventory_remove(&from);
                        }
                    }
                    ZoneEvent::Gameplay(GameplayEvent::ItemDeleted { from, count }) => {
                        if let Some(index) = self.inventory.iter().position(|item| item.slot == from)
                        {
                            if count == 0 || count >= self.inventory[index].count {
                                self.inventory_remove(&from);
                            } else {
                                self.inventory[index].count -= count;
                            }
                        }
                    }
                    ZoneEvent::Gameplay(GameplayEvent::ItemChargeUsed { from, .. }) => {
                        if let Some(index) = self
                            .cursor_items
                            .iter()
                            .position(|item| item.slot == from)
                        {
                            self.cursor_items.remove(index);
                        } else if let Some(index) =
                            self.inventory.iter().position(|item| item.slot == from)
                        {
                            if self.inventory[index].charges > -1 {
                                self.inventory[index].charges -= 1;
                            }
                        }
                    }
                    ZoneEvent::Gameplay(GameplayEvent::LootOpened { response, .. }) => {
                        // EQEmu LootResponse: 1/3 open normally; 0 someone else,
                        // 2 not at this time, 4 hostiles, 5 too far, 6 loot-all.
                        println!("loot| window response {response}");
                        // Keep an opened window open: NmsLootOffers can follow
                        // the Normal response with a LootAll (6) notice.
                        if matches!(response, 1 | 3) {
                            self.loot_open = true;
                        }
                    }
                    ZoneEvent::Gameplay(GameplayEvent::LootItemAcknowledged {
                        corpse_id,
                        slot,
                        rejected,
                        ..
                    }) => {
                        println!("loot| item corpse={corpse_id} slot={slot} rejected={rejected}");
                    }
                    ZoneEvent::Gameplay(GameplayEvent::LootComplete) => {
                        println!("loot| complete");
                        self.loot_open = false;
                    }
                    ZoneEvent::Gameplay(GameplayEvent::Tasks(event)) => match event {
                        TaskEvent::Selector(selector) => {
                            println!(
                                "task| selector: {} offer(s) from npc {} (shared={} type={})",
                                selector.offers.len(),
                                selector.giver_id,
                                selector.shared,
                                selector.task_type
                            );
                            for (index, offer) in selector.offers.iter().enumerate() {
                                println!(
                                    "task| offer {}: id={} title='{}' elements={} duration={}",
                                    index + 1,
                                    offer.task_id,
                                    offer.title,
                                    offer.element_count,
                                    offer.duration
                                );
                            }
                            self.task_selector = Some(selector);
                        }
                        TaskEvent::Description(description) => {
                            println!(
                                "task| description slot={} id={} type={} title='{}'",
                                description.slot,
                                description.task_id,
                                description.task_type,
                                description.title
                            );
                            // Keep repeated descriptions: a fresh accept after a
                            // cancel must still be observable by step code.
                            self.accepted_tasks.push(description.task_id);
                            self.task_descriptions
                                .insert(description.task_id, description);
                        }
                    },
                    ZoneEvent::Gameplay(GameplayEvent::Trade(TradeEvent::Acknowledged {
                        to_id,
                        from_id,
                    })) => {
                        self.trade_ack = Some((to_id, from_id));
                    }
                    ZoneEvent::Gameplay(GameplayEvent::Trade(TradeEvent::Finished)) => {
                        self.trade_finished = true;
                    }
                    ZoneEvent::Gameplay(GameplayEvent::Trade(TradeEvent::WindowClosed)) => {
                        self.trade_closed = true;
                    }
                    ZoneEvent::Gameplay(GameplayEvent::Trade(TradeEvent::Cancelled {
                        player_id,
                        ..
                    })) => {
                        // NPC cancels echo the NPC id in player_id.
                        self.trade_cancelled = Some(player_id);
                        println!("trade| cancelled by entity {player_id}");
                    }
                    ZoneEvent::GroundItem { drop_id, name, position } => {
                        self.ground_items.insert(drop_id, (name.clone(), position));
                        println!(
                            "ground| drop={drop_id} name='{name}' at {:.0},{:.0},{:.0}",
                            position.x, position.y, position.z
                        );
                    }
                    ZoneEvent::Other { opcode: 0x3bc2, .. } => {
                        println!("groundspawn| despawn/click-ack");
                    }
                    ZoneEvent::Gameplay(GameplayEvent::Death(death)) => {
                        let name = self
                            .spawns
                            .get(&death.id)
                            .map(|spawn| spawn.name.clone())
                            .unwrap_or_default();
                        self.corpses.push(death.corpse_id);
                        println!(
                            "kill| entity {} '{}' died, killer {}, corpse field {}",
                            death.id, name, death.killer_id, death.corpse_id
                        );
                        self.deaths.push(DeathRecord {
                            id: death.id,
                            killer_id: death.killer_id,
                            corpse_field: death.corpse_id,
                            name,
                        });
                    }
                    ZoneEvent::NmsData(data) => {
                        self.nms.handle(&data);
                    }
                    ZoneEvent::Ready => {
                        if !self.nms.hello_sent {
                            zone.send_nms_hello().await?;
                            self.nms.hello_sent = true;
                            println!("nms| hello sent");
                        }
                        // OP_ClientReady went out: the zone will mark this
                        // client connected, which is when CAuth starts to be
                        // dispatched. Give that a beat (one heartbeat) so the
                        // reply can never share a wire burst with ClientReady.
                        self.zone_ready = true;
                        self.auth_retry_at = Some(
                            tokio::time::Instant::now()
                                + Duration::from_millis(700),
                        );
                    }
                    ZoneEvent::AuthStats(_) => {
                        let classes = zone.classes();
                        if !classes.is_empty() && self.classes_reported != Some(classes) {
                            self.classes_reported = Some(classes);
                            println!(
                                "classes| {} ({}{})",
                                classes,
                                classes.count(),
                                if classes.is_multiclass() { " classes" } else { " class" }
                            );
                        }
                    }
                    ZoneEvent::Other { opcode: 0x7777, .. } if !self.auth_echo => {
                        self.auth_echo = true;
                        println!("cauth| server echo received — authorized");
                    }
                    ZoneEvent::Gameplay(GameplayEvent::Recovery(
                        openeq_net::death::DeathEvent::RespawnWindow(window),
                    )) => {
                        for option in &window.options {
                            println!(
                                "respawnwin| id={} zone={} label='{}' needs_rez={}",
                                option.id, option.zone_id, option.label,
                                option.requires_resurrection
                            );
                        }
                        self.respawn_options = window
                            .options
                            .iter()
                            .map(|o| (o.label.clone(), o.requires_resurrection, o.id))
                            .collect();
                    }
                    ZoneEvent::Gameplay(GameplayEvent::Recovery(
                        openeq_net::death::DeathEvent::ResurrectionOffer(offer),
                    )) => {
                        let spell = offer.spell_id();
                        zone.command(Command::Death(openeq_net::death::DeathCommand::AnswerResurrection {
                            offer,
                            accept: true,
                        }))
                        .await?;
                        println!("rez| resurrection offer accepted (spell {spell})");
                    }
                    ZoneEvent::Gameplay(GameplayEvent::Buffs { id, buffs, .. }) => {
                        for buff in buffs {
                            println!(
                                "buff| owner={id} slot={} spell={} ticks={} caster='{}'",
                                buff.slot, buff.spell_id, buff.ticks_remaining, buff.caster
                            );
                        }
                    }
                    ZoneEvent::Gameplay(GameplayEvent::BuffChanged { id, buff, removed }) => {
                        println!(
                            "buff| owner={id} slot={} spell={} removed={removed}",
                            buff.slot, buff.spell_id
                        );
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }

    fn find_npc(&self, name: &str) -> Option<(u32, Position)> {
        // Scenario anchors may be written either way: #Tunat and Tunat are the
        // same live spawn. Strip the quest prefix from the needle too, not just
        // from the spawn name, so both forms resolve.
        let needle = name.trim().trim_start_matches('#').to_ascii_lowercase();
        self.spawns
            .values()
            .find(|s| {
                s.npc
                    // Many zones carry #quest-boss prefixes and 000 suffixes;
                    // strip the prefix so scripted names match their live names.
                    && s.name.trim_start_matches('#').to_ascii_lowercase().starts_with(&needle)
            })
            .map(|s| (s.id, s.position))
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "openeq_net=info".into()),
        )
        .init();
    let mut args = std::env::args().skip(1);
    let mut config = None;
    let mut scenario = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--config" => config = args.next().map(PathBuf::from),
            "--scenario" => scenario = args.next().map(PathBuf::from),
            other => bail!("unknown argument {other}"),
        }
    }
    let config = ConnectionConfig::load(&config.context("--config is required")?)?;
    let scenario: Scenario = serde_json::from_str(
        &std::fs::read_to_string(&scenario.context("--scenario is required")?)?,
    )
    .context("invalid scenario")?;

    let mut zone = config.connect().await?;
    println!("connected; entering world as {}", config.character);
    // Shared XOR key for OP_CAuth; overridable via env without printing it.
    let auth_key = std::env::var("QUESTPROBE_AUTHKEY")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(352236586); // the shipped dinput8 add-on's constant
    let mut world = World {
        character: config.character.clone(),
        spawns: HashMap::new(),
        own: None,
        position_ready: false,
        transcript: Vec::new(),
        classes_reported: None,
        zone_ready: false,
        auth_sent_bits: None,
        auth_tries: 0,
        auth_retry_at: None,
        auth_echo: false,
        auth_key,
        inventory: Vec::new(),
        cursor_items: std::collections::VecDeque::new(),
        stowed: Vec::new(),
        respawn_options: Vec::new(),
        trade_ack: None,
        trade_finished: false,
        trade_closed: false,
        trade_cancelled: None,
        ground_items: HashMap::new(),
        corpse_spawns: HashMap::new(),
        corpses: Vec::new(),
        deaths: Vec::new(),
        loot_items: Vec::new(),
        loot_open: false,
        task_selector: None,
        task_descriptions: HashMap::new(),
        accepted_tasks: Vec::new(),
        errors: Vec::new(),
        step_errors: Vec::new(),
        gm_flag_off: false,
        nms: nms_probe::NmsState::default(),
        nms_hello_at: None,
    };
    world.pump(&mut zone, 4).await?;
    anyhow::ensure!(world.own.is_some(), "own spawn not found after settle");

    let mut failures = 0;
    for (index, step) in scenario.steps.iter().enumerate() {
        println!(
            "step {index}: npc '{}' say {:?} task_update {:?} expect {:?}",
            step.npc, step.say, step.task_update, step.expect
        );
        let start = world.transcript.len();
        world.step_errors.clear();
        let failures_at_step_start = failures;
        // After a zone transition the own spawn re-arrives with the new spawn stream.
        for _ in 0..12 {
            if world.own.is_some() {
                break;
            }
            world.pump(&mut zone, 1).await?;
        }
        let anchor = if step.npc.is_empty() {
            None
        } else {
            world.find_npc(&step.npc)
        };
        let click_target = anchor.map(|(id, _)| id);
        if let Some((npc_id, npc_position)) = anchor {
            // Teleport next to the NPC; this server accepts client-authoritative positions.
            if let Some(own) = world.own
                && let Some(spawn) = world.spawns.get_mut(&own)
            {
                spawn.position = Position {
                    x: npc_position.x + 4.0,
                    y: npc_position.y,
                    z: npc_position.z,
                    ..Default::default()
                };
            }
            if let Some(own) = world.own
                && let Some(spawn) = world.spawns.get(&own)
            {
                zone.send_position(own, spawn.position).await?;
            }
            world.position_ready = true;
            zone.target(npc_id).await?;
            world.pump(&mut zone, 1).await?;

            if let Some(secs) = step.attack {
                // Stand just south of the NPC and face north (EQ heading 0) so the
                // server's facing/LoS gate lets the swing through.
                if let Some(own) = world.own
                    && let Some(spawn) = world.spawns.get_mut(&own)
                {
                    spawn.position = Position {
                        x: npc_position.x,
                        y: npc_position.y - 4.0,
                        z: npc_position.z,
                        heading: 0.0,
                        ..Default::default()
                    };
                }
                if let Some(own) = world.own
                    && let Some(spawn) = world.spawns.get(&own)
                {
                    zone.send_position(own, spawn.position).await?;
                }
                world.position_ready = true;
                world.pump(&mut zone, 1).await?;
                zone.command(Command::AutoAttack(true)).await?;
                println!("attack| autoattack on for {secs}s");
                world.pump(&mut zone, u64::from(secs)).await?;
                zone.command(Command::AutoAttack(false)).await?;
                println!("attack| autoattack off");
            }
        } else if !step.npc.is_empty() {
            println!("FAIL step {index}: npc '{}' not found in zone", step.npc);
            let mut nearby: Vec<_> = world
                .spawns
                .values()
                .filter(|spawn| spawn.npc && !spawn.is_corpse)
                .map(|spawn| (spawn.name.clone(), spawn.id))
                .collect();
            nearby.sort();
            nearby.dedup();
            let names: Vec<String> = nearby
                .iter()
                .take(24)
                .map(|(name, id)| format!("{name}#{id}"))
                .collect();
            println!("npc| {} npc spawn(s) in zone: {}", nearby.len(), names.join(", "));
            failures += 1;
            continue;
        }

        if let Some(on) = step.gm_flag {
            let text = format!("#gm {}", if on { "on" } else { "off" });
            let before = world.transcript.len();
            world.say_text(&mut zone, &text).await?;
            world.pump(&mut zone, 2).await?;
            let reply = world.transcript[before..].join("\n").to_ascii_lowercase();
            if reply.contains("flagged as a gm") {
                world.gm_flag_off = !on;
                println!("gm| flag -> {on}");
            } else {
                println!("FAIL step {index}: '{text}' was not acknowledged");
                failures += 1;
            }
        }
        if step.refresh_status {
            let before = world.transcript.len();
            world.say_text(&mut zone, "#set gm_status").await?;
            world.pump(&mut zone, 2).await?;
            let reply = world.transcript[before..].join("\n").to_ascii_lowercase();
            if reply.contains("refreshed") {
                println!("status| zone admin refreshed from the account database");
            } else {
                println!(
                    "FAIL step {index}: '#set gm_status' could not refresh the zone admin \
                     (status gate still stale; world/zone need a status refresh)"
                );
                failures += 1;
            }
        }
        if step.save_state {
            if let Some(own) = world.own {
                let _ = zone.target(own).await;
            }
            let before = world.transcript.len();
            world.say_text(&mut zone, "#save").await?;
            world.pump(&mut zone, 2).await?;
            let reply = world.transcript[before..].join("\n").to_ascii_lowercase();
            if reply.contains("saved") {
                println!("save| character/task state saved through #save");
            } else {
                println!("FAIL step {index}: '#save' did not confirm a save");
                failures += 1;
            }
        }
        if let Some(claims) = &step.parcel_claim {
            match (world.own, click_target) {
                (Some(own_id), Some(merchant_id)) => {
                    println!(
                        "parcel| merchant entity {merchant_id}, claiming {} parcel(s)",
                        claims.len()
                    );
                    for claim in claims {
                        let before = world.transcript.len();
                        if let Err(error) = zone
                            .send_parcel_retrieve(merchant_id, own_id, claim.slot, claim.item_id)
                            .await
                        {
                            println!(
                                "FAIL step {index}: parcel slot {} item {} send failed: {error}",
                                claim.slot, claim.item_id
                            );
                            failures += 1;
                            continue;
                        }
                        world.pump(&mut zone, 2).await?;
                        let reply = world.transcript[before..].join(" | ");
                        if reply.is_empty() {
                            println!(
                                "parcel| slot {} item {} -> no chat line (claimed or ignored)",
                                claim.slot, claim.item_id
                            );
                        } else {
                            println!("parcel| slot {} item {} -> {reply}", claim.slot, claim.item_id);
                        }
                    }
                }
                _ => {
                    println!(
                        "FAIL step {index}: parcel_claim needs an `npc` anchor in the same zone"
                    );
                    failures += 1;
                }
            }
        }
        // A selector window is the NPC's answer to the offer line, so
        // offer+select can live in one step: say first, then accept. The later
        // say loop skips the phrases already sent.
        let mut say_sent = 0usize;
        if (step.task_select.is_some() || step.task_decline) && !step.say.is_empty() {
            for phrase in &step.say {
                world.say_text(&mut zone, phrase).await?;
                println!("say| {phrase}");
                world.pump(&mut zone, 2).await?;
            }
            say_sent = step.say.len();
        }
        if step.task_decline {
            match world.task_selector.clone() {
                Some(selector) => {
                    zone.command(Command::DeclineTask {
                        task_type: selector.task_type,
                        npc_entity_id: selector.giver_id,
                    })
                    .await?;
                    println!(
                        "task_decline| dismissed {} offer(s) from npc {}",
                        selector.offers.len(),
                        selector.giver_id
                    );
                    world.pump(&mut zone, 2).await?;
                    world.task_selector = None;
                }
                None => {
                    println!("FAIL step {index}: task_decline without a selector window");
                    failures += 1;
                }
            }
        }
        if let Some(spec) = &step.task_select {
            let Some(selector) = world.task_selector.clone() else {
                println!(
                    "FAIL step {index}: task_select without an OP_TaskSelectWindow \
                     (say the offer line in a previous step)"
                );
                failures += 1;
                continue;
            };
            let pick = match spec {
                TaskSelectSpec::Index(position) => (*position)
                    .checked_sub(1)
                    .map(|index| (index as usize, index as usize))
                    .filter(|(_, index)| *index < selector.offers.len()),
                TaskSelectSpec::Named { index, id, title } => {
                    if let Some(position) = index {
                        (*position)
                            .checked_sub(1)
                            .map(|index| (index as usize, index as usize))
                            .filter(|(_, index)| *index < selector.offers.len())
                    } else if let Some(id) = id {
                        selector
                            .offers
                            .iter()
                            .position(|offer| offer.task_id == *id)
                            .map(|index| (index, index))
                    } else if let Some(title) = title {
                        let needle = title.to_ascii_lowercase();
                        selector
                            .offers
                            .iter()
                            .position(|offer| {
                                offer.title.to_ascii_lowercase().contains(&needle)
                            })
                            .map(|index| (index, index))
                    } else {
                        None
                    }
                }
            };
            let Some((position, index)) = pick else {
                let offered: Vec<u32> = selector
                    .offers
                    .iter()
                    .map(|offer| offer.task_id)
                    .collect();
                println!(
                    "FAIL step {index}: task_select {spec:?} matches no offer ({offered:?})"
                );
                failures += 1;
                continue;
            };
            let offer = selector.offers[index].clone();
            let giver = selector.giver_id;
            // The accept is validated against the giver from the window and
            // its distance; stand next to it even if earlier steps moved away.
            if let Some(spawn) = world.spawns.get(&giver).cloned() {
                if let Some(own) = world.own
                    && let Some(own_spawn) = world.spawns.get_mut(&own)
                {
                    own_spawn.position = Position {
                        x: spawn.position.x + 4.0,
                        y: spawn.position.y,
                        z: spawn.position.z,
                        ..Default::default()
                    };
                }
                if let Some(own) = world.own
                    && let Some(own_spawn) = world.spawns.get(&own)
                {
                    zone.send_position(own, own_spawn.position).await?;
                }
                world.position_ready = true;
                world.pump(&mut zone, 1).await?;
            }
            let confirmed_before = world.accepted_tasks.len();
            if selector.shared {
                zone.command(Command::AcceptSharedTask {
                    npc_entity_id: giver,
                    task_id: offer.task_id,
                })
                .await?;
            } else {
                zone.command(Command::AcceptTask {
                    task_type: selector.task_type,
                    task_id: offer.task_id,
                    npc_entity_id: giver,
                })
                .await?;
            }
            println!(
                "task_select| offer {} id={} title='{}' from npc {} (shared={})",
                position + 1,
                offer.task_id,
                offer.title,
                giver,
                selector.shared
            );
            for _ in 0..8 {
                world.pump(&mut zone, 1).await?;
                if world.accepted_tasks.len() > confirmed_before {
                    break;
                }
            }
            if world.accepted_tasks.len() > confirmed_before {
                println!(
                    "task_select| server confirmed task {} (OP_TaskDescription)",
                    offer.task_id
                );
                world.task_selector = None;
            } else {
                println!(
                    "FAIL step {index}: task {} was not accepted (no OP_TaskDescription; \
                     check giver {} / distance / active-slot limits)",
                    offer.task_id, giver
                );
                failures += 1;
            }
        }
        if let Some(spec) = &step.kill_credit {
            let Some((npc_id, npc_position)) = anchor else {
                println!("FAIL step {index}: kill_credit requires an npc anchor");
                failures += 1;
                continue;
            };
            let deaths_before = world.deaths.len();
            let started = std::time::Instant::now();
            let mut died = false;
            if spec.mode == "attack" {
                // Stand south of the NPC and face north so the facing gate
                // accepts the swings, exactly like the `attack` step.
                if let Some(own) = world.own
                    && let Some(spawn) = world.spawns.get_mut(&own)
                {
                    spawn.position = Position {
                        x: npc_position.x,
                        y: npc_position.y - 4.0,
                        z: npc_position.z,
                        heading: 0.0,
                        ..Default::default()
                    };
                }
                if let Some(own) = world.own
                    && let Some(spawn) = world.spawns.get(&own)
                {
                    zone.send_position(own, spawn.position).await?;
                }
                world.position_ready = true;
                world.pump(&mut zone, 1).await?;
                let _ = zone.target(npc_id).await;
                zone.command(Command::AutoAttack(true)).await?;
                println!("kill_credit| autoattack until death (max {}s)", spec.timeout_secs);
                while started.elapsed().as_secs() < spec.timeout_secs {
                    world.pump_ms(&mut zone, 500).await?;
                    if world.deaths.len() > deaths_before {
                        died = true;
                        break;
                    }
                }
                zone.command(Command::AutoAttack(false)).await?;
            } else {
                let _ = zone.target(npc_id).await;
                println!(
                    "kill_credit| #damage {} until death (max {}s)",
                    spec.amount, spec.timeout_secs
                );
                while started.elapsed().as_secs() < spec.timeout_secs {
                    world
                        .say_text(&mut zone, &format!("#damage {}", spec.amount))
                        .await?;
                    // Short pumps so the loot request beats the ~1s empty-corpse
                    // decay after NmsLootOffers moves the loot table to offers.
                    world.pump_ms(&mut zone, 200).await?;
                    if world.deaths.len() > deaths_before {
                        died = true;
                        break;
                    }
                }
            }
            if !died {
                println!(
                    "FAIL step {index}: kill_credit '{}' did not die in {}s",
                    step.npc, spec.timeout_secs
                );
                failures += 1;
                continue;
            }
            let Some(death) = pick_death(&world.deaths, deaths_before, &step.npc) else {
                println!("FAIL step {index}: kill_credit '{}' produced no death", step.npc);
                failures += 1;
                continue;
            };
            match world.own {
                Some(own) if death.killer_id == own => println!(
                    "kill_credit| '{}' (entity {}) died with client killer {} — \
                     task/death credit path ran",
                    death.name, death.id, death.killer_id
                ),
                _ => {
                    println!(
                        "FAIL step {index}: '{}' died but killer was {} (no client credit; \
                         UpdateTaskActivityOnKill skipped)",
                        death.name, death.killer_id
                    );
                    failures += 1;
                }
            }
            if spec.loot {
                let corpse = world
                    .corpse_for_death(&death.name)
                    .or_else(|| (death.corpse_field != 0).then_some(death.corpse_field));
                match corpse {
                    Some(corpse) => {
                        match world
                            .loot_corpse_entity(&mut zone, corpse, &death.name)
                            .await
                        {
                            Ok(true) => println!("kill_credit| looted corpse {corpse}"),
                            Ok(false) => {
                                println!(
                                    "FAIL step {index}: kill_credit could not loot corpse {corpse}"
                                );
                                failures += 1;
                            }
                            Err(error) => {
                                println!("FAIL step {index}: kill_credit loot -> {error}");
                                failures += 1;
                            }
                        }
                    }
                    None => {
                        println!("FAIL step {index}: kill_credit found no corpse id");
                        failures += 1;
                    }
                }
            }
        }
        if let Some(name) = &step.loot_corpse {
            // Corpse spawns are not guaranteed: RoF2 clients learn about the
            // corpse via OP_BecomeCorpse and the entity id is reused, so the
            // death record is the primary candidate for a client kill.
            let mut corpse = world
                .corpse_spawn_for(name)
                .or_else(|| world.corpse_for_death(name));
            for _ in 0..10 {
                if corpse.is_some() {
                    break;
                }
                world.pump(&mut zone, 1).await?;
                corpse = world
                    .corpse_spawn_for(name)
                    .or_else(|| world.corpse_for_death(name));
            }
            match corpse {
                Some(corpse) => match world.loot_corpse_entity(&mut zone, corpse, name).await {
                    Ok(true) => println!("loot| looted corpse {corpse} ('{name}')"),
                    Ok(false) => {
                        println!("FAIL step {index}: loot_corpse '{name}' opened nothing");
                        failures += 1;
                    }
                    Err(error) => {
                        println!("FAIL step {index}: loot_corpse '{name}' -> {error}");
                        failures += 1;
                    }
                },
                None => {
                    println!(
                        "FAIL step {index}: loot_corpse '{name}' found no corpse spawn \
                         (known {:?})",
                        world.corpse_spawns
                    );
                    failures += 1;
                }
            }
        }
        if let Some(task_id) = step.task_accept {
            // Prefer the giver from the selector window: the server validates
            // against it, then falls back to the scenario anchor for legacy
            // hard-coded accepts.
            let (giver, task_type) = match world.task_selector.as_ref() {
                Some(selector) if selector.offers.iter().any(|o| o.task_id == task_id) => {
                    (selector.giver_id, selector.task_type)
                }
                Some(selector) => {
                    println!(
                        "FAIL step {index}: task_accept {task_id} was not offered by npc {} ({:?})",
                        selector.giver_id,
                        selector.offers.iter().map(|o| o.task_id).collect::<Vec<_>>()
                    );
                    failures += 1;
                    continue;
                }
                None => match click_target {
                    Some(npc_id) => (npc_id, 0),
                    None => {
                        println!("FAIL step {index}: task_accept requires an npc anchor or selector");
                        failures += 1;
                        continue;
                    }
                },
            };
            let confirmed_before = world.accepted_tasks.len();
            zone.command(Command::AcceptTask {
                task_type,
                task_id,
                npc_entity_id: giver,
            })
            .await?;
            println!("task_accept| {task_id} from npc {giver}");
            for _ in 0..8 {
                world.pump(&mut zone, 1).await?;
                if world.accepted_tasks.len() > confirmed_before {
                    break;
                }
            }
            if world.accepted_tasks.len() > confirmed_before {
                println!("task_accept| server confirmed task {task_id}");
            } else {
                println!(
                    "FAIL step {index}: task_accept {task_id} was not confirmed by the server"
                );
                failures += 1;
            }
        }
        if let Some(task_id) = step.shared_task_accept {
            let giver = world
                .task_selector
                .as_ref()
                .map(|selector| selector.giver_id)
                .filter(|giver| *giver != 0)
                .or(click_target);
            let Some(giver) = giver else {
                println!("FAIL step {index}: shared_task_accept requires an npc anchor or selector");
                failures += 1;
                continue;
            };
            let confirmed_before = world.accepted_tasks.len();
            zone.command(Command::AcceptSharedTask {
                npc_entity_id: giver,
                task_id,
            })
            .await?;
            println!("shared_task_accept| {task_id} from npc {giver}");
            for _ in 0..8 {
                world.pump(&mut zone, 1).await?;
                if world.accepted_tasks.len() > confirmed_before {
                    break;
                }
            }
            if world.accepted_tasks.len() > confirmed_before {
                println!("shared_task_accept| server confirmed task {task_id}");
            } else {
                println!(
                    "FAIL step {index}: shared_task_accept {task_id} was not confirmed by the server"
                );
                failures += 1;
            }
        }
        if let Some(spec) = &step.clear_cursor {
            match spec {
                ClearCursorSpec::All(false) => {}
                ClearCursorSpec::All(true) => world.clear_cursor(&mut zone, None).await?,
                ClearCursorSpec::Keep { keep } => {
                    world.clear_cursor(&mut zone, *keep).await?
                }
            }
        }
        if let Some(spec) = &step.stow_cursor {
            let (count, allow_worn) = match spec {
                StowSpec::Count(count) => (*count, false),
                StowSpec::Options { count, allow_worn } => (*count, *allow_worn),
            };
            for _ in 0..count {
                let Some(free_slot) = world.inventory_free_slot(allow_worn) else {
                    println!(
                        "stow| no free {} slot for the cursor queue",
                        if allow_worn { "possessions" } else { "general" }
                    );
                    break;
                };
                if !world.stow_cursor_head(&mut zone, free_slot).await? {
                    break;
                }
                // Resyncs can overwrite the destination slot; give the server's
                // item packets a beat before the next move.
                world.pump(&mut zone, 1).await?;
            }
        }
        if let Some(pattern) = &step.item_click {
            let needle = pattern.to_ascii_lowercase();
            let item = world
                .inventory
                .iter()
                .find(|i| i.name.to_ascii_lowercase().contains(&needle))
                .cloned();
            if let (Some(mut item), Some(target_id)) = (item, click_target) {
                if let Some(addr) = &step.item_click_slot
                    && addr.len() == 2
                {
                    item.slot = InventorySlot {
                        kind: 0,
                        slot: addr[0],
                        bag: Some(addr[1]),
                        augment: None,
                    };
                }
                match zone.item_click(item.slot, target_id).await {
                    Ok(()) => {
                        println!("item_click| {} -> target {target_id}", item.name);
                        world.pump(&mut zone, 2).await?;
                    }
                    Err(err) => {
                        println!("FAIL step {index}: item_click '{pattern}' -> {err}");
                        failures += 1;
                    }
                }
            } else {
                println!("FAIL step {index}: item_click needs item '{pattern}' and an npc anchor");
                failures += 1;
            }
        }
        if let Some(option_id) = step.respawn_id {
            zone.command(Command::Death(
                openeq_net::death::DeathCommand::SelectRespawn { option_id },
            ))
            .await?;
            println!("respawn| blind-selected option {option_id}");
        }
        if let Some(keyword) = &step.respawn {
            let needle = keyword.to_ascii_lowercase();
            let pick = world
                .respawn_options
                .iter()
                .find(|(label, needs_rez, _)| !*needs_rez && label.to_ascii_lowercase().contains(&needle));
            match pick {
                Some((_, _, id)) => {
                    zone.command(Command::Death(
                        openeq_net::death::DeathCommand::SelectRespawn { option_id: *id },
                    ))
                    .await?;
                    println!("respawn| selected option {id}");
                }
                None => {
                    println!(
                        "respawn| no option matching '{keyword}' in {:?}",
                        world.respawn_options
                    );
                }
            }
        }
        if let Some(pattern) = &step.delete_item {
            let needle = pattern.to_ascii_lowercase();
            let matches: Vec<InventoryItem> = world
                .inventory
                .iter()
                .filter(|item| item.name.to_ascii_lowercase().contains(&needle))
                .cloned()
                .collect();
            if matches.is_empty() {
                println!("item| no inventory match for '{pattern}'");
            }
            for item in &matches {
                zone.command(Command::DeleteItem {
                    slot: item.slot.clone(),
                    count: 1,
                })
                .await?;
                println!(
                    "item| deleted id={} {} from kind={} slot={} bag={:?}",
                    item.id, item.name, item.slot.kind, item.slot.slot, item.slot.bag
                );
            }
        }
        if let Some(spec) = &step.move_item {
            let from = InventorySlot {
                kind: spec.from_kind,
                slot: spec.from_slot,
                bag: spec.from_bag,
                augment: None,
            };
            // to_slot 0 = first free general slot (dynamic stow of cursor items).
            let to_slot = if spec.to_slot == 0 {
                match world.inventory_free_general() {
                    Some(slot) => slot,
                    None => {
                        println!("FAIL step {index}: no free general slot to stow into");
                        failures += 1;
                        continue;
                    }
                }
            } else {
                spec.to_slot
            };
            let to = InventorySlot {
                kind: spec.to_kind,
                slot: to_slot,
                bag: spec.to_bag,
                augment: None,
            };
            zone.command(Command::MoveItem { from, to, count: 0 }).await?;
            world.pump(&mut zone, 1).await?;
            world.inventory_move(from, to);
            println!(
                "move| slot {} bag {:?} -> slot {} bag {:?}",
                spec.from_slot, spec.from_bag, to_slot, spec.to_bag
            );
        }
        if let Some(spec) = &step.craft {
            match world.craft(&mut zone, spec).await {
                Ok(true) => {}
                Ok(false) => {
                    println!("FAIL step {index}: craft product {} not produced", spec.product);
                    failures += 1;
                }
                Err(error) => {
                    println!("FAIL step {index}: craft -> {error}");
                    failures += 1;
                }
            }
        }
        if step.list_objects {
            let objects: Vec<&Spawn> = world.spawns.values().filter(|s| !s.npc).collect();
            println!("objects| {} non-npc spawns", objects.len());
            for s in objects.iter().take(40) {
                println!(
                    "objects| id={} name='{}' last='{}' at {:.0},{:.0},{:.0}",
                    s.id, s.name, s.last_name, s.position.x, s.position.y, s.position.z
                );
            }
        }
        if let Some(kill_name) = &step.kill_loot {
            let deaths_before = world.deaths.len();
            let known_corpses: Vec<u32> = world.corpse_spawns.keys().copied().collect();
            // A GM #kill has no client killer: no corpse is built and task/death
            // credit never runs. Use a client-authored #damage kill, which keeps
            // the credit path and creates the corpse; fall back to #kill only for
            // damage-immune targets (where looting is impossible regardless).
            let mut died = false;
            for _ in 0..20 {
                world.say_text(&mut zone, "#damage 1000000000").await?;
                world.pump_ms(&mut zone, 200).await?;
                if world.deaths.len() > deaths_before {
                    died = true;
                    break;
                }
            }
            if !died {
                println!("kill_loot| target survived #damage; falling back to #kill (no corpse)");
                world.say_text(&mut zone, "#kill").await?;
                for _ in 0..10 {
                    world.pump_ms(&mut zone, 200).await?;
                    if world.deaths.len() > deaths_before {
                        died = true;
                        break;
                    }
                }
            }
            if !died {
                println!("FAIL step {index}: kill_loot '{kill_name}' produced no death");
                failures += 1;
                continue;
            }
            let Some(death) = pick_death(&world.deaths, deaths_before, kill_name) else {
                println!("FAIL step {index}: kill_loot '{kill_name}' produced no death");
                failures += 1;
                continue;
            };
            // RoF2 reuses the dying mob's id for the corpse (EntityList::AddCorpse)
            // and does not send a second spawn for it, so the death field is the
            // lootable entity. A separately announced corpse spawn wins if present.
            let Some(corpse) = world
                .corpse_spawn_for_new(&death.name, &known_corpses)
                .or_else(|| (death.corpse_field != 0).then_some(death.corpse_field))
            else {
                println!(
                    "FAIL step {index}: kill_loot '{kill_name}' produced no corpse \
                     (death field {}; known corpses {:?})",
                    death.corpse_field, world.corpse_spawns
                );
                failures += 1;
                continue;
            };
            match world.loot_corpse_entity(&mut zone, corpse, kill_name).await {
                Ok(true) => println!("kill| looted corpse {corpse} ('{}')", death.name),
                Ok(false) => {
                    println!(
                        "FAIL step {index}: kill_loot '{kill_name}' could not loot corpse {corpse}"
                    );
                    failures += 1;
                }
                Err(error) => {
                    println!("FAIL step {index}: kill_loot '{kill_name}' -> {error}");
                    failures += 1;
                }
            }
        }
        if let Some(needle) = &step.click_object {
            let n = needle.to_ascii_lowercase();
            let by_name = world
                .ground_items
                .iter()
                .find(|(_, (name, _))| name.to_ascii_lowercase().contains(&n))
                .map(|(id, (name, pos))| (*id, name.clone(), *pos));
            let target = match by_name {
                Some(t) => Some(t),
                None => {
                    // No name match: with a single ground item in the zone,
                    // clicking it is the intended action.
                    if world.ground_items.len() == 1 {
                        world
                            .ground_items
                            .iter()
                            .next()
                            .map(|(id, (name, pos))| (*id, name.clone(), *pos))
                    } else {
                        None
                    }
                }
            };
            match target {
                Some((drop_id, name, position)) => {
                    if let Some(own_id) = world.own {
                        // Stand next to it first so the pickup validates.
                        if let Some(spawn) = world.spawns.get_mut(&own_id) {
                            spawn.position = Position {
                                x: position.x + 3.0,
                                y: position.y,
                                z: position.z,
                                ..Default::default()
                            };
                        }
                        if let Some(spawn) = world.spawns.get(&own_id) {
                            zone.send_position(own_id, spawn.position).await?;
                        }
                        world.position_ready = true;
                        world.pump(&mut zone, 1).await?;
                        zone.click_object(drop_id, own_id).await?;
                        println!("object| clicked drop {drop_id} ('{name}')");
                        world.pump(&mut zone, 2).await?;
                    }
                }
                None => {
                    println!(
                        "FAIL step {index}: object '{needle}' not found ({} ground items known)",
                        world.ground_items.len()
                    );
                    failures += 1;
                    continue;
                }
            }
        }
        if let Some(requested) = &step.handin {
            use openeq_net::trade::TradeCommand;
            let Some(own_id) = world.own else {
                println!("FAIL step {index}: handin without own spawn id");
                failures += 1;
                continue;
            };
            let Some((npc_id, _)) = anchor else {
                println!("FAIL step {index}: handin requires an npc anchor");
                failures += 1;
                continue;
            };
            // A dirty cursor queue (leftover deliveries, refunds from earlier
            // trades) breaks the offer moves below: MoveItem source->cursor and
            // cursor->trade-slot both act on the FRONT of the queue, so the item
            // that lands in the trade window is not the one we moved (a hand-in
            // then fails with the wrong item ids).
            // A freshly summoned item may still be arriving on the cursor
            // queue; give the server's packets a moment before declaring it lost.
            for _ in 0..4 {
                let all_present = requested.iter().all(|entry| {
                    world.inventory.iter().any(|item| item.id == entry.id)
                        || world.cursor_has(entry.id)
                        || world.stowed.iter().any(|(id, _)| *id == entry.id)
                });
                if all_present {
                    break;
                }
                world.pump(&mut zone, 1).await?;
            }
            // Cursor deliveries share one slot, so only the head is
            // addressable; stow unrelated heads until a requested id surfaces.
            // If no requested id is queued, the queue is junk.
            let requested_on_cursor = requested.iter().any(|entry| world.cursor_has(entry.id));
            if requested_on_cursor {
                for entry in requested {
                    if !world.cursor_has(entry.id) {
                        continue;
                    }
                    if !world.expose_cursor_item(&mut zone, entry.id).await? {
                        println!(
                            "trade| requested item {} is queued on the cursor but never surfaced",
                            entry.id
                        );
                        continue;
                    }
                    // Move it off the queue so every later cursor move starts
                    // from an empty head. It stays reachable through `stowed`.
                    if let Some(free_slot) = world.inventory_free_general() {
                        world.stow_cursor_head(&mut zone, free_slot).await?;
                    }
                }
            } else {
                world.clear_cursor(&mut zone, None).await?;
            }
            zone.command(Command::Trade(TradeCommand::Request {
                to_id: npc_id,
                from_id: own_id,
            }))
            .await?;
            for _ in 0..10 {
                if world.trade_ack.is_some() {
                    break;
                }
                world.pump(&mut zone, 1).await?;
            }
            anyhow::ensure!(
                world.trade_ack.is_some(),
                "trade request to {npc_id} not acknowledged"
            );
            println!("trade| session with npc {npc_id} acknowledged");
            // Refunds/returns arrive on the cursor; a pre-occupied cursor eats
            // them. Stow any cursor item into a free main slot first.
            let cursor_head_requested = world
                .cursor_items
                .front()
                .map(|item| requested.iter().any(|entry| entry.id == item.id))
                .unwrap_or(false);
            if !cursor_head_requested {
                if let Some(free_slot) = world.inventory_free_general() {
                    world.stow_cursor_head(&mut zone, free_slot).await?;
                } else if !world.cursor_items.is_empty() {
                    anyhow::bail!("cursor occupied and no free main slot to stow");
                }
            }
            println!(
                "trade| inventory snapshot: {:?}",
                world.inventory.iter().map(|i| (i.id, i.slot.kind, i.slot.slot, i.slot.bag)).collect::<Vec<_>>()
            );
            let mut trade_slot: u16 = 0;
            for entry in requested {
                for _ in 0..entry.qty {
                    let mut from = world.handin_source(entry.id);
                    if from.is_none() {
                        // A summon/trade resync may still be in flight.
                        world.pump(&mut zone, 1).await?;
                        from = world.handin_source(entry.id);
                    }
                    let Some(from) = from else {
                        println!(
                            "FAIL step {index}: handin item {} not in inventory, stowed \
                             items or cursor queue",
                            entry.id
                        );
                        failures += 1;
                        break;
                    };
                    if from != InventorySlot::CURSOR {
                        // The cursor addresses only its head; an item staged
                        // behind another would be the wrong one offered.
                        while !world.cursor_items.is_empty() {
                            let Some(free) = world.inventory_free_general() else {
                                break;
                            };
                            world.stow_cursor_head(&mut zone, free).await?;
                        }
                        world.inventory_take_slot(&from);
                        world.stowed.retain(|(id, _)| *id != entry.id);
                        zone.command(Command::MoveItem {
                            from: from.clone(),
                            to: InventorySlot::CURSOR,
                            count: 0,
                        })
                        .await?;
                        world.pump(&mut zone, 1).await?;
                    }
                    zone.command(Command::MoveItem {
                        from: InventorySlot::CURSOR,
                        to: InventorySlot::trade(trade_slot),
                        count: 0,
                    })
                    .await?;
                    world.pump(&mut zone, 1).await?;
                    if world.cursor_items.front().map(|item| item.id) == Some(entry.id) {
                        world.cursor_items.pop_front();
                    }
                    println!("trade| offered {} into slot {trade_slot}", entry.id);
                    trade_slot += 1;
                    anyhow::ensure!(trade_slot <= 4, "NPC hand-ins consume only slots 0-3");
                }
            }
            zone.command(Command::Trade(TradeCommand::Accept { player_id: own_id }))
                .await?;
            for _ in 0..12 {
                if world.trade_finished && world.trade_closed {
                    break;
                }
                if world.trade_cancelled.is_some() {
                    break;
                }
                world.pump(&mut zone, 1).await?;
            }
            println!(
                "trade| handin done finished={} closed={} cancelled={:?}",
                world.trade_finished, world.trade_closed, world.trade_cancelled
            );
            world.trade_ack = None;
            world.trade_finished = false;
            world.trade_closed = false;
            world.trade_cancelled = None;
        }
        if let Some(position) = &step.teleport
            && let Some(own) = world.own
        {
            if let Some(spawn) = world.spawns.get_mut(&own) {
                spawn.position = Position {
                    x: position[0],
                    y: position[1],
                    z: position[2],
                    ..Default::default()
                };
            }
            if let Some(spawn) = world.spawns.get(&own) {
                zone.send_position(own, spawn.position).await?;
            }
            world.position_ready = true;
            world.pump(&mut zone, 2).await?;
        }
        if let Some(destination_zone_id) = step.zoneline {
            match zone.zone_point(destination_zone_id) {
                Some(point) => {
                    let position = world
                        .own
                        .and_then(|id| world.spawns.get(&id))
                        .map(|spawn| [spawn.position.x, spawn.position.y, spawn.position.z])
                        .unwrap_or([0.0, 0.0, 0.0]);
                    zone.command(Command::ZoneChange {
                        character: world.character.clone(),
                        zone_id: point.zone_id,
                        instance_id: point.instance_id,
                        position,
                        reason: 0,
                    })
                    .await?;
                    println!(
                        "zoneline| requesting zone {} (known exits {:?})",
                        point.zone_id,
                        zone.zone_point_destinations()
                    );
                    world.pump(&mut zone, 12).await?;
                }
                None => {
                    println!(
                        "FAIL step {index}: no zone point to zone {destination_zone_id} (known exits {:?})",
                        zone.zone_point_destinations()
                    );
                    failures += 1;
                    continue;
                }
            }
        }
        if step.self_target
            && let Some(own) = world.own
        {
            for _ in 0..10 {
                let result = zone.target(own).await;
                if result.is_ok() {
                    break;
                }
                world.pump(&mut zone, 1).await?;
            }
        }
        if !step.target_npc.is_empty() {
            let Some((npc_id, _)) = world.find_npc(&step.target_npc) else {
                println!(
                    "FAIL step {index}: target npc '{}' not found in zone",
                    step.target_npc
                );
                failures += 1;
                continue;
            };
            // A bind/zone handoff may still be in flight; let it finish first.
            for _ in 0..10 {
                let result = zone.target(npc_id).await;
                if result.is_ok() {
                    break;
                }
                world.pump(&mut zone, 1).await?;
            }
        }
        if let (Some(door_id), Some(position)) = (step.door, &step.door_pos)
            && let Some(own) = world.own
        {
            if let Some(spawn) = world.spawns.get_mut(&own) {
                spawn.position = Position {
                    x: position[0],
                    y: position[1],
                    z: position[2],
                    ..Default::default()
                };
            }
            if let Some(spawn) = world.spawns.get(&own) {
                zone.send_position(own, spawn.position).await?;
            }
            world.position_ready = true;
            world.pump(&mut zone, 1).await?;
            let before = world.transcript.len();
            zone.command(Command::ClickDoor {
                door_id,
                player_id: own,
            })
            .await?;
            println!("door| clicked {door_id}");
            world.pump(&mut zone, 2).await?;
            let reply = world.transcript[before..].join("\n").to_ascii_lowercase();
            if reply.contains("door commands") || reply.contains("#door edit") {
                if step.door_allow_gm {
                    println!(
                        "door| {door_id} opened the GM editor (allowed by door_allow_gm)"
                    );
                } else {
                    println!(
                        "FAIL step {index}: door {door_id} opened the GM '#door edit' window \
                         instead of the quest handler; run this step with gm_flag=false"
                    );
                    failures += 1;
                }
            }
        }
        if let Some(update) = &step.task_update {
            let text = format!(
                "#taskcredit {} {} {}",
                update.task_id, update.activity_id, update.count
            );
            zone.command(Command::Chat {
                channel: ChatChannel::Say,
                target: String::new(),
                text: text.clone(),
                language: 0,
            })
            .await?;
            println!("task_update| {text}");
            world.pump(&mut zone, 2).await?;
        }
        for phrase in step.say.iter().skip(say_sent) {
            zone.command(Command::Chat {
                channel: ChatChannel::Say,
                target: String::new(),
                text: phrase.clone(),
                language: 0,
            })
            .await?;
            println!("say| {phrase}");
            world.pump(&mut zone, 2).await?;
        }
        world.pump(&mut zone, step.listen_secs).await?;

        if let Some(needle) = &step.nms_wait {
            let mut found = world.nms.has(needle);
            for _ in 0..10 {
                if found {
                    break;
                }
                world.pump(&mut zone, 1).await?;
                found = world.nms.has(needle);
            }
            if found {
                println!("nms| window matched '{needle}'");
            } else {
                println!("FAIL step {index}: no NMS window matching '{needle}'");
                failures += 1;
            }
        }
        if let Some(key) = &step.nms_key {
            if let Some(id) = world.nms.window_id() {
                let value = nms_key_value(key);
                zone.send_nms_event(2, id, 0, value, "").await?;
                println!("nms| key {key} ({value}) -> window {id}");
                world.pump(&mut zone, 2).await?;
            } else {
                println!("FAIL step {index}: nms_key with no open window");
                failures += 1;
            }
        }
        if let Some(label) = &step.nms_click {
            if let Some((kind, action)) = world.nms.click_action(label) {
                if let Some(id) = world.nms.window_id() {
                    zone.send_nms_event(kind, id, action, 0, "").await?;
                    println!("nms| click {label} kind={kind} action={action} -> window {id}");
                    world.pump(&mut zone, 2).await?;
                }
            } else {
                println!("FAIL step {index}: no NMS button matching '{label}'");
                failures += 1;
            }
        }
        if let Some(action) = step.nms_action {
            if let Some(id) = world.nms.window_id() {
                let kind = step.nms_kind.unwrap_or(6);
                zone.send_nms_event(kind, id, action, 0, "").await?;
                println!("nms| action {action} kind={kind} -> window {id}");
                world.pump(&mut zone, 2).await?;
            } else {
                println!("FAIL step {index}: nms_action with no open window");
                failures += 1;
            }
        }
        if step.nms_dump {
            world.nms.dump();
        }
        if let Some(expect) = &step.nms_expect {
            let text = world.nms.text().join("\n").to_ascii_lowercase();
            if !text.contains(&expect.to_ascii_lowercase()) {
                println!("FAIL step {index}: NMS text missing '{expect}'");
                failures += 1;
            } else {
                println!("nms| text matched '{expect}'");
            }
        }

        let captured: String = world.transcript[start..].join("\n").to_ascii_lowercase();
        let missing: Vec<&String> = step
            .expect
            .iter()
            .filter(|e| !captured.contains(&e.to_ascii_lowercase()))
            .collect();
        // Hard failures increment `failures` mid-step; report the step once
        // and never print PASS after one of them.
        let hard_failure = failures > failures_at_step_start;
        let mut failed = hard_failure;
        if !world.step_errors.is_empty() {
            for error in &world.step_errors {
                println!("error| {error}");
            }
            if step.allow_errors {
                println!(
                    "warn| step {index}: {} quest script diagnostic(s) captured (allowed)",
                    world.step_errors.len()
                );
            } else {
                println!(
                    "FAIL step {index}: {} quest script error(s) captured in chat",
                    world.step_errors.len()
                );
                failed = true;
            }
        }
        if !missing.is_empty() {
            println!("FAIL step {index}: missing expectations {missing:?}");
            failed = true;
        }
        if hard_failure {
            println!("FAIL step {index}: one or more actions failed");
        }
        if failed {
            if !hard_failure {
                failures += 1;
            }
        } else {
            println!("PASS step {index}");
        }
    }
    if !world.errors.is_empty() {
        println!(
            "errors| {} quest diagnostic line(s) captured this session:",
            world.errors.len()
        );
        for line in world.errors.iter().take(40) {
            println!("errors| {line}");
        }
    }
    // Never leave the tester de-GM'd, even when a step failed mid-scenario.
    if world.gm_flag_off {
        let _ = world.say_text(&mut zone, "#gm on").await;
        let _ = world.pump(&mut zone, 2).await;
        println!("gm| restored the GM flag before logout");
        world.gm_flag_off = false;
    }
    // Task/activity state is durable only after Client::Save. Ask for one
    // explicitly so a scenario can end on a fresh accept/credit instead of
    // depending on disconnect timing, then wait for the server to close the
    // session and destroy the client (the destructor saves again).
    if let Some(own) = world.own {
        let _ = zone.target(own).await;
    }
    let _ = world.say_text(&mut zone, "#save").await;
    let _ = world.pump(&mut zone, 2).await;
    // Bound the confirmation wait: a server that does not close promptly must
    // not add its full 20-second roster timeout to every scenario.
    match tokio::time::timeout(Duration::from_secs(8), zone.logout_for_roster()).await {
        Ok(Ok(())) => println!("logout| server closed the session after a clean save"),
        Ok(Err(error)) => println!("logout| graceful logout did not confirm: {error}"),
        Err(_) => println!("logout| server did not close within 8s; exiting after the save"),
    }
    // Give the zone loop a beat to reap the client and persist task state.
    tokio::time::sleep(Duration::from_secs(2)).await;
    anyhow::ensure!(world.auth_echo, "client auth (OP_CAuth) was not acknowledged");
    anyhow::ensure!(failures == 0, "{failures} scenario step(s) failed");
    println!("ALL PASS");
    Ok(())
}

#[cfg(test)]
mod probe_tests {
    use super::*;

    #[test]
    fn task_select_accepts_index_id_and_title_shapes() {
        let bare: TaskSelectSpec = serde_json::from_str("2").unwrap();
        assert!(matches!(bare, TaskSelectSpec::Index(2)));
        let by_id: TaskSelectSpec = serde_json::from_str(r#"{"id": 920280}"#).unwrap();
        match by_id {
            TaskSelectSpec::Named { id, .. } => assert_eq!(id, Some(920280)),
            TaskSelectSpec::Index(value) => panic!("parsed as index {value}"),
        }
        let by_title: TaskSelectSpec =
            serde_json::from_str(r#"{"title": "Misty"}"#).unwrap();
        match by_title {
            TaskSelectSpec::Named { title, .. } => {
                assert_eq!(title.as_deref(), Some("Misty"))
            }
            TaskSelectSpec::Index(value) => panic!("parsed as index {value}"),
        }
        // An object with no selector fields parses but matches nothing; the
        // step reports that at run time.
        assert!(matches!(
            serde_json::from_str::<TaskSelectSpec>("{}").unwrap(),
            TaskSelectSpec::Named {
                index: None,
                id: None,
                title: None
            }
        ));
    }

    #[test]
    fn scenario_names_match_live_spawn_names() {
        assert_eq!(normalize_name("#Misty_Blackfoot"), "misty_blackfoot");
        assert_eq!(normalize_name("Misty Blackfoot 000"), "misty_blackfoot");
        assert_eq!(normalize_name(" a_pile_of_bones "), "a_pile_of_bones");
    }

    #[test]
    fn quest_runtime_errors_are_recognized_in_chat() {
        assert!(script_error(
            "[QuestErrors] [AddError] Script Error | Package [qst_npc_1] Event [EVENT_SAY]"
        ));
        assert!(script_error("Error loading module 'lua/foo.lua'"));
        assert!(script_error("Lua Error: attempt to call a nil value"));
        assert!(!script_error("You are not assigned to the raid beyond this entrance"));
        assert!(!script_error("Summoned item 88006 into slot 33 for yourself."));
    }

    fn death(id: u32, name: &str) -> DeathRecord {
        DeathRecord {
            id,
            killer_id: 0,
            corpse_field: id,
            name: name.to_string(),
        }
    }

    #[test]
    fn death_selection_prefers_the_killed_name() {
        let deaths = [death(1, "a pile of bones"), death(2, "Misty Blackfoot 000")];
        assert_eq!(
            pick_death(&deaths, 0, "Misty_Blackfoot").map(|d| d.id),
            Some(2)
        );
        // Nothing matches the prompt: the newest death is still reported.
        assert_eq!(pick_death(&deaths, 1, "unrelated").map(|d| d.id), Some(2));
        assert!(pick_death(&deaths, 2, "unrelated").is_none());
    }

    #[test]
    fn cursor_slot_is_recognized_without_treating_bags_as_cursor() {
        assert!(is_cursor_slot(&InventorySlot::CURSOR));
        assert!(!is_cursor_slot(&InventorySlot::possessions(32)));
        assert!(!is_cursor_slot(&InventorySlot::possessions(33).in_bag(0)));
    }
}

