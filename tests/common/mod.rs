//! Pretend PCs: each has its own clone and its own settings, and they only meet through one
//! shared repo that plays GitHub.
#![allow(dead_code)] // every test file uses a different part of this

use std::env;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};

static WORLDS: AtomicU32 = AtomicU32::new(0);

/// A temporary folder with a fake GitHub in it. Deleted when the test ends.
pub struct World {
    pub folder: PathBuf,
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.folder);
    }
}

pub struct Pc {
    pub name: String,
    pub home: PathBuf,
    pub game: PathBuf,
    pub session: String,
}

pub fn git(folder: &Path, args: &[&str]) -> String {
    let done = Command::new("git").arg("-C").arg(folder).args(args).output().unwrap();
    let text = String::from_utf8_lossy(&done.stdout).trim().to_string();
    assert!(done.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&done.stderr));
    text
}

pub fn write(path: PathBuf, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

impl World {
    /// A game with a few files on a dev branch, and one PC that started its board.
    pub fn new() -> (World, Pc) {
        let number = WORLDS.fetch_add(1, Ordering::Relaxed);
        let folder = env::temp_dir().join(format!("crew-test-{}-{number}", std::process::id()));
        fs::create_dir_all(&folder).unwrap();
        let world = World { folder };
        git(&world.folder, &["init", "-q", "--bare", "-b", "dev", "github.git"]);
        let first = world.clone_game("first");
        for name in ["a", "b", "c", "d", "e", "f"] {
            write(first.game.join(format!("src/{name}.luau")), "line one\n");
        }
        git(&first.game, &["add", "."]);
        git(&first.game, &["commit", "-qm", "started"]);
        git(&first.game, &["push", "-q", "origin", "HEAD:dev"]);
        first.ok(&["init", "--base", "dev"]);
        (world, first)
    }

    pub fn clone_game(&self, name: &str) -> Pc {
        let game = self.folder.join(name).join("game");
        git(&self.folder, &["clone", "-q", "github.git", game.to_str().unwrap()]);
        git(&game, &["config", "user.name", "tester"]);
        git(&game, &["config", "user.email", "tester@example.com"]);
        git(&game, &["checkout", "-q", "-B", "dev"]);
        let home = self.folder.join(name).join("crew");
        write(home.join("config.json"), &format!("{{\"pc\": \"{name}\"}}"));
        Pc { name: name.into(), home, game, session: format!("chat-{name:.3}") }
    }

    pub fn pc(&self, name: &str) -> Pc {
        let pc = self.clone_game(name);
        pc.ok(&["join", "."]);
        pc
    }

    pub fn on_dev(&self, file: &str) -> String {
        git(&self.folder.join("github.git"), &["show", &format!("dev:{file}")])
    }
}

impl Pc {
    pub fn command(&self, folder: &Path) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_crew"));
        command
            .current_dir(folder)
            .env("CREW_HOME", &self.home)
            .env("CLAUDE_CONFIG_DIR", self.home.join("claude"))
            .env("CREW_CLAUDE", Path::new(env!("CARGO_BIN_EXE_crew")).with_file_name("examples").join("fake_claude.exe"))
            .env("ANTHROPIC_API_KEY", "must not reach Claude")
            .env("CLAUDE_CODE_SESSION_ID", &self.session);
        command
    }

    /// Run crew in a folder: (did it work, everything it printed).
    pub fn run_in(&self, folder: &Path, args: &[&str]) -> (bool, String) {
        let done = self.command(folder).args(args).output().unwrap();
        let text = String::from_utf8_lossy(&done.stdout) + String::from_utf8_lossy(&done.stderr);
        (done.status.success(), text.into_owned())
    }

    pub fn ok(&self, args: &[&str]) -> String {
        let (worked, text) = self.run_in(&self.game, args);
        assert!(worked, "crew {args:?} on {}: {text}", self.name);
        text
    }

    pub fn fails(&self, args: &[&str]) -> String {
        let (worked, text) = self.run_in(&self.game, args);
        assert!(!worked, "crew {args:?} should have failed: {text}");
        text
    }

    pub fn task_folder(&self, id: u32) -> PathBuf {
        self.game.join(".crew").join(id.to_string())
    }

    pub fn commit(&self, id: u32, file: &str, text: &str) {
        let folder = self.task_folder(id);
        write(folder.join(file), text);
        git(&folder, &["add", "."]);
        git(&folder, &["commit", "-qm", "changed a file"]);
    }

    /// A change on GitHub by someone who doesn't use crew.
    pub fn push_dev(&self, file: &str, text: &str) {
        write(self.game.join(file), text);
        git(&self.game, &["add", "."]);
        git(&self.game, &["commit", "-qm", &format!("changed {file}")]);
        git(&self.game, &["push", "-q", "origin", "dev"]);
    }

    /// What the hook answers when this PC's agent is about to edit a file.
    pub fn edits(&self, path: &Path) -> String {
        self.hook("PreToolUse", serde_json::json!({"file_path": path}))
    }

    pub fn hook(&self, event: &str, input: serde_json::Value) -> String {
        let text = serde_json::json!({
            "hook_event_name": event, "session_id": self.session, "cwd": self.game, "tool_input": input
        });
        let mut child =
            self.command(&self.game).arg("hook").stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        child.stdin.take().unwrap().write_all(text.to_string().as_bytes()).unwrap();
        let done = child.wait_with_output().unwrap();
        assert!(done.status.success());
        String::from_utf8(done.stdout).unwrap()
    }
}
