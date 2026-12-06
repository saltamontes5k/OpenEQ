//! Headless quest/progression probe: teleport to a named NPC, say phrases, capture the
//! dialogue transcript, and assert expected substrings per step. Exit 0 only if all pass.
use anyhow::{bail, Context};
use openeq_net::{
    gameplay::{ChatChannel, Command, GameplayEvent},
    inventory::{InventoryItem, InventorySlot},
    session::ConnectionConfig,
    trade::TradeEvent,
    zone::{Position, Spawn, ZoneClient, ZoneEvent},
};
use serde::Deserialize;
use std::{collections::HashMap, path::PathBuf, time::Duration};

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
    /// Destroy the whole cursor queue. Login deliveries and earlier refunds
    /// queue items on the cursor; a single-slot cursor assumption then moves
    /// the wrong item, so clear it before any summon/stow/hand-in sequence.
    #[serde(default)]
    clear_cursor: bool,
    /// Move `n` items from the front of the cursor queue into free main slots.
    #[serde(default)]
    stow_cursor: Option<u32>,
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
    /// Accept a task just offered by the anchored NPC (shared tasks need the
    /// real OP_AcceptNewTask packet, which the headless client cannot click).
    #[serde(default)]
    task_accept: Option<u32>,
    /// Accept a shared task via OP_SharedTaskAcceptNew (0x6646).
    #[serde(default)]
    shared_task_accept: Option<u32>,
    #[serde(default)]
    say: Vec<String>,
    #[serde(default)]
    expect: Vec<String>,
    #[serde(default = "default_listen")]
    listen_secs: u64,
}

#[derive(Deserialize, Clone, Debug)]
struct MoveSpec {
    from_slot: u16,
    #[serde(default)]
    from_bag: Option<u16>,
    to_slot: u16,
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

fn default_handin_qty() -> u32 {
    1
}

fn default_listen() -> u64 {
    4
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
    classes_bits: Option<u32>,
    /// This zone's entry handshake finished (its 0x5ae2 arrived, so we sent
    /// OP_ClientReady). The zone processes packets from a still-connecting
    /// client against a different table that has no CAuth entry: answering
    /// 0x1338 before this flag is set is silently discarded and used to cost
    /// the whole session its authorization.
    zone_ready: bool,
    /// Bitmask answered most recently in this zone (0x1338 key 1 can change).
    auth_sent_bits: Option<u32>,
    auth_tries: u32,
    auth_retry_at: Option<tokio::time::Instant>,
    auth_echo: bool,
    auth_key: u32,
    inventory: Vec<InventoryItem>,
    /// Items moved off the cursor by `stow_cursor`; the inventory snapshot can
    /// be overwritten by resync packets, so hand-ins consult this first.
    stowed: Vec<(u32, InventorySlot)>,
    respawn_options: Vec<(String, bool, u32)>,
    trade_ack: Option<(u32, u32)>,
    trade_finished: bool,
    trade_closed: bool,
    trade_cancelled: Option<u32>,
    ground_items: HashMap<u32, (String, Position)>,
    corpses: Vec<u32>,
    loot_items: Vec<InventoryItem>,
}

impl World {
    fn note(&mut self, line: String) {
        println!("chat| {line}");
        self.transcript.push(line);
    }

