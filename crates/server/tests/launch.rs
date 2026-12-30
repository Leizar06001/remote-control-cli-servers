//! Starting and resuming sessions through the API, in a real tmux (on a
//! private socket) running a fake `claude` that logs its arguments and, like
//! the real one, asks about an untrusted folder before registering itself.
//! Skipped where tmux isn't installed.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use conductor_core::api::{
    ErrorBody, HostInfo, HostSettings, LaunchResult, RcServer, RemoteSession, StartRcServerResult,
    WindowScreen,
};
use conductor_core::tls::pinned_client_config;
use conductor_server::certs::Identity;
use conductor_server::config::Config;
use conductor_server::procs::SystemProcesses;
use conductor_server::routes::ServerState;
use conductor_server::serve::serve;
use conductor_server::store::Store;
use reqwest::StatusCode;

const RESUMABLE: &str = "5d0f1a2b-3c4d-4e5f-8a9b-0c1d2e3f4a5b";
/// Titled by Claude only: nobody named it.
const AUTO_TITLED: &str = "6e1f2a3b-4c5d-4e6f-9a0b-1c2d3e4f5a6b";

/// Acts out the parts of `claude` the server relies on: an optional trust
/// prompt (in folders holding `.untrusted`; one listing pre-approved
/// permissions, taller than the window, with `.preapproved` too; the one of
/// Claude Code 2.1.35x, "Trust this repository?", with `.new-prompt`), then a
/// registry entry naming its tmux pane, then an empty prompt, where
/// `/rename <name>` renames it in the registry.
const FAKE_CLAUDE: &str = r#"#!/bin/bash
if [ "$1" = "auth" ] && [ "$2" = "logout" ]; then rm -f "$CLAUDE_CONFIG_DIR/.credentials.json"; exit 0; fi
# Answered at once, as the real one does: they're asked before a session starts.
if [ "$1" = "--version" ]; then echo "2.1.0 (Claude Code)"; exit 0; fi
# Claude Manager's fork: its live sessions, as agents.json says, else none.
if [ "$1" = "agents" ]; then cat "$CLAUDE_CONFIG_DIR/agents.json" 2>/dev/null || echo '[]'; exit 0; fi
if [ "$1" = "auth" ] && [ "$2" = "status" ]; then
  if [ -e "$CLAUDE_CONFIG_DIR/.credentials.json" ]; then echo '{"loggedIn":true}'; else echo '{"loggedIn":false}'; fi
  exit 0
fi
log="$CLAUDE_CONFIG_DIR/fake-claude.log"
{ echo "START"; echo "CWD=$PWD"; echo "CONFIG=$CLAUDE_CONFIG_DIR"; for arg in "$@"; do echo "ARG=$arg"; done; } >> "$log"
if [ -e "$PWD/.untrusted" ]; then
  selected=no
  draw() {
    clear
    if [ -e "$PWD/.new-prompt" ]; then
      echo " Trust this repository?"
      echo " $PWD"
      echo " Files here can run code without asking. Learn more"
      if [ "$selected" = no ]; then echo " ❯ No, exit"; echo "   Yes, I trust this repository"
      else echo "   No, exit"; echo " ❯ Yes, I trust this repository"; fi
      echo " enter to confirm · esc to cancel"
      return
    fi
    echo "Quick safety check: Is this a project you created or one you trust?"
    if [ -e "$PWD/.preapproved" ]; then
      echo " ⚠ This folder pre-approves 30 tool permissions in .claude/settings.local.json:"
      for n in $(seq 1 29); do echo "   Bash(sudo tool$n:*),"; done
      echo "   Bash(sudo cp:*)"
      echo " These will apply without asking. Only proceed if you trust this configuration."
    fi
    if [ "$selected" = no ]; then echo " ❯ No, exit"; echo "   Yes, I trust this folder"
    else echo "   No, exit"; echo " ❯ Yes, I trust this folder"; fi
  }
  draw
  while IFS= read -rsn1 key; do
    if [ "$key" = $'\x1b' ]; then
      read -rsn2 rest
      case "$rest" in "[B"|"OB") selected=yes ;; esac
      draw
    elif [ -z "$key" ]; then
      [ "$selected" = yes ] && break
      echo "EXITED-UNTRUSTED" >> "$log"; exit 1
    fi
  done
fi
session=$(cat /proc/sys/kernel/random/uuid 2>/dev/null || uuidgen)
while [ $# -gt 0 ]; do [ "$1" = "-r" ] && session="$2"; shift; done
where=$(tmux display-message -p -t "$TMUX_PANE" '#{session_name}:#{window_id}.#{pane_id}')
mkdir -p "$CLAUDE_CONFIG_DIR/sessions"
printf '{"pid":%d,"sessionId":"%s","tmux":"%s","cwd":"%s","startedAt":%s}' $$ "$session" "$where" "$PWD" "$(($(date +%s) * 1000))" > "$CLAUDE_CONFIG_DIR/sessions/$$.json"
echo "READY" >> "$log"
# A resumed session replays its old conversation, Remote Control's last word
# included.
[ -e "$PWD/.rc-disconnected" ] && echo "● Remote Control disconnected — this session was ended or archived from another device"
rule="────────────────────"
printf '%s\n❯ \n%s\n' "$rule" "$rule"
while IFS= read -r line; do
  case "$line" in
    "/rename "*)
      name="${line#/rename }"
      printf '{"pid":%d,"sessionId":"%s","tmux":"%s","cwd":"%s","name":"%s","nameSource":"user","status":"idle"}' $$ "$session" "$where" "$PWD" "$name" > "$CLAUDE_CONFIG_DIR/sessions/$$.json"
      echo "RENAMED=$name" >> "$log"
      printf '%s\n❯ \n%s\n' "$rule" "$rule"
      ;;
  esac
done
sleep 600  # not exec: the process has to go on looking like claude
"#;

fn tmux_installed() -> bool {
    Command::new("tmux")
        .arg("-V")
        .output()
        .is_ok_and(|output| output.status.success())
}

struct Box {
    base: String,
    token: String,
    fingerprint: String,
    root: PathBuf,
    socket: String,
    _home: tempfile::TempDir,
    _stop: tokio::sync::oneshot::Sender<()>,
}

impl Drop for Box {
    fn drop(&mut self) {
        let _ = Command::new("tmux")
            .args(["-L", &self.socket, "kill-server"])
            .output();
        // kill-server leaves the socket file behind.
        let uid = Command::new("id")
            .arg("-u")
            .output()
            .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
            .unwrap_or_default();
        let dir = std::env::var("TMUX_TMPDIR").unwrap_or_else(|_| "/tmp".into());
        let _ = fs::remove_file(format!("{dir}/tmux-{uid}/{}", self.socket));
    }
}

impl Box {
    fn client(&self) -> reqwest::Client {
        reqwest::Client::builder()
            .use_preconfigured_tls(pinned_client_config(&self.fingerprint).unwrap())
            .timeout(Duration::from_secs(30))
            .build()
            .unwrap()
    }

    fn account(&self) -> PathBuf {
        self.root.join(".claude-accounts/work")
    }

    fn log(&self) -> String {
        fs::read_to_string(self.account().join("fake-claude.log")).unwrap_or_default()
    }

    async fn post(&self, path: &str, body: serde_json::Value) -> reqwest::Response {
        self.client()
            .post(format!("{}{path}", self.base))
            .bearer_auth(&self.token)
            .json(&body)
            .send()
            .await
            .unwrap()
    }

    async fn get(&self, path: &str) -> reqwest::Response {
        self.client()
            .get(format!("{}{path}", self.base))
            .bearer_auth(&self.token)
            .send()
            .await
            .unwrap()
    }

