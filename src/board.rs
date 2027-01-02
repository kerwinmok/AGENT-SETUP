//! The shared task board.
//!
//! Each game's GitHub repo holds one small JSON file at a hidden ref (a ref is a
//! name that points at a commit, like a branch). Every PC reads and writes it with
//! plain git, so no PC has to stay on as a server.
//!
//! A write only goes through if nobody else wrote since we last read. GitHub checks
//! that for us, so two PCs can never grab the same task: the slower one is refused,
//! reads again and picks something else.

use std::collections::BTreeMap;
use std::env;
use std::fmt;
use std::fs::{File, OpenOptions, TryLockError};
use std::hash::{BuildHasher, Hasher, RandomState};
use std::io::{Write, stderr, stdin, stdout};
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::sleep;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};

const REF: &str = "refs/crew/board";
/// Goes up when older versions of crew would get something wrong about a board.
const VERSION: u32 = 2;
const KEEP_MESSAGES: usize = 100;
/// Seconds without a sign of life before a task looks stuck.
const STALE_AFTER: u64 = 45 * 60;

// --- errors ------------------------------------------------------------------------

/// Everything that can go wrong. Most problems are just one sentence for the user;
/// the others have their own name because the code reacts to them.
#[derive(Debug)]
pub enum Problem {
    /// Tasks exist, but none can start yet.
    Waiting(String),
    /// This task was handed to someone else.
    Lost(String),
    /// Two tasks changed the same lines, and the agent has to put them together.
    Conflict(String),
    /// The merge looks wrong, but the agent may say that it is right.
    Check(String),
    Other(String),
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let (Problem::Waiting(text)
        | Problem::Lost(text)
        | Problem::Conflict(text)
        | Problem::Check(text)
        | Problem::Other(text)) = self;
        f.write_str(text)
    }
}

impl From<std::io::Error> for Problem {
    fn from(error: std::io::Error) -> Self {
        Problem::Other(error.to_string())
    }
}

impl From<serde_json::Error> for Problem {
    fn from(error: serde_json::Error) -> Self {
        Problem::Other(format!("unreadable JSON: {error}"))
    }
}

pub type Result<T> = std::result::Result<T, Problem>;

pub fn fail<T>(text: impl Into<String>) -> Result<T> {
    Err(Problem::Other(text.into()))
}

// --- what is on the board --------------------------------------------------------------

#[derive(Serialize, Deserialize, Clone, PartialEq)]
pub struct Board {
    pub version: u32,
    /// The branch that finished tasks go into.
    pub base: String,
    /// A command that tests the game, run before every merge. Empty if there is none.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub check: String,
    pub author: Author,
    pub next_id: u32,
    pub tasks: BTreeMap<u32, Task>,
    pub messages: Vec<Message>,
    pub next_message: u64,
    /// Every PC that joined, and when it was last heard from.
    pub pcs: BTreeMap<String, u64>,
}

#[derive(Serialize, Deserialize, Clone, PartialEq)]
pub struct Author {
    pub name: String,
    pub email: String,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Todo,
    Doing,
    Done,
}

#[derive(Serialize, Deserialize, Clone, PartialEq)]
pub struct Task {
    pub id: u32,
    pub title: String,
    pub notes: String,
    /// Files this task may change. No other running task may touch them.
    pub files: Vec<String>,
    /// Files that it only changes in a few places, like a shared config. Several running
    /// tasks may have the same ones, and git puts their changes together at the end.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shares: Vec<String>,
    /// Tasks that have to be done first.
    pub after: Vec<u32>,
    pub state: State,
    pub pc: String,
    pub session: String,
    /// Random text made when the task is taken. Whoever knows it, holds the task.
    pub key: String,
    pub started: u64,
    /// Last sign of life.
    pub beat: u64,
    /// True when unfinished commits are on GitHub.
    pub saved: bool,
    pub landed: String,
    /// Part of a plan that the user hasn't started yet.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub draft: bool,
    /// What only the user can answer. The task waits until they do.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub question: String,
    /// What the agent says it did, for the user.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub result: String,
}

#[derive(Serialize, Deserialize, Clone, PartialEq)]
pub struct Message {
    pub id: u64,
    pub at: u64,
    pub from: String,
    pub session: String,
    pub to: String,
    pub text: String,
}

