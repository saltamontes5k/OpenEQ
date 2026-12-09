//! RoF2 task selectors, task descriptions and acceptance.
//!
//! Layouts follow EQEmu's `TaskManager::SendTaskSelector`,
//! `SendSharedTaskSelector` and `SendActiveTaskDescription` serializers
//! (`common/tasks.h`). Selector records are variable length: every task and
//! every activity carries NUL-terminated and 32-bit length-prefixed strings, so
//! the offered ids can only be recovered by walking the whole packet.
use crate::{AppPacket, wire::Reader, zone::ZoneError};

pub const OP_TASK_SELECT_WINDOW: u16 = 0x705b;
pub const OP_SHARED_TASK_SELECT_WINDOW: u16 = 0x48a2;
pub const OP_TASK_DESCRIPTION: u16 = 0x3714;

const MAX_OFFERS: usize = 64;
const MAX_ELEMENTS: usize = 64;
const MAX_TITLE: usize = 64;
const MAX_TEXT: usize = 4096;
const MAX_TARGET: usize = 64;
const MAX_OVERRIDE: usize = 128;
const MAX_LIST: usize = 4096;

/// One task offered by a selector window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskOffer {
    pub task_id: u32,
    pub title: String,
    pub duration: u32,
    pub element_count: u32,
}

/// `OP_TaskSelectWindow` / `OP_SharedTaskSelectWindow`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskSelector {
    /// Shared-task selector: accepted with `OP_SharedTaskAcceptNew` (0x6646).
    pub shared: bool,
    /// Type field from the window (0 task, 1 shared, 2 quest); echoed back in
    /// `OP_AcceptNewTask`.
    pub task_type: u32,
    /// Entity id of the NPC that offered the tasks. The server validates an
    /// accept against this id, not against the client's current target.
    pub giver_id: u32,
    pub offers: Vec<TaskOffer>,
}

/// `OP_TaskDescription`: the server's authoritative acceptance/update record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskDescription {
    /// Journal slot (0 for the first task, 1.. for quests).
    pub slot: u32,
    pub task_id: u32,
    pub task_type: u32,
    pub title: String,
    pub duration: u32,
    pub start_time: u32,
    pub description: String,
    pub has_reward_selection: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskEvent {
    Selector(TaskSelector),
    Description(TaskDescription),
}

/// Client task requests. The headless probe cannot click the selector window,
/// so these replay the packets a real client sends after the click.
#[derive(Debug, Clone)]
pub enum TaskCommand {
    /// `OP_AcceptNewTask`: 0x0a23, `{ task_type, task_id, task_master_id }`.
    Accept {
        task_type: u32,
        task_id: u32,
        giver_id: u32,
    },
    /// `OP_SharedTaskAcceptNew`: 0x6646, 20-byte struct with the giver at 8.
    AcceptShared { task_id: u32, giver_id: u32 },
    /// `OP_AcceptNewTask` with task id 0 dismisses the selector.
    Decline { task_type: u32, giver_id: u32 },
}

pub fn encode_command(command: TaskCommand) -> Result<AppPacket, ZoneError> {
    Ok(match command {
        TaskCommand::Accept {
            task_type,
            task_id,
            giver_id,
        } => {
            if task_id == 0 || giver_id == 0 || task_type > 3 {
                return Err(ZoneError::Malformed("task accept"));
            }
            let mut data = Vec::with_capacity(12);
            for value in [task_type, task_id, giver_id] {
                data.extend(value.to_le_bytes());
            }
            AppPacket::new(OP_ACCEPT_NEW_TASK, data)
        }
        TaskCommand::AcceptShared { task_id, giver_id } => {
            if task_id == 0 || giver_id == 0 {
                return Err(ZoneError::Malformed("shared task accept"));
            }
            let mut data = vec![0; 20];
            data[8..12].copy_from_slice(&giver_id.to_le_bytes());
            data[12..16].copy_from_slice(&task_id.to_le_bytes());
            data[16..20].copy_from_slice(&1.0f32.to_le_bytes());
            AppPacket::new(OP_SHARED_TASK_ACCEPT_NEW, data)
        }
        TaskCommand::Decline { task_type, giver_id } => {
            if giver_id == 0 || task_type > 3 {
                return Err(ZoneError::Malformed("task decline"));
            }
            let mut data = Vec::with_capacity(12);
            for value in [task_type, 0, giver_id] {
                data.extend(value.to_le_bytes());
            }
            AppPacket::new(OP_ACCEPT_NEW_TASK, data)
        }
    })
}

