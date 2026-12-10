//! `GET /v1/cm/security`: how this machine is really set up: who the server
//! runs as, which networks it accepts, Tailscale, the firewall, SSH and
//! linger. Every probe may fail (not installed, not allowed, not Linux): it
//! then says "unknown" rather than failing the request, and none of them
//! can hold it up for long.

use std::fs;
use std::io;
use std::net::SocketAddr;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use axum::extract::State;
use axum::Json;
use conductor_core::cm::{Security, TailscaleState};
use ipnet::IpNet;
use serde_json::Value;

use crate::config::Config;
use crate::error::ApiError;
use crate::routes::{blocking, Shared};

/// How long any program asked gets: a `tailscale` whose daemon hangs mustn't
/// hold the request.
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

pub(super) async fn security(State(state): State<Shared>) -> Result<Json<Security>, ApiError> {
    blocking(move || Ok(Json(probe(&state.config)))).await
}

fn probe(config: &Config) -> Security {
    let (user, uid) = who();
    // The user's groups as the system has them now, not as this process got
    // them when it started.
    let groups = output("id", &["-Gn", &user])
        .or_else(|| output("id", &["-Gn"]))
        .unwrap_or_default();
    let tunnels: Vec<IpNet> = crate::tunnels::wireguard()
        .into_iter()
        .map(|tunnel| tunnel.network)
        .collect();
    Security {
        server_version: env!("CARGO_PKG_VERSION").into(),
        sudo: can_become_root(uid, &groups),
        listen: config.listen.to_string(),
        allow_from: config.allow_from.iter().map(ToString::to_string).collect(),
        mode: mode(config.listen, &config.allow_from, &tunnels).into(),
        tailscale: tailscale(),
        firewall: firewall(),
        sshd: sshd(),
        linger: linger(&user),
        user,
        uid,
    }
}

/// What a program wrote on stdout, if it ended within [`PROBE_TIMEOUT`]
/// (`None` otherwise), and whether it succeeded. `Err` when it couldn't be
/// started: it isn't installed.
fn run(program: &str, args: &[&str]) -> io::Result<Option<(bool, String)>> {
    let mut command = Command::new(program);
    command.args(args);
    let finished = conductor_core::child::run_within(&mut command, Vec::new(), PROBE_TIMEOUT)?;
    Ok(finished.map(|finished| {
        (
            finished.status.success(),
            String::from_utf8_lossy(&finished.stdout).into_owned(),
        )
    }))
}

/// What a program wrote on stdout, when it ran, in time, and succeeded.
fn output(program: &str, args: &[&str]) -> Option<String> {
    match run(program, args) {
        Ok(Some((true, stdout))) => Some(stdout),
        _ => None,
    }
}

/// Who the server runs as: a name and a uid. `u32::MAX` (no one) in the
/// unlikely case `id` can't say.
fn who() -> (String, u32) {
    let uid = output("id", &["-u"])
        .and_then(|uid| uid.trim().parse().ok())
        .unwrap_or(u32::MAX);
    let user = output("id", &["-un"])
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty())
        .or_else(|| std::env::var("USER").ok())
        .unwrap_or_else(|| uid.to_string());
    (user, uid)
}

/// Pure: whether a user can become root: root itself, or in a group sudo
/// lets in (`sudo` on Debian and Ubuntu, `wheel` on Fedora and Arch, `admin`
/// on macOS and older Ubuntu). `groups` as `id -Gn` lists them.
fn can_become_root(uid: u32, groups: &str) -> bool {
    uid == 0
        || groups
            .split_whitespace()
            .any(|group| matches!(group, "sudo" | "wheel" | "admin"))
}

fn ranges(texts: &[&str]) -> Vec<IpNet> {
    texts
        .iter()
        .map(|text| text.parse().expect("a valid built-in range"))
        .collect()
}

/// Pure: what the network settings amount to, given the networks of the
/// machine's WireGuard tunnels (`tunnels`): "ssh" when only this machine can
/// reach the server (it listens on loopback, or accepts only loopback),
/// "tailscale" when it accepts only Tailscale's ranges, loopback and
/// WireGuard (the default), "lan" when only private IPv4 ranges and
/// loopback, "custom" for anything else.
fn mode(listen: SocketAddr, allow_from: &[IpNet], tunnels: &[IpNet]) -> &'static str {
    let only = |accepted: &[IpNet]| {
        allow_from
            .iter()
            .all(|network| accepted.iter().any(|range| range.contains(network)))
    };
    let loopback = ranges(&["127.0.0.0/8", "::1/128"]);
    if listen.ip().is_loopback() || only(&loopback) {
        return "ssh";
    }
    let mut tailscale = Config::default_allow_from();
    tailscale.extend_from_slice(tunnels);
    if only(&tailscale) {
        return "tailscale";
    }
    let mut lan = ranges(&["10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16"]);
    lan.extend(loopback);
    if only(&lan) {
        return "lan";
    }
    "custom"
}

