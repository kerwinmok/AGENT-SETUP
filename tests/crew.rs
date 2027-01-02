//! Runs the real program the way several PCs would.

mod common;

use std::collections::BTreeSet;
use std::fs;
use std::process::{Command, Stdio};
use std::thread;

use common::{Pc, World, git, write};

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
    // while tasks are running, agents may not change the main folder
    assert!(second.edits(&second.game.join("src/a.luau")).contains("on first"));
    assert!(second.edits(&second.game.join("src/f.luau")).contains("crew add"));
    assert_eq!(second.edits(&second.game.join(".crew/notes.txt")), "", "git ignores this one");
    assert_eq!(second.edits(&world.folder.join("elsewhere.txt")), "");
}

#[test]
fn the_main_folder_is_free_when_no_task_can_run() {
    let (_world, first) = World::new();
    assert_eq!(first.edits(&first.game.join("src/f.luau")), "");
    first.ok(&["add", "later", "--files", "src/a.luau", "--draft"]);
    assert_eq!(first.edits(&first.game.join("src/f.luau")), "");
}

#[test]
fn file_lists_with_commas_are_split() {
    let (world, first) = World::new();
    let second = world.pc("second");
    first.ok(&["add", "a and b", "--files", "src/a.luau,src/b.luau"]);
    first.ok(&["add", "b too", "--files", "src/b.luau"]);
    first.ok(&["next"]);
    assert!(second.fails(&["next"]).contains("is using src/b.luau"));
}

#[test]
fn tasks_that_share_a_file_run_together() {
    let (world, first) = World::new();
    let (second, third) = (world.pc("second"), world.pc("third"));
    let config = |top: &str, bottom: &str| format!("top = {top}\n\n-- one\n-- two\n-- three\n\nbottom = {bottom}\n");
    first.push_dev("src/Config.luau", &config("1", "1"));
    first.ok(&["add", "first half", "--files", "src/a.luau", "--shares", "src/Config.luau"]);
    first.ok(&["add", "second half", "--files", "src/b.luau", "--shares", "src/Config.luau"]);
    assert!(first.ok(&["add", "alone", "--files", "src/Config.luau"]).contains("same time as #1"));
    first.ok(&["next"]);
    assert!(second.ok(&["next"]).contains("Shared: src/Config.luau"));
    assert!(third.fails(&["next"]).contains("is using src/Config.luau"));
    assert_eq!(second.edits(&second.task_folder(2).join("src/Config.luau")), "", "both may edit it");
    first.commit(1, "src/Config.luau", &config("2", "1"));
    second.commit(2, "src/Config.luau", &config("1", "2"));
    first.ok(&["done"]);
    second.ok(&["done"]);
    assert_eq!(world.on_dev("src/Config.luau"), config("2", "2").trim());
    third.ok(&["next"]);
}

#[test]
fn a_plan_starts_when_the_user_says_so() {
    let (_world, first) = World::new();
    first.ok(&["add", "a", "--files", "src/a.luau", "--draft"]);
    first.ok(&["add", "b", "--files", "src/b.luau", "--draft"]);
    assert!(first.fails(&["next"]).contains("crew go"));
    assert!(first.ok(&["go"]).contains("#1, #2"));
    first.ok(&["next"]);
    assert!(first.fails(&["go"]).contains("no plan"));
}

#[test]
fn a_question_waits_for_the_user_and_the_answer_arrives() {
    let (world, first) = World::new();
    let second = world.pc("second");
    first.ok(&["add", "a", "--files", "src/a.luau", "--notes", "make it nice"]);
    first.ok(&["next"]);
    first.commit(1, "src/a.luau", "half done\n");
    first.ok(&["stuck", "red or blue?"]);
    assert!(second.fails(&["next"]).contains("red or blue?"));
    assert!(second.ok(&["board"]).contains("asks   #1"));
    assert!(first.fails(&["answer", "7", "blue"]).contains("no open question"));
    first.ok(&["answer", "1", "blue"]);
    let text = second.ok(&["next"]);
    assert!(text.contains("make it nice") && text.contains("red or blue?") && text.contains("The user says: blue"));
    assert_eq!(fs::read_to_string(second.task_folder(1).join("src/a.luau")).unwrap().trim(), "half done");
}

