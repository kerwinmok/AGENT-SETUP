//! Runs the autopilot with a stand-in for Claude, see examples/fake_claude.rs.

mod common;

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::thread::sleep;
use std::time::{Duration, Instant};

use common::{Pc, World};

/// Switches the autopilot off when the test ends, also when it failed.
struct Running<'a>(&'a Pc);

impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.0.run_in(&self.0.game, &["autopilot", "--stop-now"]);
        wait_until("the autopilot stops", || !is_on(self.0));
    }
}

fn start<'a>(pc: &'a Pc, more: &[&str]) -> Running<'a> {
    pc.ok(&[&["autopilot"], more].concat());
    Running(pc)
}

fn is_on(pc: &Pc) -> bool {
    !pc.ok(&["autopilot", "--status"]).starts_with("Off")
}

fn wait_until(what: &str, done: impl Fn() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < Duration::from_secs(150), "waited too long until {what}");
        sleep(Duration::from_millis(500));
    }
}

fn board(pc: &Pc, text: &str) -> bool {
    pc.ok(&["board"]).contains(text)
}

fn add(pc: &Pc, title: &str, file: &str) {
    pc.ok(&["add", title, "--files", &format!("src/{file}.luau")]);
}

fn runs(pc: &Pc) -> Vec<String> {
    let text = fs::read_to_string(pc.home.join("runs.txt")).unwrap_or_default();
    text.lines().map(String::from).collect()
}

fn logs(pc: &Pc) -> String {
    let read = |agent| fs::read_to_string(pc.home.join(format!("autopilot/agent-{agent}.log"))).unwrap_or_default();
    read(1) + &read(2)
}

#[test]
fn two_pcs_empty_the_board_by_themselves() {
    let (world, first) = World::new();
    let second = world.pc("second");
    for name in ["a", "b", "c", "d"] {
        add(&first, &format!("task {name}"), name);
    }
    first.ok(&["add", "last one", "--files", "src/a.luau", "--after", "1", "2"]);
    let _running = (start(&first, &["--agents", "2"]), start(&second, &[]));
    wait_until("all tasks are done", || board(&first, "done   5"));
    assert_eq!(world.on_dev("src/a.luau"), "made by last one");
    assert_eq!(world.on_dev("src/d.luau"), "made by task d");
    let all: Vec<String> = [runs(&first), runs(&second)].concat();
    assert_eq!(all.len(), 5, "one run per task:\n{}{}", logs(&first), logs(&second));
    for run in &all {
        assert!(run.starts_with("leaked 0") && run.contains("--permission-mode auto --permission-prompts none"), "{run}");
        assert!(!run.contains("bypass") && !run.contains("dangerously"), "{run}");
    }
    let ids: BTreeSet<&str> = all.iter().filter_map(|run| run.split("--session-id ").nth(1)).collect();
    assert_eq!(ids.len(), 5, "every task gets its own chat");
}

#[test]
fn an_agent_that_stops_early_is_sent_back_and_then_parked() {
    let (world, first) = World::new();
    add(&first, "lazy", "a");
    add(&first, "never", "b");
    add(&first, "after them", "c");
    let _running = start(&first, &[]);
    wait_until("the third task is done", || board(&first, "done   2"));
    assert_eq!(world.on_dev("src/a.luau"), "made by lazy");
    assert_eq!(world.on_dev("src/c.luau"), "made by after them");
    assert!(board(&first, "asks   #2 never: The agent couldn't finish this by itself. It said last: I think it is done."));
}

#[test]
fn a_question_does_not_stop_the_other_tasks() {
    let (world, first) = World::new();
    add(&first, "asks", "a");
    add(&first, "other", "b");
    let _running = start(&first, &[]);
    wait_until("the other task is done", || board(&first, "done   1"));
    assert!(board(&first, "asks   #1 asks: which color?"));
    first.ok(&["answer", "1", "blue"]);
    wait_until("the answered task is done", || board(&first, "done   2"));
    assert_eq!(world.on_dev("src/a.luau"), "made by asks");
}

#[test]
fn it_waits_for_usage_limits_and_goes_on_after_a_stop() {
    let (world, first) = World::new();
    add(&first, "limited", "a");
    add(&first, "hangs", "b");
    {
        let _running = start(&first, &[]);
        wait_until("it works on the second task", || runs(&first).len() == 3);
        sleep(Duration::from_secs(2));
    }
    assert_eq!(world.on_dev("src/a.luau"), "made by limited");
    assert!(board(&first, "doing  #2"), "the task stays with this PC");
    let _running = start(&first, &[]);
    wait_until("it finished the second task", || board(&first, "done   2"));
    let last = runs(&first).pop().unwrap();
    assert!(last.contains("--resume"), "the same chat goes on: {last}");
}

#[test]
fn stopping_lets_the_running_task_finish() {
    let (_world, first) = World::new();
    add(&first, "one", "a");
    add(&first, "two", "b");
    let _running = start(&first, &[]);
    wait_until("it started", || runs(&first).len() == 1);
    first.ok(&["autopilot", "--stop"]);
    wait_until("the first task is done", || board(&first, "done   1"));
    wait_until("the autopilot stops", || !is_on(&first));
    assert!(board(&first, "ready  #2"));
}

#[test]
fn it_says_what_is_missing() {
    let (world, first) = World::new();
    fs::write(first.home.join("signed-out"), "").unwrap();
    assert!(first.fails(&["autopilot"]).contains("crew autopilot --sign-in"));
    let empty = world.clone_game("empty"); // never joined
    assert!(empty.fails(&["autopilot"]).contains("crew join"));
}

#[test]
fn only_one_background_program_runs() {
    let (_world, first) = World::new();
    let _running = start(&first, &[]);
    wait_until("it runs", || board_agents(&first) == 1);
    first.ok(&["autopilot", "--agents", "2"]);
    wait_until("it has two agents", || board_agents(&first) == 2);
    assert!(Path::new(&first.home.join("autopilot/running.lock")).exists());
}

fn board_agents(pc: &Pc) -> usize {
    pc.ok(&["autopilot", "--status"]).lines().filter(|line| line.starts_with("agent ")).count()
}