/// Tailscale, as its CLI says. `None` when it isn't installed; installed but
/// not running (or not answering), it says so.
fn tailscale() -> Option<TailscaleState> {
    let status = run("tailscale", &["status", "--json"]).ok()?;
    let status = status.map(|(_, stdout)| stdout).unwrap_or_default();
    // A daemon that isn't running answers with an error, not JSON, and has
    // no prefs to read either.
    if tailscale_state(&status, None).is_none() {
        return Some(TailscaleState::default());
    }
    let prefs = output("tailscale", &["debug", "prefs"]);
    tailscale_state(&status, prefs.as_deref())
}

/// Pure: Tailscale's state from `tailscale status --json` and, when they
/// could be read, its prefs (`tailscale debug prefs`). `None` when the status
/// isn't JSON.
fn tailscale_state(status_json: &str, prefs_json: Option<&str>) -> Option<TailscaleState> {
    let json = |text: &str| -> Option<Value> {
        // Past anything printed before it, a warning say.
        let start = text.find('{')?;
        serde_json::from_str::<Value>(&text[start..])
            .ok()
            .filter(Value::is_object)
    };
    let strings = |value: Option<&Value>| -> Vec<String> {
        value
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default()
    };
    let status = json(status_json)?;
    let me = status.get("Self");
    let mut addresses = strings(me.and_then(|me| me.get("TailscaleIPs")));
    if addresses.is_empty() {
        addresses = strings(status.get("TailscaleIPs"));
    }
    let ip = addresses
        .iter()
        .find(|address| !address.contains(':'))
        .or(addresses.first())
        .cloned();
    let dns_name = me
        .and_then(|me| me.get("DNSName"))
        .and_then(Value::as_str)
        .map(|name| name.trim_end_matches('.'))
        .filter(|name| !name.is_empty())
        .map(str::to_owned);
    let prefs = prefs_json.and_then(json);
    Some(TailscaleState {
        running: status.get("BackendState").and_then(Value::as_str) == Some("Running"),
        ip,
        dns_name,
        tags: strings(me.and_then(|me| me.get("Tags"))),
        ssh: prefs
            .as_ref()
            .map(|prefs| prefs.get("RunSSH").and_then(Value::as_bool) == Some(true)),
        operator: prefs
            .as_ref()
            .and_then(|prefs| prefs.get("OperatorUser"))
            .and_then(Value::as_str)
            .filter(|user| !user.is_empty())
            .map(str::to_owned),
    })
}

/// The firewall in place, ufw or firewalld. Linux only.
fn firewall() -> Option<String> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    // `ufw status` wants root; its config says whether it's on to anyone.
    let ufw = fs::read_to_string("/etc/ufw/ufw.conf")
        .ok()
        .and_then(|conf| ufw_enabled(&conf));
    let firewalld = output(
        "systemctl",
        &[
            "show",
            "firewalld.service",
            "--property=LoadState,ActiveState",
        ],
    )
    .and_then(|show| unit_state(&show));
    firewall_summary(ufw, firewalld)
}

/// Pure: whether `/etc/ufw/ufw.conf` turns ufw on (`ENABLED=yes`). `None`
/// when it doesn't say.
fn ufw_enabled(conf: &str) -> Option<bool> {
    conf.lines()
        .map(str::trim)
        .find_map(|line| line.strip_prefix("ENABLED="))
        .map(|value| value.trim().trim_matches('"').eq_ignore_ascii_case("yes"))
}

/// Pure: from `systemctl show <unit> --property=LoadState,ActiveState`,
/// whether the unit is active. `None` when there's no such unit.
fn unit_state(show: &str) -> Option<bool> {
    let value = |key: &str| {
        show.lines()
            .find_map(|line| line.trim().strip_prefix(key)?.strip_prefix('='))
    };
    match value("LoadState")? {
        "" | "not-found" => None,
        _ => Some(value("ActiveState") == Some("active")),
    }
}