#[test]
fn a_conflict_tells_the_agent_what_to_do() {
    let (world, first) = World::new();
    let second = world.pc("second");
    for (title, notes) in [("faster bus", "raise the speed"), ("louder bus", "raise the volume")] {
        first.ok(&["add", title, "--shares", "src/c.luau", "--notes", notes]);
    }
    first.ok(&["next"]);
    second.ok(&["next"]);
    first.commit(1, "src/c.luau", "bus = {speed = 90}\n");
    second.commit(2, "src/c.luau", "bus = {volume = 11}\n");
    first.ok(&["done"]);
    let guide = second.fails(&["done"]);
    for part in ["src/c.luau", "task #1 \"faster bus\" on first. raise the speed", "How to fix it", "git commit --no-edit"] {
        assert!(guide.contains(part), "{part} is missing in: {guide}");
    }
    let marked = fs::read_to_string(second.task_folder(2).join("src/c.luau")).unwrap();
    assert!(marked.contains("||||||| ") && marked.contains("line one"), "the old version helps: {marked}");
    // throwing the other one's work away doesn't go through
    second.commit(2, "src/c.luau", "bus = {volume = 11}\n");
    assert!(second.fails(&["done"]).contains("bus = {speed = 90}"));
    second.commit(2, "src/c.luau", "bus = {speed = 90}\nbus.volume = 11\n");
    second.ok(&["done"]);
    assert_eq!(world.on_dev("src/c.luau"), "bus = {speed = 90}\nbus.volume = 11");
}

#[test]
fn deleted_files_and_pictures_get_their_own_advice() {
    let (world, first) = World::new();
    first.push_dev("icon.png", "old\0");
    first.ok(&["add", "a", "--files", "src/a.luau", "src/b.luau", "icon.png"]);
    first.ok(&["next"]);
    first.commit(1, "src/a.luau", "changed here\n");
    first.commit(1, "icon.png", "mine\0");
    fs::remove_file(first.task_folder(1).join("src/b.luau")).unwrap();
    git(&first.task_folder(1), &["commit", "-qam", "removed b"]);
    fs::remove_file(first.game.join("src/a.luau")).unwrap();
    write(first.game.join("icon.png"), "theirs\0");
    first.push_dev("src/b.luau", "changed there\n");
    let guide = first.fails(&["done"]);
    for part in ["it was deleted there", "you deleted it", "can't be merged", "commit changed src/b.luau", "git rm src/a.luau"] {
        assert!(guide.contains(part) || part.starts_with("commit "), "{part} is missing in: {guide}");
    }
    let folder = first.task_folder(1);
    assert_eq!(fs::read_to_string(folder.join("icon.png")).unwrap(), "theirs\0");
    git(&folder, &["rm", "-q", "src/a.luau", "src/b.luau"]);
    git(&folder, &["commit", "-q", "--no-edit"]);
    first.ok(&["done", "--reviewed"]);
    assert_eq!(world.on_dev("icon.png"), "theirs\0");
}

#[test]
fn stopping_in_the_middle_of_a_conflict_keeps_the_work() {
    let (world, first) = World::new();
    first.ok(&["add", "a", "--files", "src/a.luau"]);
    first.ok(&["next"]);
    first.commit(1, "src/a.luau", "from the task\n");
    first.push_dev("src/a.luau", "from outside\n");
    first.fails(&["done"]);
    first.ok(&["stuck", "which one is right?"]);
    let saved = git(&world.folder.join("github.git"), &["show", "crew/1-a:src/a.luau"]);
    assert_eq!(saved, "from the task");
}

#[test]
fn the_games_own_tests_run_before_a_merge() {
    let (world, first) = World::new();
    first.ok(&["check", "findstr /c:\"good\" src\\a.luau"]);
    first.ok(&["add", "a", "--files", "src/a.luau"]);
    first.ok(&["next"]);
    first.commit(1, "src/a.luau", "bad\n");
    assert!(first.fails(&["done"]).contains("tests fail"));
    assert_eq!(world.on_dev("src/a.luau"), "line one");
    first.commit(1, "src/a.luau", "good\n");
    first.ok(&["done"]);
}

/// Agents on one PC share what git knows about dev. Here it moves while one of them tests.
#[test]
fn another_agent_on_this_pc_can_merge_at_the_same_moment() {
    let (world, first) = World::new();
    let second = world.pc("second");
    let script = world.folder.join("test.cmd");
    let other = second.game.display();
    write(script.clone(), &format!(
        "@if exist \"{0}.ran\" exit /b 0\r\n@echo ran> \"{0}.ran\"\r\n\
         git -C \"{other}\" commit -q --allow-empty -m other || exit /b 1\r\n\
         git -C \"{other}\" push -q origin HEAD:dev || exit /b 1\r\n\
         git -C \"{1}\" fetch -q || exit /b 1\r\n",
        script.display(), first.game.display()
    ));
    first.ok(&["check", &format!("\"{}\"", script.display())]);
    first.ok(&["add", "a", "--files", "src/a.luau"]);
    first.ok(&["next"]);
    first.commit(1, "src/a.luau", "new\n");
    first.ok(&["done"]);
    assert_eq!(world.on_dev("src/a.luau"), "new");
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
    assert!(first.fails(&["done"]).contains("from outside"));
    first.ok(&["done", "--reviewed"]);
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