impl Task {
    pub fn is_stale(&self) -> bool {
        self.state == State::Doing && now().saturating_sub(self.beat) > STALE_AFTER
    }

    /// Every file it may touch, whether it shares it or not.
    pub fn all_files(&self) -> Vec<String> {
        self.files.iter().chain(&self.shares).cloned().collect()
    }

    /// The first file that keeps two tasks from running together. Both may share a file,
    /// but if one of them wants it alone, the other has to wait.
    pub fn clash<'a>(&'a self, other: &'a Task) -> Option<&'a str> {
        overlap(&self.files, &other.files)
            .or_else(|| overlap(&self.files, &other.shares))
            .or_else(|| overlap(&self.shares, &other.files))
            .map(|(_, file)| file)
    }
}

impl Board {
    pub fn in_state(&self, state: State) -> impl Iterator<Item = &Task> {
        self.tasks.values().filter(move |task| task.state == state)
    }

    /// The running task that has one of these files for itself: (task, which of its files).
    pub fn holder(&self, files: &[String], except: u32) -> Option<(&Task, &str)> {
        self.in_state(State::Doing)
            .filter(|task| task.id != except)
            .find_map(|task| Some((task, overlap(files, &task.files)?.1)))
    }

    /// Why a task can't start yet. Empty means go.
    pub fn blockers(&self, task: &Task) -> Vec<String> {
        let mut reasons = Vec::new();
        if task.draft {
            reasons.push("its plan hasn't started, see: crew go".into());
        }
        if !task.question.is_empty() {
            reasons.push(format!("needs an answer: {}", task.question));
        }
        for id in &task.after {
            if self.tasks.get(id).is_some_and(|other| other.state != State::Done) {
                reasons.push(format!("needs #{id} first"));
            }
        }
        for other in self.in_state(State::Doing).filter(|other| other.id != task.id) {
            if let Some(file) = task.clash(other) {
                reasons.push(format!("#{} on {} is using {file}", other.id, other.pc));
            }
        }
        reasons
    }

    /// Whether agents are at work here, or could start right now.
    pub fn is_busy(&self) -> bool {
        self.in_state(State::Doing).next().is_some() || !self.ready().is_empty()
    }

    pub fn ready(&self) -> Vec<u32> {
        self.in_state(State::Todo)
            .filter(|task| self.blockers(task).is_empty())
            .map(|task| task.id)
            .collect()
    }
}

// --- which files clash --------------------------------------------------------------

/// Turn a path from the user into one fixed form: forward slashes, folders end in /*.
pub fn clean_pattern(text: &str, repo: &Path) -> Result<String> {
    let path = text.trim().replace('\\', "/");
    let path = path.trim_start_matches("./");
    let outside = path.is_empty() || path.starts_with('/') || path.contains(':');
    if outside || path.split('/').any(|part| part == "..") {
        return fail(format!("'{text}' must be a path inside the game folder, like src/client/Shop.luau"));
    }
    if let Some(folder) = path.strip_suffix('/') {
        return Ok(format!("{folder}/*"));
    }
    if !path.contains('*') && repo.join(path).is_dir() {
        return Ok(format!("{path}/*"));
    }
    Ok(path.to_string())
}

/// The same for a whole list. Agents like to write "a.luau,b.luau" as if it were one
/// file, which would match nothing and so protect nothing.
pub fn clean_patterns(texts: &[String], repo: &Path) -> Result<Vec<String>> {
    let mut clean = Vec::new();
    for part in texts.iter().flat_map(|text| split_list(text, repo)) {
        let pattern = clean_pattern(part, repo)?;
        if !clean.contains(&pattern) {
            clean.push(pattern);
        }
    }
    Ok(clean)
}

fn split_list<'a>(text: &'a str, repo: &Path) -> Vec<&'a str> {
    if !text.contains(',') || repo.join(text).exists() {
        return vec![text]; // a comma can really be part of a name
    }
    text.split(',').map(str::trim).filter(|part| !part.is_empty()).collect()
}

