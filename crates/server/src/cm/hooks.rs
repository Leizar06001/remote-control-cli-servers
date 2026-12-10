//! Claude Manager's activity hooks: Claude Code hooks that run
//! `~/.claude-manager/hook.sh <state>`, which records what each session is
//! doing (working, done, asking) as an empty folder,
//! `~/.claude-manager/state/<session id>.<state>.<unix seconds>`.
//!
//! The same script and the same hook entries as Claude Manager's
//! `claude_settings.py` installs in an account's `settings.json`, so either
//! way the same folders get written. The server also hands them to the
//! sessions it starts, through `--settings`, so those are followed without
//! anything in the account's own settings.

use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

use crate::config::Config;

/// The script the hooks run, byte for byte as Claude Manager writes it.
pub(crate) const SCRIPT: &str = include_str!("hook.sh");

/// What marks a hook as Claude Manager's, in its command.
pub(crate) const MARK: &str = "/.claude-manager/hook.sh";

/// The hooks: (event, matcher, state recorded).
pub(crate) const EVENTS: [(&str, Option<&str>, &str); 7] = [
    ("UserPromptSubmit", None, "working"),
    (
        "PreToolUse",
        Some("AskUserQuestion|ExitPlanMode"),
        "question",
    ),
    ("PostToolUse", Some("*"), "working"),
    ("Notification", None, "notify"),
    ("Stop", None, "idle"),
    ("SessionStart", Some("startup|resume|clear"), "idle"),
    ("SessionEnd", None, "ended"),
];

/// The home folder whose hooks the sessions the server starts carry; `None`
/// when the config turns them off (`activity_hooks = false`).
pub(crate) fn home(config: &Config) -> Option<&Path> {
    config.activity_hooks.then_some(config.home.as_path())
}

/// `~/.claude-manager`.
pub(crate) fn folder(home: &Path) -> PathBuf {
    home.join(".claude-manager")
}

/// `~/.claude-manager/hook.sh`.
pub(crate) fn script_path(home: &Path) -> PathBuf {
    folder(home).join("hook.sh")
}

/// `~/.claude-manager/state`, where the hooks record.
pub(crate) fn state_dir(home: &Path) -> PathBuf {
    folder(home).join("state")
}

/// The command a hook runs: `sh '<script>' <state>`. `None` when the
/// script's path has a quote in it, which the command couldn't carry.
pub(crate) fn command(script: &Path, state: &str) -> Option<String> {
    let script = script.to_str()?;
    (!script.contains('\'')).then(|| format!("sh '{script}' {state}"))
}

/// Pure: the hook entries, by event, each a one-group list, as
/// `settings.json` holds them. `None` when the script's path can't be
/// quoted.
pub(crate) fn groups(script: &Path) -> Option<Vec<(&'static str, Value)>> {
    EVENTS
        .iter()
        .map(|&(event, matcher, state)| {
            let hooks = json!([{"type": "command", "command": command(script, state)?}]);
            let mut group = Map::new();
            if let Some(matcher) = matcher {
                group.insert("matcher".into(), matcher.into());
            }
            group.insert("hooks".into(), hooks);
            Some((event, Value::Object(group)))
        })
        .collect()
}

/// Write the script (0755, through a temporary file) and make the state
/// folder. With `replace` false, a script already there is kept.
pub(crate) fn install(home: &Path, replace: bool) -> io::Result<PathBuf> {
    let script = script_path(home);
    fs::create_dir_all(state_dir(home))?;
    if !replace && script.is_file() {
        return Ok(script);
    }
    let temp = script.with_extension("sh.tmp");
    let written = fs::write(&temp, SCRIPT)
        .and_then(|()| fs::set_permissions(&temp, fs::Permissions::from_mode(0o755)))
        .and_then(|()| fs::rename(&temp, &script));
    if written.is_err() {
        let _ = fs::remove_file(&temp);
    }
    written.map(|()| script)
}

