//! `GET /v1/cm/limits`: how much of each account's plan limits is used, as
//! Claude Code's `/usage` shows it, asked of Anthropic with the account's
//! own sign-in the way Claude Manager's `limits.py` did over ssh.
//!
//! The access token is read from the account's `.credentials.json`, sent to
//! Anthropic alone, and never logged, kept or returned. It is never renewed
//! either (Claude Code does that when it runs): a stale one is `expired`.
//! On a Mac the sign-in is in the Keychain, so every account is `signedOut`.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::extract::State;
use axum::Json;
use conductor_core::cm::{AccountLimits, ExtraUsage, PlanLimit};
use serde_json::Value;

use crate::accounts;
use crate::error::ApiError;
use crate::routes::{blocking, Shared};

const URL: &str = "https://api.anthropic.com/api/oauth/usage";
/// How long Anthropic is given to answer.
const TIMEOUT: Duration = Duration::from_secs(10);

/// What an account's sign-in allows.
#[derive(Debug, PartialEq, Eq)]
enum SignIn {
    SignedOut,
    Expired { plan: Option<String> },
    Valid { token: String, plan: Option<String> },
}

/// `GET /v1/cm/limits`
pub(super) async fn limits(
    State(state): State<Shared>,
) -> Result<Json<BTreeMap<String, AccountLimits>>, ApiError> {
    let sign_ins = blocking(move || {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs_f64();
        Ok(accounts::discover(&state.config)
            .into_iter()
            .map(|account| (account.name, sign_in(&account.dir, now)))
            .collect::<Vec<_>>())
    })
    .await?;
    // Every account asked at once.
    let asked: Vec<_> = sign_ins
        .into_iter()
        .map(|(name, sign_in)| (name, tokio::spawn(limits_for(sign_in))))
        .collect();
    let mut answer = BTreeMap::new();
    for (name, task) in asked {
        let limits = task.await.unwrap_or_else(|_| AccountLimits::Unknown {
            error: "the request failed".into(),
            plan: None,
        });
        answer.insert(name, limits);
    }
    Ok(Json(answer))
}

async fn limits_for(sign_in: SignIn) -> AccountLimits {
    match sign_in {
        SignIn::SignedOut => AccountLimits::Unknown {
            error: "signedOut".into(),
            plan: None,
        },
        SignIn::Expired { plan } => AccountLimits::Unknown {
            error: "expired".into(),
            plan,
        },
        SignIn::Valid { token, plan } => match ask(&token).await {
            Ok(data) => limits_from(&data, plan),
            Err(error) => AccountLimits::Unknown { error, plan },
        },
    }
}

/// The account's sign-in, from its `.credentials.json`; `now` in seconds
/// since the epoch.
fn sign_in(config_dir: &Path, now: f64) -> SignIn {
    match fs::read_to_string(config_dir.join(".credentials.json")) {
        Ok(text) => parse_credentials(&text, now),
        Err(_) => SignIn::SignedOut,
    }
}

/// Pure: what `.credentials.json` holds: `claudeAiOauth`'s access token,
/// when it expires (milliseconds since the epoch), and the subscription.
fn parse_credentials(text: &str, now: f64) -> SignIn {
    let Ok(credentials) = serde_json::from_str::<Value>(text) else {
        return SignIn::SignedOut;
    };
    let Some(oauth) = credentials
        .get("claudeAiOauth")
        .filter(|oauth| oauth.is_object())
    else {
        return SignIn::SignedOut;
    };
    let Some(token) = oauth
        .get("accessToken")
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty())
    else {
        return SignIn::SignedOut;
    };
    let plan = oauth
        .get("subscriptionType")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let expires = oauth
        .get("expiresAt")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    if expires != 0.0 && expires / 1000.0 < now {
        return SignIn::Expired { plan };
    }
    SignIn::Valid {
        token: token.to_owned(),
        plan,
    }
}

/// One client for every request: no redirects, so the token goes to
/// Anthropic's address alone, and no connection kept between requests,
/// which are minutes apart.
fn client() -> Result<&'static reqwest::Client, String> {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    if let Some(client) = CLIENT.get() {
        return Ok(client);
    }
    let client = reqwest::Client::builder()
        .timeout(TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .pool_max_idle_per_host(0)
        .user_agent("claude-manager")
        .build()
        .map_err(|err| line(&err))?;
    Ok(CLIENT.get_or_init(|| client))
}

/// Anthropic's answer, or why there's none: "http <status>", or what went
/// wrong.
async fn ask(token: &str) -> Result<Value, String> {
    let response = client()?
        .get(URL)
        .bearer_auth(token)
        .header("anthropic-beta", "oauth-2025-04-20")
        .header("Content-Type", "application/json")
        .send()
        .await
        .map_err(|err| line(&err))?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!("http {}", status.as_u16()));
    }
    let body = response.bytes().await.map_err(|err| line(&err))?;
    serde_json::from_slice(&body).map_err(|err| line(&err))
}

/// An error and what caused it, in one line of at most 200 characters.
fn line(error: &dyn std::error::Error) -> String {
    let mut text = error.to_string();
    let mut cause = error.source();
    while let Some(error) = cause {
        let more = error.to_string();
        if !text.contains(&more) {
            text = format!("{text}: {more}");
        }
        cause = error.source();
    }
    text.chars().take(200).collect()
}

