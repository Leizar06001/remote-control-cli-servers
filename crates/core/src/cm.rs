//! What Claude Manager's fork adds to the API, under `/v1/cm/`: its own
//! routes, so that upstream's stay as they are and merging them stays easy.
//! A client knows a server has them by its version, `<upstream>-cm.<n>`
//! ([`level`]).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// What a server version says the fork adds: `n` in `-cm.<n>`, 0 for
/// upstream's own server.
pub fn level(server_version: &str) -> u32 {
    server_version
        .split_once("-cm.")
        .and_then(|(_, n)| n.split(|c: char| !c.is_ascii_digit()).next())
        .and_then(|n| n.parse().ok())
        .unwrap_or(0)
}

/// The most lines of scrollback a screen comes with.
pub const MAX_HISTORY: u32 = 5000;

/// `GET /v1/cm/accounts/{name}/windows/{window}/screen?history=<lines>`: a
/// window the server opened, as tmux shows it, colors included.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Screen {
    /// The lines of scrollback asked for (as many as there are, up to
    /// `history`), then the visible screen, with the terminal's own SGR
    /// escapes (colors, bold, ...) and nothing else of them: an attribute
    /// set on one line holds on the next until changed.
    pub text: String,
    pub width: u16,
    pub height: u16,
    /// How many of `text`'s lines are scrollback, above the visible screen.
    pub history: u32,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub remote_control: bool,
}

/// `GET /v1/cm/security`: how this machine is really set up, for the app to
/// show next to what it was asked to be.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Security {
    pub server_version: String,
    /// Who the server, and so every Claude session, runs as.
    pub user: String,
    pub uid: u32,
    /// Can that user become root: root itself, or in a sudo/wheel/admin group.
    pub sudo: bool,
    /// What the server listens on, e.g. "0.0.0.0:7443".
    pub listen: String,
    /// The networks it accepts, as it applies them (config's or the
    /// defaults, WireGuard peers included).
    pub allow_from: Vec<String>,
    /// "ssh" (listens on loopback only, or accepts only loopback),
    /// "tailscale" (accepts only Tailscale's ranges, loopback and WireGuard:
    /// the default), "lan" (only private IPv4 ranges and loopback), or
    /// "custom" (anything else, e.g. a public range or 0.0.0.0/0).
    pub mode: String,
    /// None when the tailscale CLI isn't installed.
    #[serde(default)]
    pub tailscale: Option<TailscaleState>,
    /// "ufw active", "ufw inactive", "firewalld active", "firewalld
    /// inactive", or None when neither is found or can't be read.
    #[serde(default)]
    pub firewall: Option<String>,
    /// An SSH server runs (`systemctl is-active ssh sshd`, else a listener on
    /// port 22); None if unknown.
    #[serde(default)]
    pub sshd: Option<bool>,
    /// The user's services keep running logged out (loginctl's Linger);
    /// None if unknown.
    #[serde(default)]
    pub linger: Option<bool>,
}

/// Tailscale on this machine, as its CLI says.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TailscaleState {
    /// It is connected: BackendState "Running".
    pub running: bool,
    /// This machine's Tailscale address, IPv4 when it has one.
    #[serde(default)]
    pub ip: Option<String>,
    /// Its MagicDNS name, without the trailing dot.
    #[serde(default)]
    pub dns_name: Option<String>,
    /// This machine's tags (Self.Tags), e.g. ["tag:claude-host"].
    #[serde(default)]
    pub tags: Vec<String>,
    /// Tailscale SSH is on (prefs RunSSH); None when the prefs can't be read.
    #[serde(default)]
    pub ssh: Option<bool>,
    /// The operator user (prefs OperatorUser), if any; None when unset or
    /// unreadable.
    #[serde(default)]
    pub operator: Option<String>,
}

/// One of `GET /v1/cm/clients`: a computer paired with this server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PairedClient {
    pub id: String,
    pub name: String,
    /// When it was paired, RFC 3339.
    pub paired_at: String,
    /// The computer asking.
    #[serde(default)]
    pub this_one: bool,
}

