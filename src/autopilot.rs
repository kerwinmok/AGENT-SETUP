//! Agents that do one task after the other by themselves, until the board is empty.
//!
//! This is a program of its own in the background. For every agent it takes a task, starts
//! Claude Code in that task's folder without a window, and waits until the task is merged
//! or has a question for you. It never uses a mode that skips Claude's own safety checks:
//! what would need your yes is refused, and the agent has to find another way or ask.

use std::collections::BTreeMap;
use std::env;
use std::ffi::c_void;
use std::fs::{self, File, TryLockError};
use std::io::{BufRead, BufReader, Write};
use std::mem::size_of;
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::ptr::null;
use std::sync::mpsc::{Receiver, channel};
use std::thread::{self, JoinHandle, sleep};
use std::time::{Duration, Instant};

use serde_json::Value;
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation, SetInformationJobObject,
};

use crate::board::{Problem, Result, Task, age, fail, in_background, now, quiet, read};
use crate::local::{self, Config, Worker};
use crate::work::{self, Job};
use crate::{awake, setup};

pub const MOST_AGENTS: usize = 4;
pub const NOT_SIGNED_IN: &str = "Claude isn't signed in for the autopilot on this PC yet. Run: crew autopilot --sign-in";
/// The first Claude Code that can refuse questions instead of waiting for an answer.
const OLDEST_CLAUDE: [u32; 3] = [2, 1, 259];
/// Between looks at the boards when there is nothing to do.
const LOOK_AGAIN: Duration = Duration::from_secs(45);
/// How often an agent that stopped too early is sent back to work.
const NUDGES: u32 = 3;
/// How often in a row Claude may break down before we give up.
const BREAKDOWNS: u32 = 3;
/// Without any news for this long, an agent hangs.
const SILENCE: u64 = 45 * 60;
/// When Claude doesn't say until when a usage limit lasts.
const LIMIT_WAIT: Duration = Duration::from_secs(15 * 60);
/// How often the board hears that we are still on it.
const BEAT_EVERY: u64 = 5 * 60;

// --- switching it on and off ------------------------------------------------------------

/// Start the agents, now and after every restart of this PC.
pub fn turn_on(agents: Option<usize>, studio: Option<bool>) -> Result<()> {
    if local::load()?.repos.is_empty() {
        return fail("this PC has no games yet. In a game's folder, run: crew join .");
    }
    let claude = find_claude()?;
    if !is_signed_in(&claude)? {
        return fail(NOT_SIGNED_IN);
    }
    adjust(agents, studio)?;
    local::edit(|config| {
        config.autopilot.on = true;
        config.autopilot.now = false;
        config.autopilot.problem.clear();
    })?;
    setup::start_with_windows("autopilot", true)?;
    start()
}

/// Change how it works. Agents that are running notice it at their next task.
pub fn adjust(agents: Option<usize>, studio: Option<bool>) -> Result<()> {
    local::edit(|config| {
        let pilot = &mut config.autopilot;
        pilot.agents = agents.unwrap_or(pilot.agents).clamp(1, MOST_AGENTS);
        pilot.studio = studio.unwrap_or(pilot.studio);
    })
}

/// Let the running tasks finish first, or stop right `at_once` and go on with them later.
pub fn turn_off(at_once: bool) -> Result<()> {
    local::edit(|config| {
        config.autopilot.on = false; // the background program sees this
        config.autopilot.now = at_once;
    })?;
    setup::start_with_windows("autopilot", false)
}

fn start() -> Result<()> {
    in_background(&["autopilot", "--here"])
}

pub fn is_running() -> bool {
    let free = open_lock().is_ok_and(|file| file.try_lock().is_ok());
    !free
}

/// Only one background program may run. Windows opens this lock when it ends, even after a crash.
fn open_lock() -> Result<File> {
    fs::create_dir_all(folder())?;
    Ok(File::options().create(true).truncate(false).write(true).open(folder().join("running.lock"))?)
}

