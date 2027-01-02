//! Stands in for Claude Code in the tests of the autopilot, so that they cost nothing.
//! What it does depends on the title of the task it gets.

use std::env;
use std::fs::{self, File};
use std::io::{Write, stdin};
use std::path::{Path, PathBuf};
use std::process::{Command, exit};
use std::thread::sleep;
use std::time::Duration;

use serde_json::{Value, json};

fn say(event: Value) {
    println!("{event}"); // println! sends every line at once, like the real one
}

fn end(failed: bool, text: &str) -> ! {
    say(json!({"type": "result", "subtype": "success", "is_error": failed, "result": text}));
    exit(i32::from(failed));
}

fn run(program: &str, args: &[&str]) {
    let done = Command::new(program).args(args).output().unwrap();
    let text = String::from_utf8_lossy(&done.stdout) + String::from_utf8_lossy(&done.stderr);
    say(json!({"type": "assistant", "message": {"content": [
        {"type": "tool_use", "name": "Bash", "input": {"command": format!("{program} {}", args.join(" "))}},
        {"type": "text", "text": text}
    ]}}));
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let home = PathBuf::from(env::var_os("CREW_HOME").unwrap());
    match args[0].as_str() {
        "--version" => return println!("2.1.999 (Claude Code)"),
        "auth" => exit(i32::from(home.join("signed-out").exists())),
        _ => {}
    }
    let mut prompt = String::new();
    std::io::Read::read_to_string(&mut stdin(), &mut prompt).unwrap();
    let chat = args.iter().skip_while(|arg| *arg != "--session-id" && *arg != "--resume").nth(1).unwrap();
    // the real one sets this for the programs it starts
    unsafe { env::set_var("CLAUDE_CODE_SESSION_ID", chat) };
    let leaked = env::vars().filter(|(name, _)| name.starts_with("ANTHROPIC_")).count();
    let mut runs = File::options().create(true).append(true).open(home.join("runs.txt")).unwrap();
    writeln!(runs, "leaked {leaked} | {}", args.join(" ")).unwrap();

    // remember the first prompt, because a resumed chat only gets a short one
    let chats = home.join("chats");
    fs::create_dir_all(&chats).unwrap();
    let resumed = args.contains(&"--resume".to_string());
    if !resumed {
        fs::write(chats.join(chat), &prompt).unwrap();
    }
    let prompt = fs::read_to_string(chats.join(chat)).unwrap();
    let after = |start: &str| prompt.lines().find_map(|line| line.strip_prefix(start)).unwrap().to_string();
    let title = after("Task #").split_once(": ").unwrap().1.to_string();
    say(json!({"type": "system", "subtype": "init", "session_id": chat}));

    let has = |word: &str| title.contains(word);
    if has("asks") && !prompt.contains("The user says: blue") {
        run("crew", &["stuck", "which color?"]);
        end(false, "I asked.");
    }
    if has("never") || has("lazy") && !resumed {
        end(false, "I think it is done.");
    }
    if has("limited") && !resumed {
        end(true, "You've hit your session limit");
    }
    if has("hangs") && !resumed {
        sleep(Duration::from_secs(600));
    }
    let file = after("Files only you may change: ").split(' ').next().unwrap().to_string();
    assert!(Path::new(&file).parent().unwrap().exists(), "started in the wrong folder");
    fs::write(&file, format!("made by {title}\n")).unwrap();
    run("git", &["add", "."]);
    run("git", &["commit", "-qm", "did it"]);
    run("crew", &["done", "--result", &format!("did {title}")]);
    end(false, "Done.");
}