/// `POST /v1/cm/pairing`: what to name the computer the code pairs. The body
/// may be left out.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PairingRequest {
    /// At most [`MAX_LABEL`] characters, none of them control characters.
    #[serde(default)]
    pub label: Option<String>,
}

/// The longest label a pairing code can carry.
pub const MAX_LABEL: usize = 64;

/// A new one-time pairing code, as `remote-control-conductor-server pair
/// --label` prints it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PairingCode {
    /// The code to paste in the app ("aip1.…").
    pub code: String,
    /// When it stops working, RFC 3339.
    pub expires_at: String,
    /// The addresses in the code.
    pub addresses: Vec<String>,
    /// The certificate fingerprint, as `pair` shows it (`AB:CD:…`).
    pub fingerprint: String,
}

/// The fewest days `GET /v1/cm/usage` adds up.
pub const MIN_USAGE_DAYS: u32 = 1;
/// The most days `GET /v1/cm/usage` adds up.
pub const MAX_USAGE_DAYS: u32 = 90;
/// How many days `GET /v1/cm/usage` adds up when not told.
pub const DEFAULT_USAGE_DAYS: u32 = 30;

/// `GET /v1/cm/usage?days=<n>`: the tokens each account used over the last
/// `n` days ([`MIN_USAGE_DAYS`] to [`MAX_USAGE_DAYS`]), added up from Claude
/// Code's transcripts the way Claude Manager's `usage.py` did over ssh: a
/// reply written more than once (streaming) counts once, and a subagent's
/// counts for the session that ran it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageReport {
    /// By account name.
    pub accounts: BTreeMap<String, AccountUsage>,
    /// The files that couldn't be read, each with why.
    #[serde(default)]
    pub errors: Vec<String>,
}

/// One account's tokens, as rows: JSON arrays, not objects, to keep a long
/// report small.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountUsage {
    /// Per hour and model, oldest first.
    pub hours: Vec<UsageHour>,
    /// Per session.
    pub sessions: Vec<UsageSession>,
}

/// `[hour, model, input, output, cacheWrite, cacheRead, replies]`. The hour
/// is UTC, as a transcript's timestamp starts: `2026-12-10T15`.
pub type UsageHour = (String, String, u64, u64, u64, u64, u64);

/// `[session id, cwd, last, input, output, cacheWrite, cacheRead, replies]`:
/// `cwd` as of the session's latest reply (`None` if none said), `last` that
/// reply's timestamp.
pub type UsageSession = (String, Option<String>, String, u64, u64, u64, u64, u64);

/// One account of `GET /v1/cm/limits` (a map by account name): how much of
/// its plan's limits it has used, as Claude Code's `/usage` shows it, asked
/// of Anthropic with the account's own sign-in, which never leaves the host.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum AccountLimits {
    /// Anthropic answered.
    Known {
        /// The subscription: "pro", "max", "team", ...
        plan: Option<String>,
        /// By limit: "five_hour", "seven_day", "seven_day_opus", ...
        limits: BTreeMap<String, PlanLimit>,
        /// Usage paid for past the plan's limits, if Anthropic says.
        extra: Option<ExtraUsage>,
    },
    /// It couldn't be asked, or it didn't answer.
    Unknown {
        /// "signedOut" (no sign-in on the host), "expired" (the sign-in's
        /// access token ran out: Claude Code renews it when it next runs),
        /// "http <status>", or what went wrong, in a line.
        error: String,
        /// The subscription, when the sign-in says.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        plan: Option<String>,
    },
}

/// One of a plan's limits.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanLimit {
    /// Percent used, 0 to 100.
    pub utilization: Option<f64>,
    /// When it starts again from zero, as Anthropic says it (RFC 3339);
    /// `None` until it is first used.
    pub resets_at: Option<String>,
}

/// Usage past the plan's limits, as Anthropic names it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ExtraUsage {
    pub is_enabled: Option<bool>,
    pub monthly_limit: Option<f64>,
    pub used_credits: Option<f64>,
    pub utilization: Option<f64>,
}