/// Here are the agents' logs.
pub fn folder() -> PathBuf {
    local::home().join("autopilot")
}

pub fn log_file(agent: usize) -> PathBuf {
    folder().join(format!("agent-{agent}.log"))
}

/// Let the user sign in to Claude in the browser. The autopilot needs this once per PC,
/// because Claude Code can't use the sign-in of the desktop app.
pub fn sign_in() -> Result<()> {
    let claude = find_claude()?;
    if !is_signed_in(&claude)? {
        without_session(&mut Command::new(&claude)).args(["auth", "login"]).status()?;
        if !is_signed_in(&claude)? {
            return fail("the sign-in didn't work, try again");
        }
    }
    println!("Claude is signed in. Start the agents with: crew autopilot");
    Ok(())
}

/// The same in a window of its own, for the dashboard.
pub fn sign_in_window() -> Result<()> {
    const NEW_WINDOW: u32 = 0x10;
    let program = env::current_exe()?;
    let script = format!("/d /s /c \"\"{}\" autopilot --sign-in || pause\"", program.display());
    Command::new("cmd").raw_arg(script).creation_flags(NEW_WINDOW).spawn()?;
    Ok(())
}

/// What it is doing, as short text.
pub fn describe(config: &Config) -> String {
    let pilot = &config.autopilot;
    if !pilot.problem.is_empty() {
        return format!("Stopped: {}", pilot.problem);
    }
    let running = is_running();
    let mut lines = vec![match (pilot.on, running) {
        (true, _) => format!("On, {} agent(s) on this PC", pilot.agents),
        (false, true) => "Stopping, the running tasks still finish".into(),
        (false, false) => "Off. Start it with: crew autopilot".into(),
    }];
    if running {
        for (number, worker) in &pilot.workers {
            lines.push(format!("agent {number}: {} ({})", worker.text, age(worker.since)));
        }
    }
    lines.join("\n")
}

// --- finding Claude -----------------------------------------------------------------------

pub fn find_claude() -> Result<PathBuf> {
    let mut places: Vec<PathBuf> = match env::var_os("CREW_CLAUDE") {
        Some(program) => vec![program.into()],
        None => vec![local::user_folder().join(".local/bin/claude.exe"), "claude".into()],
    };
    if env::var_os("CREW_CLAUDE").is_none() {
        places.extend(app_copies());
    }
    let mut too_old = false;
    for place in places {
        match version(&place) {
            Some(found) if found >= OLDEST_CLAUDE => return Ok(place),
            Some(_) => too_old = true,
            None => {}
        }
    }
    fail(if too_old {
        "Claude Code on this PC is too old. In PowerShell, run: claude update"
    } else {
        "Claude Code isn't installed on this PC. In PowerShell, run: winget install Anthropic.ClaudeCode"
    })
}

/// The desktop app brings its own Claude Code. Newest first.
fn app_copies() -> Vec<PathBuf> {
    let list = |folder: &Path| -> Vec<PathBuf> {
        fs::read_dir(folder).into_iter().flatten().flatten().map(|entry| entry.path()).collect()
    };
    let Some(data) = env::var_os("LOCALAPPDATA") else { return Vec::new() };
    let mut found: Vec<PathBuf> = list(&Path::new(&data).join("Claude-Data"))
        .iter()
        .flat_map(|account| list(&account.join("claude-code")))
        .flat_map(|version| list(&version))
        .map(|build| build.join("claude.exe"))
        .filter(|program| program.exists())
        .collect();
    found.sort_by_key(|program| fs::metadata(program).and_then(|file| file.modified()).ok());
    found.reverse();
    found
}

/// Claude Code prints something like "2.1.358 (Claude Code)".
fn version(program: &Path) -> Option<[u32; 3]> {
    let done = without_session(quiet(Command::new(program).arg("--version"))).output().ok()?;
    let text = String::from_utf8_lossy(&done.stdout);
    let mut parts = text.split_whitespace().next()?.split('.').map(|part| part.parse().ok());
    Some([parts.next()??, parts.next()??, parts.next()??])
}

