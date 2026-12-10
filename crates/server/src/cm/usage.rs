//! `GET /v1/cm/usage?days=<n>`: the tokens each account used, added up from
//! Claude Code's transcripts (`<config>/projects/**/*.jsonl`) exactly as
//! Claude Manager's `usage.py` did over ssh. Read only.
//!
//! - Only transcripts changed since the cutoff are opened, and in them only
//!   the assistant replies timestamped since then count.
//! - A reply written more than once (streaming writes each part with the
//!   same message id and request id) counts once.
//! - `<synthetic>` replies (Claude Code's own, not the model's) don't.
//! - A subagent's transcript (`<project>/<session id>/subagents/*.jsonl`)
//!   counts for the session that ran it.
//!
//! Transcripts are read a line at a time, and a line is parsed only when it
//! could be a reply with usage in it: they grow to hundreds of megabytes.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use axum::extract::{Query, State};
use axum::Json;
use chrono::{DateTime, Utc};
use conductor_core::cm::{
    AccountUsage, UsageReport, DEFAULT_USAGE_DAYS, MAX_USAGE_DAYS, MIN_USAGE_DAYS,
};
use serde::Deserialize;
use serde_json::Value;

use crate::accounts;
use crate::error::ApiError;
use crate::routes::{blocking, Shared};

#[derive(Deserialize)]
pub(super) struct UsageQuery {
    /// Days back from now; [`DEFAULT_USAGE_DAYS`] unless given, brought
    /// within [`MIN_USAGE_DAYS`] and [`MAX_USAGE_DAYS`].
    days: Option<i64>,
}

/// `GET /v1/cm/usage?days=<n>`
pub(super) async fn usage(
    State(state): State<Shared>,
    Query(query): Query<UsageQuery>,
) -> Result<Json<UsageReport>, ApiError> {
    let days = query
        .days
        .unwrap_or(DEFAULT_USAGE_DAYS.into())
        .clamp(MIN_USAGE_DAYS.into(), MAX_USAGE_DAYS.into()) as u64;
    blocking(move || {
        let cutoff = Cutoff::since(SystemTime::now(), days);
        let mut report = UsageReport::default();
        for account in accounts::discover(&state.config) {
            let usage = account_usage(&account.dir, &cutoff, &mut report.errors);
            report.accounts.insert(account.name, usage);
        }
        Ok(Json(report))
    })
    .await
}

/// From when on things count.
struct Cutoff {
    /// Transcripts last changed before this aren't opened.
    modified: SystemTime,
    /// Replies timestamped before this (`2026-12-10T15:44:03`, UTC) don't
    /// count, compared as text with their timestamps' first 19 characters.
    iso: String,
}

impl Cutoff {
    fn since(now: SystemTime, days: u64) -> Cutoff {
        let modified = now - Duration::from_secs(days * 24 * 3600);
        Cutoff {
            modified,
            iso: DateTime::<Utc>::from(modified)
                .format("%Y-%m-%dT%H:%M:%S")
                .to_string(),
        }
    }
}

/// The few fields of a transcript line that matter here. Everything else,
/// the reply's content included, is skipped without being built.
#[derive(Deserialize)]
struct Line<'a> {
    #[serde(rename = "type", borrow, default)]
    kind: Option<Cow<'a, str>>,
    #[serde(borrow, default)]
    timestamp: Option<Cow<'a, str>>,
    #[serde(rename = "requestId", borrow, default)]
    request_id: Option<Cow<'a, str>>,
    #[serde(borrow, default)]
    cwd: Option<Cow<'a, str>>,
    #[serde(borrow, default)]
    message: Option<Message<'a>>,
}

#[derive(Deserialize)]
struct Message<'a> {
    #[serde(borrow, default)]
    id: Option<Cow<'a, str>>,
    #[serde(borrow, default)]
    model: Option<Cow<'a, str>>,
    #[serde(default)]
    usage: Option<Usage>,
}

