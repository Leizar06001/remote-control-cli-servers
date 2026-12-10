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
}
