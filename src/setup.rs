//! Installing crew on a PC: the program, the Claude Code hooks, the skill and a shortcut.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{Value, json};

use crate::board::{Problem, Result, fail, quiet};
use crate::{autopilot, local, remote};

const DOWNLOAD: &str = "https://github.com/kerwinmok/AGENT-SETUP/releases/latest/download/crew.exe";
/// include_str! puts the file's text inside the program, so there is only one file to download.
const SKILL: &str = include_str!("../skill/SKILL.md");

/// Which moments we want Claude Code to call us at, and for which tools.
const HOOKS: [(&str, Option<&str>); 6] = [
    ("PreToolUse", Some("Edit|Write|NotebookEdit")),
    ("PostToolUse", Some("Edit|Write|Bash|PowerShell|mcp__computer-use__.*")),
    ("Notification", Some("permission_prompt|elicitation_dialog|agent_needs_input")),
    ("Stop", None),
    ("UserPromptSubmit", None),
    ("SessionStart", None),
];

pub fn install(name: Option<String>) -> Result<()> {
    let program = copy_program()?;
    let pc = local::edit(|config| {
        if let Some(name) = name {
            config.pc = name;
        }
        config.pc.clone()
    })?;
    edit_hooks(Some(&program))?;
    let skill = claude_folder().join("skills/crew");
    fs::create_dir_all(&skill)?;
    fs::write(skill.join("SKILL.md"), SKILL)?;
    if is_real() {
        windows_extras(&program)?;
    }
    println!("crew {} is installed. This PC is called {pc}.", env!("CARGO_PKG_VERSION"));
    let tools = [
        ("git", "needed", "winget install Git.Git"),
        ("rojo", "needed for Roblox games", "winget install Rojo.Rojo"),
        ("agy", "only for Gemini images and questions", "get it from antigravity.google"),
    ];
    for (tool, why, how) in tools {
        if quiet(Command::new(tool).arg("--version")).output().is_err() {
            println!("Missing: {tool} ({why}). {how}");
        }
    }
    if is_real() && let Err(problem) = autopilot::find_claude() {
        println!("Missing for the autopilot: {problem}");
    }
    println!("Restart the Claude app so it finds the crew command.");
    Ok(())
}

/// Tests set CREW_HOME. Then we must not touch the real Path or desktop.
fn is_real() -> bool {
    env::var_os("CREW_HOME").is_none()
}

fn claude_folder() -> PathBuf {
    env::var_os("CLAUDE_CONFIG_DIR").map_or_else(|| local::user_folder().join(".claude"), PathBuf::from)
}

/// Copy this program to ~/.crew/bin, also when an older copy is running right now.
fn copy_program() -> Result<PathBuf> {
    let folder = local::home().join("bin");
    fs::create_dir_all(&folder)?;
    let target = folder.join("crew.exe");
    let myself = env::current_exe()?;
    if local::tidy(&myself) != local::tidy(&target) {
        if target.exists() {
            // Windows won't overwrite a running program, but it lets us rename it. Even the
            // renamed one may still be running, so there can be several.
            let mut names = (1..20).map(|number| folder.join(format!("crew-old-{number}.exe")));
            let old = names.find(|name| !name.exists() || fs::remove_file(name).is_ok());
            fs::rename(&target, old.unwrap_or_else(|| folder.join("crew-old.exe")))?;
        }
        fs::copy(myself, &target)?;
    }
    Ok(target)
}

/// Add our hooks to Claude Code's settings, or take them out when program is None.
/// Everything else in the file stays as it is, and the old file is kept as a backup.
fn edit_hooks(program: Option<&Path>) -> Result<()> {
    let path = claude_folder().join("settings.json");
    let text = fs::read_to_string(&path).unwrap_or_else(|_| "{}".into());
    let mut settings: Value = serde_json::from_str(text.trim_start_matches('\u{feff}'))
        .map_err(|error| Problem::Other(format!("{} is not valid JSON, fix it first: {error}", path.display())))?;
    let before = settings.clone();
    let Some(all) = settings.as_object_mut() else {
        return fail(format!("{} doesn't hold settings", path.display()));
    };
    let hooks = all.entry("hooks").or_insert_with(|| json!({}));
    let Some(hooks) = hooks.as_object_mut() else {
        return fail(format!("\"hooks\" in {} has an unknown form", path.display()));
    };
    for (event, matcher) in HOOKS {
        let groups = hooks.entry(event).or_insert_with(|| json!([]));
        let Some(groups) = groups.as_array_mut() else {
            return fail(format!("\"{event}\" in {} has an unknown form", path.display()));
        };
        groups.retain(|group| !is_ours(group));
        if let Some(program) = program {
            let command = format!("\"{}\" hook", local::tidy(program));
            let mut group = json!({
                "hooks": [{"type": "command", "shell": "bash", "command": command, "timeout": 30}]
            });
            if let Some(matcher) = matcher {
                group["matcher"] = json!(matcher);
            }
            groups.push(group);
        }
    }
    hooks.retain(|_, groups| groups.as_array().is_none_or(|list| !list.is_empty()));
    if hooks.is_empty() {
        all.shift_remove("hooks");
    }
    if settings == before {
        return Ok(());
    }
    fs::create_dir_all(claude_folder())?;
    if path.exists() {
        fs::copy(&path, claude_folder().join("settings.json.before-crew"))?;
    }
    fs::write(path, serde_json::to_string_pretty(&settings)? + "\n")?;
    Ok(())
}