/// The first pair of patterns that could mean the same file.
///
/// `*` stands for anything, subfolders too. Upper and lower case count as the same,
/// because Windows treats them that way.
pub fn overlap<'a, 'b>(files: &'a [String], others: &'b [String]) -> Option<(&'a str, &'b str)> {
    for a in files {
        for b in others {
            if meet(a.to_ascii_lowercase().as_bytes(), b.to_ascii_lowercase().as_bytes()) {
                return Some((a, b));
            }
        }
    }
    None
}

/// Is there any text that both patterns match?
///
/// `same[i][j]` answers that for the rest of `a` from i and the rest of `b` from j.
/// Filling the table from the back means every answer it needs is already there.
fn meet(a: &[u8], b: &[u8]) -> bool {
    let mut same = vec![vec![false; b.len() + 1]; a.len() + 1];
    for i in (0..=a.len()).rev() {
        for j in (0..=b.len()).rev() {
            let (x, y) = (a.get(i), b.get(j));
            same[i][j] = match (x, y) {
                (None, None) => true,
                // a star matches nothing (move past it) or one more letter (stay on it)
                (Some(b'*'), _) => same[i + 1][j] || (y.is_some() && same[i][j + 1]),
                (_, Some(b'*')) => same[i][j + 1] || (x.is_some() && same[i + 1][j]),
                (Some(x), Some(y)) => x == y && same[i + 1][j + 1],
                _ => false,
            };
        }
    }
    same[0][0]
}

// --- git ------------------------------------------------------------------------------

/// Hooks set this, so git fails instead of opening a login window in the background.
pub static NO_LOGIN_WINDOW: AtomicBool = AtomicBool::new(false);

pub struct Output {
    pub ok: bool,
    pub out: String,
    pub err: String,
}

/// Stop Windows from flashing a console window for every command.
pub fn quiet(command: &mut Command) -> &mut Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    command
}

/// Start another crew that goes on when this one ends.
pub fn in_background(args: &[&str]) -> Result<()> {
    // Windows would hand our output on to it. Whoever reads that output, like an agent that
    // ran this command, would then wait until the other program ends too.
    for handle in [stdin().as_raw_handle(), stdout().as_raw_handle(), stderr().as_raw_handle()] {
        unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) };
    }
    let mut command = Command::new(env::current_exe()?);
    command.args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    quiet(&mut command).spawn()?;
    Ok(())
}

/// Run git and report what happened, good or bad.
pub fn try_git(repo: &Path, args: &[&str]) -> Result<Output> {
    run_git(repo, args, "", None)
}

/// Run git and return what it printed. A failure becomes an error.
pub fn git(repo: &Path, args: &[&str]) -> Result<String> {
    checked(args, try_git(repo, args)?)
}

fn checked(args: &[&str], done: Output) -> Result<String> {
    if done.ok {
        return Ok(done.out);
    }
    let reason = if done.err.is_empty() { done.out } else { done.err };
    fail(format!("git {} failed: {reason}", args[0]))
}

fn run_git(repo: &Path, args: &[&str], input: &str, author: Option<&Author>) -> Result<Output> {
    let mut command = Command::new("git");
    command
        .args(["-c", "core.longpaths=true", "-c", "core.quotepath=false"])
        // give up when the connection is dead for 20 seconds
        .args(["-c", "http.lowSpeedLimit=100", "-c", "http.lowSpeedTime=20"])
        .arg("-C")
        .arg(repo)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if NO_LOGIN_WINDOW.load(Ordering::Relaxed) {
        command.env("GCM_INTERACTIVE", "never");
    }
    if let Some(who) = author {
        command
            .env("GIT_AUTHOR_NAME", &who.name)
            .env("GIT_AUTHOR_EMAIL", &who.email)
            .env("GIT_COMMITTER_NAME", &who.name)
            .env("GIT_COMMITTER_EMAIL", &who.email);
    }
    let mut child = quiet(&mut command)
        .spawn()
        .map_err(|error| Problem::Other(format!("can't start git ({error}). Is it installed?")))?;
    // taking stdin out of child and dropping it tells git that the input has ended
    child.stdin.take().expect("stdin is piped").write_all(input.as_bytes())?;
    let done = child.wait_with_output()?;
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).trim_end().to_string();
    Ok(Output { ok: done.status.success(), out: text(&done.stdout), err: text(&done.stderr) })
}