/// Pure: the firewall to report, the one that's on first.
fn firewall_summary(ufw: Option<bool>, firewalld: Option<bool>) -> Option<String> {
    let summary = match (ufw, firewalld) {
        (Some(true), _) => "ufw active",
        (_, Some(true)) => "firewalld active",
        (Some(false), _) => "ufw inactive",
        (_, Some(false)) => "firewalld inactive",
        (None, None) => return None,
    };
    Some(summary.into())
}

/// Whether an SSH server runs. Linux only.
fn sshd() -> Option<bool> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    // `ssh` on Debian and Ubuntu, `sshd` elsewhere. is-active fails when one
    // isn't, but still says which are.
    let units = run("systemctl", &["is-active", "ssh.service", "sshd.service"])
        .ok()
        .flatten()
        .map(|(_, stdout)| stdout)
        .unwrap_or_default();
    if any_active(&units) {
        return Some(true);
    }
    // No systemd, another name, or started by its socket (Ubuntu's default
    // now): whatever it is, it listens on port 22.
    let tables: Vec<String> = ["/proc/net/tcp", "/proc/net/tcp6"]
        .into_iter()
        .filter_map(|path| fs::read_to_string(path).ok())
        .collect();
    if tables.is_empty() {
        return None;
    }
    Some(tables.iter().any(|table| listens_on(table, 22)))
}

/// Pure: whether `systemctl is-active` says any of its units is active.
fn any_active(is_active: &str) -> bool {
    is_active.lines().any(|line| line.trim() == "active")
}

/// Pure: whether a `/proc/net/tcp` (or `tcp6`) table has a socket listening
/// on `port`.
fn listens_on(table: &str, port: u16) -> bool {
    table.lines().skip(1).any(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let local_port = fields
            .get(1)
            .and_then(|local| local.rsplit_once(':'))
            .and_then(|(_, hex)| u16::from_str_radix(hex, 16).ok());
        // 0A is TCP_LISTEN.
        fields.get(3) == Some(&"0A") && local_port == Some(port)
    })
}

/// Whether the user's services keep running once they log out. Linux only.
fn linger(user: &str) -> Option<bool> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    output("loginctl", &["show-user", user, "-p", "Linger"])
        .and_then(|show| linger_of(&show))
        .or_else(|| {
            // loginctl knows only the users logged in or lingering. systemd
            // lists the lingering ones in a folder anyone can read.
            let booted = Path::new("/run/systemd/system").is_dir();
            (booted && !user.is_empty() && !user.contains('/'))
                .then(|| Path::new("/var/lib/systemd/linger").join(user).exists())
        })
}

/// Pure: `Linger=yes|no`, from `loginctl show-user <user> -p Linger`.
fn linger_of(show: &str) -> Option<bool> {
    show.lines()
        .find_map(|line| line.trim().strip_prefix("Linger="))
        .map(|value| value == "yes")
}

#[cfg(test)]
mod tests {
    use super::*;

