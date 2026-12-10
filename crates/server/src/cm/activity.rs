//! `GET /v1/cm/activity`: what Claude is doing in each session, two ways.
//!
//! - Claude Manager's hooks (see [`super::hooks`]) leave an empty folder per
//!   session in `~/.claude-manager/state`, named `<session id>.<state>.<unix
//!   seconds>`; the latest one is what the session is doing. Read as Claude
//!   Manager's `parseStates` reads the folder's listing.
//! - Claude Code's own list of an account's live sessions, `claude agents
//!   --json`, says which are busy. Kept for a moment, as each call starts
//!   `claude`; an empty list when it can't say.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use axum::extract::State;
use axum::Json;
use conductor_core::child::run_within;
use conductor_core::cm::{AccountActivity, Activity, ClaudeAgent, SessionActivity};
use serde_json::Value;

use super::hooks;
use crate::accounts::{self, AccountDir};
use crate::error::ApiError;
use crate::routes::{blocking, Shared};

/// How long `claude agents --json` is given.
const AGENTS_TIMEOUT: Duration = Duration::from_secs(5);
/// How long an account's list is kept.
const AGENTS_FRESH_FOR: Duration = Duration::from_secs(2);

/// The states the hooks record that say what a session is doing (`ended`
/// leaves no folder).
const STATES: [&str; 3] = ["working", "idle", "question"];

/// Each account's last list, by `claude` and config dir, with when it came.
type Kept = HashMap<(PathBuf, PathBuf), (Instant, Vec<ClaudeAgent>)>;
static KEPT: Mutex<Option<Kept>> = Mutex::new(None);

/// `GET /v1/cm/activity`
pub(super) async fn activity(State(state): State<Shared>) -> Result<Json<Activity>, ApiError> {
    blocking(move || {
        let accounts = accounts::discover(&state.config);
        let claude = crate::hostinfo::claude_path(&state.config);
        // Each account's `claude` at once: one slow one holds up none of
        // the others.
        let agents: BTreeMap<String, AccountActivity> = std::thread::scope(|scope| {
            let asked: Vec<_> = accounts
                .iter()
                .map(|account| {
                    let claude = claude.as_deref();
                    scope.spawn(move || claude.map(|claude| agents(claude, account)))
                })
                .collect();
            accounts
                .iter()
                .zip(asked)
                .map(|(account, asked)| {
                    let agents = asked.join().ok().flatten().unwrap_or_default();
                    (account.name.clone(), AccountActivity { agents })
                })
                .collect()
        });
        Ok(Json(Activity {
            sessions: states(&hooks::state_dir(&state.config.home)),
            accounts: agents,
        }))
    })
    .await
}

/// The latest state of each session that has a folder in `dir`.
fn states(dir: &Path) -> Vec<SessionActivity> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.path().is_dir())
        .filter_map(|entry| entry.file_name().to_str().map(str::to_owned))
        .collect();
    // In the order the server's folder listing gave them to the app.
    names.sort_by_key(|name| name.to_lowercase());
    parse_states(names.iter().map(String::as_str))
}

