//! The computers paired with this server, from the app: listing them,
//! revoking one, and issuing a code to pair another, as the server's own
//! `clients`, `revoke` and `pair` commands do.

use axum::extract::{Path as UrlPath, State};
use axum::http::StatusCode;
use axum::{Extension, Json};
use chrono::Utc;
use conductor_core::cm::{PairedClient, PairingCode, PairingRequest, MAX_LABEL};

use crate::config::Paths;
use crate::error::ApiError;
use crate::pairing_code;
use crate::routes::{blocking, Shared};
use crate::store::{Client, PAIRING_TTL};

/// `GET /v1/cm/clients`
pub(super) async fn list(
    State(state): State<Shared>,
    Extension(caller): Extension<Client>,
) -> Result<Json<Vec<PairedClient>>, ApiError> {
    blocking(move || {
        let clients = state.store.clients()?;
        Ok(Json(
            clients
                .into_iter()
                .map(|client| paired(client, &caller))
                .collect(),
        ))
    })
    .await
}

/// Pure: a paired client as the app sees it, `caller` being the one asking.
fn paired(client: Client, caller: &Client) -> PairedClient {
    PairedClient {
        this_one: client.id == caller.id,
        paired_at: client.created_at.to_rfc3339(),
        id: client.id,
        name: client.name,
    }
}

/// `DELETE /v1/cm/clients/{id}`: another computer's access, stopped. 204;
/// 404 for an id no client has; 400 for the computer asking, which unpairs
/// itself with `DELETE /v1/clients/self`.
pub(super) async fn revoke(
    State(state): State<Shared>,
    Extension(caller): Extension<Client>,
    UrlPath(id): UrlPath<String>,
) -> Result<StatusCode, ApiError> {
    blocking(move || {
        if !state.store.clients()?.iter().any(|client| client.id == id) {
            return Err(ApiError::not_found("No computer with that id is paired."));
        }
        // The store revokes by name as well as by id: neither may be this one's.
        if caller.id == id || caller.name == id {
            return Err(ApiError::invalid(
                "That's the computer asking. It unpairs itself with DELETE /v1/clients/self.",
            ));
        }
        for client in state.store.revoke(&id)? {
            eprintln!(
                "client {} ({}) revoked by {} ({})",
                client.name, client.id, caller.name, caller.id
            );
        }
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

/// `POST /v1/cm/pairing`: a one-time code for another computer, as `pair`
/// makes one: valid as long, with the same addresses.
pub(super) async fn pairing(
    State(state): State<Shared>,
    Extension(caller): Extension<Client>,
    request: Option<Json<PairingRequest>>,
) -> Result<Json<PairingCode>, ApiError> {
    let label = label(request.and_then(|Json(request)| request.label))?;
    blocking(move || {
        // Before the code is kept, so that it says no later than the code
        // really stops working.
        let expires_at = Utc::now() + PAIRING_TTL;
        // The code is kept in this server's state folder, which a test (or
        // a second instance) may have put elsewhere than the environment's.
        let paths = Paths {
            state_dir: state.state_dir.clone(),
            ..Paths::from_env()?
        };
        let issued = pairing_code::issue(&state.config, &paths, label, Vec::new())?;
        eprintln!(
            "client {} ({}) asked for a pairing code",
            caller.name, caller.id
        );
        Ok(Json(PairingCode {
            code: issued.code,
            expires_at: expires_at.to_rfc3339(),
            addresses: issued.hosts,
            fingerprint: issued.fingerprint,
        }))
    })
    .await
}

/// Pure: the label a code pairs a computer under, checked: [`MAX_LABEL`]
/// characters at most, and no control characters. A blank one is none.
fn label(given: Option<String>) -> Result<Option<String>, ApiError> {
    let Some(given) = given else {
        return Ok(None);
    };
    if given.chars().count() > MAX_LABEL {
        return Err(ApiError::invalid(format!(
            "A label is at most {MAX_LABEL} characters."
        )));
    }
    if given.chars().any(char::is_control) {
        return Err(ApiError::invalid(
            "A label is one line, without control characters.",
        ));
    }
    let label = given.trim();
    Ok((!label.is_empty()).then(|| label.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn client(id: &str, name: &str) -> Client {
        Client {
            id: id.into(),
            name: name.into(),
            token_sha256: "0".repeat(64),
            created_at: "2026-12-10T09:30:00Z".parse().unwrap(),
        }
    }

    #[test]
    fn marks_the_computer_asking() {
        let caller = client("a1", "MacBook");
        let me = paired(caller.clone(), &caller);
        assert_eq!(
            me,
            PairedClient {
                id: "a1".into(),
                name: "MacBook".into(),
                paired_at: "2026-12-10T09:30:00+00:00".into(),
                this_one: true,
            }
        );
        assert!(!paired(client("b2", "Desktop"), &caller).this_one);
        assert!(
            !paired(client("b2", "MacBook"), &caller).this_one,
            "by id, not name"
        );
    }

    #[test]
    fn a_label_is_one_short_line() {
        assert_eq!(label(None), Ok(None));
        assert_eq!(label(Some("  ".into())), Ok(None));
        assert_eq!(
            label(Some(" Marcus's MacBook ".into())),
            Ok(Some("Marcus's MacBook".into()))
        );
        assert_eq!(
            label(Some("é".repeat(MAX_LABEL))),
            Ok(Some("é".repeat(MAX_LABEL))),
            "characters, not bytes"
        );
        for refused in [
            "x".repeat(MAX_LABEL + 1),
            "a\nb".into(),
            "tab\there".into(),
            "\u{1b}[31m".into(),
        ] {
            let error = label(Some(refused.clone())).unwrap_err();
            assert_eq!(error.status, StatusCode::BAD_REQUEST, "{refused:?}");
        }
    }
}