fn is_signed_in(claude: &Path) -> Result<bool> {
    let done = without_session(quiet(Command::new(claude).args(["auth", "status"]))).output()?;
    Ok(done.status.success())
}

/// Crew may have been started by an agent. The settings of that chat must not leak into a
/// new one. An API key must not either, because then Claude costs extra money.
fn without_session(command: &mut Command) -> &mut Command {
    const KEEP: [&str; 2] = ["CLAUDE_CONFIG_DIR", "CLAUDE_CODE_GIT_BASH_PATH"];
    for (name, _) in env::vars_os() {
        let text = name.to_string_lossy().to_uppercase();
        if (text.starts_with("CLAUDE") || text.starts_with("ANTHROPIC_")) && !KEEP.contains(&text.as_str()) {
            command.env_remove(&name);
        }
    }
    command
}

// --- the background program ---------------------------------------------------------------

/// Look after the agents until the autopilot is switched off or crew is replaced by a
/// newer version.
pub fn serve() -> Result<()> {
    let lock = open_lock()?;
    let began = Instant::now();
    loop {
        match lock.try_lock() {
            Ok(()) => break,
            Err(TryLockError::WouldBlock) if began.elapsed() < Duration::from_secs(10) => {
                sleep(Duration::from_millis(300)); // the last one is just ending
            }
            Err(TryLockError::WouldBlock) => return Ok(()), // it goes on by itself
            Err(TryLockError::Error(error)) => return Err(error.into()),
        }
    }
    awake::keep(true, false);
    let claude = find_claude()?;
    let program = env::current_exe()?;
    let changed = || fs::metadata(&program).and_then(|file| file.modified()).ok();
    let installed = changed();
    let mut agents: BTreeMap<usize, JoinHandle<()>> = BTreeMap::new();
    loop {
        let pilot = local::load()?.autopilot;
        let outdated = changed().is_some_and(|time| Some(time) != installed);
        agents.retain(|_, agent| !agent.is_finished());
        if pilot.on && !outdated {
            for number in 1..=MOST_AGENTS {
                // an agent that is no longer wanted still has to finish what it began
                let has_work = pilot.workers.get(&number).is_some_and(|worker| !worker.chat.is_empty());
                if (number <= pilot.agents || has_work) && !agents.contains_key(&number) {
                    let claude = claude.clone();
                    agents.insert(number, thread::spawn(move || run_agent(number, &claude, installed)));
                }
            }
        } else if agents.is_empty() {
            drop(lock);
            if pilot.on {
                sleep(Duration::from_secs(1)); // let the installer finish
                start()?;
            }
            return Ok(());
        }
        sleep(Duration::from_secs(1));
    }
}

/// One agent: task after task, until it isn't wanted any more.
fn run_agent(number: usize, claude: &Path, installed: Option<std::time::SystemTime>) {
    let mut first = true;
    loop {
        let worker = Agent { number, claude };
        let Ok(config) = local::load() else { return };
        let pilot = &config.autopilot;
        let unfinished = pilot.workers.get(&number).filter(|worker| !worker.chat.is_empty()).cloned();
        let newest = env::current_exe().and_then(fs::metadata).and_then(|file| file.modified()).ok();
        let wanted = pilot.on && newest.is_none_or(|time| Some(time) == installed);
        if !wanted || (number > pilot.agents && !(first && unfinished.is_some())) {
            return;
        }
        first = false;
        let result = match unfinished {
            Some(saved) => worker.carry_on(&config, &saved),
            None => worker.find_work(&config),
        };
        match result {
            Ok(true) => {} // look for the next one right away
            Ok(false) => {
                worker.rest(LOOK_AGAIN);
            }
            Err(Problem::Lost(_)) => worker.forget(), // someone took the task back, so look for another one
            Err(problem) => {
                worker.show(&problem.to_string()); // usually GitHub can't be reached
                worker.rest(LOOK_AGAIN);
            }
        }
    }
}

