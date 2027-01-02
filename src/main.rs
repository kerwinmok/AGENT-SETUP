//! The crew command. This file only reads the command line and prints results.

mod app;
mod autopilot;
mod awake;
mod board;
mod gemini;
mod hook;
mod local;
mod merge;
mod phone;
mod remote;
mod screen;
mod setup;
mod tailscale;
mod work;

use std::env;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::thread::sleep;
use std::time::{Duration, Instant};

use clap::{Parser, Subcommand};

use board::{Board, Problem, Result, fail, read};

/// Lets coding agents on several PCs share one game without clashing.
#[derive(Parser)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Show all tasks and new messages
    Board,
    /// Put a task on the board
    Add {
        title: String,
        /// Files or folders that only this task may change
        #[arg(long, num_args = 1.., required_unless_present = "shares")]
        files: Vec<String>,
        /// Files it only changes in a few places. Tasks that share a file can run together
        #[arg(long, num_args = 1..)]
        shares: Vec<String>,
        /// Numbers of tasks that must be done first
        #[arg(long, num_args = 1..)]
        after: Vec<u32>,
        /// What the agent needs to know, and when the task is done
        #[arg(long, default_value = "")]
        notes: String,
        /// Part of a plan: nobody takes it before crew go
        #[arg(long)]
        draft: bool,
    },
    /// Start the plan: agents may take its tasks from now on
    Go,
    /// Take a task and make a folder for it
    Next {
        /// A task number, or leave it out for the first free one
        task: Option<u32>,
        /// Keep trying for this many minutes
        #[arg(long, value_name = "MINUTES", default_value_t = 0)]
        wait: u64,
    },
    /// Add files to your task
    Claim {
        #[arg(required = true)]
        files: Vec<String>,
    },
    /// Send unfinished commits to GitHub
    Save,
    /// Check your task and merge it
    Done {
        /// What you did, and what the user should try out
        #[arg(long, default_value = "")]
        result: String,
        /// The lines that your merge dropped had to go
        #[arg(long)]
        reviewed: bool,
    },
    /// Put your task back with a question for the user
    Stuck { question: String },
    /// Answer an agent's question, so that its task can go on
    Answer { task: u32, text: String },
    /// Set a command that tests the game before every merge ("" for none)
    Check { command: String },
    /// Let this PC do tasks by itself, one after the other
    Autopilot {
        /// How many agents work at the same time
        #[arg(long, value_parser = clap::value_parser!(u8).range(1..=autopilot::MOST_AGENTS as i64))]
        agents: Option<u8>,
        /// Whether its first agent may use Roblox Studio
        #[arg(long)]
        studio: Option<bool>,
        /// Finish the running tasks, then stop
        #[arg(long)]
        stop: bool,
        /// Stop right away. The next start goes on where it was
        #[arg(long, conflicts_with = "stop")]
        stop_now: bool,
        /// Show what it is doing
        #[arg(long)]
        status: bool,
        /// Sign in to Claude, needed once per PC
        #[arg(long)]
        sign_in: bool,
        /// Used by the program itself
        #[arg(long, hide = true)]
        here: bool,
    },
    /// Put your task back on the board
    Drop,
    /// Take a task back from a PC that stopped
    Free { task: u32 },
    /// Remove a task from the board
    Delete { task: u32 },
    /// Send a message to the other PCs
    Say {
        text: String,
        /// Name of one PC
        #[arg(long, default_value = "all")]
        to: String,
    },
    /// Bring the main folder up to date
    Sync,
    /// Have Gemini make an image
    Image {
        /// What to draw
        prompt: String,
        /// Where to save it, like assets/icons/sword.png
        #[arg(long)]
        out: PathBuf,
        /// Like 512 or 1920x1080
        #[arg(long, value_parser = parse_size)]
        size: Option<(u32, u32)>,
        #[arg(long, default_value = gemini::MODEL)]
        model: String,
    },
    /// Ask Gemini a question about this folder
    Ask {
        question: String,
        #[arg(long, default_value = gemini::MODEL)]
        model: String,
    },
    /// Open the dashboard
    App {
        /// Show the remote control settings right away
        #[arg(long)]
        remote: bool,
        /// Used by the program itself
        #[arg(long, hide = true)]
        here: bool,
    },
    /// Make the screens black and keep this PC awake, until Esc or a click
    Dark {
        /// Used by the program itself
        #[arg(long, hide = true)]
        here: bool,
    },
    /// Used by the program itself: the server for your phone and other PCs
    #[command(hide = true)]
    Remote {
        #[arg(long)]
        here: bool,
        #[arg(long, default_value_t = remote::PORT)]
        port: u16,
    },
    /// Start a board for the game in this folder (once per game)
    Init {
        /// Branch that finished tasks go into, like dev
        #[arg(long)]
        base: String,
    },
    /// Connect this PC to a game (once per PC)
    Join {
        /// GitHub link, or a folder you already have
        target: String,
        /// Where to put it
        folder: Option<PathBuf>,
    },
    /// Install crew on this PC
    Setup {
        /// What to call this PC
        #[arg(long)]
        name: Option<String>,
        /// Uninstall it again
        #[arg(long)]
        remove: bool,
    },
    /// Get the newest version
    Update,
    /// Used by Claude Code, not by you
    #[command(hide = true)]
    Hook,
}

