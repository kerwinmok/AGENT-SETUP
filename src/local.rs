//! What this one PC remembers: its name, its games and the task folders it has open.
//!
//! Stored in ~/.crew/config.json. Nothing here is shared with the other PCs.

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::board::{Board, Message, Result, fail, git, lock, now};

#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Config {
    pub pc: String,
    /// The main folder of each game.
    pub repos: Vec<String>,
    /// Task folder -> what it is for.
    pub trees: BTreeMap<String, Tree>,
    /// (chat and game, last message it has seen), oldest first. Every game counts from 1.
    pub read: Vec<(String, u64)>,
    /// Game -> when a hook last fetched its board.
    pub looked: BTreeMap<String, u64>,
    /// Whether your other devices may see and use this PC.
    pub remote: bool,
    /// The devices that may do so.
    pub devices: Vec<Device>,
    /// A code from the dashboard that wasn't used yet.
    pub pairing: Option<Pairing>,
    /// Your own password for connecting devices, only as a fingerprint.
    pub password: Option<String>,
    /// Wrong codes and passwords in a row, and until when nobody may try again.
    pub wrong: u32,
    pub blocked_until: u64,
    /// Chat -> what it needs from you.
    pub waiting: BTreeMap<String, Waiting>,
    pub autopilot: Autopilot,
}

/// The agents that do tasks by themselves on this PC.
#[derive(Serialize, Deserialize, Clone)]
#[serde(default)]
pub struct Autopilot {
    pub on: bool,
    /// Stop without waiting for the running tasks.
    pub now: bool,
    pub agents: usize,
    /// Whether the first agent may use Roblox Studio.
    pub studio: bool,
    /// Why it can't work, until the next start.
    pub problem: String,
    /// Agent number -> what it is doing.
    pub workers: BTreeMap<usize, Worker>,
}

impl Default for Autopilot {
    fn default() -> Self {
        let workers = BTreeMap::new();
        Autopilot { on: false, now: false, agents: 1, studio: true, problem: String::new(), workers }
    }
}

#[derive(Serialize, Deserialize, Clone, Default)]
#[serde(default)]
pub struct Worker {
    /// For the user: "#4 Shop window" or why it waits.
    pub text: String,
    pub since: u64,
    /// The task folder it works in. Empty between tasks.
    pub folder: String,
    /// The full id of its Claude chat, to go on with it later.
    pub chat: String,
    /// Whether that chat exists yet.
    pub started: bool,
}

