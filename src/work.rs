//! Taking a task, working on it in its own folder, and merging it when it's done.

use std::collections::BTreeSet;
use std::env;
use std::fs;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::board::{
    Author, Board, Message, Problem, Result, State, Task, age, change, clean_pattern, create, fail,
    git, now, overlap, quiet, random, read, try_git,
};
use crate::local::{self, Tree};

/// Rojo's own default is 34872, so that one stays free for the user.
const FIRST_PORT: u16 = 34880;

// --- setting up a game ---------------------------------------------------------------

/// Start a board for the game in this folder. Needed once per game.
pub fn init(folder: &Path, base: &str) -> Result<Author> {
    let repo = local::main_folder(folder)?;
    let repo = Path::new(&repo);
    if git(repo, &["ls-remote", "--heads", "origin", &format!("refs/heads/{base}")])?.is_empty() {
        return fail(format!("GitHub has no branch called {base}. Push it first."));
    }
    let author = Author {
        name: git(repo, &["config", "user.name"])?,
        email: git(repo, &["config", "user.email"])?,
    };
    create(repo, base, author.clone())?;
    join(&repo.to_string_lossy(), None)?;
    Ok(author)
}

/// Connect this PC to a game. `target` is a GitHub link or a folder that is already cloned.
pub fn join(target: &str, folder: Option<PathBuf>) -> Result<String> {
    let mut place = PathBuf::from(target);
    if target.contains("://") || target.starts_with("git@") {
        let name = target.trim_end_matches('/').rsplit('/').next().unwrap_or("game");
        place = folder.unwrap_or_else(|| local::user_folder().join(name.trim_end_matches(".git")));
        if place.exists() {
            return fail(format!("{0} already exists. Run: crew join \"{0}\"", place.display()));
        }
        git(Path::new("."), &["clone", "--quiet", target, &place.to_string_lossy()])?;
    }
    let repo = local::main_folder(&place)?;
    let root = Path::new(&repo);
    let (board, _) = read(root)?;
    // so commits from every PC carry the same name
    for (key, value) in [("user.name", &board.author.name), ("user.email", &board.author.email)] {
        if try_git(root, &["config", "--local", key])?.out.is_empty() {
            git(root, &["config", "--local", key, value])?;
        }
    }
    git(root, &["config", "--local", "core.longpaths", "true"])?;
    hide_task_folders(root)?;
    let pc = local::edit(|config| {
        if !config.repos.contains(&repo) {
            config.repos.push(repo.clone());
        }
        config.pc.clone()
    })?;
    change(root, &format!("{pc} joined"), |board| {
        board.pcs.insert(pc.clone(), now());
        Ok(())
    })?;
    Ok(repo)
}

/// Task folders live in .crew inside the game. Tell git to ignore them on this PC only.
fn hide_task_folders(repo: &Path) -> Result<()> {
    let path = git(repo, &["rev-parse", "--path-format=absolute", "--git-path", "info/exclude"])?;
    let path = PathBuf::from(path);
    let text = fs::read_to_string(&path).unwrap_or_default();
    if !text.lines().any(|line| line == "/.crew/") {
        fs::create_dir_all(path.parent().expect("a file has a folder"))?;
        fs::write(&path, format!("{}\n/.crew/\n", text.trim_end()))?;
    }
    Ok(())
}

// --- planning ------------------------------------------------------------------------

/// Put a task on the board. Returns its id, and the tasks it can't run beside.
pub fn add(repo: &Path, title: &str, files: &[String], after: &[u32], notes: &str) -> Result<(u32, Vec<u32>)> {
    let files = files.iter().map(|file| clean_pattern(file, repo)).collect::<Result<Vec<_>>>()?;
    let (_, result) = change(repo, &format!("added task: {title}"), |board| {
        if let Some(missing) = after.iter().find(|id| !board.tasks.contains_key(id)) {
            return fail(format!("there is no task #{missing}"));
        }
        let id = board.next_id;
        let clashes = board
            .tasks
            .values()
            .filter(|task| task.state != State::Done && !after.contains(&task.id))
            .filter(|task| overlap(&files, &task.files).is_some())
            .map(|task| task.id)
            .collect();
        board.next_id += 1;
        board.tasks.insert(id, Task {
            id,
            title: title.to_string(),
            notes: notes.to_string(),
            files: files.clone(),
            after: after.to_vec(),
            state: State::Todo,
            pc: String::new(),
            session: String::new(),
            key: String::new(),
            started: 0,
            beat: 0,
            saved: false,
            landed: String::new(),
        });
        Ok((id, clashes))
    })?;
    Ok(result)
}