    fn tmux(&self, args: &[&str]) -> String {
        let output = Command::new("tmux")
            .args(["-L", &self.socket])
            .args(args)
            .output()
            .unwrap();
        String::from_utf8_lossy(&output.stdout).into_owned()
    }
}

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

async fn start() -> Box {
    let home = tempfile::tempdir().unwrap();
    let root = home.path().canonicalize().unwrap();
    let claude = root.join("bin/claude");
    write(&claude, FAKE_CLAUDE);
    fs::set_permissions(&claude, fs::Permissions::from_mode(0o755)).unwrap();
    let account = root.join(".claude-accounts/work");
    fs::create_dir_all(&account).unwrap();
    for folder in ["code", "fresh", "odd $(touch pwned) 'name'"] {
        fs::create_dir_all(root.join(folder)).unwrap();
    }
    fs::write(root.join("fresh/.untrusted"), "").unwrap();
    write(
        &account.join(format!("projects/-code/{RESUMABLE}.jsonl")),
        &format!(
            "{}\n{}\n{}\n",
            format_args!(
                r#"{{"type":"user","cwd":"{}"}}"#,
                root.join("code").display()
            ),
            r#"{"type":"assistant"}"#,
            r#"{"type":"custom-title","customTitle":"Billing fix"}"#
        ),
    );
    write(
        &account.join(format!("projects/-code/{AUTO_TITLED}.jsonl")),
        &format!(
            "{}\n{}\n{}\n",
            format_args!(
                r#"{{"type":"user","cwd":"{}"}}"#,
                root.join("code").display()
            ),
            r#"{"type":"assistant"}"#,
            r#"{"type":"ai-title","aiTitle":"Session management tool"}"#
        ),
    );

    let socket = format!(
        "aip-test-{}",
        std::process::id() as u64 * 1000 + rand_suffix()
    );
    let mut config = Config::from_toml(
        &format!(
            "listen = \"127.0.0.1:0\"\ntmux_socket = \"{socket}\"\nclaude_path = \"{}\"\nfolder_roots = [\"{}\"]",
            claude.display(),
            root.display()
        ),
        &root,
    )
    .unwrap();
    config.accounts_base = root.join(".claude-accounts");
    let state_dir = root.join("state");
    let identity = Identity::load_or_create(&state_dir).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!(
        "https://127.0.0.1:{}",
        listener.local_addr().unwrap().port()
    );
    let state = Arc::new(ServerState::new(
        config,
        &state_dir,
        Arc::new(SystemProcesses),
    ));
    let tls = identity.server_config().unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        let _ = serve(state, listener, tls, async {
            let _ = stopped.await;
        })
        .await;
    });

    let store = Store::new(&state_dir);
    store.add_pending("secret", None).unwrap();
    let (_, token) = store.redeem("secret", "test").unwrap().unwrap();
    Box {
        base,
        token,
        fingerprint: identity.fingerprint,
        root,
        socket,
        _home: home,
        _stop: stop,
    }
}

/// A different number for each test in this process. Not the clock: macOS
/// counts only microseconds, so its nanoseconds modulo 1000 are always 0 and
/// every test would share one tmux server.
fn rand_suffix() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) % 1000
}