/// Pure, as Claude Manager's `parseStates`: folder names to each session's
/// state, the newest winning (the later name, for the same second). Names
/// that aren't `<id>.<working|idle|question>.<9 to 12 digits>` are skipped.
/// Sessions in the order they first appear.
fn parse_states<'a>(names: impl IntoIterator<Item = &'a str>) -> Vec<SessionActivity> {
    let mut sessions: Vec<SessionActivity> = Vec::new();
    let mut at_index: HashMap<String, usize> = HashMap::new();
    for name in names {
        let mut parts = name.split('.');
        let (Some(id), Some(state), Some(seconds), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        let id_ok = !id.is_empty()
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
        let seconds_ok =
            (9..=12).contains(&seconds.len()) && seconds.bytes().all(|b| b.is_ascii_digit());
        if !id_ok || !seconds_ok || !STATES.contains(&state) {
            continue;
        }
        let Ok(seconds) = seconds.parse::<u64>() else {
            continue;
        };
        let now = SessionActivity {
            session_id: id.to_owned(),
            state: state.to_owned(),
            at: seconds * 1000,
        };
        match at_index.get(id) {
            Some(&index) if sessions[index].at <= now.at => sessions[index] = now,
            Some(_) => {}
            None => {
                at_index.insert(id.to_owned(), sessions.len());
                sessions.push(now);
            }
        }
    }
    sessions
}

/// `account`'s live sessions as Claude Code lists them, kept for
/// [`AGENTS_FRESH_FOR`]. Empty when it can't say.
fn agents(claude: &Path, account: &AccountDir) -> Vec<ClaudeAgent> {
    let key = (claude.to_path_buf(), account.dir.clone());
    let fresh = KEPT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .and_then(|all| all.get(&key))
        .filter(|(at, _)| at.elapsed() < AGENTS_FRESH_FOR)
        .map(|(_, agents)| agents.clone());
    if let Some(agents) = fresh {
        return agents;
    }
    let agents = ask(claude, account);
    let mut all = KEPT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let all = all.get_or_insert_with(HashMap::new);
    all.retain(|_, (at, _)| at.elapsed() < AGENTS_FRESH_FOR);
    all.insert(key, (Instant::now(), agents.clone()));
    agents
}

/// Run `claude agents --json` as `account`: on its config dir, or with none
/// set for the stock install.
fn ask(claude: &Path, account: &AccountDir) -> Vec<ClaudeAgent> {
    let mut command = Command::new(claude);
    command.args(["agents", "--json"]);
    if account.is_default {
        command.env_remove("CLAUDE_CONFIG_DIR");
    } else {
        command.env("CLAUDE_CONFIG_DIR", account.config_dir());
    }
    match run_within(&mut command, Vec::new(), AGENTS_TIMEOUT) {
        Ok(Some(finished)) if finished.status.success() => {
            parse_agents(&String::from_utf8_lossy(&finished.stdout))
        }
        _ => Vec::new(),
    }
}

/// Pure: `claude agents --json`'s list, each entry read field by field so a
/// field that changes shape loses only itself. Entries without a session
/// id are left out; anything but a list is none.
fn parse_agents(json: &str) -> Vec<ClaudeAgent> {
    let Ok(Value::Array(entries)) = serde_json::from_str::<Value>(json) else {
        return Vec::new();
    };
    let text = |entry: &Value, key: &str| entry.get(key).and_then(Value::as_str).map(str::to_owned);
    entries
        .iter()
        .filter_map(|entry| {
            Some(ClaudeAgent {
                session_id: text(entry, "sessionId").filter(|id| !id.is_empty())?,
                status: text(entry, "status"),
                kind: text(entry, "kind"),
                state: text(entry, "state"),
                name: text(entry, "name"),
                cwd: text(entry, "cwd"),
                pid: entry.get("pid").and_then(Value::as_i64),
                started_at: entry.get("startedAt").and_then(|at| {
                    at.as_u64()
                        .or_else(|| at.as_f64().filter(|at| *at >= 0.0).map(|at| at as u64))
                }),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn activity(id: &str, state: &str, at: u64) -> SessionActivity {
        SessionActivity {
            session_id: id.into(),
            state: state.into(),
            at,
        }
    }

    #[test]
    fn the_newest_state_of_each_session_wins() {
        let names = [
            "abc.working.1765400000",
            "abc.idle.1765400100",
            "abc.question.1765400050",
            "def-1_x.question.1765400000",
            "def-1_x.working.1765400000",
            "ghi.idle.176540000",
            "late.idle.999999999999",
        ];
        assert_eq!(
            parse_states(names),
            [
                activity("abc", "idle", 1_765_400_100_000),
                activity("def-1_x", "working", 1_765_400_000_000),
                activity("ghi", "idle", 176_540_000_000),
                activity("late", "idle", 999_999_999_999_000),
            ],
            "the later name wins a tie"
        );
    }

    #[test]
    fn skips_what_isnt_a_state_folder() {
        for name in [
            "abc.notify.1765400000",
            "abc.ended.1765400000",
            "abc.working.17654",
            "abc.working.1765400000000",
            "abc.working.17654x0000",
            "a.b.working.1765400000",
            ".working.1765400000",
            "a b.working.1765400000",
            "abc.working.1765400000.tmp",
            "abc.working",
            "é.idle.1765400000",
        ] {
            assert!(parse_states([name]).is_empty(), "{name}");
        }
    }

    #[test]
    fn reads_the_folders_only() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("s1.working.1765400000")).unwrap();
        fs::create_dir(dir.path().join("S2.idle.1765400000")).unwrap();
        fs::create_dir(dir.path().join("s1.question.1765400009")).unwrap();
        fs::write(dir.path().join("s3.idle.1765400000"), "").unwrap();
        let sessions = states(dir.path());
        assert_eq!(
            sessions,
            [
                activity("s1", "question", 1_765_400_009_000),
                activity("S2", "idle", 1_765_400_000_000),
            ]
        );
        assert!(states(&dir.path().join("nowhere")).is_empty());
    }

    #[test]
    fn reads_claudes_own_list() {
        let json = r#"[
            {"cwd":"/w","kind":"interactive","name":"a","pid":101,"sessionId":"s1","startedAt":1765400000000,"status":"busy"},
            {"cwd":"/w","kind":"background","id":"ea8df9cb","name":"b","pid":102,"sessionId":"s2","state":"blocked","status":"idle"},
            {"kind":"interactive","name":"no id"},
            {"sessionId":"s3","pid":"odd","startedAt":"2026-12-10"}
        ]"#;
        let agents = parse_agents(json);
        assert_eq!(agents.len(), 3);
        assert_eq!(
            agents[0],
            ClaudeAgent {
                session_id: "s1".into(),
                status: Some("busy".into()),
                kind: Some("interactive".into()),
                state: None,
                name: Some("a".into()),
                cwd: Some("/w".into()),
                pid: Some(101),
                started_at: Some(1_765_400_000_000),
            }
        );
        assert_eq!(agents[1].state.as_deref(), Some("blocked"));
        assert_eq!((agents[2].pid, agents[2].started_at), (None, None));
        assert!(parse_agents("not json").is_empty());
        assert!(parse_agents(r#"{"error":"unknown command"}"#).is_empty());
    }

    #[test]
    fn a_claude_that_cant_say_lists_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let account = AccountDir {
            name: "work".into(),
            dir: dir.path().to_path_buf(),
            is_default: false,
        };
        assert!(ask(Path::new("/nowhere/claude"), &account).is_empty());
        assert!(agents(Path::new("/bin/false"), &account).is_empty());
    }
}