pub fn delete(repo: &Path, id: u32) -> Result<()> {
    change(repo, &format!("deleted #{id}"), |board| {
        match board.tasks.get(&id) {
            None => return fail(format!("there is no task #{id}")),
            Some(task) if task.state == State::Doing => {
                return fail(format!("#{id} is being worked on by {}", task.pc));
            }
            Some(_) => {}
        }
        if let Some(needs) = board.in_state(State::Todo).find(|task| task.after.contains(&id)) {
            return fail(format!("#{} still needs #{id}", needs.id));
        }
        board.tasks.remove(&id);
        Ok(())
    })?;
    Ok(())
}

// --- taking a task ---------------------------------------------------------------------

pub struct Taken {
    pub board: Board,
    pub task: Task,
    pub folder: String,
    pub port: u16,
}

/// Claim a task that clashes with nobody and make a folder for it.
pub fn take(repo: &Path, wanted: Option<u32>) -> Result<Taken> {
    let (pc, session) = (local::load()?.pc, local::session());
    let key = format!("{:016x}", random());
    let (board, task) = change(repo, &format!("{pc} took a task"), |board| {
        // an agent that lost its place gets its own task back
        let mine = |task: &&Task| task.pc == pc && task.session == session && !session.is_empty();
        if let Some(task) = board.in_state(State::Doing).find(mine) {
            if wanted.is_some_and(|id| id != task.id) {
                return fail(format!("finish or drop #{} first", task.id));
            }
            return Ok(task.clone());
        }
        let id = choose(board, wanted)?;
        let task = board.tasks.get_mut(&id).expect("choose returns a task that exists");
        task.state = State::Doing;
        task.pc = pc.clone();
        task.session = session.clone();
        task.key = key.clone();
        task.started = now();
        task.beat = now();
        let task = task.clone();
        board.pcs.insert(pc.clone(), now());
        Ok(task)
    })?;
    match make_folder(repo, &board, &task) {
        Ok((folder, port)) => Ok(Taken { board, task, folder, port }),
        Err(problem) => {
            if task.key == key {
                give_back(repo, task.id, Some(&key))?; // we just took it
            }
            Err(problem)
        }
    }
}

/// The first task that can start right now.
fn choose(board: &Board, wanted: Option<u32>) -> Result<u32> {
    let mut reasons = Vec::new();
    for task in board.in_state(State::Todo).filter(|task| wanted.is_none_or(|id| id == task.id)) {
        let stuck = board.blockers(task);
        if stuck.is_empty() {
            return Ok(task.id);
        }
        reasons.push(format!("#{} {}: {}", task.id, task.title, stuck.join("; ")));
    }
    match wanted {
        _ if !reasons.is_empty() => {
            Err(Problem::Waiting(format!("nothing can start right now\n{}", reasons.join("\n"))))
        }
        Some(id) => fail(format!("#{id} is not waiting to be done")),
        None => fail("no tasks are waiting"),
    }
}

fn branch_name(task: &Task) -> String {
    let title = task.title.to_lowercase();
    let words: Vec<&str> =
        title.split(|c: char| !c.is_ascii_alphanumeric()).filter(|word| !word.is_empty()).take(6).collect();
    let name = if words.is_empty() { "task".to_string() } else { words.join("-") };
    format!("crew/{}-{name}", task.id)
}

/// Make a git worktree: a second copy of the game on its own branch. Agents in different
/// worktrees can't overwrite each other's files.
fn make_folder(repo: &Path, board: &Board, task: &Task) -> Result<(String, u16)> {
    let folder = format!("{}/.crew/{}", repo.display(), task.id);
    let branch = branch_name(task);
    // an empty folder can be left over from last time, so look for git's own file in it
    if !Path::new(&folder).join(".git").exists() {
        fetch(repo, &board.base)?;
        let on_github = !git(repo, &["ls-remote", "--heads", "origin", &branch])?.is_empty();
        if on_github {
            fetch(repo, &branch)?;
        }
        let local_ref = format!("refs/heads/{branch}");
        let saved = format!("origin/{branch}");
        if try_git(repo, &["rev-parse", "--verify", "--quiet", &local_ref])?.ok {
            git(repo, &["worktree", "add", "-f", &folder, &branch])?;
            if on_github {
                // pick up what another PC saved in the meantime
                git(Path::new(&folder), &["merge", "--ff-only", &saved]).or_else(|_| {
                    git(Path::new(&folder), &["merge", "-m", "merged saved work", &saved])
                })?;
            }
        } else {
            let start = if on_github { saved } else { format!("origin/{}", board.base) };
            git(repo, &["worktree", "add", "-f", "--no-track", "-b", &branch, &folder, &start])?;
        }
    }
    let port = local::edit(|config| {
        let port = match config.trees.get(&folder) {
            Some(tree) => Some(tree.port),
            None => {
                let used: BTreeSet<u16> = config.trees.values().map(|tree| tree.port).collect();
                (FIRST_PORT..FIRST_PORT + 200)
                    .find(|port| !used.contains(port) && TcpListener::bind(("127.0.0.1", *port)).is_ok())
            }
        }?;
        config.trees.insert(folder.clone(), Tree {
            repo: repo.to_string_lossy().into(),
            task: task.id,
            key: task.key.clone(),
            session: task.session.clone(),
            files: task.files.clone(),
            port,
            checked: now(),
            lost: false,
        });
        Some(port)
    })?;
    match port {
        Some(port) => Ok((folder, port)),
        None => fail("no free port for Rojo"),
    }
}