struct Agent<'a> {
    number: usize,
    claude: &'a Path,
}

/// How a Claude run ended.
struct End {
    /// Claude's last words.
    said: String,
    trouble: Trouble,
}

#[derive(PartialEq, Debug)]
enum Trouble {
    None,
    /// The user wants it to stop right now.
    Stopped,
    SignedOut,
    Limit,
    NoChat,
    Other,
}

/// The log keeps earlier tasks too, so that the user can read in the morning what happened.
fn start_log(agent: usize, title: &str) {
    let path = log_file(agent);
    let is_long = fs::metadata(&path).is_ok_and(|file| file.len() > 2_000_000);
    let log = fs::OpenOptions::new().create(true).append(!is_long).write(true).truncate(is_long).open(path);
    let _ = log.and_then(|mut log| writeln!(log, "\n===== {title} ====="));
}

impl Agent<'_> {
    /// Change what this PC remembers about the agent.
    fn note(&self, change: impl FnOnce(&mut Worker)) {
        // a full disk is the only way this fails, and then the user has bigger worries
        let _ = local::edit(|config| change(config.autopilot.workers.entry(self.number).or_default()));
    }

    fn show(&self, text: &str) {
        let text = text.lines().next().unwrap_or_default().to_string();
        self.note(|worker| {
            if worker.text != text {
                worker.text = text;
                worker.since = now();
            }
        });
    }

    fn forget(&self) {
        self.note(|worker| {
            worker.chat.clear();
            worker.folder.clear();
            worker.started = false;
        });
    }

    fn is_wanted(&self) -> bool {
        local::load().is_ok_and(|config| config.autopilot.on)
    }

    /// Wait, but notice quickly when the autopilot is switched off.
    fn rest(&self, time: Duration) -> bool {
        let start = Instant::now();
        let time = if env::var_os("CREW_CLAUDE").is_some() { Duration::from_secs(1) } else { time }; // tests hurry
        while start.elapsed() < time {
            if !self.is_wanted() {
                return false;
            }
            sleep(Duration::from_secs(1));
        }
        true
    }

    /// Stop everything and tell the user why.
    fn give_up(&self, why: &str) {
        let _ = local::edit(|config| {
            config.autopilot.on = false;
            config.autopilot.problem = why.to_string();
        });
        let _ = setup::start_with_windows("autopilot", false);
    }

    /// Take a task in any of the games. False if nothing can start.
    fn find_work(&self, config: &Config) -> Result<bool> {
        let chat = new_chat_id()?;
        let mut offline = None;
        for repo in config.repos.iter().filter(|repo| Path::new(repo).exists()) {
            let repo = Path::new(repo);
            let taken = match read(repo) {
                Ok((board, _)) if board.ready().is_empty() => continue,
                Ok(_) => work::take(repo, None, &local::short(&chat)),
                Err(problem) => Err(problem),
            };
            let taken = match taken {
                Ok(taken) => taken,
                Err(Problem::Waiting(_)) => continue, // someone else was faster
                Err(problem) => {
                    offline = Some(problem);
                    continue;
                }
            };
            self.note(|worker| {
                *worker = Worker {
                    text: format!("#{} {}", taken.task.id, taken.task.title),
                    since: now(),
                    folder: taken.folder.clone(),
                    chat: chat.clone(),
                    started: false,
                }
            });
            start_log(self.number, &format!("#{} {}", taken.task.id, taken.task.title));
            let prompt = first_prompt(&taken.task, taken.port, self.may_use_studio(config));
            return self.do_task(&taken.folder, &chat, false, &prompt);
        }
        match offline {
            Some(problem) => Err(problem),
            None => {
                self.show("Waiting for a task that can start");
                Ok(false)
            }
        }
    }

    /// Go on with a task from before a restart.
    fn carry_on(&self, config: &Config, saved: &Worker) -> Result<bool> {
        let Some(tree) = config.trees.get(&saved.folder).filter(|tree| tree.session == local::short(&saved.chat)) else {
            self.forget();
            return Ok(true);
        };
        let job = Job { folder: saved.folder.clone(), tree: tree.clone() };
        let task = job.owned(&mut read(Path::new(&tree.repo))?.0)?.clone();
        self.show(&format!("#{} {}", task.id, task.title));
        let prompt = if saved.started {
            "You were interrupted, for example because this PC restarted. See with git status and git log where you \
             are, then finish your task as described before."
                .to_string()
        } else {
            first_prompt(&task, tree.port, self.may_use_studio(config))
        };
        self.do_task(&saved.folder, &saved.chat, saved.started, &prompt)
    }

    fn may_use_studio(&self, config: &Config) -> bool {
        self.number == 1 && config.autopilot.studio // two agents in one Studio disturb each other
    }

    /// Run Claude until the task is merged or has a question for the user.
    fn do_task(&self, folder: &str, chat: &str, mut started: bool, prompt: &str) -> Result<bool> {
        let (first, mut prompt) = (prompt, prompt.to_string());
        let (mut nudges, mut breakdowns) = (0, 0);
        loop {
            let Some(job) = held(folder, chat)? else {
                self.forget();
                return Ok(true);
            };
            let title = local::load()?.autopilot.workers.get(&self.number).map(|worker| worker.text.clone());
            let end = self.run_claude(&job, chat, started, &prompt)?;
            started |= end.trouble != Trouble::NoChat;
            let Some(job) = held(folder, chat)? else {
                self.forget();
                return Ok(true); // merged, or it asked the user something
            };
            match end.trouble {
                Trouble::Stopped => return Ok(false), // it stays ours, and goes on with the next start
                Trouble::None if nudges < NUDGES => {
                    nudges += 1;
                    breakdowns = 0;
                    prompt = "Your task isn't finished yet, because it isn't merged. Go on with it. When it works, run \
                              crew done. If only the user can help, run: crew stuck \"your question\". Nobody reads \
                              your answers here."
                        .into();
                }
                Trouble::None => {
                    job.commit_rest()?;
                    job.ask(&format!("The agent couldn't finish this by itself. It said last: {}", shorten(&end.said, 600)))?;
                    self.forget();
                    return Ok(true);
                }
                Trouble::SignedOut => {
                    self.give_up(NOT_SIGNED_IN);
                    return Ok(false);
                }
                Trouble::Limit => {
                    self.show("Waiting for your Claude usage limit");
                    if !self.wait_with_signs_of_life(&job, LIMIT_WAIT)? {
                        return Ok(false);
                    }
                    self.show(&title.unwrap_or_default());
                    prompt = "Go on where you stopped.".into();
                }
                Trouble::NoChat => {
                    started = false; // it was cut off before Claude saved anything
                    self.note(|worker| worker.started = false);
                    prompt = first.to_string();
                    breakdowns += 1;
                }
                Trouble::Other => {
                    breakdowns += 1;
                    prompt = "Go on where you stopped.".into();
                }
            }
            if breakdowns >= BREAKDOWNS {
                self.give_up(&format!("Claude keeps failing. It said last: {}", shorten(&end.said, 300)));
                return Ok(false);
            }
            if breakdowns > 0 && !self.rest(pause(breakdowns)) {
                return Ok(false);
            }
        }
    }

    fn wait_with_signs_of_life(&self, job: &Job, time: Duration) -> Result<bool> {
        for _ in 0..time.as_secs() / 60 {
            job.beat_if_due(BEAT_EVERY)?;
            if !self.rest(Duration::from_secs(60)) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Start Claude in the task's folder and watch it until it ends.
    fn run_claude(&self, job: &Job, chat: &str, resume: bool, prompt: &str) -> Result<End> {
        let config = local::load()?;
        let errors = folder().join(format!("agent-{}.err", self.number));
        let mut command = Command::new(self.claude);
        quiet(without_session(&mut command))
            .current_dir(&job.folder)
            .args(["-p", "--output-format", "stream-json", "--verbose"])
            // auto mode checks every action itself, and what it isn't sure about is refused
            .args(["--permission-mode", "auto", "--permission-prompts", "none"])
            .args([if resume { "--resume" } else { "--session-id" }, chat])
            // no mail, files or paid tools that are connected to the user's account
            .arg("--strict-mcp-config")
            .env("PATH", path_with_crew()?)
            .env("CLAUDE_CODE_RETRY_WATCHDOG", "1") // waits for usage limits by itself
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(File::create(&errors)?);
        let studio = Path::new(&job.folder).join(".mcp.json");
        if self.may_use_studio(&config) && studio.exists() {
            command.arg("--mcp-config").arg(studio);
        }
        let mut child = command.spawn()?;
        let _group = Group::around(&child)?; // ends everything Claude started, when this function returns
        let mut input = child.stdin.take().expect("we asked for it");
        let _ = input.write_all(prompt.as_bytes()); // if Claude ended already, we see that below
        drop(input);
        let news = read_news(&mut child, log_file(self.number));
        let mut end = self.watch(job, chat, &mut child, &news)?;
        if end.said.is_empty() {
            end.said = last_lines(&errors);
            if end.trouble == Trouble::Other {
                end.trouble = what_trouble(&end.said);
            }
        }
        Ok(end)
    }

    fn watch(&self, job: &Job, chat: &str, child: &mut Child, news: &Receiver<News>) -> Result<End> {
        let title = local::load()?.autopilot.workers.get(&self.number).map(|worker| worker.text.clone()).unwrap_or_default();
        let (mut hangs_at, mut limited) = (now() + SILENCE, false);
        let mut result = None;
        loop {
            let mut ended = child.try_wait()?.is_some();
            while let Ok(item) = news.recv_timeout(Duration::from_millis(if ended { 300 } else { 1000 })) {
                hangs_at = now() + SILENCE;
                if limited && !matches!(item, News::Limit(_)) {
                    limited = false;
                    self.show(&title);
                }
                match item {
                    News::Started => self.note(|worker| worker.started = true),
                    News::Busy => {}
                    News::Limit(until) => {
                        limited = true;
                        hangs_at = until.max(now()) + SILENCE;
                        let left = until.saturating_sub(now()).div_ceil(60);
                        self.show(&format!("{title}: waiting for your Claude usage limit, {left} more min"));
                    }
                    News::Result { failed, said } => {
                        // it may still wait for something in the background, which is only useful before the merge
                        ended |= held(&job.folder, chat)?.is_none();
                        result = Some((failed, said));
                    }
                }
                if ended {
                    break;
                }
            }
            let pilot = local::load()?.autopilot;
            let trouble = if !pilot.on && pilot.now {
                Trouble::Stopped
            } else if ended {
                match &result {
                    Some((false, _)) => Trouble::None,
                    Some((true, said)) => what_trouble(said),
                    None => Trouble::Other,
                }
            } else if now() > hangs_at {
                Trouble::Other
            } else {
                match job.beat_if_due(BEAT_EVERY) {
                    Err(Problem::Lost(text)) => return Err(Problem::Lost(text)),
                    _ => continue, // offline for a moment is fine
                }
            };
            return Ok(End { said: result.map(|(_, said)| said).unwrap_or_default(), trouble });
        }
    }
}

/// The task folder, as long as it is still this chat's.
fn held(folder: &str, chat: &str) -> Result<Option<Job>> {
    let config = local::load()?;
    let tree = config.trees.get(folder).filter(|tree| !tree.lost && tree.session == local::short(chat));
    Ok(tree.map(|tree| Job { folder: folder.to_string(), tree: tree.clone() }))
}

/// Wait longer every time: 1 minute, then 5.
fn pause(breakdowns: u32) -> Duration {
    Duration::from_secs(60 * 5_u64.pow(breakdowns - 1))
}

/// So that the agents find the crew command, even if Windows wasn't restarted since setup.
fn path_with_crew() -> Result<std::ffi::OsString> {
    let program = env::current_exe()?;
    let mut folders: Vec<PathBuf> = program.parent().map(PathBuf::from).into_iter().collect();
    folders.extend(env::split_paths(&env::var_os("PATH").unwrap_or_default()));
    env::join_paths(folders).map_err(|error| Problem::Other(format!("the Path has an unusual folder: {error}")))
}

/// A random id in the form that Claude Code expects (a "version 4 UUID").
fn new_chat_id() -> Result<String> {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes).map_err(|error| Problem::Other(format!("no random numbers: {error}")))?;
    bytes[6] = bytes[6] & 0x0f | 0x40;
    bytes[8] = bytes[8] & 0x3f | 0x80;
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    Ok(format!("{}-{}-{}-{}-{}", &hex[..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..]))
}

