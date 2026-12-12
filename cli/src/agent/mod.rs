//! `flare agent`: run this machine as an agent's host (ARCHITECTURE.md §6,
//! C4; docs/guidelines/agents.md A5, A7; docs/guidelines/cells.md C4;
//! docs/guidelines/release.md R7).

mod pair;

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use clap::Subcommand;
use flare_core::Core;
use flare_core::outcome::{AiLine, ServerInfo};
use flare_core::text::clean_name;

use crate::Outcome;
use crate::out::Out;

pub use pair::pair;

#[derive(Subcommand)]
pub enum AgentCommand {
    /// Make an agent on this machine and pair it with its sponsor in Flare.
    /// A cell that does not offer agents refuses it: `agents_off`, exit 1.
    Pair {
        #[arg(long)]
        label: String,
        /// The AI the agent uses, as 'Name · Vendor'.
        #[arg(long)]
        ai: Option<String>,
    },
}

/// What the CLI says when the cell does not offer agents.
pub fn agents_off() -> Out {
    Out::error(
        "agents_off",
        "this cell does not offer agents; its operator has turned them off",
    )
}

/// Stops before serving an agent from a cell that says it offers none. A
/// cell that does not answer now is not taken as a refusal.
pub async fn offered(core: &Core) -> Outcome {
    let info = core.server_info().await;
    if matches!(info, ServerInfo::Known { .. }) && !info.agents() {
        return Err(agents_off());
    }
    Ok(())
}

const MAX_SLUG: usize = 64;

pub fn label(raw: &str) -> Result<String, Out> {
    clean_name(raw).ok_or_else(|| Out::error("usage", "the agent label is empty"))
}

pub fn ai_line(raw: Option<&str>) -> Result<Option<AiLine>, Out> {
    let Some(raw) = raw else { return Ok(None) };
    let parsed = raw.split_once('·').and_then(|(name, vendor)| {
        if vendor.contains('·') {
            return None;
        }
        Some(AiLine {
            name: clean_name(name)?,
            vendor: clean_name(vendor)?,
        })
    });
    parsed
        .map(Some)
        .ok_or_else(|| Out::error("usage", "--ai must be 'Name · Vendor'"))
}

/// The label's ASCII words form the default directory name.
pub fn slug(label: &str) -> Result<String, Out> {
    let mut name = String::new();
    let mut separator = false;
    for byte in label.bytes() {
        if byte.is_ascii_alphanumeric() {
            if separator && !name.is_empty() {
                name.push('-');
            }
            name.push(byte.to_ascii_lowercase() as char);
            separator = false;
        } else {
            separator = true;
        }
    }
    if name.is_empty() {
        return Err(Out::error(
            "usage",
            "the label has no ASCII letters or digits; give a name with --agent",
        ));
    }
    Ok(name)
}

pub fn directory(base: &Path, name: &str) -> Result<PathBuf, Out> {
    check_slug(name)?;
    crate::dispatch::make_dir(base)?;
    let agents = base.join("agents");
    private_dir(&agents)?;
    let dir = agents.join(name);
    private_dir(&dir)?;
    Ok(dir)
}

/// Open an existing pairing without ever making an account or directory.
pub fn paired_directory(base: &Path, name: Option<&str>) -> Result<PathBuf, Out> {
    let absent = || Out::error("usage", "no agent here: run flare agent pair");
    if let Some(name) = name {
        check_slug(name)?;
    }
    let agents = base.join("agents");
    if !existing_private_dir(&agents)? {
        return Err(absent());
    }
    if let Some(name) = name {
        let dir = agents.join(name);
        return if existing_private_dir(&dir)? && key_file_exists(&dir) {
            Ok(dir)
        } else {
            Err(absent())
        };
    }
    let unreadable = || Out::error("failed", "cannot list agent directories");
    let mut selected = None;
    for entry in std::fs::read_dir(agents).map_err(|_| unreadable())? {
        let entry = entry.map_err(|_| unreadable())?;
        if entry
            .file_name()
            .to_str()
            .is_none_or(|name| check_slug(name).is_err())
        {
            continue;
        }
        let dir = entry.path();
        if existing_private_dir(&dir).is_ok_and(|present| present)
            && key_file_exists(&dir)
            && crate::keys::KeyFile::open(&dir).is_ok()
        {
            if selected.is_some() {
                return Err(Out::error("usage", "several agents: pass --agent <name>"));
            }
            selected = Some(dir);
        }
    }
    selected.ok_or_else(absent)
}

pub fn key_file_exists(dir: &Path) -> bool {
    // Do not select an unfinished pairing or a symlink as a default host.
    std::fs::symlink_metadata(dir.join("keys")).is_ok_and(|metadata| metadata.is_file())
}

fn check_slug(name: &str) -> Outcome {
    if name.len() > MAX_SLUG
        || !name.split('-').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        })
    {
        return Err(Out::error(
            "usage",
            "--agent must be a slug of at most 64 lowercase letters, digits and single hyphens",
        ));
    }
    Ok(())
}

fn private_dir(path: &Path) -> Outcome {
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    match builder.create(path) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
        Err(_) => return Err(Out::error("failed", "cannot make the agent directory")),
    }
    if existing_private_dir(path)? {
        Ok(())
    } else {
        Err(Out::error("failed", "cannot inspect the agent directory"))
    }
}

fn existing_private_dir(path: &Path) -> Result<bool, Out> {
    // Don't follow a symlink or reuse a directory exposed to other users.
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(_) => return Err(Out::error("failed", "cannot inspect the agent directory")),
    };
    let valid = metadata.is_dir();
    #[cfg(unix)]
    let valid = {
        use std::os::unix::fs::PermissionsExt;
        valid && metadata.permissions().mode() & 0o077 == 0
    };
    if !valid {
        return Err(Out::error(
            "agent_dir_exposed",
            "both agent directories must be owner-only directories, not symlinks",
        ));
    }
    Ok(true)
}