/// `GET /v1/cm/health`: how the machine is doing. Sizes in bytes; what
/// can't be read (memory, load and uptime come from Linux's `/proc`) is 0.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Health {
    /// The disk the home folder is on: its size,
    pub disk_total: u64,
    /// and what its user may still write there.
    pub disk_free: u64,
    pub mem_total: u64,
    pub mem_available: u64,
    /// The load average over 1 and 5 minutes.
    pub load1: f64,
    pub load5: f64,
    /// The processors the server may use.
    pub cpus: u32,
    pub uptime_seconds: u64,
}

/// One account of `GET /v1/cm/claude-settings` (a map by account name):
/// what its `settings.json` says new sessions start with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ClaudeSettings {
    Read {
        /// `model`, as `/model` writes it: an alias or a model id. `None`:
        /// Claude Code's default.
        model: Option<String>,
        /// `effortLevel` at the top of the file: the effort of every model
        /// without one of its own in `efforts`. Absent from servers before
        /// 0.11.0-cm.7.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effort: Option<String>,
        /// The effort per model id (`modelSettings.<id>.effortLevel`, as
        /// `/effort` writes it): "low", "medium", "high", "xhigh" or "max".
        efforts: BTreeMap<String, String>,
        /// Claude Manager's activity hooks are in it.
        #[serde(default)]
        activity: bool,
    },
    /// The file couldn't be read or written.
    Failed { error: String },
}

/// The effort levels Claude Code takes.
pub const EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

/// `PUT /v1/cm/claude-settings`: the model and effort new sessions start
/// with. Answers with the accounts changed, as `GET` shows them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaudeSettingsChange {
    /// The accounts to change; `None`: every one.
    #[serde(default)]
    pub accounts: Option<Vec<String>>,
    /// `None` takes the key out: Claude Code's default.
    #[serde(default)]
    pub model: Option<String>,
    /// One of [`EFFORTS`]; `None` takes it out for `effort_models`.
    #[serde(default)]
    pub effort: Option<String>,
    /// The model ids the effort is set for.
    #[serde(default)]
    pub effort_models: Vec<String>,
    /// The effort for every model instead (0.11.0-cm.7): `effortLevel` at
    /// the top of the file, and each model's own taken out, since it would
    /// win. What new sessions start with whatever model an alias (`opus`)
    /// or the plan picks, including models that come out later.
    /// `effort_models` is then left alone; a server before this one
    /// ignores the field and sets `effort_models`.
    #[serde(default)]
    pub every_model: bool,
}

/// `PUT /v1/cm/claude-settings/hooks`: Claude Manager's activity hooks put
/// in the accounts' `settings.json`, or taken out (other hooks are left
/// alone). Answers with the accounts changed, as `GET` shows them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActivityHooksChange {
    /// The accounts to change; `None`: every one.
    #[serde(default)]
    pub accounts: Option<Vec<String>>,
    pub enabled: bool,
}

/// `GET /v1/cm/activity`: what Claude is doing in each session.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Activity {
    /// As Claude Manager's hooks record it in `~/.claude-manager/state`,
    /// the latest for each session. Every account's: they share the folder.
    pub sessions: Vec<SessionActivity>,
    /// By account name: Claude Code's own view.
    pub accounts: BTreeMap<String, AccountActivity>,
}

/// A session's state, as the hooks last recorded it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionActivity {
    pub session_id: String,
    /// "working", "idle" (done, or waiting for a prompt) or "question"
    /// (Claude asks something, or wants a permission).
    pub state: String,
    /// Since when, in milliseconds since the epoch (the host's clock).
    pub at: u64,
}

/// One account in [`Activity`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountActivity {
    /// Its live sessions, as `claude agents --json` lists them; empty when
    /// Claude Code can't say (not installed, too old, too slow).
    pub agents: Vec<ClaudeAgent>,
}

