//! The instabox HTTP API: machine state (the sleep gate) and the documented
//! synchronous `POST /v1/machines/{id}/exec` route used by `gha-fleet serve`.
//!
//! The API key only ever travels in the `X-API-Key` header. It is never part
//! of a command, a snapshot or a log line.

use std::io::Read;
use std::time::Duration;

use serde_json::Value;

use crate::config::HostConfig;

pub const DEFAULT_API_BASE: &str = "https://api.instabox.sh";
/// Debug builds may point the client at a local fake server. Release builds
/// always use the production host, so a config file cannot redirect the key.
pub const API_BASE_ENV: &str = "GHA_FLEET_INSTABOX_API_BASE";
/// Local bound for one machine-state request.
pub const MACHINE_TIMEOUT_SECONDS: u64 = 15;
/// Extra local time granted to one exec round trip. The request's own
/// `timeoutSeconds` is lower, so a server-side timeout arrives as a definite
/// answer instead of a lost one.
pub const EXEC_MARGIN_SECONDS: u64 = 10;
/// The documented answer carries at most 1 MiB of stdout and 1 MiB of stderr.
/// JSON escaping can grow that, so allow headroom and fail closed above it.
pub const MAX_EXEC_BODY_BYTES: u64 = 8 << 20;

/// Resolve the API base. `GHA_FLEET_INSTABOX_API_BASE` is honoured only in
/// debug builds, which is what the offline tests use.
pub fn base_url() -> Result<String, String> {
    #[cfg(debug_assertions)]
    if let Ok(value) = std::env::var(API_BASE_ENV) {
        let value = value.trim();
        if !value.is_empty() {
            return validate_base(value);
        }
    }
    validate_base(DEFAULT_API_BASE)
}

pub fn validate_base(base: &str) -> Result<String, String> {
    if !(base.starts_with("https://") || base.starts_with("http://")) {
        return Err(format!(
            "instabox API base {base:?} must start with http:// or https://"
        ));
    }
    if base.contains(char::is_whitespace) {
        return Err(format!("instabox API base {base:?} contains whitespace"));
    }
    Ok(base.trim_end_matches('/').to_string())
}

/// One HTTP client configuration for every instabox call: bounded, never
/// following a redirect (a redirect could carry the key to another origin) and
/// never turning a status code into an error before we can read it.
pub fn agent(timeout: Duration) -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(timeout))
        .http_status_as_error(false)
        .max_redirects(0)
        .build()
        .into()
}

/// The key for one host, resolved from the environment variable named in
/// fleet.toml. The value is never logged.
pub fn api_key(host: &HostConfig) -> Result<String, String> {
    let name = match &host.instabox_api_key_env {
        Some(name) => name,
        None => {
            return Err(format!(
                "host {}: instabox_machine_id is set but instabox_api_key_env is missing",
                host.name
            ))
        }
    };
    match std::env::var(name) {
        Ok(key) if !key.trim().is_empty() => Ok(key.trim().to_string()),
        _ => Err(format!(
            "host {}: environment variable {name} is missing or empty",
            host.name
        )),
    }
}

/// One decoded answer of the synchronous exec route.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecReply {
    pub stdout: String,
    pub exit_code: i64,
    pub timed_out: bool,
    pub truncated: bool,
    pub invalid_utf8: bool,
    /// The `timeoutSeconds` this answer belongs to, used in messages.
    pub timeout_seconds: u64,
}

/// Run one read-only command on a machine through api-exec.
///
/// Any transport, status or decoding problem is an error: the caller must not
/// treat an unreadable answer as a successful read.
pub fn exec(
    host: &HostConfig,
    base: &str,
    key: &str,
    command: &str,
    timeout_seconds: u64,
) -> Result<ExecReply, String> {
    let machine_id = match &host.instabox_machine_id {
        Some(id) => id,
        None => {
            return Err(format!(
                "host {}: instabox_machine_id is not set",
                host.name
            ))
        }
    };
    if command.trim().is_empty() {
        return Err(format!(
            "host {}: refusing to exec an empty command",
            host.name
        ));
    }
    let body = serde_json::json!({
        "cmd": command,
        "timeoutSeconds": timeout_seconds,
        "noHistory": true,
    })
    .to_string();
    let url = format!("{base}/v1/machines/{machine_id}/exec");
    let agent = agent(Duration::from_secs(
        timeout_seconds.saturating_add(EXEC_MARGIN_SECONDS),
    ));
    let response = agent
        .post(&url)
        .header("X-API-Key", key)
        .header("Accept", "application/json")
        .header("Content-Type", "application/json")
        .send(body)
        .map_err(|e| format!("host {}: instabox exec request failed: {e}", host.name))?;
    let status = response.status().as_u16();
    if status != 200 {
        return Err(format!(
            "host {}: instabox exec returned HTTP {status}",
            host.name
        ));
    }
    let mut bytes = Vec::new();
    response
        .into_body()
        .as_reader()
        .take(MAX_EXEC_BODY_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("host {}: read instabox exec response: {e}", host.name))?;
    if bytes.len() as u64 > MAX_EXEC_BODY_BYTES {
        return Err(format!(
            "host {}: instabox exec response is larger than {} bytes",
            host.name, MAX_EXEC_BODY_BYTES
        ));
    }
    let text = String::from_utf8(bytes).map_err(|_| {
        format!(
            "host {}: instabox exec response is not valid UTF-8",
            host.name
        )
    })?;
    decode_exec(&text, timeout_seconds).map_err(|message| format!("host {}: {message}", host.name))
}