// --- reading and writing ------------------------------------------------------------------

/// Get the newest board from GitHub, and its version (a commit id).
pub fn read(repo: &Path) -> Result<(Board, String)> {
    let got = fetch(repo, REF, REF)?;
    if !got.ok {
        if got.err.contains("couldn't find remote ref") {
            return fail("this game has no board yet. Run: crew init --base <branch>");
        }
        return fail(format!("can't reach the board: {}", got.err));
    }
    // look at one fixed version, because another crew on this PC can move REF at any moment
    let version = git(repo, &["rev-parse", REF])?;
    Ok((board_at(repo, &version)?, version))
}

/// Copy a branch from GitHub. Several agents on this PC may do that at the same moment.
/// Then git lets only one of them through, and the others have to try again.
pub fn fetch(repo: &Path, from: &str, to: &str) -> Result<Output> {
    let update = format!("+{from}:{to}");
    let args = ["fetch", "--quiet", "--no-tags", "--no-write-fetch-head", "origin", &update];
    let mut got = try_git(repo, &args)?;
    for _ in 0..10 {
        let collided = ["incorrect old value", "cannot lock ref", "unable to update local ref", ".lock"];
        if got.ok || !collided.iter().any(|text| got.err.contains(text)) {
            break;
        }
        sleep(Duration::from_millis(100 + random() % 300));
        got = try_git(repo, &args)?;
    }
    Ok(got)
}

/// The board as this PC last saw it. Doesn't use the internet.
pub fn cached(repo: &Path) -> Result<Board> {
    board_at(repo, REF)
}

fn board_at(repo: &Path, version: &str) -> Result<Board> {
    let mut board: Board = serde_json::from_str(&git(repo, &["show", &format!("{version}:board.json")])?)?;
    if board.version > VERSION {
        return fail("another PC has a newer crew. Run: crew update");
    }
    // boards from older versions can have several files in one entry
    for task in board.tasks.values_mut().filter(|task| task.state != State::Done) {
        task.files = clean_patterns(&task.files, repo)?;
    }
    Ok(board)
}

/// Try to save. False means someone else saved first.
fn write(repo: &Path, board: &Board, parent: &str, note: &str) -> Result<bool> {
    let text = serde_json::to_string_pretty(board)?;
    let store = ["hash-object", "-w", "--stdin"];
    let blob = checked(&store, run_git(repo, &store, &text, None)?)?;
    let listing = format!("100644 blob {blob}\tboard.json\n");
    let tree = checked(&["mktree"], run_git(repo, &["mktree"], &listing, None)?)?;
    let mut args = vec!["commit-tree", &tree, "-m", note];
    if !parent.is_empty() {
        args.extend(["-p", parent]);
    }
    let commit = checked(&args, run_git(repo, &args, "", Some(&board.author))?)?;
    // the lease means: only accept this if the board is still the version we read
    let lease = format!("--force-with-lease={REF}:{parent}");
    let sent = try_git(repo, &["push", "--quiet", &lease, "origin", &format!("{commit}:{REF}")])?;
    if sent.ok {
        try_git(repo, &["update-ref", REF, &commit])?; // if this fails, the next read gets it anyway
        return Ok(true);
    }
    let newest = git(repo, &["ls-remote", "origin", REF])?;
    if newest.split('\t').next() == Some(parent) {
        return fail(format!("can't save the board: {}", sent.err)); // nobody was faster, so it is a real failure
    }
    Ok(false)
}

/// Read the board, let `edit` change it, and save it.
///
/// If another PC saved in between, start over with the newer board. That means `edit`
/// can run more than once.
pub fn change<T>(repo: &Path, note: &str, edit: impl Fn(&mut Board) -> Result<T>) -> Result<(Board, T)> {
    let git_folder = git(repo, &["rev-parse", "--path-format=absolute", "--git-common-dir"])?;
    let _lock = lock(&PathBuf::from(git_folder).join("crew.lock"))?; // let go when this function ends
    for attempt in 1..=12 {
        let (mut board, version) = read(repo)?;
        let before = board.clone();
        let result = edit(&mut board)?;
        if board == before {
            return Ok((board, result));
        }
        // older versions would forget these and hand out the task anyway
        let is_new = |task: &Task| task.draft || !task.question.is_empty() || !task.shares.is_empty();
        if !board.check.is_empty() || board.tasks.values().any(is_new) {
            board.version = VERSION;
        }
        let extra = board.messages.len().saturating_sub(KEEP_MESSAGES);
        board.messages.drain(..extra);
        if write(repo, &board, &version, note)? {
            return Ok((board, result));
        }
        sleep(Duration::from_millis(100 * attempt + random() % (400 * attempt)));
    }
    fail("the board is too busy right now, try again in a minute")
}

