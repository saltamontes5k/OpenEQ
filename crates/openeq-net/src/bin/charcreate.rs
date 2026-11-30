//! Headless RoF2 character creation (dev tool). Live login: reserves a name,
//! asks the world for its creation catalog, then creates one character on the
//! configured account. Credentials stay in the --config file.
//!
//! Usage: charcreate --config FILE [--name NAME] [--race N] [--class N]
//!                    [--deity N] [--zone N] [--gender N] [--list]
use openeq_net::{
    creation::{self, Appearance, Approval, Choice, Creation},
    login::LoginClient,
    opcodes::WorldOp,
    session::ConnectionConfig,
    world::WorldClient,
};
use std::{net::SocketAddr, path::PathBuf, time::Duration};

const WAIT: Duration = Duration::from_secs(25);

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "openeq_net=info".into()),
        )
        .init();

    let mut config = None;
    let mut name = "Naturesong".to_string();
    let mut race = 128u32;
    let mut class = 4u32;
    let mut deity = 396u32;
    let mut zone = 155u32;
    let mut gender = 1u8;
    let mut list = false;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--config" => config = args.next().map(PathBuf::from),
            "--name" => name = args.next().ok_or_else(|| anyhow::anyhow!("missing name"))?,
            "--race" => race = args.next().ok_or_else(|| anyhow::anyhow!("missing race"))?.parse()?,
            "--class" => class = args.next().ok_or_else(|| anyhow::anyhow!("missing class"))?.parse()?,
            "--deity" => deity = args.next().ok_or_else(|| anyhow::anyhow!("missing deity"))?.parse()?,
            "--zone" => zone = args.next().ok_or_else(|| anyhow::anyhow!("missing zone"))?.parse()?,
            "--gender" => gender = args.next().ok_or_else(|| anyhow::anyhow!("missing gender"))?.parse()?,
            "--list" => list = true,
            other => anyhow::bail!("unknown argument {other}"),
        }
    }
    let config =
        ConnectionConfig::load(&config.ok_or_else(|| anyhow::anyhow!("--config is required"))?)?;

    let addr = tokio::net::lookup_host((config.host.as_str(), config.login_port))
        .await?
        .find(|addr| addr.is_ipv4())
        .ok_or_else(|| anyhow::anyhow!("login hostname has no IPv4 address"))?;
    tracing::info!(%addr, "connecting to login server");
    let mut login = LoginClient::connect(addr).await?;
    let session = login.login(&config.username, &config.password).await?;
    tracing::info!(account_id = session.account_id, "authenticated");
    let servers = login.server_list().await?;
    let server = servers
        .iter()
        .find(|s| config.server_id.map_or(s.is_up(), |id| s.server_id == id))
        .ok_or_else(|| anyhow::anyhow!("requested world is unavailable"))?;
    login.play(server.server_id).await?;

    let world_address = SocketAddr::new(server.address, config.world_port);
    let mut world = WorldClient::connect(world_address, session.account_id, &session.key).await?;
    let roster = world.characters().await?;
    println!(
        "roster ({}): {:?}",
        roster.len(),
        roster.iter().map(|c| format!("{} lvl{} cls{} race{} zone{}", c.name, c.level, c.class, c.race, c.zone)).collect::<Vec<_>>()
    );

    world.request_creation_catalog().await?;
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let selection = world.selection();
        if let Some(error) = &selection.catalog_error {
            anyhow::bail!("server rejected the creation catalog: {error}");
        }
        if selection.catalog.is_some()
            && selection.capabilities.expansion_mask.is_some()
            && selection.capabilities.maximum_characters.is_some()
            && selection.capabilities.membership.is_some()
        {
            break;
        }
        if tokio::time::Instant::now() > deadline {
            anyhow::bail!("timed out waiting for the creation catalog/capabilities");
        }
        let _ = world.next_packet("creation catalog").await?;
    }

    let catalog = world
        .selection()
        .catalog
        .clone()
        .ok_or_else(|| anyhow::anyhow!("no creation catalog"))?;
    let capabilities = world.selection().capabilities.clone();
    let roster_len = world.selection().characters.len();

    if list {
        let mut rows: Vec<_> = catalog
            .combinations()
            .iter()
            .filter(|combination| deity == 0 || combination.choice.deity == deity)
            .map(|combination| {
                let c = combination.choice;
                format!("race {} class {} deity {} zone {} alloc {}", c.race, c.class, c.deity, c.start_zone, combination.allocation_index)
            })
            .collect();
        rows.sort();
        for row in rows {
            println!("{row}");
        }
        return Ok(());
    }

    let choice = Choice { race, class, deity, start_zone: zone };
    let (combination, allocation) = catalog
        .resolve(choice)
        .map_err(|error| anyhow::anyhow!("character choice not offered: {error}"))?;
    let stats = allocation
        .default_stats()
        .map_err(|error| anyhow::anyhow!("default stat allocation rejected: {error}"))?;
    capabilities
        .permits(combination, roster_len)
        .map_err(|error| anyhow::anyhow!("account not permitted to create this character: {error}"))?;
    println!(
        "creating {name}: race {race} class {class} deity {deity} zone {zone} gender {gender} stats STR{} STA{} AGI{} DEX{} WIS{} INT{} CHA{}",
        stats.strength, stats.stamina, stats.agility, stats.dexterity, stats.wisdom, stats.intelligence, stats.charisma
    );

    creation::validate_name(&name)?;
    world.send(&creation::approve_name(&name, choice)?).await?;
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        if tokio::time::Instant::now() > deadline {
            anyhow::bail!("timed out waiting for name approval");
        }
        let packet = world.next_packet("name approval").await?;
        if packet.opcode == creation::OP_APPROVE_NAME {
            match creation::decode_approval(&packet.data)? {
                Approval::Approved => {
                    println!("name approved: {name}");
                    break;
                }
                other => anyhow::bail!("name rejected by the server: {other:?}"),
            }
        }
    }

    let creation = Creation {
        choice,
        gender,
        appearance: Appearance::default(),
        stats,
    };
    world.send(&creation.packet()?).await?;
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        if tokio::time::Instant::now() > deadline {
            anyhow::bail!("timed out waiting for character creation");
        }
        let packet = world.next_packet("character create").await?;
        if packet.opcode == WorldOp::SendCharInfo as u16 {
            let created = world
                .selection()
                .characters
                .iter()
                .any(|character| character.name.eq_ignore_ascii_case(&name));
            if created {
                println!("created: {name}");
                for character in &world.selection().characters {
                    println!(
                        "  {} level {} class {} race {} zone {} instance {}",
                        character.name, character.level, character.class, character.race, character.zone, character.instance_id
                    );
                }
                return Ok(());
            }
        } else if packet.opcode == creation::OP_APPROVE_NAME && packet.data == [0] {
            anyhow::bail!("server rejected character creation (check world logs)");
        }
    }
}