fn first_prompt(task: &Task, port: u16, studio: bool) -> String {
    let list = |files: &[String]| if files.is_empty() { "none".to_string() } else { files.join(" ") };
    let studio = if studio {
        "If this game has tools for Roblox Studio, you may use them. Open the place file that you built from this folder, \
         and close only what you opened."
    } else {
        "Don't use Roblox Studio, another agent or the user has it. Test without it, and write in your result what still \
         has to be tried in Studio."
    };
    let before = if task.saved {
        "\nSomeone already started this task. Read the commits on this branch first.\n"
    } else {
        ""
    };
    format!(
        "You do one task of a game by yourself. The user planned it and switched on crew's autopilot, so they already \
said yes to committing it and to merging it with crew done. Nobody can answer questions while you work.

Task #{id}: {title}
{notes}
{before}
Files only you may change: {files}
Files that other agents change too, so touch only the lines you need: {shares}

How to work:
1. This folder is your own copy of the game on its own branch. Stay inside it. Read the game's own rules first \
(CLAUDE.md, HANDOFF.md or docs/HANDOFF.md) and follow them.
2. Need another file? Just edit it, and crew reserves it for you or refuses. For shell commands, run first: crew claim <file>
3. Commit in small steps, following the user's commit rules.
4. Test it. Rojo may use port {port}. {studio}
5. When it works, run: crew done --result \"what you did, and what the user should try out\"
   It merges your work with everyone else's. If it reports a problem, do what it says and run it again.
6. After crew done worked, write one sentence and stop. Don't take another task.

If something small isn't decided, pick what fits the game best and mention it in the result. If you can't go on without \
the user, or you tried three times and it still fails, commit and run: crew stuck \"your question, and what you suggest\"

Never publish the game, spend Robux, change who can play, or upload anything unless the game's own rules allow it. \
If the task needs that, do the rest and say so in the result.",
        id = task.id,
        title = task.title,
        notes = task.notes,
        files = list(&task.files),
        shares = list(&task.shares),
    )
}