    const STATUS: &str = r#"{
  "Version": "1.76.6-t1a2b3c4d-g5e6f7a8b9",
  "TUN": true,
  "BackendState": "Running",
  "HaveNodeKey": true,
  "AuthURL": "",
  "TailscaleIPs": [
    "100.101.102.103",
    "fd7a:115c:a1e0::1234:5678"
  ],
  "Self": {
    "ID": "nAbCdEf1CNTRL",
    "PublicKey": "nodekey:0123456789abcdef",
    "HostName": "atlas",
    "DNSName": "atlas.tail1234.ts.net.",
    "OS": "linux",
    "UserID": 1234567,
    "TailscaleIPs": [
      "fd7a:115c:a1e0::1234:5678",
      "100.101.102.103"
    ],
    "Tags": [
      "tag:claude-host"
    ],
    "Online": true,
    "ExitNode": false
  },
  "MagicDNSSuffix": "tail1234.ts.net",
  "CurrentTailnet": {
    "Name": "someone@example.com",
    "MagicDNSSuffix": "tail1234.ts.net",
    "MagicDNSEnabled": true
  },
  "Peer": {}
}"#;

    const PREFS: &str = r#"{
	"ControlURL": "https://controlplane.tailscale.com",
	"RouteAll": false,
	"ExitNodeID": "",
	"CorpDNS": true,
	"RunSSH": true,
	"RunWebClient": false,
	"WantRunning": true,
	"LoggedOut": false,
	"ShieldsUp": false,
	"AdvertiseTags": [
		"tag:claude-host"
	],
	"Hostname": "",
	"OperatorUser": "claude",
	"NetfilterMode": 2
}"#;

    #[test]
    fn reads_tailscale_from_its_status_and_prefs() {
        let state = tailscale_state(STATUS, Some(PREFS)).unwrap();
        assert_eq!(
            state,
            TailscaleState {
                running: true,
                ip: Some("100.101.102.103".into()),
                dns_name: Some("atlas.tail1234.ts.net".into()),
                tags: vec!["tag:claude-host".into()],
                ssh: Some(true),
                operator: Some("claude".into()),
            }
        );
    }

    #[test]
    fn tailscale_without_prefs_tags_or_a_connection_says_so() {
        let stopped = r#"{"Version":"1.76.6","BackendState":"Stopped","TailscaleIPs":null,
            "Self":{"HostName":"atlas","DNSName":"","TailscaleIPs":null}}"#;
        let state = tailscale_state(stopped, Some("not json")).unwrap();
        assert!(!state.running);
        assert_eq!((state.ip, state.dns_name), (None, None));
        assert!(state.tags.is_empty());
        assert_eq!((state.ssh, state.operator), (None, None));

        let unset = r#"{"RunSSH": false, "WantRunning": true}"#;
        let state = tailscale_state(STATUS, Some(unset)).unwrap();
        assert_eq!((state.ssh, state.operator), (Some(false), None));

        // An address only at the top, and a warning before the JSON.
        let warned = "Warning: client version \"1.70.0\" != tailscaled server version \"1.76.6\"\n\
            {\"BackendState\":\"Running\",\"TailscaleIPs\":[\"100.64.0.7\"],\"Self\":{}}";
        let state = tailscale_state(warned, None).unwrap();
        assert!(state.running);
        assert_eq!(state.ip.as_deref(), Some("100.64.0.7"));
    }

    #[test]
    fn a_daemon_that_does_not_answer_gives_no_state() {
        assert!(tailscale_state("", None).is_none());
        assert!(tailscale_state(
            "failed to connect to local tailscaled; it doesn't appear to be running",
            None
        )
        .is_none());
        assert!(tailscale_state("[]", None).is_none());
    }

    #[test]
    fn names_the_network_mode() {
        let nets = |texts: &[&str]| ranges(texts);
        let anywhere: SocketAddr = "0.0.0.0:7443".parse().unwrap();
        let wireguard = nets(&["10.8.0.0/24"]);
        let defaults = Config::default_allow_from();

        assert_eq!(
            mode("127.0.0.1:7443".parse().unwrap(), &defaults, &[]),
            "ssh"
        );
        assert_eq!(mode("[::1]:7443".parse().unwrap(), &[], &[]), "ssh");
        assert_eq!(
            mode(anywhere, &nets(&["127.0.0.0/8", "::1/128"]), &[]),
            "ssh",
            "only this machine is let in"
        );

        assert_eq!(mode(anywhere, &defaults, &[]), "tailscale");
        let mut with_wireguard = defaults.clone();
        with_wireguard.extend_from_slice(&wireguard);
        assert_eq!(mode(anywhere, &with_wireguard, &wireguard), "tailscale");
        assert_eq!(
            mode(anywhere, &nets(&["100.100.0.0/16"]), &[]),
            "tailscale",
            "a part of Tailscale's range"
        );

        let lan = nets(&["192.168.1.0/24", "10.0.0.0/8", "127.0.0.0/8", "::1/128"]);
        assert_eq!(mode(anywhere, &lan, &[]), "lan");
        assert_eq!(
            mode(anywhere, &with_wireguard, &[]),
            "custom",
            "with no tunnel behind it, 10.8.0.0/24 is a LAN, and Tailscale's ranges aren't"
        );

        assert_eq!(mode(anywhere, &nets(&["0.0.0.0/0"]), &[]), "custom");
        assert_eq!(mode(anywhere, &nets(&["203.0.113.0/24"]), &[]), "custom");
        assert_eq!(mode(anywhere, &nets(&["fd00::/8"]), &[]), "custom");
        assert_eq!(mode(anywhere, &nets(&["172.32.0.0/16"]), &[]), "custom");
    }

    #[test]
    fn root_or_a_sudo_group_can_become_root() {
        assert!(can_become_root(0, "root"));
        assert!(can_become_root(
            1000,
            "marcus adm cdrom sudo dip plugdev lxd"
        ));
        assert!(can_become_root(1000, "marcus wheel"));
        assert!(can_become_root(
            501,
            "staff everyone localaccounts _appserverusr admin _appserveradm"
        ));
        assert!(!can_become_root(1001, "claude"));
        assert!(!can_become_root(1001, "claude sudoers docker wheels"));
        assert!(!can_become_root(1001, ""));
    }

    #[test]
    fn finds_a_listener_on_port_22() {
        let tcp = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n\
   0: 3500007F:0035 00000000:0000 0A 00000000:00000000 00:00000000 00000000   991        0 21095 1 0000000000000000 100 0 0 10 5\n\
   1: 00000000:0016 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 23458 1 0000000000000000 100 0 0 10 0\n\
   2: 0B00A8C0:0016 0500A8C0:D2A4 01 00000000:00000000 02:000A5E1D 00000000     0        0 81234 4 0000000000000000 20 4 31 10 -1\n";
        assert!(listens_on(tcp, 22));
        assert!(listens_on(tcp, 53));
        assert!(!listens_on(tcp, 7443));

        // Connected to port 22 from elsewhere, nothing listening on it.
        let client_only = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n\
   0: 0B00A8C0:D2A4 0500A8C0:0016 01 00000000:00000000 02:000A5E1D 00000000  1000        0 81234 4 0000000000000000 20 4 31 10 -1\n\
   1: 0B00A8C0:0016 0500A8C0:D2A5 06 00000000:00000000 03:00001779 00000000     0        0 0 3 0000000000000000\n";
        assert!(!listens_on(client_only, 22));

        let tcp6 = "  sl  local_address                         remote_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n\
   0: 00000000000000000000000000000000:0016 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 23460 1 0000000000000000 100 0 0 10 0\n";
        assert!(listens_on(tcp6, 22));
        assert!(!listens_on("", 22));
    }

    #[test]
    fn reads_which_ssh_unit_is_active() {
        assert!(any_active("inactive\nactive\n"));
        assert!(any_active("active\n"));
        assert!(!any_active("inactive\ninactive\n"));
        assert!(!any_active("failed\nactivating\n"));
        assert!(!any_active(""));
    }

    #[test]
    fn reads_the_firewall() {
        let conf = "# /etc/ufw/ufw.conf\n#\n\n# Set to yes to start on boot. If setting this remotely, be sure to add a rule\n\
# to allow your remote connection before starting ufw. Eg: 'ufw allow 22/tcp'\nENABLED=yes\n\n\
# Please use the 'ufw' command to set the loglevel. Eg: 'ufw logging medium'.\n# See 'man ufw' for details.\nLOGLEVEL=low\n";
        assert_eq!(ufw_enabled(conf), Some(true));
        assert_eq!(ufw_enabled("ENABLED=no\nLOGLEVEL=low\n"), Some(false));
        assert_eq!(ufw_enabled("# ENABLED=yes\n"), None);
        assert_eq!(ufw_enabled(""), None);

        assert_eq!(
            unit_state("LoadState=loaded\nActiveState=active\n"),
            Some(true)
        );
        assert_eq!(
            unit_state("ActiveState=inactive\nLoadState=loaded\n"),
            Some(false)
        );
        assert_eq!(
            unit_state("LoadState=masked\nActiveState=inactive\n"),
            Some(false)
        );
        assert_eq!(
            unit_state("LoadState=not-found\nActiveState=inactive\n"),
            None
        );
        assert_eq!(unit_state(""), None);

        assert_eq!(
            firewall_summary(Some(true), Some(false)).as_deref(),
            Some("ufw active")
        );
        assert_eq!(
            firewall_summary(Some(false), Some(true)).as_deref(),
            Some("firewalld active")
        );
        assert_eq!(
            firewall_summary(Some(false), None).as_deref(),
            Some("ufw inactive")
        );
        assert_eq!(
            firewall_summary(None, Some(false)).as_deref(),
            Some("firewalld inactive")
        );
        assert_eq!(firewall_summary(None, None), None);
    }

    #[test]
    fn reads_linger() {
        assert_eq!(linger_of("Linger=yes\n"), Some(true));
        assert_eq!(linger_of("Linger=no\n"), Some(false));
        assert_eq!(linger_of(""), None);
    }

    #[test]
    fn probing_never_fails() {
        let config = Config::from_toml("", Path::new("/home/m")).unwrap();
        let security = probe(&config);
        assert_eq!(security.server_version, env!("CARGO_PKG_VERSION"));
        assert!(!security.user.is_empty());
        assert_eq!(security.allow_from.len(), config.allow_from.len());
    }
}
