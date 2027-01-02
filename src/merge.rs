//! What to do when two tasks changed the same lines.
//!
//! Git can't decide that, so the agent has to. This file writes down exactly what to do for
//! each file, and checks afterwards that nobody's work was lost on the way.

use std::collections::BTreeSet;
use std::fmt::Write;
use std::fs;
use std::path::Path;

use crate::board::{Board, Result, State, Task, git, overlap, try_git};

/// Shorter lines, like "end" or "}", are everywhere and say nothing about lost work.
const SHORTEST_LINE: usize = 6;

const STEPS: &str = "\
How to fix it:
1. Open each file. Your version is between <<<<<<< and |||||||, the old one between ||||||| and =======, \
and the other one between ======= and >>>>>>>.
2. Write one version that does what both tasks want. Usually that means keeping both changes. If they really \
contradict each other, keep the other one and fit yours around it, because it is already tested and merged.
3. Remove the marks, test both features, then: git add <the files> and git commit --no-edit
Don't take one whole side of a text file, and don't abort the merge, rebase or force push. \
If the two can't go together, ask the user instead of guessing.";

/// What `git merge` left behind in one file.
#[derive(PartialEq, Debug)]
enum Kind {
    /// Both changed the same lines.
    Lines,
    /// Both made a new file with this name.
    BothNew,
    /// It is gone in the branch, but we changed it.
    TheyDeleted,
    /// We deleted it, but the branch changed it.
    WeDeleted,
    /// A picture, model or place. Git can't put two of those together.
    Binary,
}

/// The files that still have to be fixed.
pub fn open_files(folder: &Path) -> Result<Vec<String>> {
    let files = git(folder, &["diff", "--name-only", "--diff-filter=U"])?;
    Ok(files.lines().map(String::from).collect())
}

/// Explain every conflict of the merge that is going on in this folder. Pictures and
/// models get the merged version, so that only the agent's own change is missing.
pub fn explain(folder: &Path, board: &Board, files: &[String]) -> Result<String> {
    let mut text = format!(
        "{} changed the same things as you. Nothing is lost, both versions are still there.\n\n",
        board.base
    );
    let mut has_marks = false;
    for file in files {
        let kind = kind_of(folder, file)?;
        let _ = writeln!(text, "{file}");
        for from in others(folder, board, file)? {
            let _ = writeln!(text, "  the other change: {from}");
        }
        let advice = match kind {
            Kind::Lines => "both of you changed the same lines, see below",
            Kind::BothNew => "both of you made this file. Put both contents together, or rename yours",
            Kind::TheyDeleted => {
                "it was deleted there. See in that commit where its code went and make your change in that place. \
                 Then run: git rm <file>"
            }
            Kind::WeDeleted => {
                "you deleted it, but it was changed there. Carry that change over to where the code is now, then run: \
                 git rm <file>. If it is still needed, keep it with: git add <file>"
            }
            Kind::Binary => {
                git(folder, &["checkout", "--theirs", "--", file])?;
                git(folder, &["add", "--", file])?;
                "this can't be merged, so the other version is in place now. Make your change again in it. \
                 Yours is still at: git show HEAD:<file>"
            }
        };
        has_marks |= matches!(kind, Kind::Lines | Kind::BothNew);
        let _ = writeln!(text, "  {}\n", advice.replace("<file>", file));
    }
    text += if has_marks { STEPS } else { "When that is done, commit with: git commit --no-edit" };
    Ok(text)
}

fn kind_of(folder: &Path, file: &str) -> Result<Kind> {
    // git lists the old version as 1, ours as 2 and theirs as 3. A missing one was deleted.
    let listing = git(folder, &["ls-files", "--unmerged", "--", file])?;
    let has = |stage: &str| {
        listing.lines().any(|line| line.split('\t').next().is_some_and(|info| info.ends_with(&format!(" {stage}"))))
    };
    Ok(match (has("1"), has("2"), has("3")) {
        (_, true, false) => Kind::TheyDeleted,
        (_, false, _) => Kind::WeDeleted,
        _ if is_binary(folder, file) => Kind::Binary,
        (false, ..) => Kind::BothNew,
        _ => Kind::Lines,
    })
}

