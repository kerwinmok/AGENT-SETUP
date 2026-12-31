//! Runs the real program the way several PCs would: each "PC" has its own clone and its
//! own settings, and they only meet through one shared repo that plays GitHub.

use std::collections::BTreeSet;
use std::env;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread;

static WORLDS: AtomicU32 = AtomicU32::new(0);

/// A temporary folder with a fake GitHub in it. Deleted when the test ends.
struct World {
    folder: PathBuf,
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.folder);
    }
}

struct Pc {
    name: String,
    home: PathBuf,
    game: PathBuf,
    session: String,
}

fn git(folder: &Path, args: &[&str]) -> String {
    let done = Command::new("git").arg("-C").arg(folder).args(args).output().unwrap();
    let text = String::from_utf8_lossy(&done.stdout).trim().to_string();
    assert!(done.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&done.stderr));
    text
}

fn write(path: PathBuf, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

impl World {
    /// A game with a few files on a dev branch, and one PC that started its board.
    fn new() -> (World, Pc) {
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

    fn clone_game(&self, name: &str) -> Pc {
        let game = self.folder.join(name).join("game");
        git(&self.folder, &["clone", "-q", "github.git", game.to_str().unwrap()]);
        git(&game, &["config", "user.name", "tester"]);
        git(&game, &["config", "user.email", "tester@example.com"]);
        git(&game, &["checkout", "-q", "-B", "dev"]);
        let home = self.folder.join(name).join("crew");
        write(home.join("config.json"), &format!("{{\"pc\": \"{name}\"}}"));
        Pc { name: name.into(), home, game, session: format!("chat-{name:.3}") }
    }

    fn pc(&self, name: &str) -> Pc {
        let pc = self.clone_game(name);
        pc.ok(&["join", "."]);
        pc
    }

    fn on_dev(&self, file: &str) -> String {
        git(&self.folder.join("github.git"), &["show", &format!("dev:{file}")])
    }
}

impl Pc {
    fn command(&self, folder: &Path) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_crew"));
        command
            .current_dir(folder)
            .env("CREW_HOME", &self.home)
            .env("CLAUDE_CONFIG_DIR", self.home.join("claude"))
            .env("CLAUDE_CODE_SESSION_ID", &self.session);
        command
    }

    /// Run crew in a folder: (did it work, everything it printed).
    fn run_in(&self, folder: &Path, args: &[&str]) -> (bool, String) {
        let done = self.command(folder).args(args).output().unwrap();
        let text = String::from_utf8_lossy(&done.stdout) + String::from_utf8_lossy(&done.stderr);
        (done.status.success(), text.into_owned())
    }

    fn ok(&self, args: &[&str]) -> String {
        let (worked, text) = self.run_in(&self.game, args);
        assert!(worked, "crew {args:?} on {}: {text}", self.name);
        text
    }

    fn fails(&self, args: &[&str]) -> String {
        let (worked, text) = self.run_in(&self.game, args);
        assert!(!worked, "crew {args:?} should have failed: {text}");
        text
    }

    fn task_folder(&self, id: u32) -> PathBuf {
        self.game.join(".crew").join(id.to_string())
    }

    fn commit(&self, id: u32, file: &str, text: &str) {
        let folder = self.task_folder(id);
        write(folder.join(file), text);
        git(&folder, &["add", "."]);
        git(&folder, &["commit", "-qm", "changed a file"]);
    }

    /// What the hook answers when this PC's agent is about to edit a file.
    fn edits(&self, path: &Path) -> String {
        self.hook("PreToolUse", serde_json::json!({"file_path": path}))
    }

    fn hook(&self, event: &str, input: serde_json::Value) -> String {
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

/// The number in the "#4 title" line that crew next prints first.
fn task_number(text: &str) -> u32 {
    text.trim_start_matches('#').split(' ').next().unwrap().parse().unwrap()
}

#[test]
fn five_pcs_get_five_different_tasks_at_the_same_time() {
    let (world, first) = World::new();
    first.ok(&["add", "task a", "--files", "src/a.luau"]);
    first.ok(&["add", "also a", "--files", "src/a.luau"]); // must not run beside task a
    for name in ["b", "c", "d", "e"] {
        first.ok(&["add", &format!("task {name}"), "--files", &format!("src/{name}.luau")]);
    }
    let mut pcs: Vec<Pc> = ["two", "three", "four", "five"].map(|name| world.pc(name)).into();
    pcs.push(first);
    let taken: Vec<u32> = thread::scope(|scope| {
        let running: Vec<_> = pcs.iter().map(|pc| scope.spawn(|| task_number(&pc.ok(&["next"])))).collect();
        running.into_iter().map(|thread| thread.join().unwrap()).collect()
    });
    let different: BTreeSet<u32> = taken.iter().copied().collect();
    assert_eq!(different, BTreeSet::from([1, 3, 4, 5, 6]), "{taken:?}");
}

#[test]
fn four_pcs_can_finish_at_the_same_time() {
    let (world, first) = World::new();
    let names = ["a", "b", "c", "d"];
    for name in names {
        first.ok(&["add", name, "--files", &format!("src/{name}.luau")]);
    }
    let mut pcs: Vec<Pc> = ["two", "three", "four"].map(|name| world.pc(name)).into();
    pcs.push(first);
    for (pc, id) in pcs.iter().zip(1..) {
        pc.ok(&["next"]);
        pc.commit(id, &format!("src/{}.luau", names[id as usize - 1]), &format!("made by {}\n", pc.name));
    }
    thread::scope(|scope| {
        for pc in &pcs {
            scope.spawn(|| pc.ok(&["done"]));
        }
    });
    for (pc, name) in pcs.iter().zip(names) {
        assert_eq!(world.on_dev(&format!("src/{name}.luau")), format!("made by {}", pc.name));
        assert!(pc.game.join(".crew").read_dir().unwrap().next().is_none(), "task folder should be gone");
    }
    assert!(pcs[0].ok(&["board"]).contains("done   4"));
}

#[test]
fn a_task_waits_for_the_ones_it_needs() {
    let (world, first) = World::new();
    let second = world.pc("second");
    first.ok(&["add", "remotes", "--files", "src/a.luau"]);
    first.ok(&["add", "shop", "--files", "src/b.luau", "--after", "1"]);
    first.ok(&["next"]);
    assert!(second.fails(&["next"]).contains("needs #1 first"));
    first.commit(1, "src/a.luau", "remotes\n");
    assert!(first.ok(&["done"]).contains("Now ready: #2"));
    second.ok(&["next"]);
    let sees = fs::read_to_string(second.task_folder(2).join("src/a.luau")).unwrap();
    assert_eq!(sees.trim(), "remotes", "the second task starts from the first one's work");
}

#[test]
fn the_hook_guards_files_that_someone_else_holds() {
    let (world, first) = World::new();
    let second = world.pc("second");
    first.ok(&["add", "a", "--files", "src/a.luau"]);
    first.ok(&["add", "b", "--files", "src/b.luau"]);
    first.ok(&["next"]);
    second.ok(&["next"]);
    let mine = second.task_folder(2);
    assert_eq!(second.edits(&mine.join("src/b.luau")), "", "its own file");
    let refused = second.edits(&mine.join("src/a.luau"));
    assert!(refused.contains("\"deny\"") && refused.contains("on first"), "{refused}");
    assert_eq!(second.edits(&mine.join("src/New.luau")), "", "a free file is claimed on the way");
    assert!(second.ok(&["board"]).contains("src/New.luau"));
    // editing the main folder by hand is stopped only for files in use
    assert!(second.edits(&second.game.join("src/a.luau")).contains("deny"));
    assert_eq!(second.edits(&second.game.join("src/f.luau")), "");
    assert_eq!(second.edits(&world.folder.join("elsewhere.txt")), "");
}

#[test]
fn done_refuses_files_changed_behind_the_hooks_back() {
    let (world, first) = World::new();
    let second = world.pc("second");
    first.ok(&["add", "a", "--files", "src/a.luau"]);
    first.ok(&["add", "b", "--files", "src/b.luau"]);
    first.ok(&["next"]);
    second.ok(&["next"]);
    second.commit(2, "src/a.luau", "sneaky\n");
    assert!(second.fails(&["done"]).contains("#1 on first holds"));
    assert_eq!(world.on_dev("src/a.luau"), "line one");
}

#[test]
fn a_conflict_is_reported_and_can_be_fixed() {
    let (world, first) = World::new();
    first.ok(&["add", "a", "--files", "src/a.luau"]);
    first.ok(&["next"]);
    first.commit(1, "src/a.luau", "from the task\n");
    // someone who doesn't use crew changes the same line
    write(first.game.join("src/a.luau"), "from outside\n");
    git(&first.game, &["commit", "-qam", "outside change"]);
    git(&first.game, &["push", "-q", "origin", "dev"]);
    assert!(first.fails(&["done"]).contains("src/a.luau"));
    assert!(first.fails(&["done"]).contains("finish the merge first"));
    git(&first.task_folder(1), &["add", "."]);
    git(&first.task_folder(1), &["commit", "-qm", "forgot to fix it"]);
    assert!(first.fails(&["done"]).contains("conflict marks"));
    first.commit(1, "src/a.luau", "both\n");
    first.ok(&["done"]);
    assert_eq!(world.on_dev("src/a.luau"), "both");
}

#[test]
fn another_pc_can_carry_on_with_dropped_work() {
    let (world, first) = World::new();
    let second = world.pc("second");
    first.ok(&["add", "a", "--files", "src/a.luau"]);
    first.ok(&["next"]);
    write(first.task_folder(1).join("src/a.luau"), "half done\n");
    assert!(first.fails(&["drop"]).contains("commit your work first"));
    first.commit(1, "src/a.luau", "half done\n");
    first.ok(&["drop"]);
    assert!(second.ok(&["next"]).contains("already started"));
    let carried = fs::read_to_string(second.task_folder(1).join("src/a.luau")).unwrap();
    assert_eq!(carried.trim(), "half done");
    second.commit(1, "src/a.luau", "finished\n");
    second.ok(&["done"]);
    assert_eq!(world.on_dev("src/a.luau"), "finished");
    let branches = git(&world.folder.join("github.git"), &["branch", "--list", "crew/*"]);
    assert_eq!(branches, "", "the task's branch is cleaned up");
}

#[test]
fn a_task_can_be_taken_again_after_dropping_it_from_inside_its_folder() {
    let (_world, first) = World::new();
    first.ok(&["add", "a", "--files", "src/a.luau"]);
    first.ok(&["next"]);
    let folder = first.task_folder(1);
    // a terminal that stays in the folder: Windows won't delete it, only empty it
    let mut terminal = first.command(&folder).arg("hook").stdin(Stdio::piped()).spawn().unwrap();
    first.ok(&["drop"]);
    assert_eq!(git(&first.game, &["branch", "--list", "crew/*"]), "", "the local branch is cleaned up");
    first.ok(&["next"]);
    terminal.kill().unwrap();
    terminal.wait().unwrap();
    assert!(folder.join("src/a.luau").exists(), "the folder has the game in it");
    assert_eq!(git(&folder, &["branch", "--show-current"]), "crew/1-a");
}

#[test]
fn an_agent_that_lost_its_task_is_stopped() {
    let (world, first) = World::new();
    let second = world.pc("second");
    first.ok(&["add", "a", "--files", "src/a.luau"]);
    first.ok(&["next"]);
    first.commit(1, "src/a.luau", "old agent\n");
    assert!(second.ok(&["free", "1"]).contains("from first"));
    second.ok(&["next"]);
    assert!(first.fails(&["done"]).contains("handed to someone else"));
    // the regular check notices too: pretend the last one was long ago
    let config = first.home.join("config.json");
    let mut settings: serde_json::Value = serde_json::from_str(&fs::read_to_string(&config).unwrap()).unwrap();
    for tree in settings["trees"].as_object_mut().unwrap().values_mut() {
        tree["checked"] = 0.into();
    }
    fs::write(&config, settings.to_string()).unwrap();
    assert!(first.hook("PostToolUse", serde_json::json!({})).contains("handed to someone else"));
    assert!(first.edits(&first.task_folder(1).join("src/a.luau")).contains("deny"));
}

#[test]
fn an_agent_gets_its_own_task_back_after_a_restart() {
    let (_world, first) = World::new();
    first.ok(&["add", "a", "--files", "src/a.luau"]);
    first.ok(&["add", "b", "--files", "src/b.luau"]);
    assert_eq!(task_number(&first.ok(&["next"])), 1);
    assert_eq!(task_number(&first.ok(&["next"])), 1);
    let other_chat = Pc { session: "chat-other".into(), home: first.home.clone(), game: first.game.clone(), name: "first".into() };
    let text = other_chat.ok(&["next"]);
    assert_eq!(task_number(&text), 2, "a second agent on the same PC gets its own task");
    assert!(text.contains("--port 34881") || !text.contains("--port 34880"), "and its own Rojo port: {text}");
}

#[test]
fn messages_arrive_once_and_not_at_the_sender() {
    let (world, first) = World::new();
    let (second, third) = (world.pc("second"), world.pc("third"));
    first.ok(&["say", "coins are numbers now"]);
    first.ok(&["say", "only for you", "--to", "SECOND"]);
    let got = second.hook("UserPromptSubmit", serde_json::json!({}));
    assert!(got.contains("coins are numbers now") && got.contains("only for you"), "{got}");
    assert_eq!(second.hook("UserPromptSubmit", serde_json::json!({})), "");
    assert!(!third.ok(&["board"]).contains("only for you"));
    assert!(!first.ok(&["board"]).contains("coins"));
    assert!(first.fails(&["say", "hi", "--to", "nobody"]).contains("Known: first, second, third"));
}

#[test]
fn messages_in_one_game_do_not_hide_those_in_another() {
    let (_world, first) = World::new();
    let (other_world, writer) = World::new();
    // the same PC and the same chat, but in the other game
    let game = other_world.clone_game("here").game;
    let first_there = Pc { name: "first".into(), home: first.home.clone(), game, session: first.session.clone() };
    first_there.ok(&["join", "."]);
    for text in ["one", "two", "three"] {
        first.ok(&["say", text]);
    }
    let same_pc = Pc { session: "chat-reader".into(), ..first };
    let there = Pc { session: "chat-reader".into(), ..first_there };
    assert!(same_pc.ok(&["board"]).contains("three"));
    writer.ok(&["say", "hello from the other game"]);
    assert!(there.ok(&["board"]).contains("hello from the other game"));
    assert!(!there.ok(&["board"]).contains("hello from the other game"), "and only once");
    assert!(!same_pc.ok(&["board"]).contains("three"));
}

#[test]
fn setup_keeps_other_settings_and_can_be_undone() {
    let (_world, first) = World::new();
    let settings = first.home.join("claude/settings.json");
    let before = r#"{"outputStyle":"Concise","hooks":{"Stop":[{"hooks":[{"type":"command","command":"mine"}]}]}}"#;
    write(settings.clone(), before);
    let read = || serde_json::from_str::<serde_json::Value>(&fs::read_to_string(&settings).unwrap()).unwrap();
    first.ok(&["setup", "--name", "laptop"]);
    first.ok(&["setup"]); // a second time must not add the hooks again
    let after = read();
    assert_eq!(after["outputStyle"], "Concise");
    assert_eq!(after["hooks"]["Stop"][0]["hooks"][0]["command"], "mine");
    assert_eq!(after["hooks"]["PreToolUse"].as_array().unwrap().len(), 1);
    assert!(first.home.join("bin/crew.exe").exists());
    assert!(first.home.join("claude/skills/crew/SKILL.md").exists());
    first.ok(&["setup", "--remove"]);
    assert_eq!(read(), serde_json::from_str::<serde_json::Value>(before).unwrap());
    write(settings.clone(), "{ broken");
    assert!(first.fails(&["setup"]).contains("not valid JSON"));
    assert_eq!(fs::read_to_string(&settings).unwrap(), "{ broken", "a broken file is left alone");
}

#[test]
fn a_game_that_does_not_build_is_not_merged() {
    if Command::new("rojo").arg("--version").output().is_err() {
        eprintln!("skipped, Rojo isn't installed");
        return;
    }
    let (world, first) = World::new();
    let project = |path: &str| {
        format!(r#"{{"name":"g","tree":{{"$className":"DataModel","ReplicatedStorage":{{"S":{{"$path":"{path}"}}}}}}}}"#)
    };
    first.ok(&["add", "project", "--files", "default.project.json"]);
    first.ok(&["next"]);
    first.commit(1, "default.project.json", &project("missing"));
    assert!(first.fails(&["done"]).contains("rojo build fails"));
    first.commit(1, "default.project.json", &project("src"));
    first.ok(&["done"]);
    assert!(world.on_dev("default.project.json").contains("src"));
}

#[test]
fn sync_only_touches_a_clean_main_folder() {
    let (world, first) = World::new();
    let second = world.pc("second");
    first.ok(&["add", "a", "--files", "src/a.luau"]);
    first.ok(&["next"]);
    first.commit(1, "src/a.luau", "new\n");
    first.ok(&["done"]);
    write(second.game.join("src/b.luau"), "unsaved\n");
    assert!(second.fails(&["sync"]).contains("uncommitted changes"));
    git(&second.game, &["checkout", "-q", "src/b.luau"]);
    second.ok(&["sync"]);
    assert_eq!(fs::read_to_string(second.game.join("src/a.luau")).unwrap().trim(), "new");
}

#[test]
fn remembers_which_chat_waits_for_you() {
    let (_world, first) = World::new();
    let waiting = || {
        let text = fs::read_to_string(first.home.join("config.json")).unwrap();
        let config: serde_json::Value = serde_json::from_str(&text).unwrap();
        config["waiting"].as_object().map_or(0, |chats| chats.len())
    };
    first.hook("Notification", serde_json::json!({}));
    assert_eq!(waiting(), 1);
    first.hook("PostToolUse", serde_json::json!({}));
    assert_eq!(waiting(), 0);
}