fn fetch(repo: &Path, branch: &str) -> Result<()> {
    let update = format!("+refs/heads/{branch}:refs/remotes/origin/{branch}");
    git(repo, &["fetch", "--quiet", "origin", &update])?;
    Ok(())
}

// --- while working -----------------------------------------------------------------------

/// The task folder a command is about.
pub struct Job {
    pub folder: String,
    pub tree: Tree,
}

/// Find it from the current folder, or else from the agent's chat.
pub fn current() -> Result<Job> {
    let config = local::load()?;
    let session = local::session();
    let found = config.tree_at(&env::current_dir()?).or_else(|| {
        config.trees.iter().find(|(_, tree)| !session.is_empty() && tree.session == session)
    });
    match found {
        Some((folder, tree)) => Ok(Job { folder: folder.clone(), tree: tree.clone() }),
        None => fail("you are not in a task folder. Run: crew next"),
    }
}

impl Job {
    fn repo(&self) -> &Path {
        Path::new(&self.tree.repo)
    }

    fn git(&self, args: &[&str]) -> Result<String> {
        git(Path::new(&self.folder), args)
    }

    fn try_git(&self, args: &[&str]) -> Result<crate::board::Output> {
        try_git(Path::new(&self.folder), args)
    }

    /// The task on the board, if this folder still holds it.
    pub fn owned<'a>(&self, board: &'a mut Board) -> Result<&'a mut Task> {
        let id = self.tree.task;
        match board.tasks.get_mut(&id) {
            Some(task) if task.state == State::Doing && task.key == self.tree.key => Ok(task),
            _ => Err(Problem::Lost(format!(
                "#{id} was handed to someone else or finished. Stop editing and run: crew next"
            ))),
        }
    }

    /// Add files to a running task, unless someone else holds them.
    pub fn claim(&self, files: &[String]) -> Result<Vec<String>> {
        let folder = Path::new(&self.folder);
        let files = files.iter().map(|file| clean_pattern(file, folder)).collect::<Result<Vec<_>>>()?;
        let note = format!("#{} claimed more files", self.tree.task);
        let (_, held) = change(self.repo(), &note, |board| {
            self.owned(board)?;
            if let Some((other, file)) = board.holder(&files, self.tree.task) {
                return fail(format!(
                    "{file} is being changed by #{} \"{}\" on {}",
                    other.id, other.title, other.pc
                ));
            }
            let task = self.owned(board)?;
            task.beat = now();
            let new: Vec<_> = files.iter().filter(|file| !task.files.contains(file)).cloned().collect();
            task.files.extend(new);
            Ok(task.files.clone())
        })?;
        local::edit(|config| {
            if let Some(tree) = config.trees.get_mut(&self.folder) {
                tree.files = held.clone();
            }
        })?;
        Ok(held)
    }

    fn need_clean(&self) -> Result<()> {
        let dirty = self.git(&["status", "--porcelain"])?;
        if dirty.is_empty() { Ok(()) } else { fail(format!("commit your work first:\n{dirty}")) }
    }

    /// Send unfinished commits to GitHub, so another PC could carry on.
    pub fn save(&self) -> Result<String> {
        self.need_clean()?;
        let branch = branch_name(self.owned(&mut read(self.repo())?.0)?);
        self.git(&["push", "--quiet", "origin", &format!("HEAD:refs/heads/{branch}")])?;
        change(self.repo(), &format!("#{} saved", self.tree.task), |board| {
            let task = self.owned(board)?;
            task.saved = true;
            task.beat = now();
            Ok(())
        })?;
        Ok(branch)
    }

    /// Check the task and merge it into the base branch.
    pub fn finish(&self) -> Result<Finished> {
        let mut notes = Vec::new();
        let task = self.land(&mut notes)?;
        let landed = self.git(&["rev-parse", "--short", "HEAD"])?;
        let (_, freed) = change(self.repo(), &format!("finished #{}", task.id), |board| {
            let before = board.ready();
            let task = self.owned(board)?;
            task.state = State::Done;
            task.landed = landed.clone();
            task.key.clear();
            Ok(board.ready().into_iter().filter(|id| !before.contains(id)).collect())
        })?;
        let branch = branch_name(&task);
        if task.saved {
            try_git(self.repo(), &["push", "--quiet", "origin", "--delete", &branch])?;
        }
        self.remove_folder(&branch, &mut notes)?;
        Ok(Finished { task, freed, notes })
    }

    /// Bring in what the others merged, check the result, and push it. If someone else
    /// pushes first, do it all again with their work included.
    fn land(&self, notes: &mut Vec<String>) -> Result<Task> {
        for _ in 0..6 {
            if !self.git(&["diff", "--name-only", "--diff-filter=U"])?.is_empty() {
                return fail("finish the merge first: fix the marked files, commit, then run crew done again");
            }
            self.need_clean()?;
            let (mut board, _) = read(self.repo())?;
            let task = self.owned(&mut board)?.clone();
            let base = board.base.as_str();
            fetch(Path::new(&self.folder), base)?;
            let theirs = format!("origin/{base}");
            let merged = self.try_git(&["merge", "--quiet", "-m", &format!("merged {base}"), &theirs])?;
            if !merged.ok {
                let files = self.git(&["diff", "--name-only", "--diff-filter=U"])?;
                let what = if files.is_empty() { merged.err } else { files };
                return fail(format!(
                    "{base} changed the same lines as you. Fix these files, commit, then run crew done again:\n{what}"
                ));
            }
            self.check(&board, &theirs, notes)?;
            let sent = self.try_git(&["push", "--quiet", "origin", &format!("HEAD:refs/heads/{base}")])?;
            if sent.ok {
                return Ok(task);
            }
            let known = self.git(&["rev-parse", &theirs])?;
            let newest = self.git(&["ls-remote", "origin", &format!("refs/heads/{base}")])?;
            if newest.starts_with(&known) {
                return fail(format!("GitHub refused the push to {base}: {}", sent.err)); // nobody was faster
            }
        }
        fail("other tasks keep merging first, run crew done again")
    }

    /// Last look before merging: no stray files, no leftover conflict marks, and it builds.
    fn check(&self, board: &Board, base: &str, notes: &mut Vec<String>) -> Result<()> {
        let changed = self.git(&["diff", "--name-only", "--no-renames", base, "HEAD"])?;
        let changed: Vec<String> = changed.lines().map(String::from).collect();
        if let Some((other, file)) = board.holder(&changed, self.tree.task) {
            return fail(format!(
                "you changed files that #{} on {} holds ({file}). Undo that, or wait until it is done.",
                other.id, other.pc
            ));
        }
        let lines = self.git(&["diff", base, "HEAD"])?;
        if lines.lines().any(|line| line.starts_with("+<<<<<<< ") || line.starts_with("+>>>>>>> ")) {
            return fail("there are still conflict marks (<<<<<<< or >>>>>>>) in your files");
        }
        if !Path::new(&self.folder).join("default.project.json").exists() {
            return Ok(());
        }
        let place = env::temp_dir().join(format!("crew-check-{:x}.rbxl", random()));
        let mut rojo = Command::new("rojo");
        rojo.args(["build", "default.project.json", "-o"]).arg(&place).current_dir(&self.folder);
        let Ok(built) = quiet(&mut rojo).output() else {
            notes.push("Rojo isn't installed here, so the build was not checked".into());
            return Ok(());
        };
        let _ = fs::remove_file(place);
        if built.status.success() {
            return Ok(());
        }
        fail(format!("rojo build fails, fix this first:\n{}", String::from_utf8_lossy(&built.stderr).trim()))
    }

    /// Stop working on a task, but keep its commits for whoever takes it next.
    pub fn put_back(&self) -> Result<()> {
        self.need_clean()?;
        let (mut board, _) = read(self.repo())?;
        let branch = branch_name(self.owned(&mut board)?);
        if self.git(&["rev-list", "--count", &format!("origin/{}..HEAD", board.base)])? != "0" {
            self.save()?;
        }
        give_back(self.repo(), self.tree.task, Some(&self.tree.key))?;
        self.remove_folder(&branch, &mut Vec::new())
    }

    fn remove_folder(&self, branch: &str, notes: &mut Vec<String>) -> Result<()> {
        let removed = try_git(self.repo(), &["worktree", "remove", &self.folder])?.ok;
        // Windows keeps a folder that a terminal is still inside, but by then it is empty
        let empty = || fs::read_dir(&self.folder).is_ok_and(|mut files| files.next().is_none());
        if removed || empty() {
            try_git(self.repo(), &["branch", "-D", branch])?;
        } else {
            // usually Rojo or Studio still has a file open
            notes.push(format!("couldn't delete {}, close what uses it and delete it later", self.folder));
        }
        local::edit(|config| config.trees.remove(&self.folder))?;
        Ok(())
    }
}