#[derive(Deserialize)]
struct Usage {
    input_tokens: Option<Value>,
    output_tokens: Option<Value>,
    cache_creation_input_tokens: Option<Value>,
    cache_read_input_tokens: Option<Value>,
}

/// A count as Python's `int(x or 0)` takes it: a number (cut to a whole
/// one) or digits; anything else, or below 0, is 0.
fn count(value: &Option<Value>) -> u64 {
    match value {
        Some(Value::Number(number)) => number
            .as_u64()
            .or_else(|| number.as_f64().filter(|n| *n > 0.0).map(|n| n as u64))
            .unwrap_or(0),
        Some(Value::String(text)) => text.trim().parse().unwrap_or(0),
        _ => 0,
    }
}

/// `[input, output, cacheWrite, cacheRead, replies]`
type Counts = [u64; 5];

fn add(total: &mut Counts, counts: &Counts) {
    for (total, count) in total.iter_mut().zip(counts) {
        *total += count;
    }
}

/// A session's totals while they're added up.
struct SessionTotals {
    cwd: Option<String>,
    last: String,
    counts: Counts,
}

/// One account's totals while they're added up.
#[derive(Default)]
struct Tally {
    hours: BTreeMap<(String, String), Counts>,
    /// In the order they first count.
    sessions: Vec<(String, SessionTotals)>,
    session_at: HashMap<String, usize>,
    /// (message id, request id) of the replies counted.
    seen: HashSet<(String, Option<String>)>,
}

impl Tally {
    fn into_usage(self) -> AccountUsage {
        AccountUsage {
            hours: self
                .hours
                .into_iter()
                .map(|((hour, model), [i, o, cc, cr, n])| (hour, model, i, o, cc, cr, n))
                .collect(),
            sessions: self
                .sessions
                .into_iter()
                .map(|(id, totals)| {
                    let [i, o, cc, cr, n] = totals.counts;
                    (id, totals.cwd, totals.last, i, o, cc, cr, n)
                })
                .collect(),
        }
    }

    /// Count one line of `session`'s transcript, if it is a reply that counts.
    fn line(&mut self, session: &str, line: &[u8], cutoff: &Cutoff) {
        if !contains(line, b"\"usage\"") || !contains(line, b"\"assistant\"") {
            return;
        }
        let text = String::from_utf8_lossy(line);
        let Ok(entry) = serde_json::from_str::<Line>(&text) else {
            return;
        };
        let stamp = entry.timestamp.as_deref().unwrap_or("");
        let Some(message) = entry.message.as_ref() else {
            return;
        };
        let Some(usage) = message.usage.as_ref() else {
            return;
        };
        if entry.kind.as_deref() != Some("assistant") || prefix(stamp, 19) < cutoff.iso.as_str() {
            return;
        }
        if let Some(id) = message.id.as_deref().filter(|id| !id.is_empty()) {
            let key = (
                id.to_owned(),
                entry.request_id.as_deref().map(str::to_owned),
            );
            if !self.seen.insert(key) {
                return;
            }
        }
        let model = message
            .model
            .as_deref()
            .filter(|model| !model.is_empty())
            .unwrap_or("?");
        if model == "<synthetic>" {
            return;
        }
        let counts = [
            count(&usage.input_tokens),
            count(&usage.output_tokens),
            count(&usage.cache_creation_input_tokens),
            count(&usage.cache_read_input_tokens),
            1,
        ];
        add(
            self.hours
                .entry((prefix(stamp, 13).to_owned(), model.to_owned()))
                .or_default(),
            &counts,
        );
        let index = *self
            .session_at
            .entry(session.to_owned())
            .or_insert_with(|| {
                self.sessions.push((
                    session.to_owned(),
                    SessionTotals {
                        cwd: None,
                        last: String::new(),
                        counts: [0; 5],
                    },
                ));
                self.sessions.len() - 1
            });
        let totals = &mut self.sessions[index].1;
        add(&mut totals.counts, &counts);
        if stamp > totals.last.as_str() {
            totals.last = stamp.to_owned();
            if let Some(cwd) = entry.cwd.as_deref().filter(|cwd| !cwd.is_empty()) {
                totals.cwd = Some(cwd.to_owned());
            }
        }
    }
}

