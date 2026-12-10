# OpenEQ probe limitations found during the GoD→TSS QA sweep

These are harness (`tools/openeq`) gaps, not server content bugs. Each has a workaround used in
this sweep and a suggested fix so future sessions don't need the workaround.

## 1. Quest task selectors cannot be clicked

**Symptom**: NPCs calling `eq.task_selector()` / `TaskSelectorFromNPC()` produce a chat message
("Your GM flag prevents you from having a task request cooldown") but no task is assigned.

**Workaround**: the probe was extended with `task_accept` (OP_AcceptNewTask, 0x0a23) and
`shared_task_accept` (OP_SharedTaskAcceptNew, 0x6646) steps, plus `#taskcredit shared` on the
server, which call `ClientTaskState::AcceptNewTask` directly. Requires hard-coding the task id
and an NPC anchor in the scenario.

**Fix wanted**: parse `OP_TaskSelectWindow` / `OP_SharedTaskSelectWindow` packets, expose the
offered task ids in the probe state, and add a `task_select <index|id>` step that sends the
correct accept opcode automatically. Also record `m_last_offers` giver entity id so accepts
match server validation (`ClientTaskState::CanAcceptNewTask`).

## 2. GM door clicks open `#door edit` instead of the quest handler

**Symptom**: clicking a quest-gated door as a status-100 GM returns `# Door Commands / Door (N) [#door edit]`
and handler text such as "You are not assigned to the raid beyond this entrance" never fires.

**Workaround**: set `character_data.gm = 0` for the probe character, re-login with the probe, click the door,
then restore `gm = 1`. Documented in `AGENTS.md`.

**Fix wanted**: add a probe step that temporarily drops the client's GM flag through a supported
server path (or sends a door-click opcode variant that bypasses the GM editor), then restores it.
Alternatively capture the `#door edit` response as a distinct failure so scenarios don't report PASS.

## 3. Newly summoned items are absent from the inventory snapshot

**Symptom**: `handin` of an item just created by `#taskcredit summon` fails with
"handin item N not in inventory snapshot"; the item may be on the cursor and resync packets
overwrite the map.

**Workaround**: `clear_cursor` before summoning, `stow_cursor` after, `World::stowed` tracking,
and often a **fresh probe session** before the hand-in (e.g. Galsin 84162, Eodue 52595).

**Fix wanted**: refresh `world.inventory` from the server's inventory packets after every
stow/summon/trade, and make `handin` fall back to cursor items by id rather than only the last
snapshot.

## 4. Corpse loot fails

**Symptom**: `kill_loot` reports "OP_LootRequest: Corpse not found (ent = 0)" (Misty Blackfoot,
1500000517) even though the corpse appeared in the corpse list.

**Fix wanted**: use the corpse entity id from the spawn/corpse packet rather than a stale index,
and retry `LootRequest` after the server finishes creating the corpse. Add a `loot_corpse <name>`
step for cases where the kill was issued separately.

## 5. `#kill` bypasses encounter credit

**Symptom**: GM `#kill` runs `Mob::Kill()` with no client killer, so `UpdateTaskActivityOnKill`
and some `event_death_complete` paths do not fire (Sendaii, Kellak, Vule). Curse/lockout side
effects often still happened from earlier legitimate play, which makes this easy to miss.

**Fix wanted**: add an `attack`/`#damage` driven kill step that keeps a client killer, or a
`gm_kill_credit` step that sends a client-authored kill event. Always assert the expected
chat emote or DB flag after a kill.

## 6. Shared tasks survive an abrupt logout and hold the sole shared slot

**Symptom**: a shared task accepted through `#taskcredit shared` stays attached to the character
after the probe disconnects, so the next scenario cannot accept another shared task. Reading
`character_activities` for that task shows 0 and looks like lost credit.

**Status**: this is not credit loss. Activity credit is written when it is awarded:
`ClientTaskState::IncrementDoneCount` calls `TaskManager::SaveClientState`, which REPLACEs
`character_activities`, and shared-task credit is persisted by world into
`shared_task_activity_state` on every update. Shared tasks never use `character_activities`, and
re-accepting any task resets its activity rows to 0, which is what the zeros show. A clean
`#save`/`logout` is therefore not required for credit durability; it only settles the rest of the
character snapshot.

**Workaround**: finish the chain in one scenario, or clear the old shared task before the next
one is accepted.

**Fix wanted**: a probe step that leaves/ends a shared task so the next scenario starts clean.

## 7. GM flag blocks all faction gain

**Symptom**: quest completion with `faction_reward` set does not change `faction_values` while
`character_data.gm = 1` — `Client::UpdatePersonalFaction` skips writes for GMs. This affected
DoN token turn-ins and the Ashengate faction cycles.

**Workaround**: set `gm = 0` for the probe character, re-login, grind/complete, then restore `gm = 1`.

**Fix wanted**: a probe step / GM command to toggle the character GM flag (and re-login) as part
of a scenario, so faction grinding is scriptable without direct DB updates.

## 8. Quest scripts that only exist as `#`-prefixed name-keyed files are never loaded

**Symptom**: silent NPCs even though a script exists — Librarian Hemfar (`#Librarian_Hemfar.pl`),
Fergarin (`#Fergarin_Bardon_I.pl`), Treddlehoop (`#Treddlehoop.lua`). ID-keyed files do load.

**Status**: this is a server quest-loader behaviour, but it repeatedly presented as a probe
failure. When an NPC is silent, check for an ID-keyed shadow before calling it a probe bug.

## 9. Account status cache blocks `#task` / `#rq` hot reload

**Symptom**: the account row carries a high `status`, but `#task` (needs 150) and `#rq` (needs 200)
reply "Your status is not high enough"; world/zone serve a stale cached status.

**Fix wanted**: either refresh account status in world, or give the probe a supported way to
reload quests so content fixes don't require a zone bounce.

## 10. Diagnostics are chat-only

**Symptom**: Lua/Perl script errors arrive as `chat| system: [QuestErrors] ...` lines and are easy
to filter out; scenario steps still report PASS.

**Fix wanted**: capture `[QuestErrors]`, `Error loading module`, and "Script Error" lines into a
`errors` list per step and fail the scenario (or at least print a summary at the end).
