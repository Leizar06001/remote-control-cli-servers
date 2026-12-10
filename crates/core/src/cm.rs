//! What Claude Manager's fork adds to the API, under `/v1/cm/`: its own
//! routes, so that upstream's stay as they are and merging them stays easy.
//! A client knows a server has them by its version, `<upstream>-cm.<n>`
//! ([`level`]).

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
}