pub const OP_ACCEPT_NEW_TASK: u16 = 0x0a23;
pub const OP_SHARED_TASK_ACCEPT_NEW: u16 = 0x6646;

pub fn parse_packet(opcode: u16, data: &[u8]) -> Option<Result<TaskEvent, ZoneError>> {
    match opcode {
        OP_TASK_SELECT_WINDOW | OP_SHARED_TASK_SELECT_WINDOW => Some(
            parse_selector(opcode, data)
                .map(TaskEvent::Selector)
                .ok_or(ZoneError::Malformed("task selector")),
        ),
        OP_TASK_DESCRIPTION => Some(
            parse_description(data)
                .map(TaskEvent::Description)
                .ok_or(ZoneError::Malformed("task description")),
        ),
        _ => None,
    }
}

fn length_string(r: &mut Reader<'_>, max: usize) -> Option<String> {
    let len = r.u32()? as usize;
    if len > max {
        return None;
    }
    let bytes = r.take(len)?;
    Some(String::from_utf8_lossy(bytes).into_owned())
}

/// `ActivityInformation::SerializeSelector` for RoF2 and later clients.
fn parse_activity_selector(r: &mut Reader<'_>) -> Option<()> {
    r.i32()?; // activity type
    r.i32()?; // solo/group/raid request type (retired)
    r.string(MAX_TARGET)?; // target name
    length_string(r, MAX_LIST)?; // item id list
    r.i32()?; // goal count (1 for GiveCash)
    length_string(r, MAX_LIST)?; // skill id list
    length_string(r, MAX_LIST)?; // spell id list
    r.string(MAX_TARGET)?; // zones
    r.string(MAX_OVERRIDE)?; // description override
    r.string(MAX_TARGET)?; // zones again (used as target zone version)
    Some(())
}

/// `TaskInformation::SerializeSelector` for RoF2 and later clients.
fn parse_offer(r: &mut Reader<'_>) -> Option<TaskOffer> {
    let task_id = r.u32()?;
    if task_id == 0 {
        return None;
    }
    r.float()?; // reward multiplier
    let duration = r.u32()?;
    r.u32()?; // duration code
    let title = r.string(MAX_TITLE)?;
    r.string(MAX_TEXT)?; // description
    r.u8()?; // reward selection flag
    let element_count = r.u32()?;
    if element_count as usize > MAX_ELEMENTS {
        return None;
    }
    for _ in 0..element_count {
        r.i32()?; // element index
        parse_activity_selector(r)?;
    }
    Some(TaskOffer {
        task_id,
        title,
        duration,
        element_count,
    })
}

fn parse_selector(opcode: u16, data: &[u8]) -> Option<TaskSelector> {
    let mut r = Reader(data);
    let count = r.u32()? as usize;
    let task_type = r.u32()?;
    let giver_id = r.u32()?;
    if count > MAX_OFFERS {
        return None;
    }
    let mut offers = Vec::with_capacity(count);
    for _ in 0..count {
        offers.push(parse_offer(&mut r)?);
    }
    // EQEmu sizes the packet to the serializer, so a selector with trailing
    // bytes is a different layout rather than a harmless extension.
    if !r.done() {
        return None;
    }
    Some(TaskSelector {
        shared: opcode == OP_SHARED_TASK_SELECT_WINDOW,
        task_type,
        giver_id,
        offers,
    })
}