/// Pure: `text`'s first `chars` characters, as Python's `text[:chars]`.
fn prefix(text: &str, chars: usize) -> &str {
    text.char_indices()
        .nth(chars)
        .map_or(text, |(end, _)| &text[..end])
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    memchr::memmem::find(haystack, needle).is_some()
}

/// An account's tokens since `cutoff`, from the transcripts in `config_dir`.
/// A file that can't be read is added to `errors` (what it counted before
/// that still counts).
fn account_usage(config_dir: &Path, cutoff: &Cutoff, errors: &mut Vec<String>) -> AccountUsage {
    let root = config_dir.join("projects");
    let mut tally = Tally::default();
    for path in transcripts(&root) {
        // A subagent's transcript sits in <project>/<session id>/subagents/.
        let parts: Vec<_> = path
            .strip_prefix(&root)
            .map(|relative| relative.components().collect())
            .unwrap_or_default();
        let session = match parts.get(1) {
            Some(folder) if parts.len() > 2 => folder.as_os_str().to_string_lossy().into_owned(),
            _ => path
                .file_name()
                .map(|name| name.to_string_lossy())
                .and_then(|name| name.strip_suffix(".jsonl").map(str::to_owned))
                .unwrap_or_default(),
        };
        if let Err(err) = read_transcript(&path, &session, cutoff, &mut tally) {
            errors.push(format!("{}: {err}", path.display()));
        }
    }
    tally.into_usage()
}

fn read_transcript(
    path: &Path,
    session: &str,
    cutoff: &Cutoff,
    tally: &mut Tally,
) -> io::Result<()> {
    if fs::metadata(path)?.modified()? < cutoff.modified {
        return Ok(());
    }
    let mut reader = BufReader::with_capacity(256 * 1024, File::open(path)?);
    let mut line = Vec::new();
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line)? == 0 {
            return Ok(());
        }
        tally.line(session, &line, cutoff);
    }
}

/// Every `*.jsonl` file under `root`, as Python's `os.walk` finds them:
/// links to folders aren't followed, folders that can't be read are
/// skipped. In name order.
fn transcripts(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut folders = vec![root.to_path_buf()];
    while let Some(folder) = folders.pop() {
        let Ok(entries) = fs::read_dir(&folder) else {
            continue;
        };
        let mut entries: Vec<_> = entries.flatten().collect();
        entries.sort_by_key(|entry| entry.file_name());
        let mut below = Vec::new();
        for entry in entries {
            let path = entry.path();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                below.push(path);
            } else if path.is_dir() {
                // A link to a folder.
            } else if entry.file_name().to_string_lossy().ends_with(".jsonl") {
                found.push(path);
            }
        }
        // Popped in name order.
        folders.extend(below.into_iter().rev());
    }
    found
}

#[cfg(test)]
mod tests {
    use std::fs::FileTimes;

    use super::*;

    const NOW: &str = "2026-12-10T12:00:00Z";

    fn now() -> SystemTime {
        DateTime::parse_from_rfc3339(NOW).unwrap().into()
    }

    fn reply(id: &str, request: &str, stamp: &str, model: &str, counts: [u64; 4]) -> String {
        format!(
            r#"{{"type":"assistant","timestamp":"{stamp}","requestId":"{request}","cwd":"/w/{id}","message":{{"id":"{id}","model":"{model}","role":"assistant","content":[{{"type":"text","text":"hi"}}],"usage":{{"input_tokens":{},"output_tokens":{},"cache_creation_input_tokens":{},"cache_read_input_tokens":{},"server_tool_use":{{"web_search_requests":0}}}}}}}}"#,
            counts[0], counts[1], counts[2], counts[3]
        )
    }