#[tokio::test(flavor = "multi_thread")]
async fn starts_a_named_session_with_remote_control_in_the_ai_session() {
    if !tmux_installed() {
        eprintln!("skipped: tmux isn't installed");
        return;
    }
    let server = start().await;
    let cwd = server.root.join("code");
    let response = server
        .post(
            "/v1/accounts/work/sessions",
            serde_json::json!({"cwd": cwd.display().to_string(), "name": "Deploy it", "trustFolder": true}),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let launched: LaunchResult = response.json().await.unwrap();
    assert_eq!(launched.window.session, "ai");
    assert!(!launched.already_running);
    assert!(launched.session_id.is_some(), "Claude registered itself");
    assert_eq!(launched.attention, None);
    assert_eq!(launched.remote_control_name.as_deref(), Some("Deploy it"));

    let log = server.log();
    assert!(log.contains(&format!("CWD={}", cwd.display())));
    assert!(log.contains(&format!("CONFIG={}", server.account().display())));
    assert!(log.contains("ARG=--remote-control\nARG=Deploy it\n"));
    let names = server.tmux(&[
        "list-windows",
        "-t",
        "ai",
        "-F",
        "#{window_id} #{window_name}",
    ]);
    assert!(names.contains(&format!("{} Deploy it", launched.window.window_id)));
}

#[tokio::test(flavor = "multi_thread")]
async fn adds_the_servers_name_to_remote_control_names_once_set() {
    if !tmux_installed() {
        eprintln!("skipped: tmux isn't installed");
        return;
    }
    let server = start().await;
    let put = |body: serde_json::Value| {
        server
            .client()
            .put(format!("{}/v1/settings", server.base))
            .bearer_auth(&server.token)
            .json(&body)
            .send()
    };
    let refused = put(serde_json::json!({"remoteControlSuffix": "a (b)"}))
        .await
        .unwrap();
    assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
    let set = put(serde_json::json!({"remoteControlSuffix": " atlas "}))
        .await
        .unwrap();
    assert_eq!(set.status(), StatusCode::OK);
    let info: HostInfo = server.get("/v1/info").await.json().await.unwrap();
    assert_eq!(
        info.settings
            .and_then(|settings| settings.remote_control_suffix)
            .as_deref(),
        Some("atlas")
    );

    let cwd = server.root.join("code");
    let launched: LaunchResult = server
        .post(
            "/v1/accounts/work/sessions",
            serde_json::json!({"cwd": cwd.display().to_string(), "name": "Deploy it", "trustFolder": true}),
        )
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(
        launched.remote_control_name.as_deref(),
        Some("Deploy it (atlas)")
    );
    assert!(server
        .log()
        .contains("ARG=--remote-control\nARG=Deploy it (atlas)\n"));

    let cleared = put(serde_json::json!({"remoteControlSuffix": ""}))
        .await
        .unwrap();
    let cleared: HostSettings = cleared.json().await.unwrap();
    assert_eq!(cleared.remote_control_suffix, None);
}

#[tokio::test(flavor = "multi_thread")]
async fn accepts_the_trust_prompt_only_when_asked_to() {
    if !tmux_installed() {
        eprintln!("skipped: tmux isn't installed");
        return;
    }
    let server = start().await;
    let fresh = server.root.join("fresh").display().to_string();

    let untrusted: LaunchResult = server
        .post(
            "/v1/accounts/work/sessions",
            serde_json::json!({"cwd": fresh, "trustFolder": false}),
        )
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(
        untrusted.attention.as_ref().map(|a| a.kind.as_str()),
        Some("trustPrompt")
    );
    assert_eq!(untrusted.session_id, None);

    let trusted: LaunchResult = server
        .post(
            "/v1/accounts/work/sessions",
            serde_json::json!({"cwd": fresh, "trustFolder": true}),
        )
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(trusted.attention, None, "the prompt was answered");
    assert!(trusted.session_id.is_some());
    // Unnamed, it's named after its folder, not by Remote Control.
    assert!(server.log().contains("ARG=--remote-control\nARG=fresh\n"));
    assert!(!server.log().contains("remoteControlAtStartup"));
    assert!(
        !server.log().contains("EXITED-UNTRUSTED"),
        "never answered No"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn accepts_the_trust_prompt_of_claude_code_2_1_35x() {
    if !tmux_installed() {
        eprintln!("skipped: tmux isn't installed");
        return;
    }
    let server = start().await;
    let repo = server.root.join("repo");
    write(&repo.join(".untrusted"), "");
    write(&repo.join(".new-prompt"), "");
    let repo = repo.display().to_string();

    let untrusted: LaunchResult = server
        .post(
            "/v1/accounts/work/sessions",
            serde_json::json!({"cwd": repo, "trustFolder": false}),
        )
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(
        untrusted.attention.as_ref().map(|a| a.kind.as_str()),
        Some("trustPrompt")
    );

    let trusted: LaunchResult = server
        .post(
            "/v1/accounts/work/sessions",
            serde_json::json!({"cwd": repo, "trustFolder": true}),
        )
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(trusted.attention, None, "the prompt was answered");
    assert!(trusted.session_id.is_some());
    assert!(
        !server.log().contains("EXITED-UNTRUSTED"),
        "never answered No"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn leaves_trusting_pre_approved_permissions_to_someone_typing_in_the_app() {
    if !tmux_installed() {
        eprintln!("skipped: tmux isn't installed");
        return;
    }
    let server = start().await;
    let risky = server.root.join("risky");
    write(&risky.join(".untrusted"), "");
    write(&risky.join(".preapproved"), "");

    let waiting: LaunchResult = server
        .post(
            "/v1/accounts/work/sessions",
            serde_json::json!({"cwd": risky.display().to_string(), "trustFolder": true}),
        )
        .await
        .json()
        .await
        .unwrap();
    let attention = waiting.attention.expect("left waiting");
    assert_eq!(attention.kind, "trustPermissions");
    assert!(
        attention.text.contains("Bash(sudo cp:*)"),
        "{}",
        attention.text
    );
    assert_eq!(waiting.session_id, None);
    assert!(!server.log().contains("READY"), "not trusted for anyone");

    let window = &waiting.window.window_id;
    let screen: WindowScreen = server
        .get(&format!("/v1/accounts/work/windows/{window}/screen"))
        .await
        .json()
        .await
        .unwrap();
    assert!(screen.text.contains("Yes, I trust this folder"));
    assert!(screen.width > 0 && screen.height > 0);

    let typed = server
        .post(
            &format!("/v1/accounts/work/windows/{window}/keys"),
            serde_json::json!({"keys": [{"key": "Down"}, {"key": "Enter"}]}),
        )
        .await;
    assert_eq!(typed.status(), StatusCode::OK);
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !server.log().contains("READY") && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(server.log().contains("READY"), "{}", server.log());
    let started: WindowScreen = server
        .get(&format!("/v1/accounts/work/windows/{window}/screen"))
        .await
        .json()
        .await
        .unwrap();
    assert!(
        started.session_id.is_some(),
        "the screen says it's registered"
    );

    // Only keys from the list, only plain text, only this account's windows.
    let keys = format!("/v1/accounts/work/windows/{window}/keys");
    for bad in [
        serde_json::json!({"keys": [{"key": "kill-server"}]}),
        serde_json::json!({"keys": [{"text": "rm -rf ~\n"}]}),
        serde_json::json!({"keys": []}),
    ] {
        assert_eq!(
            server.post(&keys, bad).await.status(),
            StatusCode::BAD_REQUEST
        );
    }
    fs::create_dir_all(server.root.join(".claude-accounts/other")).unwrap();
    for path in [
        format!("/v1/accounts/other/windows/{window}/screen"),
        "/v1/accounts/work/windows/@99999/screen".to_owned(),
    ] {
        assert_eq!(
            server.get(&path).await.status(),
            StatusCode::NOT_FOUND,
            "{path}"
        );
    }
    let mine = server.tmux(&["new-window", "-d", "-P", "-F", "#{window_id}", "sleep 60"]);
    assert_eq!(
        server
            .get(&format!("/v1/accounts/work/windows/{}/screen", mine.trim()))
            .await
            .status(),
        StatusCode::NOT_FOUND,
        "a window the server didn't open"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn resumes_once_and_then_points_at_the_running_window() {
    if !tmux_installed() {
        eprintln!("skipped: tmux isn't installed");
        return;
    }
    let server = start().await;
    let path = format!("/v1/accounts/work/sessions/{RESUMABLE}/resume");
    let first: LaunchResult = server
        .post(&path, serde_json::json!({"trustFolder": true}))
        .await
        .json()
        .await
        .unwrap();
    assert!(!first.already_running);
    assert_eq!(first.session_id.as_deref(), Some(RESUMABLE));
    assert_eq!(first.remote_control_name.as_deref(), Some("Billing fix"));
    assert!(server.log().contains(&format!(
        "ARG=--remote-control\nARG=Billing fix\nARG=-r\nARG={RESUMABLE}\n"
    )));

    let second: LaunchResult = server
        .post(&path, serde_json::json!({"trustFolder": true}))
        .await
        .json()
        .await
        .unwrap();
    assert!(second.already_running);
    assert_eq!(second.window.window_id, first.window.window_id);
    assert_eq!(server.log().matches("START").count(), 1, "no second copy");

    let sessions: Vec<RemoteSession> = server
        .client()
        .get(format!("{}/v1/accounts/work/sessions", server.base))
        .bearer_auth(&server.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let listed = sessions.iter().find(|s| s.id == RESUMABLE).unwrap();
    assert!(listed.running);
    assert_eq!(
        listed.window.as_ref().unwrap().window_id,
        first.window.window_id
    );
}

impl Box {
    async fn sessions(&self) -> Vec<RemoteSession> {
        self.client()
            .get(format!("{}/v1/accounts/work/sessions", self.base))
            .bearer_auth(&self.token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap()
    }

    /// The ids of the windows in the server's tmux.
    fn windows(&self) -> Vec<String> {
        let output = Command::new("tmux")
            .args([
                "-L",
                &self.socket,
                "list-windows",
                "-a",
                "-F",
                "#{window_id}",
            ])
            .output()
            .unwrap();
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(str::to_owned)
            .collect()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn stops_a_running_session_and_closes_the_window_it_was_started_in() {
    if !tmux_installed() {
        eprintln!("skipped: tmux isn't installed");
        return;
    }
    let server = start().await;
    let resumed: LaunchResult = server
        .post(
            &format!("/v1/accounts/work/sessions/{RESUMABLE}/resume"),
            serde_json::json!({"trustFolder": true}),
        )
        .await
        .json()
        .await
        .unwrap();
    assert!(server.windows().contains(&resumed.window.window_id));

    let stop = format!("/v1/accounts/work/sessions/{RESUMABLE}/stop");
    let stopped: serde_json::Value = server
        .post(&stop, serde_json::json!({}))
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(stopped["wasRunning"], true);
    let listed = server.sessions().await;
    assert!(!listed.iter().find(|s| s.id == RESUMABLE).unwrap().running);
    assert!(
        !server.windows().contains(&resumed.window.window_id),
        "its window is closed"
    );

    let again: serde_json::Value = server
        .post(&stop, serde_json::json!({}))
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(again["wasRunning"], false, "nothing left to stop");
}

#[tokio::test(flavor = "multi_thread")]
async fn restarts_a_session_in_a_new_process_and_resumes_one_that_was_not_running() {
    if !tmux_installed() {
        eprintln!("skipped: tmux isn't installed");
        return;
    }
    let server = start().await;
    let restart = format!("/v1/accounts/work/sessions/{RESUMABLE}/restart");
    let first: LaunchResult = server
        .post(&restart, serde_json::json!({"trustFolder": true}))
        .await
        .json()
        .await
        .unwrap();
    assert!(!first.already_running, "not running yet: just resumed");
    assert_eq!(server.log().matches("START").count(), 1);

    let second: LaunchResult = server
        .post(&restart, serde_json::json!({"trustFolder": true}))
        .await
        .json()
        .await
        .unwrap();
    assert!(!second.already_running);
    assert_eq!(second.session_id.as_deref(), Some(RESUMABLE));
    assert_eq!(server.log().matches("START").count(), 2, "a new process");
    // Only the new window is left. Not "the old id is gone": closing the old
    // window can empty the tmux server, and a new one numbers from @0 again.
    assert_eq!(
        server.windows(),
        vec![second.window.window_id.clone()],
        "the old window is gone"
    );
    let listed = server.sessions().await;
    let session = listed.iter().find(|s| s.id == RESUMABLE).unwrap();
    assert!(session.running);
    assert_eq!(
        session.window.as_ref().unwrap().window_id,
        second.window.window_id
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn signs_out_only_once_told_to_stop_what_runs() {
    if !tmux_installed() {
        eprintln!("skipped: tmux isn't installed");
        return;
    }
    let server = start().await;
    let credentials = server.account().join(".credentials.json");
    fs::write(&credentials, "{}").unwrap();
    let resumed = server
        .post(
            &format!("/v1/accounts/work/sessions/{RESUMABLE}/resume"),
            serde_json::json!({"trustFolder": true}),
        )
        .await;
    assert_eq!(resumed.status(), StatusCode::OK);

    let refused = server
        .post("/v1/accounts/work/logout", serde_json::json!({}))
        .await;
    assert_eq!(refused.status(), StatusCode::CONFLICT);
    assert_eq!(
        refused.json::<ErrorBody>().await.unwrap().error.code,
        "sessions_running"
    );
    assert!(credentials.exists(), "still signed in");

    let signed_out = server
        .post(
            "/v1/accounts/work/logout",
            serde_json::json!({"stopRunning": true}),
        )
        .await;
    assert_eq!(signed_out.status(), StatusCode::OK);
    let body: serde_json::Value = signed_out.json().await.unwrap();
    assert_eq!(body["stopped"], 1);
    assert!(!credentials.exists(), "signed out");
    let listed = server.sessions().await;
    assert!(!listed.iter().find(|s| s.id == RESUMABLE).unwrap().running);
}

#[tokio::test(flavor = "multi_thread")]
async fn starts_beside_another_session_in_the_same_folder() {
    if !tmux_installed() {
        eprintln!("skipped: tmux isn't installed");
        return;
    }
    let server = start().await;
    let resumed = server
        .post(
            &format!("/v1/accounts/work/sessions/{RESUMABLE}/resume"),
            serde_json::json!({"trustFolder": true}),
        )
        .await;
    assert_eq!(resumed.status(), StatusCode::OK);

    // Several sessions in one repo is ordinary: nothing to confirm.
    let code = server.root.join("code").display().to_string();
    let started = server
        .post(
            "/v1/accounts/work/sessions",
            serde_json::json!({"cwd": code, "trustFolder": true}),
        )
        .await;
    assert_eq!(started.status(), StatusCode::OK);
    assert_eq!(server.log().matches("START").count(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn passes_odd_folder_and_session_names_through_literally() {
    if !tmux_installed() {
        eprintln!("skipped: tmux isn't installed");
        return;
    }
    let server = start().await;
    let odd = server.root.join("odd $(touch pwned) 'name'");
    let launched: LaunchResult = server
        .post(
            "/v1/accounts/work/sessions",
            serde_json::json!({"cwd": odd.display().to_string(), "name": "a \"quoted\" $(name)", "trustFolder": true}),
        )
        .await
        .json()
        .await
        .unwrap();
    assert!(launched.session_id.is_some());
    let log = server.log();
    assert!(log.contains(&format!("CWD={}", odd.display())));
    assert!(log.contains("ARG=a \"quoted\" $(name)\n"));
    assert!(!odd.join("pwned").exists() && !server.root.join("pwned").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn refuses_folders_outside_the_roots_and_unknown_sessions() {
    if !tmux_installed() {
        eprintln!("skipped: tmux isn't installed");
        return;
    }
    let server = start().await;
    let outside = server
        .post(
            "/v1/accounts/work/sessions",
            serde_json::json!({"cwd": "/", "trustFolder": true}),
        )
        .await;
    assert_eq!(outside.status(), StatusCode::FORBIDDEN);
    let unknown = server
        .post(
            "/v1/accounts/work/sessions/00000000-0000-0000-0000-000000000000/resume",
            serde_json::json!({}),
        )
        .await;
    assert_eq!(unknown.status(), StatusCode::NOT_FOUND);
    let bad = server
        .post(
            "/v1/accounts/work/sessions/not-an-id/resume",
            serde_json::json!({}),
        )
        .await;
    assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        bad.json::<ErrorBody>().await.unwrap().error.code,
        "invalid_request"
    );
    assert!(server.log().is_empty(), "nothing was started");
}

#[tokio::test(flavor = "multi_thread")]
async fn renames_a_running_session_through_claude_and_a_stopped_one_in_its_transcript() {
    if !tmux_installed() {
        eprintln!("skipped: tmux isn't installed");
        return;
    }
    let server = start().await;
    let resumed = server
        .post(
            &format!("/v1/accounts/work/sessions/{RESUMABLE}/resume"),
            serde_json::json!({"trustFolder": true}),
        )
        .await;
    assert_eq!(resumed.status(), StatusCode::OK);

    // Running: Claude is asked, at its empty prompt, and its answer is kept.
    let renamed = server
        .post(
            &format!("/v1/accounts/work/sessions/{RESUMABLE}/rename"),
            serde_json::json!({"name": "  Billing, shipped  "}),
        )
        .await;
    assert_eq!(renamed.status(), StatusCode::OK);
    let renamed: serde_json::Value = renamed.json().await.unwrap();
    assert_eq!(renamed["name"], "Billing, shipped");
    assert_eq!(renamed["live"], true);
    assert!(server.log().contains("RENAMED=Billing, shipped\n"));

    let stopped = server
        .post(
            &format!("/v1/accounts/work/sessions/{RESUMABLE}/stop"),
            serde_json::json!({}),
        )
        .await;
    assert_eq!(stopped.status(), StatusCode::OK);

    // Stopped: the transcript gets the title, which the list shows.
    let renamed = server
        .post(
            &format!("/v1/accounts/work/sessions/{RESUMABLE}/rename"),
            serde_json::json!({"name": "Billing archive"}),
        )
        .await;
    assert_eq!(renamed.status(), StatusCode::OK);
    let renamed: serde_json::Value = renamed.json().await.unwrap();
    assert_eq!(renamed["live"], false);
    let sessions: Vec<RemoteSession> = server
        .get("/v1/accounts/work/sessions")
        .await
        .json()
        .await
        .unwrap();
    let session = sessions.iter().find(|s| s.id == RESUMABLE).unwrap();
    assert_eq!(session.title.as_deref(), Some("Billing archive"));
    assert!(session.named);

    let refused = server
        .post(
            &format!("/v1/accounts/work/sessions/{RESUMABLE}/rename"),
            serde_json::json!({"name": "two\nlines"}),
        )
        .await;
    assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test(flavor = "multi_thread")]
async fn names_remote_control_after_the_title_the_app_lists() {
    if !tmux_installed() {
        eprintln!("skipped: tmux isn't installed");
        return;
    }
    let server = start().await;
    let resumed = server
        .post(
            &format!("/v1/accounts/work/sessions/{AUTO_TITLED}/resume"),
            serde_json::json!({"trustFolder": true}),
        )
        .await;
    assert_eq!(resumed.status(), StatusCode::OK);
    // Not a name Remote Control makes up, which would match nothing else.
    assert!(server
        .log()
        .contains("ARG=--remote-control\nARG=Session management tool\n"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_just_resumed_session_is_connecting_though_it_replays_an_old_disconnect() {
    if !tmux_installed() {
        eprintln!("skipped: tmux isn't installed");
        return;
    }
    let server = start().await;
    fs::write(server.root.join("code/.rc-disconnected"), "").unwrap();
    let resumed = server
        .post(
            &format!("/v1/accounts/work/sessions/{RESUMABLE}/resume"),
            serde_json::json!({"trustFolder": true}),
        )
        .await;
    assert_eq!(resumed.status(), StatusCode::OK);
    std::thread::sleep(Duration::from_millis(300));
    let sessions: Vec<RemoteSession> = server
        .get("/v1/accounts/work/sessions")
        .await
        .json()
        .await
        .unwrap();
    let session = sessions.iter().find(|s| s.id == RESUMABLE).unwrap();
    assert!(session.running);
    assert!(!session.remote_control);
    assert!(
        session.remote_control_connecting,
        "the disconnect it shows is history"
    );
}

/// Acts out `claude remote-control`: a compiled program, since a script would
/// show its interpreter (`/bin/bash`) as the process, where the real one is
/// `claude` itself. It serves one session (a child whose arguments carry
/// `--sdk-url`), shows itself connected, and ends at Ctrl+C.
const FAKE_RC_SERVER: &str = r#"
#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>

int main(int argc, char **argv) {
    if (argc < 2 || strcmp(argv[1], "remote-control") != 0) return 2;
    if (fork() == 0) {
        execl("/bin/sh", "sh", "-c", "sleep 600; :", "session", "--sdk-url", "wss://test", (char *)0);
        _exit(1);
    }
    printf("Remote Control\n\n  Connected  https://claude.ai/code?environment=env_test\n");
    fflush(stdout);
    signal(SIGINT, SIG_DFL);
    for (;;) pause();
}
"#;

/// The fake server, compiled over the fake `claude`; `false` where there's
/// no C compiler.
fn compile_fake_rc_server(root: &Path) -> bool {
    let source = root.join("fake-rc.c");
    write(&source, FAKE_RC_SERVER);
    Command::new("cc")
        .arg("-o")
        .arg(root.join("bin/claude"))
        .arg(&source)
        .output()
        .is_ok_and(|output| output.status.success())
}

#[tokio::test(flavor = "multi_thread")]
async fn finds_a_remote_control_server_in_the_process_table_and_stops_it() {
    if !tmux_installed() {
        eprintln!("skipped: tmux isn't installed");
        return;
    }
    let server = start().await;
    if !compile_fake_rc_server(&server.root) {
        eprintln!("skipped: no C compiler");
        return;
    }
    let folder = server.root.join("code");
    let response = server
        .post(
            "/v1/accounts/work/rc-servers",
            serde_json::json!({"folder": folder.display().to_string(), "name": "Docs (test)"}),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let started: StartRcServerResult = response.json().await.unwrap();
    assert!(!started.already_running);
    let pid = started.server.pid;
    assert!(started.server.window.is_some(), "started in a window here");

    // Its child, the session it serves, may take a moment to appear.
    let mut listed = Vec::new();
    for _ in 0..40 {
        listed = server
            .get("/v1/accounts/work/rc-servers")
            .await
            .json::<Vec<RcServer>>()
            .await
            .unwrap();
        if listed.first().is_some_and(|found| found.sessions == 1) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert_eq!(listed.len(), 1, "found in the process table: {listed:?}");
    let found = &listed[0];
    assert_eq!(found.pid, pid);
    assert_eq!(
        found.folder,
        folder.display().to_string(),
        "its working folder"
    );
    assert_eq!(
        found.name.as_deref(),
        Some("Docs (test)"),
        "its argv, spaces kept"
    );
    assert_eq!(found.spawn, "same-dir");
    assert_eq!(found.sessions, 1, "its child with --sdk-url");
    assert_eq!(
        found.environment_url.as_deref(),
        Some("https://claude.ai/code?environment=env_test")
    );

    let stopped = server
        .post(
            &format!("/v1/accounts/work/rc-servers/{pid}/stop"),
            serde_json::json!({}),
        )
        .await;
    assert_eq!(stopped.status(), StatusCode::OK);
    let after: Vec<RcServer> = server
        .get("/v1/accounts/work/rc-servers")
        .await
        .json()
        .await
        .unwrap();
    assert!(after.is_empty(), "stopped: {after:?}");
}

/// Claude Manager's fork: a window through its own route, colors and
/// scrollback included, kept to the same windows and the same token.
#[tokio::test(flavor = "multi_thread")]
async fn cm_shows_a_window_with_its_colors() {
    if !tmux_installed() {
        eprintln!("skipped: tmux isn't installed");
        return;
    }
    let server = start().await;
    let risky = server.root.join("risky");
    write(&risky.join(".untrusted"), "");
    write(&risky.join(".preapproved"), "");
    let waiting: LaunchResult = server
        .post(
            "/v1/accounts/work/sessions",
            serde_json::json!({"cwd": risky.display().to_string(), "trustFolder": true}),
        )
        .await
        .json()
        .await
        .unwrap();
    let window = &waiting.window.window_id;
    let plain: WindowScreen = server
        .get(&format!("/v1/accounts/work/windows/{window}/screen"))
        .await
        .json()
        .await
        .unwrap();
    let path = format!("/v1/cm/accounts/work/windows/{window}/screen");
    let colored: conductor_core::cm::Screen = server
        .get(&format!("{path}?history=50"))
        .await
        .json()
        .await
        .unwrap();
    assert!(colored.text.contains("Yes, I trust this folder"));
    assert_eq!((colored.width, colored.height), (plain.width, plain.height));
    assert!(colored.history <= 50);
    assert_eq!(
        server
            .get(&format!("{path}?history=999999999"))
            .await
            .status(),
        StatusCode::OK,
        "more than the most is the most"
    );

    fs::create_dir_all(server.root.join(".claude-accounts/other")).unwrap();
    for other in [
        format!("/v1/cm/accounts/other/windows/{window}/screen"),
        "/v1/cm/accounts/work/windows/@99999/screen".to_owned(),
    ] {
        assert_eq!(
            server.get(&other).await.status(),
            StatusCode::NOT_FOUND,
            "{other}"
        );
    }
    let anonymous = server
        .client()
        .get(format!("{}{path}", server.base))
        .send()
        .await
        .unwrap();
    assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED);
}

/// Claude Manager's fork: how the machine is set up, as the app shows it.
#[tokio::test(flavor = "multi_thread")]
async fn cm_says_how_the_machine_is_set_up() {
    let server = start().await;
    let response = server.get("/v1/cm/security").await;
    assert_eq!(response.status(), StatusCode::OK);
    let security: conductor_core::cm::Security = response.json().await.unwrap();
    assert_eq!(security.server_version, env!("CARGO_PKG_VERSION"));
    assert_eq!(security.listen, "127.0.0.1:0");
    assert_eq!(security.mode, "ssh", "it listens on this machine alone");
    assert!(security.allow_from.contains(&"100.64.0.0/10".to_owned()));
    let uid = Command::new("id").arg("-u").output().unwrap().stdout;
    assert_eq!(
        security.uid.to_string(),
        String::from_utf8_lossy(&uid).trim()
    );
    assert!(!security.user.is_empty());
    assert!(security.uid != 0 || security.sudo, "root can become root");
}

/// Claude Manager's fork: the computers paired with the server, from the
/// app: listed, a new one paired with a code, and revoked.
#[tokio::test(flavor = "multi_thread")]
async fn cm_lists_pairs_and_revokes_computers() {
    use conductor_core::cm::{PairedClient, PairingCode};

    let server = start().await;
    let listed = |token: String| {
        let request = server
            .client()
            .get(format!("{}/v1/cm/clients", server.base))
            .bearer_auth(token);
        async move { request.send().await.unwrap() }
    };
    let clients: Vec<PairedClient> = listed(server.token.clone()).await.json().await.unwrap();
    assert_eq!(clients.len(), 1);
    assert_eq!(
        (clients[0].name.as_str(), clients[0].this_one),
        ("test", true)
    );
    assert!(chrono::DateTime::parse_from_rfc3339(&clients[0].paired_at).is_ok());
    let me = clients[0].id.clone();

    let response = server
        .post("/v1/cm/pairing", serde_json::json!({"label": "Laptop"}))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let issued: PairingCode = response.json().await.unwrap();
    assert!(issued.code.starts_with("aip1."), "{}", issued.code);
    let code = conductor_core::pairing::decode(&issued.code).unwrap();
    assert_eq!(code.hosts, issued.addresses);
    assert_eq!(
        issued.addresses,
        ["127.0.0.1:0"],
        "listening on this machine alone, as `pair` says"
    );
    assert_eq!(code.fp, server.fingerprint);
    assert_eq!(
        issued.fingerprint,
        conductor_core::pairing::display_fingerprint(&server.fingerprint)
    );
    let left = chrono::DateTime::parse_from_rfc3339(&issued.expires_at)
        .unwrap()
        .signed_duration_since(chrono::Utc::now());
    assert!(
        left > chrono::Duration::minutes(9) && left <= chrono::Duration::minutes(10),
        "{left}"
    );

    // Redeemed, as the app does with a code pasted in.
    let paired: conductor_core::api::PairResponse = server
        .client()
        .post(format!("{}/v1/pair", server.base))
        .json(&serde_json::json!({"secret": code.secret, "clientName": "laptop.local"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let clients: Vec<PairedClient> = listed(server.token.clone()).await.json().await.unwrap();
    assert_eq!(clients.len(), 2);
    let laptop = clients.iter().find(|client| !client.this_one).unwrap();
    assert_eq!(
        (laptop.id.as_str(), laptop.name.as_str()),
        (paired.client_id.as_str(), "Laptop")
    );
    let theirs: Vec<PairedClient> = listed(paired.token.clone()).await.json().await.unwrap();
    assert!(theirs
        .iter()
        .any(|client| client.id == paired.client_id && client.this_one));

    let revoke = |id: String| {
        let request = server
            .client()
            .delete(format!("{}/v1/cm/clients/{id}", server.base))
            .bearer_auth(&server.token);
        async move { request.send().await.unwrap() }
    };
    assert_eq!(
        revoke("no-such-client".into()).await.status(),
        StatusCode::NOT_FOUND
    );
    let refused = revoke(me.clone()).await;
    assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
    let error: ErrorBody = refused.json().await.unwrap();
    assert!(
        error.error.message.contains("/v1/clients/self"),
        "{error:?}"
    );
    assert_eq!(
        revoke(paired.client_id.clone()).await.status(),
        StatusCode::NO_CONTENT
    );
    let clients: Vec<PairedClient> = listed(server.token.clone()).await.json().await.unwrap();
    assert_eq!(
        clients
            .iter()
            .map(|client| client.id.as_str())
            .collect::<Vec<_>>(),
        [me]
    );
    assert_eq!(
        listed(paired.token).await.status(),
        StatusCode::UNAUTHORIZED
    );

    // A code without a label, the body left out; labels `pair` wouldn't take.
    let bare = server
        .client()
        .post(format!("{}/v1/cm/pairing", server.base))
        .bearer_auth(&server.token)
        .send()
        .await
        .unwrap();
    assert_eq!(bare.status(), StatusCode::OK);
    for label in ["x".repeat(65), "two\nlines".into()] {
        let response = server
            .post("/v1/cm/pairing", serde_json::json!({ "label": label }))
            .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{label:?}");
    }
}

/// Claude Manager's fork: its routes about the machine and its clients want
/// the token too.
#[tokio::test(flavor = "multi_thread")]
async fn cm_machine_and_client_routes_need_the_token() {
    let server = start().await;
    let client = server.client();
    for request in [
        client.get(format!("{}/v1/cm/security", server.base)),
        client.get(format!("{}/v1/cm/clients", server.base)),
        client.delete(format!("{}/v1/cm/clients/some-id", server.base)),
        client
            .post(format!("{}/v1/cm/pairing", server.base))
            .json(&serde_json::json!({})),
    ] {
        let response = request.send().await.unwrap();
        assert_eq!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "{}",
            response.url()
        );
    }
}

/// Claude Manager's fork: a `PUT` with the token.
async fn put(server: &Box, path: &str, body: serde_json::Value) -> reqwest::Response {
    server
        .client()
        .put(format!("{}{path}", server.base))
        .bearer_auth(&server.token)
        .json(&body)
        .send()
        .await
        .unwrap()
}

/// A reply in a transcript, as Claude Code writes one, with its usage.
fn reply_line(id: &str, stamp: &str, cwd: &Path, counts: [u64; 4]) -> String {
    serde_json::json!({
        "type": "assistant",
        "timestamp": stamp,
        "requestId": format!("req_{id}"),
        "cwd": cwd.display().to_string(),
        "message": {
            "id": id,
            "model": "claude-opus-5-5",
            "role": "assistant",
            "content": [{"type": "text", "text": "done"}],
            "usage": {
                "input_tokens": counts[0],
                "output_tokens": counts[1],
                "cache_creation_input_tokens": counts[2],
                "cache_read_input_tokens": counts[3]
            }
        }
    })
    .to_string()
}

/// Claude Manager's fork: the tokens each account used, from its
/// transcripts, a streamed reply once and a subagent's for its session.
#[tokio::test(flavor = "multi_thread")]
async fn cm_adds_up_the_tokens_used() {
    use conductor_core::cm::UsageReport;

    let server = start().await;
    let now = chrono::Utc::now();
    let stamp = |minutes_ago: i64| {
        (now - chrono::Duration::minutes(minutes_ago))
            .format("%Y-%m-%dT%H:%M:%S%.3fZ")
            .to_string()
    };
    let cwd = server.root.join("code");
    let session = "7a1b2c3d-4e5f-4a6b-8c7d-9e0f1a2b3c4d";
    let project = server.account().join("projects/-code");
    write(
        &project.join(format!("{session}.jsonl")),
        &[
            reply_line("msg_1", &stamp(30), &cwd, [10, 5, 100, 1000]),
            reply_line("msg_1", &stamp(30), &cwd, [10, 5, 100, 1000]),
            reply_line("msg_2", &stamp(20), &cwd, [1, 2, 3, 4]),
            // Days ago: past a 1-day cutoff.
            reply_line("msg_0", &stamp(3 * 24 * 60), &cwd, [500, 0, 0, 0]),
        ]
        .join("\n"),
    );
    write(
        &project.join(format!("{session}/subagents/agent-a1.jsonl")),
        &reply_line("msg_3", &stamp(10), &cwd, [7, 7, 0, 0]),
    );

    let response = server.get("/v1/cm/usage?days=7").await;
    assert_eq!(response.status(), StatusCode::OK);
    let report: UsageReport = response.json().await.unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    let work = &report.accounts["work"];
    let row = work
        .sessions
        .iter()
        .find(|row| row.0 == session)
        .expect("the session counted");
    assert_eq!(
        (row.1.as_deref(), row.3, row.4, row.5, row.6, row.7),
        (cwd.to_str(), 518, 14, 103, 1004, 4)
    );
    assert_eq!(row.2, stamp(10), "its latest reply, the subagent's");
    assert_eq!(
        work.sessions.len(),
        1,
        "the harness's replies have no usage"
    );
    let replies: u64 = work.hours.iter().map(|hour| hour.6).sum();
    assert_eq!(replies, 4);
    assert!(work.hours.iter().all(|hour| hour.1 == "claude-opus-5-5"));

    let day: UsageReport = server
        .get("/v1/cm/usage?days=1")
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(day.accounts["work"].sessions[0].3, 18, "not the old reply");
    for days in ["0", "1000", "-5"] {
        let response = server.get(&format!("/v1/cm/usage?days={days}")).await;
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "days={days} is brought in range"
        );
    }
    let default: UsageReport = server.get("/v1/cm/usage").await.json().await.unwrap();
    assert_eq!(default.accounts["work"].sessions[0].3, 518, "30 days");
}

/// Claude Manager's fork: the plan limits, without asking Anthropic when the
/// sign-in won't do.
#[tokio::test(flavor = "multi_thread")]
async fn cm_says_when_limits_cant_be_asked() {
    let server = start().await;
    let response = server.get("/v1/cm/limits").await;
    assert_eq!(response.status(), StatusCode::OK);
    let limits: serde_json::Value = response.json().await.unwrap();
    assert_eq!(limits, serde_json::json!({"work": {"error": "signedOut"}}));

    let expired = chrono::Utc::now().timestamp_millis() - 60_000;
    fs::write(
        server.account().join(".credentials.json"),
        serde_json::json!({"claudeAiOauth": {
            "accessToken": "sk-ant-oat01-never-sent",
            "expiresAt": expired,
            "subscriptionType": "pro"
        }})
        .to_string(),
    )
    .unwrap();
    let response = server.get("/v1/cm/limits").await;
    let text = response.text().await.unwrap();
    assert!(!text.contains("never-sent"), "the token stays on the host");
    let limits: std::collections::BTreeMap<String, conductor_core::cm::AccountLimits> =
        serde_json::from_str(&text).unwrap();
    assert_eq!(
        limits["work"],
        conductor_core::cm::AccountLimits::Unknown {
            error: "expired".into(),
            plan: Some("pro".into())
        }
    );
}

/// Claude Manager's fork: disk, memory, load, processors and uptime.
#[tokio::test(flavor = "multi_thread")]
async fn cm_says_how_the_machine_is_doing() {
    let server = start().await;
    let response = server.get("/v1/cm/health").await;
    assert_eq!(response.status(), StatusCode::OK);
    let json: serde_json::Value = response.json().await.unwrap();
    for key in [
        "diskTotal",
        "diskFree",
        "memTotal",
        "memAvailable",
        "load1",
        "load5",
        "cpus",
        "uptimeSeconds",
    ] {
        assert!(json[key].is_number(), "{key}: {json}");
    }
    let health: conductor_core::cm::Health = serde_json::from_value(json).unwrap();
    assert!(health.disk_total > 0 && health.disk_free <= health.disk_total);
    assert!(health.cpus >= 1);
    if cfg!(target_os = "linux") {
        assert!(health.mem_total > 0 && health.uptime_seconds > 0);
    }
}

/// Claude Manager's fork: the model and effort new sessions start with, read
/// and changed in the account's settings.json, everything else kept.
#[tokio::test(flavor = "multi_thread")]
async fn cm_reads_and_changes_the_model_and_effort() {
    use conductor_core::cm::ClaudeSettings;
    type Settings = std::collections::BTreeMap<String, ClaudeSettings>;

    let server = start().await;
    let settings: Settings = server
        .get("/v1/cm/claude-settings")
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(
        settings["work"],
        ClaudeSettings::Read {
            model: None,
            effort: None,
            efforts: Default::default(),
            activity: false
        }
    );
    let file = server.account().join("settings.json");
    fs::write(
        &file,
        r#"{"theme":"dark","model":"sonnet","env":{"A":"1"}}"#,
    )
    .unwrap();

    let response = put(
        &server,
        "/v1/cm/claude-settings",
        serde_json::json!({"accounts": null, "model": "claude-opus-5-5[1m]", "effort": "xhigh", "effortModels": ["claude-opus-5-5"]}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let changed: Settings = response.json().await.unwrap();
    let expected = ClaudeSettings::Read {
        model: Some("claude-opus-5-5[1m]".into()),
        effort: None,
        efforts: [("claude-opus-5-5".to_owned(), "xhigh".to_owned())].into(),
        activity: false,
    };
    assert_eq!(changed["work"], expected);
    let read: Settings = server
        .get("/v1/cm/claude-settings")
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(read["work"], expected);
    assert_eq!(
        fs::read_to_string(&file).unwrap(),
        "{\n  \"theme\": \"dark\",\n  \"model\": \"claude-opus-5-5[1m]\",\n  \"env\": {\n    \"A\": \"1\"\n  },\n  \"modelSettings\": {\n    \"claude-opus-5-5\": {\n      \"effortLevel\": \"xhigh\"\n    }\n  }\n}\n"
    );

    // Back to Claude Code's defaults, for the account named.
    let back: Settings = put(
        &server,
        "/v1/cm/claude-settings",
        serde_json::json!({"accounts": ["work"], "model": null, "effort": null, "effortModels": ["claude-opus-5-5"]}),
    )
    .await
    .json()
    .await
    .unwrap();
    assert!(
        matches!(&back["work"], ClaudeSettings::Read { model: None, efforts, .. } if efforts.is_empty())
    );
    assert_eq!(
        fs::read_to_string(&file).unwrap(),
        "{\n  \"theme\": \"dark\",\n  \"env\": {\n    \"A\": \"1\"\n  }\n}\n"
    );

    // One effort for every model, whichever an alias picks: effortModels,
    // for servers before this one, is left alone.
    fs::write(
        &file,
        r#"{"modelSettings":{"claude-opus-5-5":{"effortLevel":"xhigh"}}}"#,
    )
    .unwrap();
    let every: Settings = put(
        &server,
        "/v1/cm/claude-settings",
        serde_json::json!({"accounts": null, "model": "opus", "effort": "high", "effortModels": ["claude-fable-5-2"], "everyModel": true}),
    )
    .await
    .json()
    .await
    .unwrap();
    assert_eq!(
        every["work"],
        ClaudeSettings::Read {
            model: Some("opus".into()),
            effort: Some("high".into()),
            efforts: Default::default(),
            activity: false,
        }
    );
    assert_eq!(
        fs::read_to_string(&file).unwrap(),
        "{\n  \"model\": \"opus\",\n  \"effortLevel\": \"high\"\n}\n"
    );

    for (body, status) in [
        (
            serde_json::json!({"effort": "turbo"}),
            StatusCode::BAD_REQUEST,
        ),
        (
            serde_json::json!({"model": "opus'; rm -rf ~"}),
            StatusCode::BAD_REQUEST,
        ),
        (
            serde_json::json!({"effort": "low", "effortModels": ["a b"]}),
            StatusCode::BAD_REQUEST,
        ),
        (
            serde_json::json!({"accounts": ["nobody"], "model": "opus"}),
            StatusCode::NOT_FOUND,
        ),
    ] {
        let response = put(&server, "/v1/cm/claude-settings", body.clone()).await;
        assert_eq!(response.status(), status, "{body}");
    }
    fs::write(&file, "[]").unwrap();
    let broken: Settings = server
        .get("/v1/cm/claude-settings")
        .await
        .json()
        .await
        .unwrap();
    assert!(
        matches!(&broken["work"], ClaudeSettings::Failed { error } if error.contains("isn't an object"))
    );
}

/// Claude Manager's fork: its activity hooks put in an account's
/// settings.json, with the script they run, and taken out again.
#[tokio::test(flavor = "multi_thread")]
async fn cm_puts_the_activity_hooks_in_and_takes_them_out() {
    use conductor_core::cm::ClaudeSettings;
    type Settings = std::collections::BTreeMap<String, ClaudeSettings>;

    let server = start().await;
    let file = server.account().join("settings.json");
    fs::write(
        &file,
        r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"notify-send done"}]}]}}"#,
    )
    .unwrap();
    let on: Settings = put(
        &server,
        "/v1/cm/claude-settings/hooks",
        serde_json::json!({"accounts": ["work"], "enabled": true}),
    )
    .await
    .json()
    .await
    .unwrap();
    assert!(matches!(
        on["work"],
        ClaudeSettings::Read { activity: true, .. }
    ));
    let script = server.root.join(".claude-manager/hook.sh");
    let text = fs::read_to_string(&script).unwrap();
    assert!(text.starts_with("#!/bin/sh\n# Claude Manager"));
    assert_eq!(
        fs::metadata(&script).unwrap().permissions().mode() & 0o777,
        0o755
    );
    assert!(server.root.join(".claude-manager/state").is_dir());
    let settings: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
    let stop = settings["hooks"]["Stop"].as_array().unwrap();
    assert_eq!(stop.len(), 2, "theirs kept, ours added");
    assert_eq!(
        stop[1]["hooks"][0]["command"],
        format!("sh '{}' idle", script.display())
    );
    let read: Settings = server
        .get("/v1/cm/claude-settings")
        .await
        .json()
        .await
        .unwrap();
    assert!(matches!(
        read["work"],
        ClaudeSettings::Read { activity: true, .. }
    ));

    let off: Settings = put(
        &server,
        "/v1/cm/claude-settings/hooks",
        serde_json::json!({"accounts": null, "enabled": false}),
    )
    .await
    .json()
    .await
    .unwrap();
    assert!(matches!(
        off["work"],
        ClaudeSettings::Read {
            activity: false,
            ..
        }
    ));
    assert_eq!(
        fs::read_to_string(&file).unwrap(),
        "{\n  \"hooks\": {\n    \"Stop\": [\n      {\n        \"hooks\": [\n          {\n            \"type\": \"command\",\n            \"command\": \"notify-send done\"\n          }\n        ]\n      }\n    ]\n  }\n}\n"
    );
    assert!(script.is_file(), "the script stays");
    let none: Settings = put(
        &server,
        "/v1/cm/claude-settings/hooks",
        serde_json::json!({"accounts": ["nobody"], "enabled": true}),
    )
    .await
    .json()
    .await
    .unwrap();
    assert!(none.is_empty());
}

/// Claude Manager's fork: what Claude is doing, from the hooks' folders and
/// from Claude Code's own list.
#[tokio::test(flavor = "multi_thread")]
async fn cm_says_what_claude_is_doing() {
    use conductor_core::cm::{Activity, SessionActivity};

    let server = start().await;
    let empty: Activity = server.get("/v1/cm/activity").await.json().await.unwrap();
    assert!(empty.sessions.is_empty());
    assert!(empty.accounts["work"].agents.is_empty());

    let states = server.root.join(".claude-manager/state");
    for name in [
        "5d0f1a2b-3c4d-4e5f-8a9b-0c1d2e3f4a5b.working.1765400000",
        "5d0f1a2b-3c4d-4e5f-8a9b-0c1d2e3f4a5b.idle.1765400060",
        "6e1f2a3b-4c5d-4e6f-9a0b-1c2d3e4f5a6b.question.1765400030",
        "not-a-state",
    ] {
        fs::create_dir_all(states.join(name)).unwrap();
    }
    fs::write(states.join("7f.working.1765400000"), "").unwrap();
    fs::write(
        server.account().join("agents.json"),
        r#"[{"cwd":"/w","kind":"interactive","name":"Deploy","pid":4242,"sessionId":"5d0f1a2b-3c4d-4e5f-8a9b-0c1d2e3f4a5b","startedAt":1765400000000,"status":"busy"}]"#,
    )
    .unwrap();

    let response = server.get("/v1/cm/activity").await;
    assert_eq!(response.status(), StatusCode::OK);
    let activity: Activity = response.json().await.unwrap();
    assert_eq!(
        activity.sessions,
        [
            SessionActivity {
                session_id: "5d0f1a2b-3c4d-4e5f-8a9b-0c1d2e3f4a5b".into(),
                state: "idle".into(),
                at: 1_765_400_060_000,
            },
            SessionActivity {
                session_id: "6e1f2a3b-4c5d-4e6f-9a0b-1c2d3e4f5a6b".into(),
                state: "question".into(),
                at: 1_765_400_030_000,
            },
        ]
    );
    // Claude's list may be the one from a moment ago: kept for 2 seconds.
    tokio::time::sleep(Duration::from_millis(2100)).await;
    let activity: Activity = server.get("/v1/cm/activity").await.json().await.unwrap();
    let agents = &activity.accounts["work"].agents;
    assert_eq!(agents.len(), 1);
    assert_eq!(
        (
            agents[0].status.as_deref(),
            agents[0].pid,
            agents[0].name.as_deref()
        ),
        (Some("busy"), Some(4242), Some("Deploy"))
    );

    fs::write(server.account().join("agents.json"), "not json").unwrap();
    tokio::time::sleep(Duration::from_millis(2100)).await;
    let activity: Activity = server.get("/v1/cm/activity").await.json().await.unwrap();
    assert!(
        activity.accounts["work"].agents.is_empty(),
        "an answer that isn't a list is none"
    );
}

/// Claude Manager's fork: a session the server starts carries the activity
/// hooks, and the script they run is put in place.
#[tokio::test(flavor = "multi_thread")]
async fn cm_starts_sessions_with_the_activity_hooks() {
    if !tmux_installed() {
        eprintln!("skipped: tmux isn't installed");
        return;
    }
    let server = start().await;
    let response = server
        .post(
            "/v1/accounts/work/sessions",
            serde_json::json!({"cwd": server.root.join("code").display().to_string(), "name": "Hooked", "trustFolder": true}),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let log = server.log();
    assert!(log.contains("ARG=--remote-control\nARG=Hooked\n"), "{log}");
    let settings = log
        .lines()
        .skip_while(|line| *line != "ARG=--settings")
        .nth(1)
        .and_then(|line| line.strip_prefix("ARG="))
        .expect("--settings passed");
    let settings: serde_json::Value = serde_json::from_str(settings).unwrap();
    let script = server.root.join(".claude-manager/hook.sh");
    assert_eq!(
        settings["hooks"]["UserPromptSubmit"][0]["hooks"][0]["command"],
        format!("sh '{}' working", script.display())
    );
    assert_eq!(settings["hooks"].as_object().unwrap().len(), 7);
    assert!(script.is_file());
    assert!(
        !server.account().join("settings.json").exists(),
        "the account's own settings untouched"
    );
}

/// Claude Manager's fork: the routes that replace ssh want the token too.
#[tokio::test(flavor = "multi_thread")]
async fn cm_host_routes_need_the_token() {
    let server = start().await;
    let client = server.client();
    let url = |path: &str| format!("{}{path}", server.base);
    for request in [
        client.get(url("/v1/cm/usage")),
        client.get(url("/v1/cm/limits")),
        client.get(url("/v1/cm/health")),
        client.get(url("/v1/cm/claude-settings")),
        client
            .put(url("/v1/cm/claude-settings"))
            .json(&serde_json::json!({"model": "opus"})),
        client
            .put(url("/v1/cm/claude-settings/hooks"))
            .json(&serde_json::json!({"enabled": true})),
        client.get(url("/v1/cm/activity")),
    ] {
        let response = request.send().await.unwrap();
        assert_eq!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "{}",
            response.url()
        );
    }
    assert!(!server.root.join(".claude-manager").exists());
    assert!(!server.account().join("settings.json").exists());
}
