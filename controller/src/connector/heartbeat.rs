//! Connector heartbeat and contract handshake.
//!
//! Heartbeat: every authenticated request the connector makes to dispatch (the job poll and
//! lease renewals) carries `X-Ignis-*` headers with the connector version, the contract
//! version it implements and when it last finished a poll. Raphael already stamps
//! `last_used_at` on every authenticated connector request; the headers let it also store the
//! versions. Unknown headers are ignored by older dispatch builds, so this is always safe.
//!
//! Handshake: dispatch's unauthenticated `GET /health` reports `contracts_version`. The
//! connector checks it on start and then every heartbeat interval. On a mismatch it logs an
//! error and refuses to poll for jobs until the versions agree again.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use chrono::{DateTime, Utc};
use reqwest::{Client, RequestBuilder};
use serde_json::Value;
use tracing::{error, info, warn};

/// Connector (Ignis controller) release version.
pub const CONNECTOR_VERSION: &str = env!("CARGO_PKG_VERSION");
/// `contracts-vX.Y.Z` release this build implements.
pub const CONTRACTS_VERSION: &str = "1.6.2";

pub const HEADER_VERSION: &str = "x-ignis-version";
pub const HEADER_CONTRACTS: &str = "x-ignis-contracts-version";
pub const HEADER_LAST_POLL: &str = "x-ignis-last-poll-at";

const DEFAULT_INTERVAL_SECONDS: u64 = 60;
const MIN_INTERVAL_SECONDS: u64 = 5;

/// Heartbeat/handshake interval from `RAPHAEL_CONNECTOR_HEARTBEAT_INTERVAL_SECONDS`
/// (default 60, minimum 5).
pub fn interval_from_env() -> Duration {
    let seconds = std::env::var("RAPHAEL_CONNECTOR_HEARTBEAT_INTERVAL_SECONDS")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_INTERVAL_SECONDS)
        .max(MIN_INTERVAL_SECONDS);
    Duration::from_secs(seconds)
}

fn parse_version(raw: &str) -> Option<(u64, u64, u64)> {
    let trimmed = raw
        .trim()
        .trim_start_matches("contracts-")
        .trim_start_matches('v');
    let mut parts = trimmed.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next().map(|p| p.parse().ok()).unwrap_or(Some(0))?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

/// Compatible when the majors match and dispatch is not newer (by minor) than this connector.
/// Minor releases only add verbs and fields, so an older dispatch works with a newer
/// connector, but a newer dispatch may send verbs this connector does not know.
pub fn check_compatible(local: &str, remote: &str) -> Result<(), String> {
    let (Some(local_v), Some(remote_v)) = (parse_version(local), parse_version(remote)) else {
        return Err(format!(
            "cannot compare contract versions (connector {local}, dispatch {remote})"
        ));
    };
    if local_v.0 != remote_v.0 {
        return Err(format!(
            "dispatch speaks contracts {remote} but this connector implements {local} (major mismatch)"
        ));
    }
    if remote_v.1 > local_v.1 {
        return Err(format!(
            "dispatch speaks contracts {remote}, newer than the {local} this connector implements; upgrade the connector"
        ));
    }
    Ok(())
}

#[derive(Debug, Default)]
pub struct ContractState {
    mismatch: AtomicBool,
    last_poll: Mutex<Option<DateTime<Utc>>>,
}

impl ContractState {
    pub fn refusing(&self) -> bool {
        self.mismatch.load(Ordering::SeqCst)
    }

    pub fn record_poll(&self) {
        *self.last_poll.lock().unwrap() = Some(Utc::now());
    }

    pub fn last_poll(&self) -> Option<DateTime<Utc>> {
        *self.last_poll.lock().unwrap()
    }

    /// Attach the heartbeat headers to an outbound dispatch request.
    pub fn decorate(&self, request: RequestBuilder) -> RequestBuilder {
        let request = request
            .header(HEADER_VERSION, CONNECTOR_VERSION)
            .header(HEADER_CONTRACTS, CONTRACTS_VERSION);
        match self.last_poll() {
            Some(at) => request.header(HEADER_LAST_POLL, at.to_rfc3339()),
            None => request,
        }
    }

    /// Ask dispatch which contracts it speaks and update the refuse-jobs flag.
    /// A dispatch that cannot be reached or does not report a version leaves the flag as it
    /// was: polling itself reports those failures, and an old dispatch must keep working.
    pub async fn handshake(&self, client: &Client, dispatch_url: &str) {
        let url = format!("{}/health", dispatch_url.trim_end_matches('/'));
        let body: Value = match client.get(&url).send().await {
            Ok(response) if response.status().is_success() => match response.json().await {
                Ok(body) => body,
                Err(err) => {
                    warn!(error = %err, "contract handshake: dispatch /health was not JSON");
                    return;
                }
            },
            Ok(response) => {
                warn!(status = %response.status(), "contract handshake: dispatch /health failed");
                return;
            }
            Err(err) => {
                warn!(error = %err, "contract handshake: dispatch unreachable");
                return;
            }
        };
        let Some(remote) = body.get("contracts_version").and_then(Value::as_str) else {
            warn!("contract handshake: dispatch did not report contracts_version; skipping check");
            return;
        };
        match check_compatible(CONTRACTS_VERSION, remote) {
            Ok(()) => {
                if self.mismatch.swap(false, Ordering::SeqCst) {
                    info!(
                        dispatch_contracts = remote,
                        "contract versions agree again; accepting jobs"
                    );
                } else {
                    info!(
                        connector_version = CONNECTOR_VERSION,
                        connector_contracts = CONTRACTS_VERSION,
                        dispatch_contracts = remote,
                        "contract handshake ok"
                    );
                }
            }
            Err(reason) => {
                self.mismatch.store(true, Ordering::SeqCst);
                error!(
                    connector_contracts = CONTRACTS_VERSION,
                    dispatch_contracts = remote,
                    "contract version mismatch, refusing jobs: {reason}"
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compatibility_rules() {
        assert!(check_compatible("1.6.2", "contracts-v1.6.2").is_ok());
        assert!(check_compatible("1.6.2", "1.6.0").is_ok());
        assert!(check_compatible("1.6.2", "1.5.0").is_ok());
        assert!(check_compatible("1.6.2", "1.6.9").is_ok());
        assert!(check_compatible("1.6.2", "1.7.0").is_err());
        assert!(check_compatible("1.6.2", "2.0.0").is_err());
        assert!(check_compatible("1.6.2", "garbage").is_err());
    }

    #[tokio::test]
    async fn handshake_sets_and_clears_refusal() {
        use axum::{routing::get, Json, Router};
        use serde_json::json;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let served = std::sync::Arc::new(Mutex::new("1.7.0".to_string()));
        let shared = served.clone();
        let app = Router::new().route(
            "/health",
            get(move || {
                let version = shared.lock().unwrap().clone();
                async move { Json(json!({"status": "ok", "contracts_version": version})) }
            }),
        );
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let state = ContractState::default();
        let client = Client::new();
        let url = format!("http://{address}");
        state.handshake(&client, &url).await;
        assert!(state.refusing());
        *served.lock().unwrap() = "1.6.2".into();
        state.handshake(&client, &url).await;
        assert!(!state.refusing());
    }
}