fn parse_description(data: &[u8]) -> Option<TaskDescription> {
    // eq_packet_structs.h is packed: the byte flag is followed immediately by
    // the task type, with no alignment padding.
    let mut r = Reader(data);
    let slot = r.u32()?;
    let task_id = r.u32()?;
    r.u8()?; // open_window
    let task_type = r.u32()?;
    r.u32()?; // reward type
    let title = r.string(MAX_TITLE)?;
    let duration = r.u32()?;
    r.u32()?; // duration code
    let start_time = r.u32()?;
    let description = r.string(MAX_TEXT)?;
    r.u8()?; // has_rewards
    r.u32()?; // coin reward
    r.u32()?; // experience reward flag
    r.u32()?; // faction reward flag
    r.string(MAX_LIST)?; // reward text
    r.string(MAX_LIST)?; // item link text
    r.u32()?; // points
    let has_reward_selection = r.u8()? != 0;
    if !r.done() {
        return None;
    }
    Some(TaskDescription {
        slot,
        task_id,
        task_type,
        title,
        duration,
        start_time,
        description,
        has_reward_selection,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cstr(out: &mut Vec<u8>, value: &str) {
        out.extend(value.as_bytes());
        out.push(0);
    }

    fn length(out: &mut Vec<u8>, value: &str) {
        out.extend((value.len() as u32).to_le_bytes());
        out.extend(value.as_bytes());
    }

    fn activity(out: &mut Vec<u8>, index: i32, goal: i32) -> u32 {
        out.extend(index.to_le_bytes());
        out.extend(1i32.to_le_bytes()); // activity type: loot
        out.extend(0i32.to_le_bytes()); // request type
        cstr(out, "a frost giant"); // target name
        length(out, "1001"); // item list
        out.extend(goal.to_le_bytes());
        length(out, "-1"); // skill list
        length(out, "0"); // spell list
        cstr(out, "400"); // zones
        cstr(out, ""); // description override
        cstr(out, "0"); // zones again
        1
    }

    fn selector(shared: bool, giver: u32, tasks: &[(u32, &str, u32)]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend((tasks.len() as u32).to_le_bytes());
        out.extend(if shared { 1u32 } else { 2u32 }.to_le_bytes());
        out.extend(giver.to_le_bytes());
        for (task_id, title, elements) in tasks {
            out.extend(task_id.to_le_bytes());
            out.extend(1.0f32.to_le_bytes());
            out.extend(3600u32.to_le_bytes()); // duration
            out.extend(1u32.to_le_bytes()); // duration code
            cstr(&mut out, title);
            cstr(&mut out, "Slay the giant and return.");
            out.push(0); // reward selection
            out.extend(elements.to_le_bytes());
            for index in 0..*elements {
                activity(&mut out, index as i32, 5);
            }
        }
        out
    }

    #[test]
    fn parses_offers_and_giver_from_a_quest_selector() {
        let packet = selector(false, 255, &[(505748, "Misty for You", 2), (505750, "Errand", 1)]);
        let Some(Ok(TaskEvent::Selector(selector))) = parse_packet(OP_TASK_SELECT_WINDOW, &packet)
        else {
            panic!("selector")
        };
        assert!(!selector.shared);
        assert_eq!(selector.task_type, 2);
        assert_eq!(selector.giver_id, 255);
        assert_eq!(selector.offers.len(), 2);
        assert_eq!(selector.offers[0].task_id, 505748);
        assert_eq!(selector.offers[0].title, "Misty for You");
        assert_eq!(selector.offers[0].element_count, 2);
        assert_eq!(selector.offers[1].task_id, 505750);
    }

    #[test]
    fn parses_shared_selector_and_keeps_giver() {
        let packet = selector(true, 91, &[(920280, "Shared Study", 1)]);
        let Some(Ok(TaskEvent::Selector(selector))) =
            parse_packet(OP_SHARED_TASK_SELECT_WINDOW, &packet)
        else {
            panic!("selector")
        };
        assert!(selector.shared);
        assert_eq!(selector.task_type, 1);
        assert_eq!(selector.giver_id, 91);
        assert_eq!(selector.offers[0].task_id, 920280);
    }

    #[test]
    fn rejects_truncated_or_trailing_selector_bytes() {
        let packet = selector(false, 255, &[(7, "Short", 1)]);
        for n in 0..packet.len() {
            assert!(
                parse_packet(OP_TASK_SELECT_WINDOW, &packet[..n])
                    .unwrap()
                    .is_err()
            );
        }
        let mut trailing = packet;
        trailing.push(0);
        assert!(
            parse_packet(OP_TASK_SELECT_WINDOW, &trailing)
                .unwrap()
                .is_err()
        );
    }

    #[test]
    fn parses_task_description_acceptance_record() {
        let mut packet = Vec::new();
        packet.extend(3u32.to_le_bytes()); // slot
        packet.extend(920280u32.to_le_bytes()); // task id
        packet.push(1); // open window
        packet.extend(1u32.to_le_bytes()); // task type: shared
        packet.extend(0u32.to_le_bytes()); // reward type
        cstr(&mut packet, "Shared Study");
        packet.extend(0u32.to_le_bytes()); // duration
        packet.extend(0u32.to_le_bytes()); // duration code
        packet.extend(1_700_000_000u32.to_le_bytes()); // start time
        cstr(&mut packet, "Study the shard.");
        packet.push(1); // has rewards
        packet.extend(0u32.to_le_bytes());
        packet.extend(0u32.to_le_bytes());
        packet.extend(0u32.to_le_bytes());
        cstr(&mut packet, "Experience");
        cstr(&mut packet, "");
        packet.extend(0u32.to_le_bytes()); // points
        packet.push(0); // reward selection
        let Some(Ok(TaskEvent::Description(description))) =
            parse_packet(OP_TASK_DESCRIPTION, &packet)
        else {
            panic!("description")
        };
        assert_eq!(description.slot, 3);
        assert_eq!(description.task_id, 920280);
        assert_eq!(description.task_type, 1);
        assert_eq!(description.title, "Shared Study");
        for n in 0..packet.len() {
            assert!(
                parse_packet(OP_TASK_DESCRIPTION, &packet[..n])
                    .unwrap()
                    .is_err()
            );
        }
    }

    #[test]
    fn accept_packets_echo_the_selector_giver() {
        let accept = encode_command(TaskCommand::Accept {
            task_type: 2,
            task_id: 505748,
            giver_id: 255,
        })
        .unwrap();
        assert_eq!(accept.opcode, OP_ACCEPT_NEW_TASK);
        assert_eq!(accept.data.len(), 12);
        let values: Vec<u32> = accept
            .data
            .chunks_exact(4)
            .map(|c| u32::from_le_bytes(c.try_into().unwrap()))
            .collect();
        assert_eq!(values, vec![2, 505748, 255]);

        let shared = encode_command(TaskCommand::AcceptShared {
            task_id: 920280,
            giver_id: 91,
        })
        .unwrap();
        assert_eq!(shared.opcode, OP_SHARED_TASK_ACCEPT_NEW);
        assert_eq!(shared.data.len(), 20);
        assert_eq!(u32_at(&shared.data, 8), 91);
        assert_eq!(u32_at(&shared.data, 12), 920280);
        assert!(
            encode_command(TaskCommand::Accept {
                task_type: 0,
                task_id: 0,
                giver_id: 1
            })
            .is_err()
        );
        assert!(
            encode_command(TaskCommand::AcceptShared {
                task_id: 1,
                giver_id: 0
            })
            .is_err()
        );
    }

    fn u32_at(bytes: &[u8], offset: usize) -> u32 {
        u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
    }
}
