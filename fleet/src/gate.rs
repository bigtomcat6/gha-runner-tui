//! The instabox sleep gate: do not open SSH or exec to a host that is not running.

use std::time::Duration;

use crate::api;
use crate::config::HostConfig;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateOutcome {
    /// No gate configured, or the machine is running.
    Open,
    Asleep(String),
    Error(String),
}

#[derive(Debug, Clone)]
pub struct Gate {
    base: String,
}

impl Gate {
    pub fn from_env() -> Result<Self, String> {
        Self::new(&api::base_url()?)
    }

    pub fn new(base: &str) -> Result<Self, String> {
        Ok(Gate {
            base: api::validate_base(base)?,
        })
    }

    pub fn base(&self) -> &str {
        &self.base
    }

    /// Read the machine's state. Every uncertain answer is an error: `serve`
    /// must not fall through to an exec when it cannot prove the host is up.
    pub fn check(&self, host: &HostConfig) -> GateOutcome {
        self.check_with(host, false)
    }

    /// Like `check`, but for `serve`: require exactly HTTP 200 and a response
    /// `id` that names the configured machine, matching the Go API client.
    /// SSH callers keep the legacy state-only check above.
    pub fn check_strict(&self, host: &HostConfig) -> GateOutcome {
        self.check_with(host, true)
    }

    fn check_with(&self, host: &HostConfig, require_identity: bool) -> GateOutcome {
        let Some(machine_id) = &host.instabox_machine_id else {
            return GateOutcome::Open;
        };
        let key = match api::api_key(host) {
            Ok(key) => key,
            Err(message) => return GateOutcome::Error(message),
        };
        let url = format!("{}/v1/machines/{}", self.base, machine_id);
        let agent = api::agent(Duration::from_secs(api::MACHINE_TIMEOUT_SECONDS));
        let response = agent.get(&url).header("X-API-Key", &key).call();
        match response {
            Ok(mut response) => {
                let status = response.status().as_u16();
                let accepted = if require_identity {
                    status == 200
                } else {
                    (200..=299).contains(&status)
                };
                if !accepted {
                    return GateOutcome::Error(format!(
                        "host {}: instabox API returned HTTP {status}",
                        host.name
                    ));
                }
                let body = match response.body_mut().read_to_string() {
                    Ok(body) => body,
                    Err(e) => {
                        return GateOutcome::Error(format!(
                            "host {}: read instabox response: {e}",
                            host.name
                        ))
                    }
                };
                let value: serde_json::Value = match serde_json::from_str(&body) {
                    Ok(value) => value,
                    Err(e) => {
                        return GateOutcome::Error(format!(
                            "host {}: instabox response is not valid JSON: {e}",
                            host.name
                        ))
                    }
                };
                if require_identity {
                    match value.get("id").and_then(|id| id.as_str()) {
                        Some(id) if id == machine_id => {}
                        Some(_) => {
                            return GateOutcome::Error(format!(
                                "host {}: instabox response machine id mismatch",
                                host.name
                            ))
                        }
                        None => {
                            return GateOutcome::Error(format!(
                                "host {}: instabox response has no machine id",
                                host.name
                            ))
                        }
                    }
                }
                let state = value
                    .get("state")
                    .and_then(|state| state.as_str())
                    .unwrap_or("");
                if state.is_empty() {
                    return GateOutcome::Error(format!(
                        "host {}: instabox response has no string state",
                        host.name
                    ));
                }
                if state == "running" {
                    GateOutcome::Open
                } else {
                    GateOutcome::Asleep(format!("asleep({state})"))
                }
            }
            Err(e) => GateOutcome::Error(format!(
                "host {}: instabox API request failed: {e}",
                host.name
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_base_url() {
        assert!(Gate::new("https://api.instabox.sh").is_ok());
        assert!(Gate::new("http://127.0.0.1:1234/").is_ok());
        assert!(Gate::new("ftp://example.com").is_err());
        assert!(Gate::new("https://a b").is_err());
    }

    #[test]
    fn exposes_the_base_for_the_exec_client() {
        assert_eq!(
            Gate::new("http://127.0.0.1:1234/").unwrap().base(),
            "http://127.0.0.1:1234"
        );
    }
}