pub fn create(repo: &Path, base: &str, author: Author) -> Result<()> {
    let board = Board {
        version: 1, // it goes up by itself once something needs the newer one
        base: base.to_string(),
        check: String::new(),
        author,
        next_id: 1,
        tasks: BTreeMap::new(),
        messages: Vec::new(),
        next_message: 1,
        pcs: BTreeMap::new(),
    };
    if write(repo, &board, "", "started the board")? {
        return Ok(());
    }
    fail("this game already has a board. Run: crew join .")
}

/// Let one process on this PC through at a time. Windows drops the lock by itself when
/// the process ends, even in a crash, so it can't get stuck.
pub fn lock(path: &Path) -> Result<File> {
    let file = OpenOptions::new().create(true).truncate(false).write(true).open(path)?;
    let start = Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(TryLockError::WouldBlock) if start.elapsed() < Duration::from_secs(90) => {
                sleep(Duration::from_millis(50));
            }
            Err(TryLockError::WouldBlock) => {
                return fail("another crew command on this PC is taking too long, try again");
            }
            Err(TryLockError::Error(error)) => return Err(error.into()),
        }
    }
}

// --- small helpers ----------------------------------------------------------------------------

/// Seconds since 1970.
pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |time| time.as_secs())
}

/// Rust seeds each RandomState randomly, which saves us a library.
pub fn random() -> u64 {
    RandomState::new().build_hasher().finish()
}

pub fn age(since: u64) -> String {
    let minutes = now().saturating_sub(since) / 60;
    match minutes {
        0..60 => format!("{minutes}m"),
        60..1440 => format!("{}h {}m", minutes / 60, minutes % 60),
        _ => format!("{}d", minutes / 1440),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clash(a: &str, b: &str) -> bool {
        overlap(&[a.to_string()], &[b.to_string()]).is_some()
    }

    #[test]
    fn finds_patterns_that_share_a_file() {
        assert!(clash("src/client/Shop.luau", "src/client/Shop.luau"));
        assert!(clash("src/client/*", "src/client/ui/Shop.luau"));
        assert!(clash("src/*", "src/client/*"));
        assert!(clash("SRC/client/shop.luau", "src/client/*"));
        assert!(clash("src/*View.luau", "src/client/*"));
        assert!(clash("*", "anything"));
    }

    #[test]
    fn lets_different_files_run_together() {
        assert!(!clash("src/client/*", "src/server/*"));
        assert!(!clash("src/client/Shop.luau", "src/client/ShopView.luau"));
        assert!(!clash("src/client/*View.luau", "src/client/*Scene.luau"));
        assert!(!clash("src/client/*", "src/client2/A.luau"));
        assert!(!clash("a*b", "a*c"));
    }

    #[test]
    fn splits_lists_that_were_written_with_commas() {
        let texts = ["src/A.luau,src/B.luau, src/".to_string(), "src/A.luau".to_string()];
        assert_eq!(clean_patterns(&texts, Path::new(".")).unwrap(), ["src/A.luau", "src/B.luau", "src/*"]);
    }

    #[test]
    fn cleans_paths_and_refuses_ones_outside() {
        let here = Path::new(".");
        assert_eq!(clean_pattern("src\\client\\", here).unwrap(), "src/client/*");
        assert_eq!(clean_pattern("./src", here).unwrap(), "src/*"); // a real folder in this repo
        assert_eq!(clean_pattern("src/New.luau", here).unwrap(), "src/New.luau");
        for bad in ["../other", "C:/Windows", "/etc", "", "src/../../x"] {
            assert!(clean_pattern(bad, here).is_err(), "{bad}");
        }
    }
}