    fn write(path: &Path, lines: &[String]) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, lines.join("\n") + "\n").unwrap();
    }

    fn count_in(dir: &Path, days: u64) -> (AccountUsage, Vec<String>) {
        let mut errors = Vec::new();
        let usage = account_usage(dir, &Cutoff::since(now(), days), &mut errors);
        (usage, errors)
    }

    #[test]
    fn the_cutoff_is_days_back_in_utc() {
        let cutoff = Cutoff::since(now(), 30);
        assert_eq!(cutoff.iso, "2026-11-10T12:00:00");
        assert_eq!(
            now().duration_since(cutoff.modified).unwrap(),
            Duration::from_secs(30 * 86400)
        );
        assert_eq!(prefix("2026-12-10T15:44:03.000Z", 13), "2026-12-10T15");
        assert_eq!(prefix("2026", 13), "2026");
        assert_eq!(prefix("ééé", 2), "éé");
    }

    #[test]
    fn counts_each_reply_once_per_hour_model_and_session() {
        let dir = tempfile::tempdir().unwrap();
        let projects = dir.path().join("projects");
        let session = "11111111-2222-3333-4444-555555555555";
        write(
            &projects.join(format!("-w/{session}.jsonl")),
            &[
                r#"{"type":"user","timestamp":"2026-12-10T10:00:00.000Z","message":{"role":"user","content":"hi"}}"#.into(),
                // Streamed: the same reply twice, counted once.
                reply("m1", "r1", "2026-12-10T10:00:05.000Z", "claude-opus-5-5", [10, 5, 100, 1000]),
                reply("m1", "r1", "2026-12-10T10:00:06.000Z", "claude-opus-5-5", [10, 5, 100, 1000]),
                reply("m2", "r2", "2026-12-10T10:30:00.000Z", "claude-opus-5-5", [1, 2, 3, 4]),
                reply("m3", "r3", "2026-12-10T11:00:00.000Z", "claude-fable-5-2", [7, 7, 0, 0]),
                // Claude Code's own, not the model's.
                reply("m4", "r4", "2026-12-10T11:10:00.000Z", "<synthetic>", [50, 50, 0, 0]),
                "not json \"usage\" \"assistant\"".into(),
                r#"{"type":"user","timestamp":"2026-12-10T11:20:00.000Z","message":{"role":"assistant","usage":{"input_tokens":99}}}"#.into(),
            ],
        );
        let (usage, errors) = count_in(dir.path(), 30);
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(
            usage.hours,
            [
                (
                    "2026-12-10T10".into(),
                    "claude-opus-5-5".into(),
                    11,
                    7,
                    103,
                    1004,
                    2
                ),
                (
                    "2026-12-10T11".into(),
                    "claude-fable-5-2".into(),
                    7,
                    7,
                    0,
                    0,
                    1
                ),
            ]
        );
        assert_eq!(
            usage.sessions,
            [(
                session.into(),
                Some("/w/m3".into()),
                "2026-12-10T11:00:00.000Z".into(),
                18,
                14,
                103,
                1004,
                3
            )]
        );
    }

    #[test]
    fn a_subagent_counts_for_its_session() {
        let dir = tempfile::tempdir().unwrap();
        let projects = dir.path().join("projects");
        write(
            &projects.join("-w/main.jsonl"),
            &[reply(
                "m1",
                "r1",
                "2026-12-10T10:00:00.000Z",
                "claude-opus-5-5",
                [1, 1, 1, 1],
            )],
        );
        write(
            &projects.join("-w/main/subagents/agent-a1.jsonl"),
            &[reply(
                "s1",
                "q1",
                "2026-12-10T10:05:00.000Z",
                "claude-haiku-5",
                [2, 2, 2, 2],
            )],
        );
        write(
            &projects.join("loose.jsonl"),
            &[reply(
                "l1",
                "q2",
                "2026-12-10T10:06:00.000Z",
                "claude-haiku-5",
                [3, 0, 0, 0],
            )],
        );
        fs::write(projects.join("-w/notes.txt"), "\"usage\" \"assistant\"").unwrap();
        let (usage, _) = count_in(dir.path(), 30);
        let sessions: Vec<(&str, u64, u64)> = usage
            .sessions
            .iter()
            .map(|row| (row.0.as_str(), row.3, row.7))
            .collect();
        // The files of a folder before the folders in it, as os.walk goes.
        assert_eq!(sessions, [("loose", 3, 1), ("main", 3, 2)]);
        assert_eq!(usage.hours.len(), 2);
    }

    #[test]
    fn leaves_out_what_is_older_than_the_cutoff() {
        let dir = tempfile::tempdir().unwrap();
        let projects = dir.path().join("projects");
        let recent = projects.join("-w/recent.jsonl");
        write(
            &recent,
            &[
                reply(
                    "old",
                    "r0",
                    "2026-11-09T23:59:59.999Z",
                    "claude-opus-5-5",
                    [100, 0, 0, 0],
                ),
                reply(
                    "edge",
                    "r1",
                    "2026-11-10T12:00:00.000Z",
                    "claude-opus-5-5",
                    [1, 0, 0, 0],
                ),
                reply(
                    "new",
                    "r2",
                    "2026-12-01T00:00:00.000Z",
                    "claude-opus-5-5",
                    [2, 0, 0, 0],
                ),
            ],
        );
        // Last changed long ago: not even opened.
        let stale = projects.join("-w/stale.jsonl");
        write(
            &stale,
            &[reply(
                "s",
                "r3",
                "2026-12-01T00:00:00.000Z",
                "claude-opus-5-5",
                [1000, 0, 0, 0],
            )],
        );
        let long_ago = now() - Duration::from_secs(40 * 86400);
        File::options()
            .write(true)
            .open(&stale)
            .unwrap()
            .set_times(FileTimes::new().set_modified(long_ago))
            .unwrap();
        let (usage, _) = count_in(dir.path(), 30);
        assert_eq!(usage.sessions.len(), 1);
        assert_eq!(
            (usage.sessions[0].3, usage.sessions[0].7),
            (3, 2),
            "{usage:?}"
        );
        assert_eq!(usage.hours[0].0, "2026-11-10T12");

        let (day, _) = count_in(dir.path(), 1);
        assert!(day.sessions.is_empty(), "only replies within the day");
    }

    #[test]
    fn a_reply_without_ids_isnt_taken_for_another() {
        let dir = tempfile::tempdir().unwrap();
        let line = r#"{"type":"assistant","timestamp":"2026-12-10T10:00:00Z","message":{"model":"m","usage":{"input_tokens":5,"output_tokens":null}}}"#;
        write(
            &dir.path().join("projects/p/s.jsonl"),
            &[line.into(), line.into()],
        );
        let (usage, _) = count_in(dir.path(), 30);
        assert_eq!(
            usage.hours,
            [("2026-12-10T10".into(), "m".into(), 10, 0, 0, 0, 2)]
        );
        assert_eq!(usage.sessions[0].1, None, "no cwd said");
    }

    #[test]
    fn an_unreadable_transcript_is_an_error_not_a_failure() {
        let dir = tempfile::tempdir().unwrap();
        let projects = dir.path().join("projects/p");
        fs::create_dir_all(&projects).unwrap();
        std::os::unix::fs::symlink(projects.join("gone"), projects.join("broken.jsonl")).unwrap();
        let (usage, errors) = count_in(dir.path(), 30);
        assert!(usage.sessions.is_empty());
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("broken.jsonl"), "{errors:?}");
        let (_, none) = count_in(&dir.path().join("nowhere"), 30);
        assert!(none.is_empty());
    }

    #[test]
    fn counts_numbers_as_python_does() {
        assert_eq!(count(&Some(serde_json::json!(12))), 12);
        assert_eq!(count(&Some(serde_json::json!(12.9))), 12);
        assert_eq!(count(&Some(serde_json::json!("7"))), 7);
        assert_eq!(count(&Some(serde_json::json!(null))), 0);
        assert_eq!(count(&Some(serde_json::json!(-3))), 0);
        assert_eq!(count(&None), 0);
    }
}