    /// Merge one inventory item into the snapshot by slot identity (the server
    /// streams inventory in chunks; whole-replacement loses earlier chunks).
    fn inventory_upsert(&mut self, item: InventoryItem) {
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

    fn inventory_find(&self, id: u32) -> Option<InventoryItem> {
        self.inventory.iter().find(|i| i.id == id).cloned()
    }

    fn inventory_free_general(&self) -> Option<u16> {
        (23..=32u16).find(|slot| {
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
    async fn clear_cursor(&mut self, zone: &mut ZoneClient) -> anyhow::Result<()> {
        // The server's cursor is a QUEUE and it delivers one Item packet per
        // queued item, but every delivery carries the same cursor slot, so the
        // snapshot only ever shows the head. The tail keeps arriving for a few
        // seconds after zone-in: require several consecutive empty pumps before
        // calling the queue drained, otherwise the leftovers repopulate it.
        let mut empty_pumps = 0;
        for _ in 0..80 {
            self.pump(zone, 1).await?;
            let Some(item) = self
                .inventory
                .iter()
                .find(|i| i.slot.kind == 0 && i.slot.slot == 33)
                .cloned()
            else {
                empty_pumps += 1;
                if empty_pumps >= 3 {
                    break;
                }
                continue;
            };
            empty_pumps = 0;
            zone.command(Command::DeleteItem {
                slot: InventorySlot::CURSOR,
                count: 0,
            })
            .await?;
            self.pump(zone, 1).await?;
            self.inventory_take(item.id);
            println!("cursor| destroyed '{}' ({})", item.name, item.id);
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
        self.clear_cursor(zone).await?;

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
            if let Some(item) = self.inventory_find(id) {
                return Ok(item);
            }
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

    fn inventory_take(&mut self, id: u32) -> Option<InventorySlot> {
        let found = self
            .inventory
            .iter()
            .position(|i| i.id == id && i.slot.kind == 0)?;
        Some(self.inventory.remove(found).slot)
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
        let (Some(id), Some(bits)) = (self.own, self.classes_bits) else {
            return Ok(());
        };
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
            "cauth| sent try {}/{} (classes_bits={bits} spawn={id})",
            self.auth_tries, MAX_CAUTH_TRIES
        );
        Ok(())
    }

    async fn pump(&mut self, zone: &mut ZoneClient, secs: u64) -> anyhow::Result<()> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(secs);
        let mut heartbeat = tokio::time::interval(Duration::from_millis(700));
        loop {
            tokio::select! {
                _ = tokio::time::sleep_until(deadline) => break,
                _ = heartbeat.tick() => {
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
                        self.classes_bits = None;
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
                        // 0x6a = limbo/cursor delivery (returns, rewards, refunds).
                        println!(
                            "item| type={packet_type:#x} kind={} slot={} bag={:?} id={} {}",
                            item.slot.kind, item.slot.slot, item.slot.bag, item.id, item.name
                        );
                        self.inventory_upsert(item);
                    }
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
                        self.corpses.push(death.corpse_id);
                        println!(
                            "kill| entity {} died, corpse {}",
                            death.id, death.corpse_id
                        );
                    }
                    ZoneEvent::Ready => {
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
                    ZoneEvent::AuthStats(stats) => {
                        if let Some(&(_, bits)) = stats.iter().find(|(key, _)| *key == 1) {
                            self.classes_bits = Some(bits as u32);
                            println!("cauth| server bitmask {bits}");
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
        let needle = name.to_ascii_lowercase();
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
        classes_bits: None,
        zone_ready: false,
        auth_sent_bits: None,
        auth_tries: 0,
        auth_retry_at: None,
        auth_echo: false,
        auth_key,
        inventory: Vec::new(),
        stowed: Vec::new(),
        respawn_options: Vec::new(),
        trade_ack: None,
        trade_finished: false,
        trade_closed: false,
        trade_cancelled: None,
        ground_items: HashMap::new(),
        corpses: Vec::new(),
        loot_items: Vec::new(),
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
            failures += 1;
            continue;
        }
        if let Some(task_id) = step.task_accept {
            if let Some(npc_id) = click_target {
                zone.command(Command::AcceptTask {
                    task_type: 0,
                    task_id,
                    npc_entity_id: npc_id,
                })
                .await?;
                println!("task_accept| {task_id} from npc {npc_id}");
                world.pump(&mut zone, 3).await?;
            } else {
                println!("FAIL step {index}: task_accept requires an npc anchor");
                failures += 1;
            }
        }
        if let Some(task_id) = step.shared_task_accept {
            if let Some(npc_id) = click_target {
                zone.command(Command::AcceptSharedTask {
                    npc_entity_id: npc_id,
                    task_id,
                })
                .await?;
                println!("shared_task_accept| {task_id} from npc {npc_id}");
                world.pump(&mut zone, 3).await?;
            } else {
                println!("FAIL step {index}: shared_task_accept requires an npc anchor");
                failures += 1;
            }
        }
        if step.clear_cursor {
            world.clear_cursor(&mut zone).await?;
        }
        if let Some(count) = step.stow_cursor {
            for _ in 0..count {
                let cursor = world
                    .inventory
                    .iter()
                    .find(|item| item.slot.kind == 0 && item.slot.slot == 33 && item.slot.bag.is_none())
                    .cloned();
                let Some(item) = cursor else { break };
                let free = (0..32u16).rev().find(|slot| {
                    !world.inventory.iter().any(|other| {
                        other.slot.kind == 0 && other.slot.slot == *slot && other.slot.bag.is_none()
                    })
                });
                let Some(free_slot) = free else {
                    println!("stow| no free main slot for cursor item {}", item.id);
                    break;
                };
                zone.command(Command::MoveItem {
                    from: item.slot.clone(),
                    to: InventorySlot::possessions(free_slot),
                    count: 0,
                })
                .await?;
                world.pump(&mut zone, 2).await?;
                world.stowed.retain(|(id, _)| *id != item.id);
                world.stowed.push((item.id, InventorySlot::possessions(free_slot)));
                println!("stow| cursor item {} -> slot {free_slot}", item.id);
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
                kind: 0,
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
                kind: 0,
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
            let corpses_before = world.corpses.len();
            // Anchor handles positioning+targeting; then kill via GM command.
            zone.command(Command::Chat {
                channel: ChatChannel::Say,
                target: String::new(),
                text: "#kill".into(),
                language: 0,
            })
            .await?;
            for _ in 0..8 {
                if world.corpses.len() > corpses_before {
                    break;
                }
                world.pump(&mut zone, 1).await?;
            }
            // The death packet can arrive before the server finishes creating the
            // corpse. Give it a moment to become lootable before opening the window.
            world.pump(&mut zone, 2).await?;
            let corpse = world.corpses.get(corpses_before).copied();
            match corpse {
                Some(corpse) => {
                    zone.command(Command::LootRequest(corpse)).await?;
                    world.pump(&mut zone, 2).await?;
                    if let Some(own_id) = world.own {
                        let loot_slot = world
                            .loot_items
                            .iter()
                            .find(|i| i.id != 0)
                            .map(|i| i.slot.slot)
                            .unwrap_or(0);
                        zone.command(Command::LootItem {
                            corpse_id: corpse,
                            player_id: own_id,
                            slot: loot_slot,
                            auto_loot: true,
                        })
                        .await?;
                        world.pump(&mut zone, 2).await?;
                    }
                    zone.command(Command::EndLoot(corpse)).await?;
                    world.pump(&mut zone, 1).await?;
                    println!("kill| looted corpse {corpse}");
                }
                None => {
                    println!("FAIL step {index}: kill_loot '{kill_name}' produced no corpse");
                    failures += 1;
                    continue;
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
            // then fails with the wrong item ids). Empty the queue first.
            // Keep requested items that arrived as cursor deliveries (e.g. decaying
            // quest tokens); clear only unrelated cursor junk. The stow block below
            // moves the kept item into a normal slot before the offer.
            let requested_on_cursor = requested.iter().any(|entry| {
                world.inventory.iter().any(|item| {
                    item.slot.kind == 0 && item.slot.slot == 33 && item.id == entry.id
                })
            });
            if !requested_on_cursor {
                world.clear_cursor(&mut zone).await?;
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
            let requested_stowed = requested.iter().any(|entry| {
                world.stowed.iter().any(|(id, _)| *id == entry.id)
            });
            if !requested_stowed && let Some(cursor_item) = world
                .inventory
                .iter()
                .find(|i| i.slot.kind == 0 && i.slot.slot == 33 && i.slot.bag.is_none())
                .cloned()
            {
                let free = (22..32u16).find(|s| {
                    !world
                        .inventory
                        .iter()
                        .any(|i| i.slot.kind == 0 && i.slot.slot == *s && i.slot.bag.is_none())
                });
                match free {
                    Some(free_slot) => {
                        zone.command(Command::MoveItem {
                            from: cursor_item.slot.clone(),
                            to: InventorySlot::possessions(free_slot),
                            count: 0,
                        })
                        .await?;
                        println!(
                            "trade| stowed cursor item {} into slot {free_slot}",
                            cursor_item.id
                        );
                        world.inventory_upsert(InventoryItem {
                            slot: InventorySlot::possessions(free_slot),
                            ..cursor_item
                        });
                    }
                    None => anyhow::bail!("cursor occupied and no free main slot to stow"),
                }
            }
            println!(
                "trade| inventory snapshot: {:?}",
                world.inventory.iter().map(|i| (i.id, i.slot.kind, i.slot.slot, i.slot.bag)).collect::<Vec<_>>()
            );
            let mut trade_slot: u16 = 0;
            for entry in requested {
                for _ in 0..entry.qty {
                    let from = world.inventory_take(entry.id).or_else(|| {
                        world
                            .stowed
                            .iter()
                            .position(|(id, _)| *id == entry.id)
                            .map(|index| world.stowed.remove(index).1)
                    });
                    let Some(from) = from else {
                        println!(
                            "FAIL step {index}: handin item {} not in inventory snapshot",
                            entry.id
                        );
                        failures += 1;
                        break;
                    };
                    zone.command(Command::MoveItem {
                        from,
                        to: InventorySlot::CURSOR,
                        count: 0,
                    })
                    .await?;
                    zone.command(Command::MoveItem {
                        from: InventorySlot::CURSOR,
                        to: InventorySlot::trade(trade_slot),
                        count: 0,
                    })
                    .await?;
                    println!("trade| offered {} into slot {trade_slot}", entry.id);
                    trade_slot += 1;
                    anyhow::ensure!(trade_slot <= 4, "NPC hand-ins consume only slots 0-3");
                    world.pump(&mut zone, 1).await?;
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
            zone.command(Command::ClickDoor {
                door_id,
                player_id: own,
            })
            .await?;
            println!("door| clicked {door_id}");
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
        for phrase in &step.say {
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
        let captured: String = world.transcript[start..].join("\n").to_ascii_lowercase();
        let missing: Vec<&String> = step
            .expect
            .iter()
            .filter(|e| !captured.contains(&e.to_ascii_lowercase()))
            .collect();
        if missing.is_empty() {
            println!("PASS step {index}");
        } else {
            println!("FAIL step {index}: missing expectations {missing:?}");
            failures += 1;
        }
    }
    // Always attempt a clean logout before asserting, so failed scenarios do not
    // leave ghost sessions holding the character.
    let logout = zone.logout().await;
    if let Err(error) = logout {
        println!("logout error: {error}");
    }
    anyhow::ensure!(world.auth_echo, "client auth (OP_CAuth) was not acknowledged");
    anyhow::ensure!(failures == 0, "{failures} scenario step(s) failed");
    println!("ALL PASS");
    Ok(())
}