pub struct Finished {
    pub task: Task,
    /// Tasks that were waiting for this one and can start now.
    pub freed: Vec<u32>,
    pub notes: Vec<String>,
}

/// Put a running task back on the board. Without a key it is taken from whoever has it,
/// for a PC that was switched off. Returns that PC.
pub fn give_back(repo: &Path, id: u32, key: Option<&str>) -> Result<String> {
    let (_, held_by) = change(repo, &format!("put back #{id}"), |board| {
        match board.tasks.get_mut(&id) {
            Some(task) if task.state == State::Doing && key.is_none_or(|key| key == task.key) => {
                task.state = State::Todo;
                task.key.clear();
                task.session.clear();
                Ok(std::mem::take(&mut task.pc)) // returns the name and leaves it empty
            }
            _ => fail(format!("#{id} is not being worked on")),
        }
    })?;
    Ok(held_by)
}

// --- talking and catching up ----------------------------------------------------------------

pub fn say(repo: &Path, text: &str, to: &str) -> Result<()> {
    let (pc, session) = (local::load()?.pc, local::reader());
    change(repo, "sent a message", |board| {
        let to = match board.pcs.keys().find(|name| name.eq_ignore_ascii_case(to)) {
            Some(name) => name.clone(),
            None if to == "all" => "all".to_string(),
            None => {
                let known: Vec<_> = board.pcs.keys().cloned().collect();
                return fail(format!("no PC called {to}. Known: {}", known.join(", ")));
            }
        };
        board.messages.push(Message {
            id: board.next_message,
            at: now(),
            from: pc.clone(),
            session: session.clone(),
            to,
            text: text.to_string(),
        });
        board.next_message += 1;
        Ok(())
    })?;
    Ok(())
}