fn parse_size(text: &str) -> std::result::Result<(u32, u32), String> {
    let (width, height) = text.split_once('x').unwrap_or((text, text));
    match (width.parse(), height.parse()) {
        (Ok(w @ 1..=4096), Ok(h @ 1..=4096)) => Ok((w, h)),
        _ => Err("use a size up to 4096, like 512 or 1920x1080".into()),
    }
}

fn main() -> ExitCode {
    let command = Cli::parse().command;
    if let Cmd::Hook = command {
        if let Err(problem) = hook::run() {
            eprintln!("crew hook: {problem}");
        }
        return ExitCode::SUCCESS; // a problem in here must never block an agent
    }
    match run(command) {
        Ok(()) => ExitCode::SUCCESS,
        Err(problem) => {
            eprintln!("crew: {problem}");
            match problem {
                Problem::Conflict(_) => eprintln!("Then run crew done again."),
                Problem::Check(_) => eprintln!("If they really had to go, run: crew done --reviewed"),
                _ => {}
            }
            ExitCode::FAILURE
        }
    }
}

fn run(command: Cmd) -> Result<()> {
    match command {
        Cmd::Board => {
            let repo = here()?;
            let (board, _) = read(&repo)?;
            println!("{}", work::describe(&board));
            show_messages(&board, &repo)?;
        }
        Cmd::Add { title, files, shares, after, notes, draft } => {
            let (id, clashes) = work::add(&here()?, &work::Idea { title, files, shares, after, notes, draft })?;
            println!("Added #{id}");
            for (other, file) in clashes {
                println!("It can't run at the same time as #{other}, because of {file}.");
            }
        }
        Cmd::Go => println!("Started: {}", numbers(&work::go(&here()?)?)),
        Cmd::Next { task, wait } => next(task, wait)?,
        Cmd::Claim { files } => println!("Yours now: {}", work::current()?.claim(&files)?.join(" ")),
        Cmd::Save => println!("Saved on GitHub as {}", work::current()?.save()?),
        Cmd::Done { result, reviewed } => {
            let result = work::current()?.finish(&result, reviewed)?;
            println!("#{} is merged.", result.task.id);
            for note in result.notes {
                println!("Note: {note}");
            }
            if !result.freed.is_empty() {
                println!("Now ready: {}", numbers(&result.freed));
            }
        }
        Cmd::Stuck { question } => {
            let job = work::current()?;
            job.ask(&question)?;
            println!("#{} waits for the user's answer. Take another task with: crew next", job.tree.task);
        }
        Cmd::Answer { task, text } => {
            work::answer(&here()?, task, &text)?;
            println!("#{task} can go on.");
        }
        Cmd::Check { command } => {
            work::set_check(&here()?, &command)?;
            println!("Saved. crew done runs it before every merge.");
        }
        Cmd::Autopilot { here: true, .. } => autopilot::serve()?,
        Cmd::Autopilot { sign_in: true, .. } => autopilot::sign_in()?,
        Cmd::Autopilot { status: true, .. } => println!("{}", autopilot::describe(&local::load()?)),
        Cmd::Autopilot { stop, stop_now, .. } if stop || stop_now => {
            autopilot::turn_off(stop_now)?;
            println!("{}", if stop_now { "Stopping." } else { "Stops when the running tasks are done." });
        }
        Cmd::Autopilot { agents, studio, .. } => {
            autopilot::turn_on(agents.map(usize::from), studio)?;
            println!("{}", autopilot::describe(&local::load()?));
        }
        Cmd::Drop => {
            let job = work::current()?;
            job.put_back()?;
            println!("#{} is back on the board.", job.tree.task);
        }
        Cmd::Free { task } => {
            let pc = work::give_back(&here()?, task, None)?;
            println!("Took #{task} back from {pc}. Work it didn't save is only on that PC.");
        }
        Cmd::Delete { task } => {
            work::delete(&here()?, task)?;
            println!("Deleted.");
        }
        Cmd::Say { text, to } => {
            work::say(&here()?, &text, &to)?;
            println!("Sent.");
        }
        Cmd::Sync => println!("Up to date: {}", work::sync(&here()?)?),
        Cmd::Image { prompt, out, size, model } => {
            let (width, height) = gemini::draw(&prompt, &out, size, &model)?;
            println!("Saved {} ({width}x{height})", out.display());
        }
        Cmd::Ask { question, model } => println!("{}", gemini::ask(&question, &model)?),
        Cmd::App { here, remote } => app::open(here, remote)?,
        Cmd::Dark { here } => awake::black_screen(here)?,
        Cmd::Remote { here: true, port } => remote::serve(port)?,
        Cmd::Remote { .. } => remote::start()?,
        Cmd::Init { base } => {
            let who = work::init(Path::new("."), &base)?;
            println!("Board ready. Finished tasks go into {base}, signed {} <{}>.", who.name, who.email);
        }
        Cmd::Join { target, folder } => {
            let repo = work::join(&target, folder)?;
            println!("{} joined. Game folder: {repo}", local::load()?.pc);
        }
        Cmd::Setup { remove: true, .. } => setup::remove()?,
        Cmd::Setup { name, .. } => setup::install(name)?,
        Cmd::Update => setup::update()?,
        Cmd::Hook => unreachable!("main handles hooks"),
    }
    Ok(())
}