// --- what Claude tells us -------------------------------------------------------------------

enum News {
    /// The chat exists now, so it can be continued later.
    Started,
    Busy,
    /// A usage limit, and until when it lasts.
    Limit(u64),
    Result { failed: bool, said: String },
}

/// Claude prints one line of JSON for everything it does. A thread of its own reads them,
/// because waiting for a line would keep us from noticing that the user wants to stop.
fn read_news(child: &mut Child, log: PathBuf) -> Receiver<News> {
    let (sender, news) = channel();
    let output = child.stdout.take().expect("we asked for it");
    thread::spawn(move || {
        let mut log = File::options().create(true).append(true).open(log).ok();
        for line in BufReader::new(output).lines().map_while(std::result::Result::ok) {
            let Ok(event) = serde_json::from_str::<Value>(&line) else { continue };
            if let Some(log) = &mut log {
                let _ = write!(log, "{}", for_people(&event));
            }
            if sender.send(understand(&event)).is_err() {
                return;
            }
        }
    });
    news
}

fn understand(event: &Value) -> News {
    match (event["type"].as_str(), event["subtype"].as_str()) {
        (Some("system"), Some("init")) => News::Started,
        (Some("system"), Some("api_retry")) => match event["usage_limit"]["resets_at"].as_u64() {
            Some(until) => News::Limit(until),
            None => News::Busy,
        },
        (Some("result"), _) => News::Result {
            failed: event["is_error"].as_bool().unwrap_or(false),
            said: event["result"].as_str().unwrap_or_default().to_string(),
        },
        _ => News::Busy,
    }
}

