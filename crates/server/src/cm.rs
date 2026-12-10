//! What Claude Manager's fork adds to the server: its own routes, under
//! `/v1/cm/` (see `conductor_core::cm`), behind the same token as the rest.
//! Upstream's files only gain a `pub(crate)` here and there and the router
//! one `merge`, so upstream's changes keep merging in easily.

use axum::extract::{Path as UrlPath, Query, State};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use conductor_core::cm::{Screen, MAX_HISTORY};
use serde::Deserialize;

use crate::error::ApiError;
use crate::routes::{blocking, our_window, screen_of, window_gone, Shared};
use crate::tmux::Tmux;

mod activity;
mod claude_settings;
mod clients;
mod health;
pub(crate) mod hooks;
mod limits;
mod security;
mod usage;

pub(crate) fn routes() -> Router<Shared> {
    Router::new()
        .route(
            "/v1/cm/accounts/{name}/windows/{window}/screen",
            get(window_screen),
        )
        .route("/v1/cm/security", get(security::security))
        .route("/v1/cm/clients", get(clients::list))
        .route("/v1/cm/clients/{id}", delete(clients::revoke))
        .route("/v1/cm/pairing", post(clients::pairing))
        // What Claude Manager ran over ssh before: usage, limits, health,
        // Claude's settings, and what Claude is doing.
        .route("/v1/cm/usage", get(usage::usage))
        .route("/v1/cm/limits", get(limits::limits))
        .route("/v1/cm/health", get(health::health))
        .route(
            "/v1/cm/claude-settings",
            get(claude_settings::get).put(claude_settings::set),
        )
        .route("/v1/cm/claude-settings/hooks", put(claude_settings::hooks))
        .route("/v1/cm/activity", get(activity::activity))
}

#[derive(Deserialize)]
struct ScreenQuery {
    /// Lines of scrollback wanted above the screen.
    #[serde(default)]
    history: u32,
}

/// A window the server opened, with its colors and, if asked, scrollback.
async fn window_screen(
    State(state): State<Shared>,
    UrlPath((name, window)): UrlPath<(String, String)>,
    Query(query): Query<ScreenQuery>,
) -> Result<Json<Screen>, ApiError> {
    blocking(move || {
        let found = our_window(&state, &name, &window)?;
        // Whether Claude has registered there, as upstream's screen says.
        let plain = screen_of(&state, &found)?;
        let (text, width, height, history) = colored(
            &state.tmux,
            &found.0.window.pane_id,
            query.history.min(MAX_HISTORY),
        )
        .ok_or_else(window_gone)?;
        Ok(Json(Screen {
            text,
            width,
            height,
            history,
            session_id: plain.session_id,
            remote_control: plain.remote_control,
        }))
    })
    .await
}

/// What a pane shows with its colors (`capture-pane -e`: SGR escapes only),
/// below up to `history` lines of its scrollback, with its width, its
/// height and how many scrollback lines came. `None` when it's gone.
pub(crate) fn colored(tmux: &Tmux, pane_id: &str, history: u32) -> Option<(String, u16, u16, u32)> {
    let size = tmux
        .run_ok(&[
            "display-message",
            "-p",
            "-t",
            pane_id,
            "#{pane_width}:#{pane_height}:#{history_size}",
        ])
        .ok()?;
    let mut fields = size.trim().split(':');
    let width = fields.next()?.parse().ok()?;
    let height = fields.next()?.parse().ok()?;
    let available: u32 = fields.next()?.parse().ok()?;
    let history = history.min(available);
    let start = format!("-{history}");
    let mut args = vec!["capture-pane", "-p", "-e", "-t", pane_id];
    if history > 0 {
        args.extend(["-S", start.as_str()]);
    }
    let text = tmux.run_ok(&args).ok()?;
    Some((text, width, height, history))
}

#[cfg(test)]
mod tests {
    use std::process::Command;
    use std::time::{Duration, Instant};

    use super::*;

    /// A tmux server of its own, killed at the end.
    struct Server(String);

    impl Drop for Server {
        fn drop(&mut self) {
            let _ = Command::new("tmux")
                .args(["-L", &self.0, "kill-server"])
                .output();
        }
    }

    fn tmux(socket: &str, args: &[&str]) -> String {
        let output = Command::new("tmux")
            .args(["-L", socket])
            .args(args)
            .output()
            .expect("tmux runs");
        assert!(output.status.success(), "tmux {args:?}");
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    #[test]
    fn captures_colors_and_scrollback() {
        if Command::new("tmux").arg("-V").output().is_err() {
            return;
        }
        let socket = format!("cm-test-{}", std::process::id());
        let _server = Server(socket.clone());
        // 1 red line, then 30 more, in a pane 10 rows high.
        tmux(
            &socket,
            &[
                "new-session",
                "-d",
                "-s",
                "cm",
                "-x",
                "40",
                "-y",
                "10",
                "printf '\\033[31mred\\033[0m\\n'; seq 1 30; sleep 30",
            ],
        );
        let pane = tmux(&socket, &["list-panes", "-t", "cm", "-F", "#{pane_id}"]);
        let tmux = Tmux::new("cm", Some(&socket));
        let deadline = Instant::now() + Duration::from_secs(5);
        let (text, width, height, history) = loop {
            let screen = colored(&tmux, &pane, 100).expect("the pane is there");
            if screen.0.contains("30") || Instant::now() > deadline {
                break screen;
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        assert_eq!((width, height), (40, 10));
        assert!(history >= 20, "the lines above the screen came: {history}");
        assert!(text.contains("\u{1b}[31mred"), "colors kept: {text:?}");
        assert!(text.lines().count() as u32 >= history);

        let (visible, _, _, none) = colored(&tmux, &pane, 0).unwrap();
        assert_eq!(none, 0);
        assert!(!visible.contains("red"), "scrolled off the screen");
        assert!(visible.contains("30"));

        assert!(colored(&tmux, "%99999", 0).is_none());
    }
}
