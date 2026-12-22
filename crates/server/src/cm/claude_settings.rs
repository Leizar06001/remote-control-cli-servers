//! Each account's Claude Code settings, as Claude Manager's
//! `claude_settings.py` read and changed them over ssh: the model and the
//! effort new sessions start with (the keys `/model` and `/effort` write:
//! `model`, and `modelSettings.<model id>.effortLevel`; or `effortLevel`,
//! every model's), and Claude Manager's activity hooks. Everything else in `settings.json` is left as
//! it was, key order included; a change is written to a temporary file
//! that then takes the file's place.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use axum::extract::State;
use axum::Json;
use conductor_core::cm::{ActivityHooksChange, ClaudeSettings, ClaudeSettingsChange, EFFORTS};
use serde_json::{Map, Value};

use super::hooks;
use crate::accounts::{self, AccountDir};
use crate::error::ApiError;
use crate::routes::{blocking, Shared};

/// The answer: by account name.
type Settings = BTreeMap<String, ClaudeSettings>;

/// One change at a time, so two can't each write over the other's.
static WRITING: Mutex<()> = Mutex::new(());

/// What to do to an account's `settings.json`.
enum Change<'a> {
    /// Nothing: only read it.
    Read,
    /// `None` takes the key out.
    Model {
        model: Option<&'a str>,
        effort: Option<&'a str>,
        effort_models: &'a [String],
        /// The effort for every model: see [`ClaudeSettingsChange::every_model`].
        every_model: bool,
    },
    /// The hooks taken out, and put back in with `Some(script)`.
    Hooks { script: Option<&'a Path> },
}

/// `GET /v1/cm/claude-settings`
pub(super) async fn get(State(state): State<Shared>) -> Result<Json<Settings>, ApiError> {
    blocking(move || {
        let accounts = accounts::discover(&state.config);
        Ok(Json(apply_all(&accounts, &Change::Read)))
    })
    .await
}

/// `PUT /v1/cm/claude-settings`: 400 for a model or an effort Claude Code
/// wouldn't take, 404 when none of the accounts named is here.
pub(super) async fn set(
    State(state): State<Shared>,
    Json(change): Json<ClaudeSettingsChange>,
) -> Result<Json<Settings>, ApiError> {
    if let Some(model) = change.model.as_deref().filter(|model| !model_ok(model)) {
        return Err(ApiError::invalid(format!("{model:?} isn't a model.")));
    }
    if let Some(effort) = change
        .effort
        .as_deref()
        .filter(|effort| !EFFORTS.contains(effort))
    {
        return Err(ApiError::invalid(format!(
            "{effort:?} isn't an effort level: {}.",
            EFFORTS.join(", ")
        )));
    }
    if let Some(id) = change.effort_models.iter().find(|id| !model_ok(id)) {
        return Err(ApiError::invalid(format!("{id:?} isn't a model.")));
    }
    blocking(move || {
        let accounts = chosen(&state, change.accounts.as_deref());
        if accounts.is_empty() {
            return Err(ApiError::not_found(format!(
                "There is no account called {}.",
                change.accounts.unwrap_or_default().join(", ")
            )));
        }
        let change = Change::Model {
            model: change.model.as_deref(),
            effort: change.effort.as_deref(),
            effort_models: &change.effort_models,
            every_model: change.every_model,
        };
        Ok(Json(apply_all(&accounts, &change)))
    })
    .await
}

/// `PUT /v1/cm/claude-settings/hooks`: on, the script is written (again)
/// first, even when no account is named.
pub(super) async fn hooks(
    State(state): State<Shared>,
    Json(change): Json<ActivityHooksChange>,
) -> Result<Json<Settings>, ApiError> {
    blocking(move || {
        let home = &state.config.home;
        let script = if change.enabled {
            let script = hooks::script_path(home);
            if hooks::command(&script, "").is_none() {
                return Err(ApiError::conflict(
                    "home_unquotable",
                    "The home folder's path has a quote in it, which the hooks can't run from.",
                ));
            }
            Some(hooks::install(home, true)?)
        } else {
            None
        };
        let accounts = chosen(&state, change.accounts.as_deref());
        let change = Change::Hooks {
            script: script.as_deref(),
        };
        Ok(Json(apply_all(&accounts, &change)))
    })
    .await
}