/// The log is for the user, so it only has what Claude says and does.
fn for_people(event: &Value) -> String {
    let mut text = String::new();
    for part in event["message"]["content"].as_array().into_iter().flatten() {
        if event["type"] != "assistant" {
            break;
        }
        if let Some(words) = part["text"].as_str() {
            text += &format!("\n{}\n", words.trim());
        } else if let Some(tool) = part["name"].as_str() {
            let input = &part["input"];
            let about = ["command", "file_path", "pattern", "description"].iter().find_map(|key| input[key].as_str());
            text += &format!("  {tool}: {}\n", shorten(about.unwrap_or_default(), 160));
        }
    }
    if event["type"] == "result" && event["is_error"] == true {
        text += &format!("\nProblem: {}\n", event["result"].as_str().unwrap_or_default());
    }
    text
}

fn what_trouble(said: &str) -> Trouble {
    let text = said.to_lowercase();
    let has = |words: &[&str]| words.iter().any(|word| text.contains(word));
    if has(&["no conversation found"]) {
        Trouble::NoChat
    } else if has(&["/login", "not logged in", "auth login", "authenticat", "oauth"]) {
        Trouble::SignedOut
    } else if has(&["usage limit", "session limit", "weekly limit", "hit your limit", "limit reached", "rate limit"]) {
        Trouble::Limit
    } else {
        Trouble::Other
    }
}