/// The main folder of the game that the command was run in.
fn here() -> Result<PathBuf> {
    let (config, folder) = (local::load()?, env::current_dir()?);
    let repo = match config.tree_at(&folder) {
        Some((_, tree)) => tree.repo.clone(),
        None => local::main_folder(&folder)?,
    };
    if config.repo_at(Path::new(&repo)).is_none() {
        return fail("this PC hasn't joined this game yet. Run: crew join .");
    }
    Ok(repo.into())
}

fn next(wanted: Option<u32>, wait: u64) -> Result<()> {
    let (repo, start) = (here()?, Instant::now());
    let taken = loop {
        match work::take(&repo, wanted, &local::session()) {
            Err(Problem::Waiting(_)) if start.elapsed() < Duration::from_secs(wait * 60) => {
                sleep(Duration::from_secs(20));
            }
            result => break result?,
        }
    };
    let task = taken.task;
    println!("#{} {}", task.id, task.title);
    println!("Folder: {}", taken.folder);
    println!("Files:  {}", task.files.join(" "));
    if !task.shares.is_empty() {
        println!("Shared: {} (others change these too, so touch only the lines you need)", task.shares.join(" "));
    }
    println!("Rojo:   rojo serve --port {}", taken.port);
    if !task.notes.is_empty() {
        println!("Notes:  {}", task.notes);
    }
    if task.saved {
        println!("Someone already started this. Read the commits on this branch first.");
    }
    println!("Only edit inside that folder. Commit there, then run crew done from it.");
    show_messages(&taken.board, &repo)
}

fn show_messages(board: &Board, repo: &Path) -> Result<()> {
    let reader = local::reader();
    let new = local::load()?.unread(board, repo, &reader);
    if !new.is_empty() {
        println!("\nMessages:");
        for message in &new {
            println!("[{}] {}", message.from, message.text);
        }
        local::mark_read(board, repo, &reader)?;
    }
    Ok(())
}

fn numbers(ids: &[u32]) -> String {
    ids.iter().map(|id| format!("#{id}")).collect::<Vec<_>>().join(", ")
}
