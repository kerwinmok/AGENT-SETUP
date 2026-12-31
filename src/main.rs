//! The crew command. This file only reads the command line and prints results.

mod app;
mod awake;
mod board;
mod gemini;
mod hook;
mod local;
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
        /// Files or folders the task may change
        #[arg(long, required = true, num_args = 1..)]
        files: Vec<String>,
        /// Numbers of tasks that must be done first
        #[arg(long, num_args = 1..)]
        after: Vec<u32>,
        /// What the agent needs to know, and when the task is done
        #[arg(long, default_value = "")]
        notes: String,
    },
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
    Done,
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
        Cmd::Add { title, files, after, notes } => {
            let (id, clashes) = work::add(&here()?, &title, &files, &after, &notes)?;
            println!("Added #{id}");
            if !clashes.is_empty() {
                println!(
                    "It shares files with {}, so they can't run at the same time. \
                     Split the files differently if they should.",
                    numbers(&clashes)
                );
            }
        }
        Cmd::Next { task, wait } => next(task, wait)?,
        Cmd::Claim { files } => println!("Yours now: {}", work::current()?.claim(&files)?.join(" ")),
        Cmd::Save => println!("Saved on GitHub as {}", work::current()?.save()?),
        Cmd::Done => {
            let result = work::current()?.finish()?;
            println!("#{} is merged.", result.task.id);
            for note in result.notes {
                println!("Note: {note}");
            }
            if !result.freed.is_empty() {
                println!("Now ready: {}", numbers(&result.freed));
            }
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
        match work::take(&repo, wanted) {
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