/// A session's command line with the activity hooks in its `--settings`
/// (merged into the JSON one already there, else added at the end), the
/// script installed in `home` first if it isn't there. `home` `None` (the
/// hooks are off), or the script can't be put there: as it was.
pub(crate) fn for_launch(mut argv: Vec<String>, home: Option<&Path>) -> Vec<String> {
    let Some(home) = home else {
        return argv;
    };
    let script = match install(home, false) {
        Ok(script) => script,
        Err(err) => {
            eprintln!(
                "activity hooks left out: {}: {err}",
                script_path(home).display()
            );
            return argv;
        }
    };
    let Some(groups) = groups(&script) else {
        return argv;
    };
    let hooks: Map<String, Value> = groups
        .into_iter()
        .map(|(event, group)| (event.to_owned(), Value::Array(vec![group])))
        .collect();
    let given = argv.iter().position(|arg| arg == "--settings");
    let mut settings = given
        .and_then(|at| argv.get(at + 1))
        .and_then(|text| serde_json::from_str::<Map<String, Value>>(text).ok())
        .unwrap_or_default();
    settings.insert("hooks".into(), Value::Object(hooks));
    let settings = Value::Object(settings).to_string();
    match given {
        Some(at) if at + 1 < argv.len() => argv[at + 1] = settings,
        _ => argv.extend(["--settings".to_owned(), settings]),
    }
    argv
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_script_is_claude_managers() {
        assert!(SCRIPT.starts_with("#!/bin/sh\n# Claude Manager : dit à l'app"));
        assert!(SCRIPT.contains(r#"dir="$HOME/.claude-manager/state""#));
        assert!(SCRIPT.ends_with("exit 0\n"));
    }

    #[test]
    fn hooks_run_the_script_with_the_state() {
        let script = Path::new("/home/alex/.claude-manager/hook.sh");
        let groups = groups(script).unwrap();
        assert_eq!(groups.len(), 7);
        assert_eq!(
            groups[0],
            (
                "UserPromptSubmit",
                json!({"hooks": [{"type": "command", "command": "sh '/home/alex/.claude-manager/hook.sh' working"}]})
            )
        );
        assert_eq!(
            serde_json::to_string(&groups[1].1).unwrap(),
            r#"{"matcher":"AskUserQuestion|ExitPlanMode","hooks":[{"type":"command","command":"sh '/home/alex/.claude-manager/hook.sh' question"}]}"#,
            "the matcher first, as the script writes it"
        );
        assert!(super::groups(Path::new("/home/o'neil/.claude-manager/hook.sh")).is_none());
    }

    #[test]
    fn installs_the_script_once_unless_told_to_replace_it() {
        let home = tempfile::tempdir().unwrap();
        let script = install(home.path(), false).unwrap();
        assert_eq!(fs::read_to_string(&script).unwrap(), SCRIPT);
        assert_eq!(
            fs::metadata(&script).unwrap().permissions().mode() & 0o777,
            0o755
        );
        assert!(state_dir(home.path()).is_dir());
        fs::write(&script, "older").unwrap();
        install(home.path(), false).unwrap();
        assert_eq!(fs::read_to_string(&script).unwrap(), "older");
        install(home.path(), true).unwrap();
        assert_eq!(fs::read_to_string(&script).unwrap(), SCRIPT);
        assert!(!script.with_extension("sh.tmp").exists());
    }

    #[test]
    fn a_launch_gets_the_hooks_in_its_settings() {
        let home = tempfile::tempdir().unwrap();
        let argv = |args: &[&str]| args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>();
        let unnamed = argv(&[
            "/usr/bin/env",
            "claude",
            "--settings",
            r#"{"remoteControlAtStartup":true}"#,
        ]);
        assert_eq!(for_launch(unnamed.clone(), None), unnamed, "off");

        let merged = for_launch(unnamed, Some(home.path()));
        assert_eq!(merged.len(), 4, "one --settings: {merged:?}");
        let settings: Value = serde_json::from_str(&merged[3]).unwrap();
        assert_eq!(settings["remoteControlAtStartup"], true);
        let command = format!("sh '{}' idle", script_path(home.path()).display());
        assert_eq!(settings["hooks"]["Stop"][0]["hooks"][0]["command"], command);
        assert_eq!(
            settings["hooks"]["SessionStart"][0]["matcher"],
            "startup|resume|clear"
        );
        assert!(script_path(home.path()).is_file(), "the script is there");

        let named = for_launch(
            argv(&["claude", "--name", "a", "--remote-control", "a", "-r", "x"]),
            Some(home.path()),
        );
        assert_eq!(
            &named[..7],
            ["claude", "--name", "a", "--remote-control", "a", "-r", "x"]
        );
        assert_eq!(named[7], "--settings");
        let settings: Value = serde_json::from_str(&named[8]).unwrap();
        assert_eq!(settings.as_object().unwrap().len(), 1);
        assert_eq!(settings["hooks"].as_object().unwrap().len(), 7);
    }

    #[test]
    fn the_hooks_at_launch_are_on_unless_turned_off() {
        let home = Path::new("/home/m");
        let on = Config::from_toml("", home).unwrap();
        assert_eq!(super::home(&on), Some(home));
        let off = Config::from_toml("activity_hooks = false", home).unwrap();
        assert_eq!(super::home(&off), None);
    }
}