/// Git's own rule: a file with a zero byte near the start isn't text.
fn is_binary(folder: &Path, file: &str) -> bool {
    fs::read(folder.join(file)).is_ok_and(|bytes| bytes.iter().take(8000).any(|byte| *byte == 0))
}

/// Who made the other change, and what for: the task if there was one, or else the commits.
fn others(folder: &Path, board: &Board, file: &str) -> Result<Vec<String>> {
    let new = git(folder, &["log", "--format=%H", "HEAD..MERGE_HEAD"])?;
    let new: BTreeSet<&str> = new.lines().collect();
    let touched = |task: &&Task| {
        !task.landed.is_empty()
            && new.iter().any(|commit| commit.starts_with(&task.landed))
            && overlap(&[file.to_string()], &task.all_files()).is_some()
    };
    let tasks: Vec<String> = board
        .in_state(State::Done)
        .filter(touched)
        .map(|task| format!("task #{} \"{}\" on {}. {}", task.id, task.title, task.pc, start_of(&task.notes)))
        .collect();
    if !tasks.is_empty() {
        return Ok(tasks);
    }
    let commits = git(folder, &["log", "-4", "--no-merges", "--format=commit %h, %s", "HEAD..MERGE_HEAD", "--", file])?;
    Ok(commits.lines().map(String::from).collect())
}

fn start_of(notes: &str) -> String {
    let flat = notes.split_whitespace().collect::<Vec<_>>().join(" ");
    let short: String = flat.chars().take(240).collect();
    if short.len() < flat.len() { format!("{short}...") } else { short }
}

/// Lines that the others added and that are gone again since we merged with them.
///
/// Git never does that by itself, but someone who fixes a conflict in a hurry does. Only
/// files that both sides changed can have this, in merges that aren't on GitHub yet.
pub fn lost_lines(folder: &Path, base: &str) -> Result<Option<String>> {
    let mut report = String::new();
    let lines_of = |name: String| -> Result<BTreeSet<String>> {
        Ok(try_git(folder, &["show", &name])?.out.lines().map(|line| line.trim().to_string()).collect())
    };
    // code may have moved to another file, so what we added elsewhere counts too
    let added = git(folder, &["diff", "--unified=0", base, "HEAD"])?;
    let added: BTreeSet<&str> = added.lines().filter_map(|line| Some(line.strip_prefix('+')?.trim())).collect();
    let mut seen = BTreeSet::new();
    let merges = git(folder, &["rev-list", "--merges", "--first-parent", &format!("{base}..HEAD")])?;
    for merge in merges.lines() {
        let (ours, theirs) = (format!("{merge}^1"), format!("{merge}^2"));
        let start = try_git(folder, &["merge-base", &ours, &theirs])?;
        if !start.ok {
            continue; // the two have nothing in common
        }
        let changed = |to: &str| -> Result<BTreeSet<String>> {
            let names = git(folder, &["diff", "--name-only", "--no-renames", &start.out, to])?;
            Ok(names.lines().map(String::from).collect())
        };
        for file in changed(&ours)?.intersection(&changed(&theirs)?) {
            let (wanted, kept) = (lines_of(format!("{base}:{file}"))?, lines_of(format!("HEAD:{file}"))?);
            let is_gone = |line: &&str| wanted.contains(*line) && !kept.contains(*line) && !added.contains(line);
            let diff = git(folder, &["diff", "--unified=0", "--no-renames", &start.out, &theirs, "--", file])?;
            let lost: Vec<&str> = diff
                .lines()
                .filter(|line| !line.starts_with("+++"))
                .filter_map(|line| Some(line.strip_prefix('+')?.trim()))
                .filter(|line| line.len() >= SHORTEST_LINE)
                .filter(is_gone)
                .filter(|line| seen.insert((file.clone(), line.to_string())))
                .collect();
            if lost.is_empty() {
                continue;
            }
            let _ = writeln!(report, "{file}");
            for line in lost.iter().take(12) {
                let _ = writeln!(report, "  {line}");
            }
            if lost.len() > 12 {
                let _ = writeln!(report, "  and {} more", lost.len() - 12);
            }
        }
    }
    if report.is_empty() {
        return Ok(None);
    }
    Ok(Some(format!(
        "these lines from other tasks are missing since you fixed the conflict:\n{report}\
         Put them back and commit. If one had to change to fit with yours, check that its feature still works."
    )))
}