/// Accept only the full documented ExecResult shape. A partial or keepalive
/// prefixed answer is an error, never a zero success.
pub fn decode_exec(text: &str, timeout_seconds: u64) -> Result<ExecReply, String> {
    let value: Value = serde_json::from_str(text)
        .map_err(|_| "instabox exec returned an invalid result document".to_string())?;
    let object = value
        .as_object()
        .ok_or_else(|| "instabox exec returned an invalid result document".to_string())?;
    // The documented after-200 error envelope is {"error": ..., "status": N}.
    if let Some(error) = object.get("error") {
        if !error.is_null() {
            let status = object.get("status").and_then(Value::as_u64).unwrap_or(0);
            return Err(if status >= 400 {
                format!("instabox exec returned an error envelope with status {status}")
            } else {
                "instabox exec returned an error document instead of a result".to_string()
            });
        }
    }
    let incomplete = || "instabox exec returned an incomplete result document".to_string();
    let stdout = object
        .get("stdout")
        .and_then(Value::as_str)
        .ok_or_else(incomplete)?
        .to_string();
    // stderr is required by the contract but never logged or stored.
    object
        .get("stderr")
        .and_then(Value::as_str)
        .ok_or_else(incomplete)?;
    let exit_code = object
        .get("exitCode")
        .and_then(Value::as_i64)
        .ok_or_else(incomplete)?;
    let timed_out = object
        .get("timedOut")
        .and_then(Value::as_bool)
        .ok_or_else(incomplete)?;
    let truncated = object
        .get("truncated")
        .and_then(Value::as_bool)
        .ok_or_else(incomplete)?;
    let invalid_utf8 = match object.get("invalidUtf8") {
        None | Some(Value::Null) => false,
        Some(value) => value.as_bool().ok_or_else(incomplete)?,
    };
    Ok(ExecReply {
        stdout,
        exit_code,
        timed_out,
        truncated,
        invalid_utf8,
        timeout_seconds,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reply(timed_out: bool, truncated: bool, exit_code: i64) -> String {
        format!(
            r#"{{"stdout":"{{}}","stderr":"","exitCode":{exit_code},"timedOut":{timed_out},"truncated":{truncated}}}"#
        )
    }

    #[test]
    fn validates_base_url() {
        assert!(validate_base("https://api.instabox.sh").is_ok());
        assert!(validate_base("http://127.0.0.1:1234/").is_ok());
        assert!(validate_base("ftp://example.com").is_err());
        assert!(validate_base("https://a b").is_err());
    }

    #[test]
    fn decodes_a_complete_result() {
        let decoded = decode_exec(&reply(false, false, 0), 20).unwrap();
        assert_eq!(decoded.exit_code, 0);
        assert!(!decoded.timed_out && !decoded.truncated && !decoded.invalid_utf8);
        assert_eq!(decoded.timeout_seconds, 20);
        assert_eq!(decoded.stdout, "{}");
    }

    #[test]
    fn decodes_the_optional_invalid_utf8_flag() {
        let text = r#"{"stdout":"x","stderr":"","exitCode":0,"timedOut":false,"truncated":false,"invalidUtf8":true}"#;
        assert!(decode_exec(text, 20).unwrap().invalid_utf8);
        let absent = reply(false, false, 0);
        assert!(!decode_exec(&absent, 20).unwrap().invalid_utf8);
        let null = r#"{"stdout":"x","stderr":"","exitCode":0,"timedOut":false,"truncated":false,"invalidUtf8":null}"#;
        assert!(!decode_exec(null, 20).unwrap().invalid_utf8);
    }

    #[test]
    fn rejects_incomplete_or_wrong_typed_documents() {
        for text in [
            r#"{"stdout":"x","stderr":"","timedOut":false,"truncated":false}"#,
            r#"{"stderr":"","exitCode":0,"timedOut":false,"truncated":false}"#,
            r#"{"stdout":"x","stderr":"","exitCode":null,"timedOut":false,"truncated":false}"#,
            r#"{"stdout":"x","stderr":"","exitCode":0,"timedOut":false,"truncated":false,"invalidUtf8":"true"}"#,
            r#"{"stdout":"x","stderr":"","exitCode":0,"timedOut":false}"#,
            "not json",
            "[]",
        ] {
            assert!(decode_exec(text, 20).is_err(), "{text}");
        }
    }

    #[test]
    fn reports_the_documented_error_envelope() {
        let text = r#"{"error":{"code":"busy"},"status":409}"#;
        let message = decode_exec(text, 20).unwrap_err();
        assert!(message.contains("409"), "{message}");
        let text = r#"{"error":{"code":"busy"},"status":200}"#;
        assert!(decode_exec(text, 20).is_err());
    }
}