fn shorten(text: &str, length: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= length { flat } else { flat.chars().take(length).collect::<String>() + "..." }
}

fn last_lines(file: &Path) -> String {
    let text = String::from_utf8_lossy(&fs::read(file).unwrap_or_default()).into_owned();
    let lines: Vec<&str> = text.trim().lines().collect();
    lines[lines.len().saturating_sub(5)..].join("\n")
}

// --- ending programs ------------------------------------------------------------------------

/// A Windows "job object": a group of programs that end together. Claude starts others, like
/// Rojo, and they would stay behind if we only ended Claude.
struct Group(HANDLE);

impl Group {
    fn around(child: &Child) -> Result<Group> {
        unsafe {
            let group = Group(CreateJobObjectW(null(), null()));
            let mut rules = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            rules.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let size = size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32;
            let pointer = (&raw const rules).cast::<c_void>();
            if SetInformationJobObject(group.0, JobObjectExtendedLimitInformation, pointer, size) == 0
                || AssignProcessToJobObject(group.0, child.as_raw_handle()) == 0
            {
                return Err(std::io::Error::last_os_error().into());
            }
            Ok(group)
        }
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn makes_ids_that_claude_accepts() {
        let id = new_chat_id().unwrap();
        let lengths: Vec<usize> = id.split('-').map(str::len).collect();
        assert_eq!(lengths, [8, 4, 4, 4, 12]);
        assert_eq!(&id[14..15], "4");
        assert_ne!(id, new_chat_id().unwrap());
    }

    #[test]
    fn understands_why_claude_stopped() {
        assert_eq!(what_trouble("Not logged in · Please run /login"), Trouble::SignedOut);
        assert_eq!(what_trouble("You've hit your weekly limit · resets 3pm"), Trouble::Limit);
        assert_eq!(what_trouble("No conversation found with session ID: 1"), Trouble::NoChat);
        assert_eq!(what_trouble("API Error: 500"), Trouble::Other);
    }
}