/// The accounts named, those that are here; every one for `None`.
fn chosen(state: &Shared, names: Option<&[String]>) -> Vec<AccountDir> {
    let mut accounts = accounts::discover(&state.config);
    if let Some(names) = names {
        accounts.retain(|account| names.contains(&account.name));
    }
    accounts
}

fn apply_all(accounts: &[AccountDir], change: &Change) -> Settings {
    let _writing = (!matches!(change, Change::Read)).then(|| {
        WRITING
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    });
    accounts
        .iter()
        .map(|account| (account.name.clone(), apply(&account.dir, change)))
        .collect()
}

/// A model id or alias as Claude Code takes it, as Claude Manager checks
/// it: `claude-opus-5-5`, `claude-fable-5-2[1m]`, `sonnet`.
fn model_ok(model: &str) -> bool {
    !model.is_empty()
        && model.len() <= 80
        && !model.starts_with('-')
        && model
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'[' | b']'))
}

/// The account's settings after `change`, or why they couldn't be read or
/// written (in a line of at most 200 characters).
fn apply(config_dir: &Path, change: &Change) -> ClaudeSettings {
    match change_file(config_dir, change) {
        Ok(data) => ClaudeSettings::Read {
            model: data.get("model").and_then(Value::as_str).map(str::to_owned),
            effort: data
                .get("effortLevel")
                .and_then(Value::as_str)
                .filter(|effort| !effort.is_empty())
                .map(str::to_owned),
            efforts: efforts_of(&data),
            activity: has_ours(&data),
        },
        Err(err) => ClaudeSettings::Failed {
            error: err.to_string().chars().take(200).collect(),
        },
    }
}

fn change_file(config_dir: &Path, change: &Change) -> io::Result<Map<String, Value>> {
    // Through a link, to the file it points at.
    let path = real_path(&config_dir.join("settings.json"), 8);
    let mut data = match fs::read_to_string(&path) {
        Ok(text) => match serde_json::from_str::<Value>(&text) {
            Ok(Value::Object(data)) => data,
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "settings.json isn't an object",
                ))
            }
            Err(err) => return Err(io::Error::new(io::ErrorKind::InvalidData, err)),
        },
        Err(err) if err.kind() == io::ErrorKind::NotFound => Map::new(),
        Err(err) => return Err(err),
    };
    match *change {
        Change::Read => return Ok(data),
        Change::Model {
            model,
            effort,
            effort_models,
            every_model,
        } => set_model(&mut data, model, effort, effort_models, every_model),
        Change::Hooks { script } => set_hooks(&mut data, script)?,
    }
    write_atomically(&path, &data)?;
    Ok(data)
}

/// Pure: `model` set (or taken out), and `effort` for each of
/// `effort_models` (or taken out), keeping an emptied `modelSettings` out.
fn set_model(
    data: &mut Map<String, Value>,
    model: Option<&str>,
    effort: Option<&str>,
    effort_models: &[String],
    every_model: bool,
) {
    match model {
        Some(model) => {
            data.insert("model".into(), model.into());
        }
        None => {
            data.shift_remove("model");
        }
    }
    let mut settings = match data.get("modelSettings") {
        Some(Value::Object(settings)) => settings.clone(),
        _ => Map::new(),
    };
    if every_model {
        match effort {
            Some(effort) => {
                data.insert("effortLevel".into(), effort.into());
            }
            None => {
                data.shift_remove("effortLevel");
            }
        }
        // A model's own level would win over it.
        for entry in settings.values_mut() {
            if let Value::Object(entry) = entry {
                entry.shift_remove("effortLevel");
            }
        }
        settings.retain(|_, entry| !matches!(entry, Value::Object(entry) if entry.is_empty()));
    }
    for id in effort_models.iter().filter(|_| !every_model) {
        let mut entry = match settings.get(id) {
            Some(Value::Object(entry)) => entry.clone(),
            _ => Map::new(),
        };
        match effort {
            Some(effort) => {
                entry.insert("effortLevel".into(), effort.into());
            }
            None => {
                entry.shift_remove("effortLevel");
            }
        }
        if entry.is_empty() {
            settings.shift_remove(id);
        } else {
            settings.insert(id.clone(), Value::Object(entry));
        }
    }
    if settings.is_empty() {
        data.shift_remove("modelSettings");
    } else {
        data.insert("modelSettings".into(), Value::Object(settings));
    }
}