fn is_ours(group: &Value) -> bool {
    let commands = group["hooks"].as_array().into_iter().flatten();
    commands.filter_map(|hook| hook["command"].as_str()).any(|text| text.ends_with("/crew.exe\" hook"))
}

/// Put crew on the Path (so typing "crew" works) and make a desktop shortcut.
fn windows_extras(program: &Path) -> Result<()> {
    // Path can hold parts like %USERPROFILE%. Reading it this way keeps them as they are.
    // Setting CREW_BIN at the end makes Windows tell open programs about the change.
    powershell(
        r"$key = Get-Item HKCU:\Environment
        $path = $key.GetValue('Path', '', 'DoNotExpandEnvironmentNames')
        if (($path -split ';') -notcontains $env:CREW_FOLDER) {
            $path = (@($path.TrimEnd(';'), $env:CREW_FOLDER) | Where-Object { $_ }) -join ';'
            Set-ItemProperty HKCU:\Environment Path $path -Type ExpandString
        }
        [Environment]::SetEnvironmentVariable('CREW_BIN', $env:CREW_FOLDER, 'User')
        $link = (New-Object -ComObject WScript.Shell).CreateShortcut([Environment]::GetFolderPath('Desktop') + '\Crew.lnk')
        $link.TargetPath = $env:CREW_FOLDER + '\crew.exe'
        $link.Arguments = 'app'
        $link.WindowStyle = 7
        $link.Save()",
        program,
    )
}

/// Start a part of crew, like "remote" or "autopilot", when you sign in to Windows, or stop
/// doing so.
pub fn start_with_windows(part: &str, on: bool) -> Result<()> {
    if !is_real() {
        return Ok(());
    }
    let script = if on {
        r"$link = (New-Object -ComObject WScript.Shell).CreateShortcut([Environment]::GetFolderPath('Startup') + '\Crew PART.lnk')
        $link.TargetPath = $env:CREW_FOLDER + '\crew.exe'
        $link.Arguments = 'PART'
        $link.WindowStyle = 7
        $link.Save()"
    } else {
        r"Remove-Item ([Environment]::GetFolderPath('Startup') + '\Crew PART.lnk') -ErrorAction SilentlyContinue"
    };
    powershell(&script.replace("PART", part), &local::home().join("bin/crew.exe"))
}

fn powershell(script: &str, program: &Path) -> Result<()> {
    let folder = program.parent().expect("a file has a folder");
    let mut command = Command::new("powershell");
    command.args(["-NoProfile", "-NonInteractive", "-Command", "$ErrorActionPreference = 'Stop';", script]);
    let done = quiet(command.env("CREW_FOLDER", folder)).output()?;
    if done.status.success() {
        return Ok(());
    }
    fail(format!("Windows setup failed: {}", String::from_utf8_lossy(&done.stderr).trim()))
}

pub fn remove() -> Result<()> {
    edit_hooks(None)?;
    let config = local::load()?;
    if config.remote {
        remote::turn_off()?;
    }
    if config.autopilot.on {
        autopilot::turn_off(true)?;
    }
    let skill = claude_folder().join("skills/crew/SKILL.md");
    if skill.exists() {
        fs::remove_file(&skill)?;
        let _ = fs::remove_dir(skill.parent().expect("a file has a folder"));
    }
    if is_real() {
        powershell(
            r"$path = (Get-Item HKCU:\Environment).GetValue('Path', '', 'DoNotExpandEnvironmentNames')
            $path = ($path -split ';' | Where-Object { $_ -ne $env:CREW_FOLDER }) -join ';'
            Set-ItemProperty HKCU:\Environment Path $path -Type ExpandString
            [Environment]::SetEnvironmentVariable('CREW_BIN', $null, 'User')
            Remove-Item ([Environment]::GetFolderPath('Desktop') + '\Crew.lnk') -ErrorAction SilentlyContinue",
            &local::home().join("bin/crew.exe"),
        )?;
    }
    println!("crew is disconnected. Your games are untouched. You can delete {}.", local::home().display());
    Ok(())
}

/// Download the newest release and let it install itself over this one.
pub fn update() -> Result<()> {
    let fresh = local::home().join("bin/crew-new.exe");
    let got = Command::new("curl.exe").args(["-fsSL", "-o"]).arg(&fresh).arg(DOWNLOAD).status()?;
    if !got.success() {
        return fail("couldn't download the newest version");
    }
    let done = Command::new(&fresh).arg("setup").status()?;
    let _ = fs::remove_file(fresh);
    if done.success() { Ok(()) } else { fail("the new version couldn't install itself") }
}
