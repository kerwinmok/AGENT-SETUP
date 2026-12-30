//! Hand work to Gemini through Google Antigravity's command line tool (agy).
//!
//! Gemini has its own quota, so images and side questions don't use up Claude's.
//! It can't run commands or change files. Antigravity lets it read almost anything by
//! default, so everything else in the user's folder is blocked before each request.

use std::env;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::{self, Command};

use image::ImageReader;
use image::imageops::FilterType;
use serde::Deserialize;
use serde_json::json;

use crate::board::{Problem, Result, fail, git, quiet};
use crate::local::{home, tidy, user_folder};

pub const MODEL: &str = "gemini-4-neon-high";
/// Windows refuses command lines over 32,767 characters, so a long list of files is cut.
const LIST_LIMIT: usize = 12_000;

#[derive(Deserialize)]
struct Reply {
    #[serde(default)]
    conversation_id: String,
    #[serde(default)]
    response: String,
    #[serde(default)]
    status: String,
}

fn send(prompt: &str, model: &str, mut deny: Vec<String>) -> Result<Reply> {
    deny.extend(["command(*)".into(), "write_file(*)".into()]);
    let rules = json!({"permissions": {"deny": deny}});
    // the rules can be longer than a Windows command line may be, so they go in a file
    let settings = home().join(format!("gemini-{}.json", process::id()));
    fs::create_dir_all(home())?;
    fs::write(&settings, rules.to_string())?;
    let mut agy = Command::new("agy");
    agy.args(["--no-server", "--disable-slash-commands", "--output-format", "json"])
        .args(["--print-timeout", "300s", "--model", model, "-p", prompt, "--settings"])
        .arg(&settings);
    let run = quiet(&mut agy).output();
    fs::remove_file(&settings)?;
    let done = match run {
        Err(error) if error.kind() == ErrorKind::NotFound => {
            return fail("Antigravity's agy command isn't installed on this PC");
        }
        other => other?,
    };
    match serde_json::from_slice::<Reply>(&done.stdout) {
        Ok(reply) if done.status.success() && !reply.response.trim().is_empty() => Ok(reply),
        Ok(reply) => fail(format!("Gemini gave no answer ({})", reply.status)),
        Err(_) => fail(format!("Gemini failed: {}", String::from_utf8_lossy(&done.stderr).trim())),
    }
}

/// Block rules for everything in the user's folder except the way down to `folder`:
/// passwords, other projects and app data. A rule for a folder covers all that's in it.
fn off_limits(folder: &Path) -> Result<Vec<String>> {
    let rule = |path: &Path| format!("read_file({})", path.to_string_lossy().replace('\\', "/"));
    let mut level = PathBuf::from(tidy(&user_folder()));
    let folder = PathBuf::from(tidy(folder));
    let Ok(way) = folder.strip_prefix(&level) else {
        return Ok(vec![rule(&level)]);
    };
    if way.as_os_str().is_empty() {
        return fail("run this inside a project folder, so Gemini doesn't get to read all your files");
    }
    let mut rules = Vec::new();
    for next in way {
        for entry in fs::read_dir(&level)? {
            let path = entry?.path();
            // Windows has old links, like "Local Settings", that can lead back to the project
            if !folder.starts_with(tidy(&path)) {
                rules.push(rule(&path));
            }
        }
        level.push(next);
    }
    Ok(rules)
}

/// Ask a question about the current folder.
pub fn ask(question: &str, model: &str) -> Result<String> {
    // Gemini can't list folders without running commands, so it gets the list from here
    let mut files = git(Path::new("."), &["ls-files", "--cached", "--others", "--exclude-standard"])
        .unwrap_or_default();
    if files.len() > LIST_LIMIT {
        let end = files[..files.floor_char_boundary(LIST_LIMIT)].rfind('\n').unwrap_or(0);
        files.truncate(end);
        files.push_str("\n(the list is longer, this is the first part)");
    }
    let prompt = format!(
        "You help another coding agent. Read the files you need in the current folder. This is \
         read-only, so change nothing. Do the reading yourself: start no other agents and nothing \
         in the background, because only this one reply is passed on. Answer in under 200 words, \
         most important point first, and give file:line for anything you found in code.\
         \n\nQUESTION:\n{question}\n\nFILES HERE:\n{files}"
    );
    Ok(send(&prompt, model, off_limits(&env::current_dir()?)?)?.response)
}

/// Make one image and save it as `out`. The file ending decides the format.
/// `size` is width and height; the picture is cropped to fit, never stretched.
pub fn draw(what: &str, out: &Path, size: Option<(u32, u32)>, model: &str) -> Result<(u32, u32)> {
    let shape = match size {
        Some((width, height)) if width != height => format!("The shape is {width} by {height}."),
        _ => "The shape is square.".to_string(),
    };
    let prompt = format!(
        "Use your image generation tool to make exactly one image. {shape} \
         Don't write any files yourself. Reply DONE when it is finished.\n\nTHE IMAGE:\n{what}"
    );
    let reply = send(&prompt, model, vec!["read_file(*)".into()])?;
    // Antigravity keeps every picture in a folder named after the conversation
    let folder = user_folder().join(".gemini/antigravity-cli/brain").join(&reply.conversation_id);
    let Some(made) = newest_image(&folder) else {
        return fail(format!("Gemini made no image. It said: {}", reply.response.trim()));
    };
    let unreadable = |error| Problem::Other(format!("can't convert the image: {error}"));
    let mut picture = ImageReader::open(made)?
        .with_guessed_format()?
        .decode()
        .map_err(unreadable)?;
    if let Some((width, height)) = size {
        picture = picture.resize_to_fill(width, height, FilterType::Lanczos3);
    }
    if let Some(parent) = out.parent() {
        fs::create_dir_all(parent)?;
    }
    picture.save(out).map_err(unreadable)?;
    Ok((picture.width(), picture.height()))
}

fn newest_image(folder: &Path) -> Option<PathBuf> {
    let is_image = |path: &PathBuf| {
        let ending = path.extension().unwrap_or_default().to_string_lossy().to_lowercase();
        ["png", "jpg", "jpeg", "webp"].contains(&ending.as_str())
    };
    fs::read_dir(folder)
        .ok()?
        .filter_map(|entry| Some(entry.ok()?.path()))
        .filter(is_image)
        .max_by_key(|path| path.metadata().and_then(|info| info.modified()).ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_everything_beside_the_project() {
        let user = PathBuf::from(tidy(&user_folder()));
        let rules = off_limits(&user.join("AppData/Local/Temp")).unwrap();
        let has = |path: &str| rules.contains(&format!("read_file({}/{path})", tidy(&user_folder())));
        assert!(has(".claude") || has("Documents"));
        assert!(has("AppData/Roaming"));
        assert!(!has("AppData") && !has("AppData/Local") && !has("AppData/Local/Temp"));
        assert!(!has("Local Settings"), "an old link to AppData/Local");
        assert!(off_limits(&user).is_err());
        assert_eq!(off_limits(Path::new("C:/Windows")).unwrap().len(), 1);
    }
}