/// Pure: Claude Manager's hooks taken out of `hooks`, then, with a script,
/// put back in at the end of each event's list. A `hooks` left empty goes.
fn set_hooks(data: &mut Map<String, Value>, script: Option<&Path>) -> io::Result<()> {
    let mut hooks = without_ours(data.get("hooks"));
    if let Some(script) = script {
        let groups = hooks::groups(script).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "the script's path has a quote in it",
            )
        })?;
        for (event, group) in groups {
            match hooks
                .entry(event)
                .or_insert_with(|| Value::Array(Vec::new()))
            {
                Value::Array(list) => list.push(group),
                _ => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("hooks.{event} isn't a list"),
                    ))
                }
            }
        }
    }
    if hooks.is_empty() {
        data.shift_remove("hooks");
    } else {
        data.insert("hooks".into(), Value::Object(hooks));
    }
    Ok(())
}

/// Whether a hook entry is Claude Manager's: its command runs the script.
fn is_ours(hook: &Value) -> bool {
    let Some(hook) = hook.as_object() else {
        return false;
    };
    match hook.get("command") {
        Some(Value::String(command)) => command.contains(hooks::MARK),
        Some(other) => other.to_string().contains(hooks::MARK),
        None => false,
    }
}

/// Pure: the `hooks` setting without Claude Manager's entries; a group left
/// without entries goes, and an event left without groups. Anything not
/// shaped as Claude Code reads it is kept as it is; a `hooks` that isn't an
/// object, dropped.
fn without_ours(hooks: Option<&Value>) -> Map<String, Value> {
    let Some(Value::Object(hooks)) = hooks else {
        return Map::new();
    };
    let mut kept = Map::new();
    for (event, groups) in hooks {
        let Value::Array(groups) = groups else {
            kept.insert(event.clone(), groups.clone());
            continue;
        };
        let mut new_groups = Vec::new();
        for group in groups {
            match group.as_object() {
                Some(fields) if fields.get("hooks").is_some_and(Value::is_array) => {
                    let entries: Vec<Value> = fields["hooks"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter(|hook| !is_ours(hook))
                        .cloned()
                        .collect();
                    if !entries.is_empty() {
                        let mut fields = fields.clone();
                        fields.insert("hooks".into(), Value::Array(entries));
                        new_groups.push(Value::Object(fields));
                    }
                }
                _ => new_groups.push(group.clone()),
            }
        }
        if !new_groups.is_empty() {
            kept.insert(event.clone(), Value::Array(new_groups));
        }
    }
    kept
}

/// Pure: every one of Claude Manager's hooks is in the settings.
fn has_ours(data: &Map<String, Value>) -> bool {
    let Some(Value::Object(hooks)) = data.get("hooks") else {
        return false;
    };
    hooks::EVENTS.iter().all(|(event, _, _)| {
        hooks
            .get(*event)
            .and_then(Value::as_array)
            .is_some_and(|groups| {
                groups.iter().any(|group| {
                    group
                        .get("hooks")
                        .and_then(Value::as_array)
                        .is_some_and(|entries| entries.iter().any(is_ours))
                })
            })
    })
}

/// Pure: the effort set for each model id.
fn efforts_of(data: &Map<String, Value>) -> BTreeMap<String, String> {
    let Some(Value::Object(settings)) = data.get("modelSettings") else {
        return BTreeMap::new();
    };
    settings
        .iter()
        .filter_map(|(id, entry)| {
            let effort = entry.get("effortLevel")?.as_str()?;
            (!effort.is_empty()).then(|| (id.clone(), effort.to_owned()))
        })
        .collect()
}

/// `path` with the links on the way followed, as Python's `realpath`: a
/// link to a file that isn't there yet leads to where the file would be.
fn real_path(path: &Path, links: u32) -> PathBuf {
    if let Ok(real) = fs::canonicalize(path) {
        return real;
    }
    let parent = path.parent().unwrap_or(Path::new("/"));
    if let (Ok(target), true) = (fs::read_link(path), links > 0) {
        return real_path(&parent.join(target), links - 1);
    }
    match (fs::canonicalize(parent), path.file_name()) {
        (Ok(parent), Some(name)) => parent.join(name),
        _ => path.to_path_buf(),
    }
}

/// `data` as `path`, with two-space indents as Claude Manager's script
/// wrote it, through a temporary file beside it that then takes its place,
/// with the permissions the file had (0644 for a new one).
fn write_atomically(path: &Path, data: &Map<String, Value>) -> io::Result<()> {
    let folder = path.parent().unwrap_or(Path::new("."));
    let bits = fs::metadata(path).map_or(0o644, |meta| meta.permissions().mode() & 0o777);
    let mut text = serde_json::to_string_pretty(data).map_err(io::Error::other)?;
    text.push('\n');
    let temp = folder.join(format!(".settings.{}.tmp", uuid::Uuid::new_v4().simple()));
    let written = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp)
        .and_then(|mut file| {
            file.write_all(text.as_bytes())?;
            file.sync_all()
        })
        .and_then(|()| fs::set_permissions(&temp, fs::Permissions::from_mode(bits)))
        .and_then(|()| fs::rename(&temp, path));
    if written.is_err() {
        let _ = fs::remove_file(&temp);
    }
    written
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const SCRIPT: &str = "/home/alex/.claude-manager/hook.sh";

    fn account() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    fn read(dir: &Path) -> String {
        fs::read_to_string(dir.join("settings.json")).unwrap()
    }

    fn model<'a>(model: Option<&'a str>, effort: Option<&'a str>, ids: &'a [String]) -> Change<'a> {
        Change::Model {
            model,
            effort,
            effort_models: ids,
            every_model: false,
        }
    }

    #[test]
    fn sets_one_effort_for_every_model() {
        let dir = account();
        let path = dir.path().join("settings.json");
        fs::write(
            &path,
            r#"{"model":"claude-opus-5-5","effortLevel":"low","modelSettings":{"claude-opus-5-5":{"effortLevel":"xhigh"},"claude-fable-5-2":{"effortLevel":"high","autoCompactWindow":200000}},"theme":"dark"}"#,
        )
        .unwrap();
        let every = |model, effort| Change::Model {
            model,
            effort,
            // Ignored: a server before 0.11.0-cm.7 would set these.
            effort_models: &[],
            every_model: true,
        };
        let settings = apply(dir.path(), &every(Some("opus"), Some("max")));
        assert_eq!(
            settings,
            ClaudeSettings::Read {
                model: Some("opus".into()),
                effort: Some("max".into()),
                efforts: BTreeMap::new(),
                activity: false
            }
        );
        let data: Value = serde_json::from_str(&read(dir.path())).unwrap();
        assert_eq!(
            data,
            json!({"model":"opus","effortLevel":"max","modelSettings":{"claude-fable-5-2":{"autoCompactWindow":200000}},"theme":"dark"}),
            "each model's own level goes, what else it had stays"
        );

        // Claude Code's default effort, for every model.
        apply(dir.path(), &every(None, None));
        let data: Value = serde_json::from_str(&read(dir.path())).unwrap();
        assert_eq!(
            data,
            json!({"modelSettings":{"claude-fable-5-2":{"autoCompactWindow":200000}},"theme":"dark"})
        );
    }

    #[test]
    fn reads_model_efforts_and_whether_the_hooks_are_in() {
        let dir = account();
        assert_eq!(
            apply(dir.path(), &Change::Read),
            ClaudeSettings::Read {
                model: None,
                effort: None,
                efforts: BTreeMap::new(),
                activity: false
            },
            "no settings.json yet"
        );
        assert!(
            !dir.path().join("settings.json").exists(),
            "reading writes nothing"
        );
        fs::write(
            dir.path().join("settings.json"),
            r#"{"model":"opus","modelSettings":{"claude-opus-5-5":{"effortLevel":"high"},"x":{"effortLevel":""},"y":3}}"#,
        )
        .unwrap();
        assert_eq!(
            apply(dir.path(), &Change::Read),
            ClaudeSettings::Read {
                model: Some("opus".into()),
                effort: None,
                efforts: [("claude-opus-5-5".to_owned(), "high".to_owned())].into(),
                activity: false
            }
        );
        fs::write(dir.path().join("settings.json"), "[1]").unwrap();
        assert_eq!(
            apply(dir.path(), &Change::Read),
            ClaudeSettings::Failed {
                error: "settings.json isn't an object".into()
            }
        );
        fs::write(dir.path().join("settings.json"), "{oops").unwrap();
        assert!(matches!(
            apply(dir.path(), &Change::Read),
            ClaudeSettings::Failed { .. }
        ));
    }

    #[test]
    fn sets_model_and_effort_keeping_everything_else_in_its_order() {
        let dir = account();
        let path = dir.path().join("settings.json");
        fs::write(
            &path,
            r#"{"theme":"dark","model":"sonnet","permissions":{"allow":["Bash(ls)"]},"modelSettings":{"other":{"effortLevel":"low","note":1}},"zeta":"é"}"#,
        )
        .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let ids = ["claude-opus-5-5".to_owned(), "other".to_owned()];
        let settings = apply(
            dir.path(),
            &model(Some("claude-opus-5-5[1m]"), Some("xhigh"), &ids),
        );
        assert_eq!(
            settings,
            ClaudeSettings::Read {
                model: Some("claude-opus-5-5[1m]".into()),
                effort: None,
                efforts: [
                    ("claude-opus-5-5".to_owned(), "xhigh".to_owned()),
                    ("other".to_owned(), "xhigh".to_owned())
                ]
                .into(),
                activity: false
            }
        );
        // As Python's json.dump(indent=2, ensure_ascii=False) writes it.
        assert_eq!(
            read(dir.path()),
            "{\n  \"theme\": \"dark\",\n  \"model\": \"claude-opus-5-5[1m]\",\n  \"permissions\": {\n    \"allow\": [\n      \"Bash(ls)\"\n    ]\n  },\n  \"modelSettings\": {\n    \"other\": {\n      \"effortLevel\": \"xhigh\",\n      \"note\": 1\n    },\n    \"claude-opus-5-5\": {\n      \"effortLevel\": \"xhigh\"\n    }\n  },\n  \"zeta\": \"é\"\n}\n"
        );
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600,
            "its permissions kept"
        );

        // Back to Claude Code's defaults: the keys go, an emptied entry and
        // modelSettings with them, and only those.
        apply(dir.path(), &model(None, None, &ids));
        let data: Value = serde_json::from_str(&read(dir.path())).unwrap();
        assert_eq!(
            data,
            json!({"theme":"dark","permissions":{"allow":["Bash(ls)"]},"modelSettings":{"other":{"note":1}},"zeta":"é"})
        );
        apply(dir.path(), &model(None, None, &["other".to_owned()]));
        let data: Value = serde_json::from_str(&read(dir.path())).unwrap();
        assert_eq!(data["modelSettings"]["other"], json!({"note": 1}));
        assert_eq!(
            fs::read_dir(dir.path()).unwrap().count(),
            1,
            "no temporary file left"
        );
    }

    #[test]
    fn a_new_settings_file_is_0644_and_goes_through_a_link() {
        let dir = account();
        apply(dir.path(), &model(Some("opus"), None, &[]));
        let path = dir.path().join("settings.json");
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o644
        );
        assert_eq!(read(dir.path()), "{\n  \"model\": \"opus\"\n}\n");

        let shared = account();
        let linked = account();
        std::os::unix::fs::symlink(
            shared.path().join("settings.json"),
            linked.path().join("settings.json"),
        )
        .unwrap();
        apply(linked.path(), &model(Some("haiku"), None, &[]));
        assert!(fs::symlink_metadata(linked.path().join("settings.json"))
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(read(shared.path()), "{\n  \"model\": \"haiku\"\n}\n");
    }

    #[test]
    fn puts_the_hooks_in_once_and_takes_only_them_out() {
        let dir = account();
        fs::write(
            dir.path().join("settings.json"),
            r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"notify-send done"}]}],"Odd":"kept"},"model":"opus"}"#,
        )
        .unwrap();
        let script = Some(Path::new(SCRIPT));
        let on = apply(dir.path(), &Change::Hooks { script });
        assert!(matches!(on, ClaudeSettings::Read { activity: true, .. }));
        // Twice: still one of each.
        apply(dir.path(), &Change::Hooks { script });
        let data: Value = serde_json::from_str(&read(dir.path())).unwrap();
        let stop = data["hooks"]["Stop"].as_array().unwrap();
        assert_eq!(stop.len(), 2, "theirs, then ours: {stop:?}");
        assert_eq!(stop[0]["hooks"][0]["command"], "notify-send done");
        assert_eq!(
            stop[1],
            json!({"hooks":[{"type":"command","command":"sh '/home/alex/.claude-manager/hook.sh' idle"}]})
        );
        assert_eq!(
            data["hooks"]["PreToolUse"],
            json!([{"matcher":"AskUserQuestion|ExitPlanMode","hooks":[{"type":"command","command":"sh '/home/alex/.claude-manager/hook.sh' question"}]}])
        );
        assert_eq!(data["hooks"]["Odd"], "kept");
        let keys: Vec<&String> = data["hooks"].as_object().unwrap().keys().collect();
        assert_eq!(
            keys[..2],
            ["Stop", "Odd"],
            "the events there first stay first"
        );
        assert_eq!(keys.len(), 8);

        let off = apply(dir.path(), &Change::Hooks { script: None });
        assert!(matches!(
            off,
            ClaudeSettings::Read {
                activity: false,
                ..
            }
        ));
        let data: Value = serde_json::from_str(&read(dir.path())).unwrap();
        assert_eq!(
            data,
            json!({"hooks":{"Stop":[{"hooks":[{"type":"command","command":"notify-send done"}]}],"Odd":"kept"},"model":"opus"})
        );

        let bare = account();
        apply(bare.path(), &Change::Hooks { script });
        apply(bare.path(), &Change::Hooks { script: None });
        assert_eq!(read(bare.path()), "{}\n", "no hooks left: no hooks key");
    }

    #[test]
    fn a_group_mixing_ours_and_theirs_keeps_theirs() {
        let hooks = json!({
            "PostToolUse": [
                {"matcher": "*", "hooks": [
                    {"type": "command", "command": "sh '/h/.claude-manager/hook.sh' working"},
                    {"type": "command", "command": "logger used"}
                ]},
                "odd",
                {"matcher": "*", "hooks": [{"type": "command", "command": "sh '/h/.claude-manager/hook.sh' working"}]}
            ],
            "Empty": []
        });
        assert_eq!(
            Value::Object(without_ours(Some(&hooks))),
            json!({"PostToolUse": [
                {"matcher": "*", "hooks": [{"type": "command", "command": "logger used"}]},
                "odd"
            ]})
        );
        assert!(without_ours(Some(&json!("not an object"))).is_empty());
    }

    #[test]
    fn checks_models_as_the_app_does() {
        assert!(model_ok("claude-fable-5-2[1m]"));
        assert!(model_ok("sonnet"));
        assert!(!model_ok("opus'; rm -rf ~"));
        assert!(!model_ok("-x"));
        assert!(!model_ok(""));
        assert!(!model_ok("a b"));
    }
}