/// A phone or PC that may see and use this one.
#[derive(Serialize, Deserialize, Clone, PartialEq)]
pub struct Device {
    pub name: String,
    pub hash: String,
    pub added: u64,
    pub seen: u64,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct Pairing {
    pub hash: String,
    pub until: u64,
}

/// A chat that can't go on without you.
#[derive(Serialize, Deserialize, Clone)]
pub struct Waiting {
    /// Name of the folder it works in.
    pub place: String,
    pub text: String,
    pub at: u64,
}

/// A folder where one task is being worked on.
#[derive(Serialize, Deserialize, Clone)]
pub struct Tree {
    pub repo: String,
    pub task: u32,
    pub key: String,
    pub session: String,
    pub files: Vec<String>,
    pub port: u16,
    pub checked: u64,
    pub lost: bool,
}

pub fn user_folder() -> PathBuf {
    env::home_dir().unwrap_or_else(|| PathBuf::from("."))
}

pub fn home() -> PathBuf {
    env::var_os("CREW_HOME").map_or_else(|| user_folder().join(".crew"), PathBuf::from)
}

pub fn load() -> Result<Config> {
    let mut config: Config = match fs::read_to_string(home().join("config.json")) {
        Ok(text) => serde_json::from_str(&text)?,
        Err(_) => Config::default(),
    };
    if config.pc.is_empty() {
        config.pc = env::var("COMPUTERNAME").unwrap_or_else(|_| "pc".into());
    }
    Ok(config)
}

/// Load the config, let `change` edit it, save it. Safe with many agents at once.
pub fn edit<T>(change: impl FnOnce(&mut Config) -> T) -> Result<T> {
    fs::create_dir_all(home())?;
    let _lock = lock(&home().join("config.lock"))?;
    let mut config = load()?;
    let result = change(&mut config);
    let temp = home().join("config.tmp");
    fs::write(&temp, serde_json::to_string_pretty(&config)?)?;
    fs::rename(temp, home().join("config.json"))?; // one step, so nobody reads half a file
    Ok(result)
}

/// A short id for the agent's chat, or empty when run by hand.
pub fn session() -> String {
    short(&env::var("CLAUDE_CODE_SESSION_ID").unwrap_or_default())
}

/// The name that messages are read and sent under.
pub fn reader() -> String {
    let session = session();
    if session.is_empty() { "by-hand".into() } else { session }
}

pub fn short(session: &str) -> String {
    session.chars().take(8).collect()
}

/// The full, real spelling of a path with forward slashes. Works for new files too.
pub fn tidy(path: &Path) -> String {
    let mut known = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut missing = Vec::new();
    // canonicalize only works on things that exist, so walk up until something does
    while known.canonicalize().is_err() {
        match known.file_name() {
            Some(name) => missing.push(name.to_owned()),
            None => break,
        }
        known.pop();
    }
    let mut full = known.canonicalize().unwrap_or(known);
    full.extend(missing.iter().rev());
    full.to_string_lossy().replace('\\', "/").trim_start_matches("//?/").to_string()
}

pub fn inside(path: &Path, folder: &str) -> bool {
    inner_name(path, folder).is_some()
}

/// The path as the board writes it: relative to the folder. None if it is elsewhere.
pub fn inner_name(path: &Path, folder: &str) -> Option<String> {
    let (path, folder) = (tidy(path), tidy(Path::new(folder)));
    let start = path.get(..folder.len())?;
    let rest = &path[folder.len()..];
    let same = start.eq_ignore_ascii_case(&folder) && (rest.is_empty() || rest.starts_with('/'));
    same.then(|| rest.trim_start_matches('/').to_string())
}

impl Config {
    /// The task folder that a path belongs to.
    pub fn tree_at(&self, path: &Path) -> Option<(&String, &Tree)> {
        self.trees.iter().find(|(folder, _)| inside(path, folder))
    }

    /// The game that a path belongs to.
    pub fn repo_at(&self, path: &Path) -> Option<&String> {
        self.repos.iter().find(|repo| inside(path, repo))
    }

    /// Chats that need you. After half a day it is more likely that the chat was closed.
    pub fn waiting_now(&self) -> impl Iterator<Item = &Waiting> {
        self.waiting.values().filter(|item| now().saturating_sub(item.at) < 12 * 3600)
    }

    /// Messages this chat hasn't seen. A new chat gets the last 12 hours.
    pub fn unread(&self, board: &Board, repo: &Path, reader: &str) -> Vec<Message> {
        let place = place(repo, reader);
        let last = self.read.iter().find(|(name, _)| *name == place).map(|(_, id)| *id);
        let fresh = |message: &&Message| match last {
            Some(id) => message.id > id,
            None => now().saturating_sub(message.at) < 12 * 3600,
        };
        let for_us = |message: &&Message| {
            let own = message.from == self.pc && message.session == reader;
            !own && (message.to == "all" || message.to == self.pc)
        };
        board.messages.iter().filter(fresh).filter(for_us).cloned().collect()
    }
}

fn place(repo: &Path, reader: &str) -> String {
    format!("{reader} {}", repo.display())
}

pub fn mark_read(board: &Board, repo: &Path, reader: &str) -> Result<()> {
    let place = place(repo, reader);
    edit(|config| {
        config.read.retain(|(name, _)| *name != place);
        config.read.push((place, board.next_message - 1));
        let extra = config.read.len().saturating_sub(60);
        config.read.drain(..extra);
    })
}

/// The game's main folder, even when path is a worktree (an extra copy) of it.
pub fn main_folder(path: &Path) -> Result<String> {
    let Ok(listing) = git(path, &["worktree", "list", "--porcelain"]) else {
        return fail(format!("{} is not inside a git repo", tidy(path)));
    };
    let first = listing.lines().next().unwrap_or_default();
    Ok(tidy(Path::new(first.trim_start_matches("worktree "))))
}