/// Pure: Anthropic's answer as the app shows it: every entry with a
/// `utilization` and a `resets_at` is a limit; `extra_usage`, the usage
/// paid for past them.
fn limits_from(data: &Value, plan: Option<String>) -> AccountLimits {
    let number = |value: &Value, key: &str| value.get(key).and_then(Value::as_f64);
    let mut limits = BTreeMap::new();
    let mut extra = None;
    for (key, value) in data.as_object().into_iter().flatten() {
        let Some(fields) = value.as_object() else {
            continue;
        };
        if fields.contains_key("utilization") && fields.contains_key("resets_at") {
            limits.insert(
                key.clone(),
                PlanLimit {
                    utilization: number(value, "utilization"),
                    resets_at: value
                        .get("resets_at")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                },
            );
        } else if key == "extra_usage" {
            extra = Some(ExtraUsage {
                is_enabled: value.get("is_enabled").and_then(Value::as_bool),
                monthly_limit: number(value, "monthly_limit"),
                used_credits: number(value, "used_credits"),
                utilization: number(value, "utilization"),
            });
        }
    }
    AccountLimits::Known {
        plan,
        limits,
        extra,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const NOW: f64 = 1_765_400_000.0;

    #[test]
    fn reads_the_sign_in() {
        let valid = r#"{"claudeAiOauth":{"accessToken":"sk-ant-oat01-x","refreshToken":"r","expiresAt":1765400600000,"subscriptionType":"max","scopes":["user:inference"]}}"#;
        assert_eq!(
            parse_credentials(valid, NOW),
            SignIn::Valid {
                token: "sk-ant-oat01-x".into(),
                plan: Some("max".into())
            }
        );
        let stale = r#"{"claudeAiOauth":{"accessToken":"t","expiresAt":1765399999000,"subscriptionType":"pro"}}"#;
        assert_eq!(
            parse_credentials(stale, NOW),
            SignIn::Expired {
                plan: Some("pro".into())
            }
        );
        let undated = r#"{"claudeAiOauth":{"accessToken":"t"}}"#;
        assert_eq!(
            parse_credentials(undated, NOW),
            SignIn::Valid {
                token: "t".into(),
                plan: None
            },
            "no expiry: asked"
        );
        for signed_out in [
            "",
            "[]",
            "{}",
            r#"{"claudeAiOauth":null}"#,
            r#"{"claudeAiOauth":"x"}"#,
            r#"{"claudeAiOauth":{"accessToken":""}}"#,
            r#"{"claudeAiOauth":{"refreshToken":"r"}}"#,
        ] {
            assert_eq!(
                parse_credentials(signed_out, NOW),
                SignIn::SignedOut,
                "{signed_out}"
            );
        }
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(sign_in(dir.path(), NOW), SignIn::SignedOut, "no file");
    }

    #[test]
    fn reads_anthropics_answer() {
        let data = json!({
            "five_hour": {"utilization": 23.0, "resets_at": "2026-12-10T18:00:00.000000+00:00"},
            "seven_day": {"utilization": 41, "resets_at": "2026-12-14T09:00:00+00:00"},
            "seven_day_opus": {"utilization": null, "resets_at": null},
            "seven_day_oauth_apps": null,
            "extra_usage": {"is_enabled": true, "monthly_limit": 5000, "used_credits": 120.5, "utilization": null, "currency": "USD"},
            "note": "ignored"
        });
        let AccountLimits::Known {
            plan,
            limits,
            extra,
        } = limits_from(&data, Some("max".into()))
        else {
            panic!("known");
        };
        assert_eq!(plan.as_deref(), Some("max"));
        assert_eq!(
            limits.keys().collect::<Vec<_>>(),
            ["five_hour", "seven_day", "seven_day_opus"]
        );
        assert_eq!(limits["seven_day"].utilization, Some(41.0));
        assert_eq!(
            limits["five_hour"].resets_at.as_deref(),
            Some("2026-12-10T18:00:00.000000+00:00")
        );
        assert_eq!(
            limits["seven_day_opus"],
            PlanLimit {
                utilization: None,
                resets_at: None
            }
        );
        assert_eq!(
            extra,
            Some(ExtraUsage {
                is_enabled: Some(true),
                monthly_limit: Some(5000.0),
                used_credits: Some(120.5),
                utilization: None
            })
        );

        let json = serde_json::to_value(limits_from(&json!({}), None)).unwrap();
        assert_eq!(json, json!({"plan": null, "limits": {}, "extra": null}));
        assert!(matches!(
            limits_from(&json!([1, 2]), None),
            AccountLimits::Known { ref limits, .. } if limits.is_empty()
        ));
    }

    #[tokio::test]
    async fn answers_without_asking_when_the_sign_in_wont_do() {
        let signed_out = serde_json::to_string(&limits_for(SignIn::SignedOut).await).unwrap();
        assert_eq!(signed_out, r#"{"error":"signedOut"}"#);
        let expired = limits_for(SignIn::Expired {
            plan: Some("pro".into()),
        })
        .await;
        assert_eq!(
            serde_json::to_string(&expired).unwrap(),
            r#"{"error":"expired","plan":"pro"}"#
        );
    }
}