/// One of `claude agents --json`'s sessions.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaudeAgent {
    pub session_id: String,
    /// "busy" while Claude works, "idle" otherwise.
    #[serde(default)]
    pub status: Option<String>,
    /// "interactive" or "background".
    #[serde(default)]
    pub kind: Option<String>,
    /// A background session's own state, e.g. "blocked".
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub pid: Option<i64>,
    /// In milliseconds since the epoch.
    #[serde(default)]
    pub started_at: Option<u64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_fork_level_from_the_version() {
        assert_eq!(level("0.11.0"), 0);
        assert_eq!(level("0.11.0-cm.1"), 1);
        assert_eq!(level("0.12.3-cm.12"), 12);
        assert_eq!(level("0.12.3-cm.2+build"), 2);
        assert_eq!(level("0.11.0-cm."), 0);
    }

    #[test]
    fn security_reads_as_the_app_expects() {
        let security: Security = serde_json::from_str(
            r#"{"serverVersion":"0.11.0-cm.3","user":"claude","uid":1001,"sudo":false,
                "listen":"0.0.0.0:7443","allowFrom":["100.64.0.0/10"],"mode":"tailscale",
                "tailscale":{"running":true,"ip":"100.64.0.11","dnsName":"atlas.tail1.ts.net",
                "tags":["tag:claude-host"],"ssh":false,"operator":null},
                "firewall":"ufw active","sshd":true,"linger":null}"#,
        )
        .unwrap();
        assert_eq!(security.allow_from, ["100.64.0.0/10"]);
        let tailscale = security.tailscale.clone().unwrap();
        assert_eq!(tailscale.dns_name.as_deref(), Some("atlas.tail1.ts.net"));
        assert_eq!(tailscale.ssh, Some(false));
        assert_eq!(security.linger, None);
        let json = serde_json::to_value(&security).unwrap();
        assert_eq!(json["serverVersion"], "0.11.0-cm.3");
        assert_eq!(json["tailscale"]["dnsName"], "atlas.tail1.ts.net");
    }

    #[test]
    fn a_pairing_request_may_be_empty() {
        let empty: PairingRequest = serde_json::from_str("{}").unwrap();
        assert_eq!(empty.label, None);
        let named: PairingRequest = serde_json::from_str(r#"{"label":"mac"}"#).unwrap();
        assert_eq!(named.label.as_deref(), Some("mac"));
        let client: PairedClient = serde_json::from_str(
            r#"{"id":"a","name":"mac","pairedAt":"2026-12-10T10:00:00+00:00","thisOne":true}"#,
        )
        .unwrap();
        assert!(client.this_one);
    }

    #[test]
    fn usage_rows_are_json_arrays() {
        let report: UsageReport = serde_json::from_str(
            r#"{"accounts":{"default":{"hours":[["2026-12-10T15","claude-opus-5-5",10,5,100,1000,1]],
                "sessions":[["abc","/home/h/p","2026-12-10T15:44:03.000Z",11,7,100,1000,2],
                ["def",null,"2026-12-10T16:00:00.000Z",1,1,0,0,1]]}},"errors":[]}"#,
        )
        .unwrap();
        let account = &report.accounts["default"];
        assert_eq!(account.hours[0].3, 5);
        assert_eq!(account.sessions[0].1.as_deref(), Some("/home/h/p"));
        assert_eq!(account.sessions[1].1, None);
        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(
            json["accounts"]["default"]["hours"][0],
            serde_json::json!(["2026-12-10T15", "claude-opus-5-5", 10, 5, 100, 1000, 1])
        );
        let empty: UsageReport = serde_json::from_str(r#"{"accounts":{}}"#).unwrap();
        assert!(empty.errors.is_empty());
    }

    #[test]
    fn limits_read_as_the_app_expects() {
        let known: AccountLimits = serde_json::from_str(
            r#"{"plan":"max","limits":{"five_hour":{"utilization":12.0,"resetsAt":"2026-12-10T18:00:00+00:00"},
                "seven_day_opus":{"utilization":null,"resetsAt":null}},
                "extra":{"is_enabled":false,"monthly_limit":null,"used_credits":null,"utilization":null}}"#,
        )
        .unwrap();
        let AccountLimits::Known {
            plan,
            limits,
            extra,
        } = &known
        else {
            panic!("{known:?}");
        };
        assert_eq!(plan.as_deref(), Some("max"));
        assert_eq!(limits["five_hour"].utilization, Some(12.0));
        assert_eq!(extra.as_ref().unwrap().is_enabled, Some(false));
        let json = serde_json::to_value(&known).unwrap();
        assert_eq!(
            json["limits"]["five_hour"]["resetsAt"],
            "2026-12-10T18:00:00+00:00"
        );

        let signed_out: AccountLimits = serde_json::from_str(r#"{"error":"signedOut"}"#).unwrap();
        assert_eq!(
            signed_out,
            AccountLimits::Unknown {
                error: "signedOut".into(),
                plan: None
            }
        );
        assert_eq!(
            serde_json::to_string(&signed_out).unwrap(),
            r#"{"error":"signedOut"}"#
        );
        let expired = AccountLimits::Unknown {
            error: "expired".into(),
            plan: Some("pro".into()),
        };
        assert_eq!(
            serde_json::to_string(&expired).unwrap(),
            r#"{"error":"expired","plan":"pro"}"#
        );
    }

    #[test]
    fn health_and_settings_read_as_the_app_expects() {
        let health = serde_json::to_value(Health {
            disk_total: 1,
            uptime_seconds: 2,
            ..Health::default()
        })
        .unwrap();
        assert_eq!(health["diskTotal"], 1);
        assert_eq!(health["uptimeSeconds"], 2);
        assert_eq!(health["load1"], 0.0);

        let settings: BTreeMap<String, ClaudeSettings> = serde_json::from_str(
            r#"{"a":{"model":"opus","efforts":{"claude-opus-5-5":"high"},"activity":true},
                "b":{"model":null,"efforts":{}},"c":{"error":"settings.json isn't an object"}}"#,
        )
        .unwrap();
        assert_eq!(
            settings["a"],
            ClaudeSettings::Read {
                model: Some("opus".into()),
                effort: None,
                efforts: [("claude-opus-5-5".to_owned(), "high".to_owned())].into(),
                activity: true,
            }
        );
        assert!(matches!(
            settings["b"],
            ClaudeSettings::Read {
                activity: false,
                ..
            }
        ));
        assert!(matches!(settings["c"], ClaudeSettings::Failed { .. }));

        let change: ClaudeSettingsChange = serde_json::from_str(
            r#"{"accounts":null,"model":"opus","effort":null,"effortModels":["claude-opus-5-5"]}"#,
        )
        .unwrap();
        assert_eq!(change.accounts, None);
        assert_eq!(change.effort_models, ["claude-opus-5-5"]);
        assert!(
            !change.every_model,
            "as Claude Manager before 0.5.6 sends it"
        );
        let every: ClaudeSettingsChange = serde_json::from_str(
            r#"{"accounts":null,"model":"opus","effort":"max","effortModels":[],"everyModel":true}"#,
        )
        .unwrap();
        assert!(every.every_model);
        // Read from a server before 0.11.0-cm.7: no top-level effort.
        let old: ClaudeSettings = serde_json::from_str(r#"{"model":null,"efforts":{}}"#).unwrap();
        assert!(matches!(old, ClaudeSettings::Read { effort: None, .. }));
        let hooks: ActivityHooksChange =
            serde_json::from_str(r#"{"accounts":["work"],"enabled":true}"#).unwrap();
        assert!(hooks.enabled);
    }

    #[test]
    fn activity_reads_as_the_app_expects() {
        let activity: Activity = serde_json::from_str(
            r#"{"sessions":[{"sessionId":"s1","state":"working","at":1765400000000}],
                "accounts":{"work":{"agents":[{"sessionId":"s1","status":"busy"}]}}}"#,
        )
        .unwrap();
        assert_eq!(activity.sessions[0].at, 1_765_400_000_000);
        let agent = &activity.accounts["work"].agents[0];
        assert_eq!(agent.status.as_deref(), Some("busy"));
        assert_eq!(agent.pid, None);
        let json = serde_json::to_value(&activity).unwrap();
        assert_eq!(json["sessions"][0]["sessionId"], "s1");
        assert_eq!(
            json["accounts"]["work"]["agents"][0]["startedAt"],
            serde_json::Value::Null
        );
    }
}