/// Bring the main folder up to date, only when that can't lose anything.
pub fn sync(repo: &Path) -> Result<String> {
    let base = read(repo)?.0.base;
    let branch = git(repo, &["branch", "--show-current"])?;
    if branch != base {
        return fail(format!("the main folder is on '{branch}', not {base}, so it was left alone"));
    }
    if !git(repo, &["status", "--porcelain", "--untracked-files=no"])?.is_empty() {
        return fail("the main folder has uncommitted changes, so it was left alone");
    }
    fetch(repo, &base)?;
    if !try_git(repo, &["merge", "--quiet", "--ff-only", &format!("origin/{base}")])?.ok {
        return fail(format!("{base} on this PC has commits that GitHub doesn't. Push them first."));
    }
    git(repo, &["log", "-1", "--format=%h %s"])
}

/// The whole board as short text.
pub fn describe(board: &Board) -> String {
    let mut lines = Vec::new();
    for task in board.in_state(State::Doing) {
        let stuck = if task.is_stale() { format!(", silent for {}", age(task.beat)) } else { String::new() };
        let (id, title, pc, files) = (task.id, &task.title, &task.pc, task.files.join(" "));
        lines.push(format!("doing  #{id} {title}  [{pc}, {}{stuck}]  {files}", age(task.started)));
    }
    for task in board.in_state(State::Todo) {
        let why = board.blockers(task);
        if why.is_empty() {
            lines.push(format!("ready  #{} {}", task.id, task.title));
        } else {
            lines.push(format!("waits  #{} {}  ({})", task.id, task.title, why.join("; ")));
        }
    }
    if let Some(last) = board.in_state(State::Done).last() {
        let count = board.in_state(State::Done).count();
        lines.push(format!("done   {count}, newest: #{} {}", last.id, last.title));
    }
    if lines.is_empty() { "The board is empty. Add tasks with: crew add".into() } else { lines.join("\n") }
}
