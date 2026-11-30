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
/// The documented limit for the exec `cmd` field.
pub const MAX_EXEC_CMD_BYTES: usize = 64 * 1024;
/// The documented limit for the exec `stdin` field, in UTF-8 bytes.
pub const MAX_EXEC_STDIN_BYTES: usize = 1024 * 1024;
/// An error body is only parsed for its code and message. Keep the read small;
/// a server cannot make the client buffer an arbitrarily large error document.
pub const MAX_EXEC_ERROR_BODY_BYTES: u64 = 64 * 1024;
/// Bound the two untrusted strings copied into a log line.
const MAX_ERROR_CODE_CHARS: usize = 80;
const MAX_ERROR_MESSAGE_CHARS: usize = 500;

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
    exec_with(host, base, key, command, None, timeout_seconds)
}

/// Run one command and carry `stdin` in the request's documented `stdin`
/// field. The text is sent verbatim as UTF-8 JSON, never base64 or appended to
/// the command.
pub fn exec_with_stdin(
    host: &HostConfig,
    base: &str,
    key: &str,
    command: &str,
    stdin: &str,
    timeout_seconds: u64,
) -> Result<ExecReply, String> {
    exec_with(host, base, key, command, Some(stdin), timeout_seconds)
}

/// Shared implementation for both entry points. `stdin` is `None` for the
/// original read-only exec, so its request body has no `stdin` field at all.
fn exec_with(
    host: &HostConfig,
    base: &str,
    key: &str,
    command: &str,
    stdin: Option<&str>,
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
    // Fail locally instead of sending a request the documented API must
    // reject with 400. The limits are bytes, not characters.
    if command.len() > MAX_EXEC_CMD_BYTES {
        return Err(format!(
            "host {}: instabox exec command is {} bytes, exceeding the 64 KiB limit",
            host.name,
            command.len()
        ));
    }
    if command.contains('\0') {
        return Err(format!(
            "host {}: instabox exec command contains a NUL byte",
            host.name
        ));
    }
    if let Some(stdin) = stdin {
        if stdin.len() > MAX_EXEC_STDIN_BYTES {
            return Err(format!(
                "host {}: instabox exec stdin is {} bytes, exceeding the 1 MiB limit",
                host.name,
                stdin.len()
            ));
        }
    }
    let mut request = serde_json::json!({
        "cmd": command,
        "timeoutSeconds": timeout_seconds,
        "noHistory": true,
    });
    if let Some(stdin) = stdin {
        request["stdin"] = Value::String(stdin.to_string());
    }
    let body = request.to_string();
    let url = format!("{base}/v1/machines/{machine_id}/exec");
    let agent = agent(Duration::from_secs(
        timeout_seconds.saturating_add(EXEC_MARGIN_SECONDS),
    ));
    // `agent` turns off `http_status_as_error` and redirects, so a non-200
    // (including a redirect) is a response we can read, not a transport error.
    // This request is a mutation: it is sent exactly once, never retried.
    let response = agent
        .post(&url)
        .header("X-API-Key", key)
        .header("Accept", "application/json")
        .header("Content-Type", "application/json")
        .send(body)
        .map_err(|e| format!("host {}: instabox exec request failed: {e}", host.name))?;
    let status = response.status().as_u16();
    if status != 200 {
        return Err(exec_status_error(host, key, status, response));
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

/// Build an error from the documented non-200 envelope
/// `{"error":{"code":"...","message":"..."}}`.
///
/// Only those two sanitized strings are ever copied into the error. A body
/// that is oversized, is not UTF-8, is not JSON, or has another shape is not
/// echoed: the HTTP status is all the caller sees from it.
fn exec_status_error(
    host: &HostConfig,
    key: &str,
    status: u16,
    response: ureq::http::Response<ureq::Body>,
) -> String {
    let prefix = format!("host {}: instabox exec returned HTTP {status}", host.name);
    let mut bytes = Vec::new();
    let read = response
        .into_body()
        .as_reader()
        .take(MAX_EXEC_ERROR_BODY_BYTES + 1)
        .read_to_end(&mut bytes);
    if read.is_err() || bytes.len() as u64 > MAX_EXEC_ERROR_BODY_BYTES {
        return prefix;
    }
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return prefix;
    };
    let Some((code, message)) = decode_error_envelope(text) else {
        return prefix;
    };
    let code = sanitize_error_field(&code, key, MAX_ERROR_CODE_CHARS);
    let message = sanitize_error_field(&message, key, MAX_ERROR_MESSAGE_CHARS);
    match (code.is_empty(), message.is_empty()) {
        (false, false) => format!("{prefix}: {code}: {message}"),
        (false, true) => format!("{prefix}: {code}"),
        (true, false) => format!("{prefix}: {message}"),
        (true, true) => prefix,
    }
}

/// Extract the official nested error envelope. Unknown fields are ignored and
/// non-string code/message values are treated as absent.
fn decode_error_envelope(text: &str) -> Option<(String, String)> {
    let value: Value = serde_json::from_str(text).ok()?;
    let error = value.get("error")?.as_object()?;
    let code = error.get("code").and_then(Value::as_str).unwrap_or("");
    let message = error.get("message").and_then(Value::as_str).unwrap_or("");
    if code.is_empty() && message.is_empty() {
        return None;
    }
    Some((code.to_string(), message.to_string()))
}

/// Sanitize an already-captured error string before it is written to the
/// service log. API non-200 details are normally sanitized by
/// `exec_status_error`, but a transport error or a test double can still carry
/// control characters or the process credential; every log path uses this
/// helper so neither reaches the journal. The bound is deliberately larger
/// than one envelope field because the message may already include a host
/// prefix and status code.
pub(crate) fn sanitize_log_detail(host: &HostConfig, text: &str) -> String {
    let key = api_key(host).unwrap_or_default();
    // Bound the input as well as the output: a transport error from a test
    // double or a future API layer must not make this path allocate the whole
    // message just to truncate it afterwards.
    let limited: String = text.chars().take(MAX_ERROR_MESSAGE_CHARS * 4).collect();
    sanitize_error_field(&limited, &key, MAX_ERROR_MESSAGE_CHARS * 2)
}

/// Make one untrusted envelope field safe to print in a log line.
///
/// Terminal escape sequences are dropped, other control and bidi/format
/// characters become spaces, the known API key and common credential shapes
/// are redacted, whitespace is collapsed, and the result is truncated.
fn sanitize_error_field(raw: &str, key: &str, max_chars: usize) -> String {
    let mut cleaned = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\u{1b}' {
            skip_escape_sequence(&mut chars);
            cleaned.push(' ');
        } else if ch.is_control() || ch == '\u{2028}' || ch == '\u{2029}' || is_invisible_format(ch)
        {
            cleaned.push(' ');
        } else {
            cleaned.push(ch);
        }
    }
    // Redact the known key before inserting any `[redacted]` markers, so a
    // short key that happens to occur inside a marker cannot mangle them.
    let mut text = if key.is_empty() {
        cleaned
    } else {
        cleaned.replace(key, "[redacted]")
    };
    text = redact_credentials(&text);
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_chars(&text, max_chars)
}

fn skip_escape_sequence(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    match chars.peek().copied() {
        // CSI: parameter/intermediate bytes followed by one final byte.
        Some('[') => {
            chars.next();
            for ch in chars.by_ref() {
                if ('\u{40}'..='\u{7e}').contains(&ch) {
                    break;
                }
            }
        }
        // OSC, DCS, SOS, PM, APC: skip to BEL or ST (ESC '\').
        Some(']') | Some('P') | Some('^') | Some('_') => {
            chars.next();
            let mut previous = '\0';
            for ch in chars.by_ref() {
                if ch == '\u{7}' || (previous == '\u{1b}' && ch == '\\') {
                    break;
                }
                previous = ch;
            }
        }
        // Any other two-byte escape.
        Some(_) => {
            chars.next();
        }
        None => {}
    }
}

fn is_invisible_format(ch: char) -> bool {
    matches!(
        ch,
        '\u{061c}'
            | '\u{200b}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{206f}'
            | '\u{feff}'
    )
}

/// Redact values that look like credentials even when they are not the key
/// this process knows. The redaction is deliberately shape-based: a keyword
/// must be followed by `:` or `=`, or the scheme must be Bearer/Basic.
fn redact_credentials(text: &str) -> String {
    fn credential_name(name: &str) -> bool {
        matches!(
            name,
            "authorization"
                | "proxy-authorization"
                | "x-api-key"
                | "api-key"
                | "api_key"
                | "apikey"
                | "access-token"
                | "access_token"
                | "token"
                | "secret"
                | "password"
                | "passwd"
        )
    }
    fn trim_value(word: &str) -> &str {
        word.trim_matches(|ch: char| "()[]{}<>,;\"'`".contains(ch))
    }
    fn punctuation_start(word: &str) -> &str {
        let end = word
            .find(|ch: char| !"()[]{}<>,;\"'`".contains(ch))
            .unwrap_or(word.len());
        &word[..end]
    }

    let mut output: Vec<String> = Vec::new();
    let mut redact_next = false;
    for word in text.split_whitespace() {
        let lower = word.to_ascii_lowercase();
        let bare = trim_value(&lower);
        if redact_next {
            redact_next = false;
            if trim_value(word).chars().count() >= 8 {
                output.push(format!("{}[redacted]", punctuation_start(word)));
                continue;
            }
        }
        if let Some(separator) = word.find([':', '=']) {
            let name = trim_value(&lower[..separator]);
            let value = trim_value(&word[separator + 1..]);
            if credential_name(name) {
                if value.chars().count() >= 8 {
                    output.push(format!(
                        "{}{}[redacted]",
                        &word[..separator + 1],
                        punctuation_start(&word[separator + 1..])
                    ));
                } else {
                    // A separator with nothing after it puts the value in the
                    // next word; a short inline value is left alone.
                    redact_next = value.is_empty();
                    output.push(word.to_string());
                }
                continue;
            }
        }
        if bare == "bearer" || bare == "basic" {
            output.push(word.to_string());
            redact_next = true;
            continue;
        }
        output.push(word.to_string());
    }
    output.join(" ")
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut truncated: String = text.chars().take(max_chars).collect();
    truncated.push_str("...");
    truncated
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

    fn host() -> HostConfig {
        HostConfig {
            name: "s1".into(),
            ssh: "instabox-s1".into(),
            cli: "/opt/gha-runner-tui/bin/gha-runner-tui".into(),
            config: "/etc/gha-runner-tui/config.yaml".into(),
            timeout_seconds: 20,
            instabox_machine_id: Some("m_s1".into()),
            instabox_api_key_env: Some("S1_KEY".into()),
        }
    }

    #[derive(Clone, Debug)]
    struct RecordedRequest {
        method: String,
        path: String,
        headers: String,
        body: String,
    }

    /// A one-route HTTP server local to these tests; the shared integration
    /// helper is outside this file's ownership, so api.rs carries its own.
    struct MockServer {
        base: String,
        requests: std::sync::Arc<std::sync::Mutex<Vec<RecordedRequest>>>,
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl MockServer {
        fn start(status: &str, response_body: &str) -> Self {
            use std::io::Write as _;
            use std::net::TcpListener;
            use std::sync::atomic::{AtomicBool, Ordering};
            use std::sync::{Arc, Mutex};
            use std::time::Duration;

            let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
            let addr = listener.local_addr().unwrap();
            listener.set_nonblocking(true).unwrap();
            let requests = Arc::new(Mutex::new(Vec::new()));
            let stop = Arc::new(AtomicBool::new(false));
            let status = status.to_string();
            let response_body = response_body.to_string();
            let seen = Arc::clone(&requests);
            let stopped = Arc::clone(&stop);
            let handle = std::thread::spawn(move || {
                while !stopped.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                            if let Some(request) = read_request(&mut stream) {
                                seen.lock().unwrap().push(request);
                            }
                            let response = format!(
                                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n\
                                 Content-Length: {}\r\nConnection: close\r\n\r\n{}",
                                response_body.len(),
                                response_body
                            );
                            let _ = stream.write_all(response.as_bytes());
                            let _ = stream.flush();
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(2));
                        }
                        Err(_) => break,
                    }
                }
            });
            Self {
                base: format!("http://{addr}"),
                requests,
                stop,
                handle: Some(handle),
            }
        }
    }

    impl Drop for MockServer {
        fn drop(&mut self) {
            use std::sync::atomic::Ordering;
            self.stop.store(true, Ordering::SeqCst);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    fn read_request(stream: &mut std::net::TcpStream) -> Option<RecordedRequest> {
        use std::io::Read as _;

        fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
            haystack.windows(needle.len()).position(|w| w == needle)
        }

        let mut buffer = Vec::new();
        let mut chunk = [0u8; 8192];
        let header_end = loop {
            if let Some(position) = find(&buffer, b"\r\n\r\n") {
                break position + 4;
            }
            let read = stream.read(&mut chunk).ok()?;
            if read == 0 {
                return None;
            }
            buffer.extend_from_slice(&chunk[..read]);
        };
        let headers = String::from_utf8_lossy(&buffer[..header_end]).into_owned();
        let mut lines = headers.split("\r\n");
        let request_line = lines.next()?;
        let mut parts = request_line.split_whitespace();
        let method = parts.next()?.to_string();
        let path = parts.next()?.to_string();
        let content_length = lines
            .filter_map(|line| {
                let (name, value) = line.split_once(':')?;
                if name.trim().eq_ignore_ascii_case("content-length") {
                    value.trim().parse::<usize>().ok()
                } else {
                    None
                }
            })
            .next()
            .unwrap_or(0);
        while buffer.len() < header_end + content_length {
            let read = stream.read(&mut chunk).ok()?;
            if read == 0 {
                break;
            }
            buffer.extend_from_slice(&chunk[..read]);
        }
        let body_end = (header_end + content_length).min(buffer.len());
        Some(RecordedRequest {
            method,
            path,
            headers,
            body: String::from_utf8_lossy(&buffer[header_end..body_end]).into_owned(),
        })
    }

    #[test]
    fn stdin_is_serialized_only_by_the_wrapper() {
        let server = MockServer::start("200 OK", &reply(false, false, 0));
        let host = host();
        assert_eq!(
            exec(&host, &server.base, "test-key", "status", 20)
                .unwrap()
                .exit_code,
            0
        );
        assert_eq!(
            exec_with_stdin(&host, &server.base, "test-key", "apply -f -", "hello π", 20,)
                .unwrap()
                .exit_code,
            0
        );

        let requests = server.requests.lock().unwrap().clone();
        assert_eq!(requests.len(), 2);
        for request in &requests {
            assert_eq!(request.method, "POST");
            assert_eq!(request.path, "/v1/machines/m_s1/exec");
            assert!(
                request
                    .headers
                    .lines()
                    .any(|line| line.eq_ignore_ascii_case("X-API-Key: test-key")),
                "{}",
                request.headers
            );
        }

        let plain: Value = serde_json::from_str(&requests[0].body).unwrap();
        assert_eq!(plain["cmd"], "status");
        assert_eq!(plain["timeoutSeconds"], 20);
        assert_eq!(plain["noHistory"], true);
        assert!(
            plain.get("stdin").is_none(),
            "the original exec must not grow a stdin field: {}",
            requests[0].body
        );

        let wrapped: Value = serde_json::from_str(&requests[1].body).unwrap();
        assert_eq!(wrapped["cmd"], "apply -f -");
        assert_eq!(wrapped["noHistory"], true);
        assert_eq!(wrapped["stdin"], "hello π");
    }

    #[test]
    fn a_100k_multibyte_stdin_is_sent_verbatim() {
        // 34,000 three-byte characters is just over 100 KiB of UTF-8.
        let stdin = "€".repeat(34_000);
        assert!((100_000..MAX_EXEC_STDIN_BYTES).contains(&stdin.len()));
        let server = MockServer::start("200 OK", &reply(false, false, 0));
        exec_with_stdin(
            &host(),
            &server.base,
            "test-key",
            "apply --config /etc/x.yaml -f - --json",
            &stdin,
            30,
        )
        .unwrap();

        let requests = server.requests.lock().unwrap().clone();
        assert_eq!(requests.len(), 1);
        let body: Value = serde_json::from_str(&requests[0].body).unwrap();
        let sent = body["stdin"].as_str().expect("stdin string");
        assert_eq!(sent.len(), stdin.len(), "bytes, not characters");
        assert_eq!(sent, stdin);
        assert!(sent.contains('€'), "stdin must not be base64 encoded");
    }

    #[test]
    fn oversized_or_nul_inputs_are_rejected_before_the_network() {
        let host = host();
        // Port 9 is never contacted because every case below fails locally.
        let base = "http://127.0.0.1:9";

        let too_large = "x".repeat(MAX_EXEC_STDIN_BYTES + 1);
        let error = exec_with_stdin(&host, base, "key", "apply", &too_large, 20).unwrap_err();
        assert!(error.contains("1 MiB"), "{error}");
        assert!(error.contains(&too_large.len().to_string()), "{error}");

        // Three-byte characters make the byte check stricter than a char count.
        let multibyte = "€".repeat(MAX_EXEC_STDIN_BYTES / 3 + 1);
        assert!(multibyte.len() > MAX_EXEC_STDIN_BYTES);
        assert!(multibyte.chars().count() < MAX_EXEC_STDIN_BYTES);
        let error = exec_with_stdin(&host, base, "key", "apply", &multibyte, 20).unwrap_err();
        assert!(error.contains("1 MiB"), "{error}");

        let command = "x".repeat(MAX_EXEC_CMD_BYTES + 1);
        let error = exec(&host, base, "key", &command, 20).unwrap_err();
        assert!(error.contains("64 KiB"), "{error}");

        let error = exec(&host, base, "key", "echo \0 now", 20).unwrap_err();
        assert!(error.contains("NUL"), "{error}");
    }

    #[test]
    fn a_non_200_error_envelope_is_reported_with_sanitized_fields() {
        let secret = "sk-live-super-secret";
        let bearer = "abcdefghijkl\nnext";
        let error_body = serde_json::json!({
            "error": {
                "code": "bad_request\u{1b}[31m",
                "message": format!(
                    "stdin {secret} \u{1b}]8;;https://evil.example\u{7}hidden\
                     \u{1b}]8;;\u{7} Authorization: Bearer {bearer} \u{202e}tail"
                ),
            }
        })
        .to_string();
        let server = MockServer::start("400 Bad Request", &error_body);
        let error = exec_with_stdin(&host(), &server.base, secret, "apply", "x", 20).unwrap_err();

        assert!(error.contains("HTTP 400"), "{error}");
        assert!(error.contains("bad_request"), "{error}");
        assert!(error.contains("stdin"), "{error}");
        assert!(error.contains("hidden"), "{error}");
        assert!(!error.contains(secret), "api key leaked: {error}");
        assert!(!error.contains(bearer), "bearer value leaked: {error}");
        assert!(!error.contains('\u{1b}'), "escape survived: {error}");
        assert!(
            !error.contains('\u{202e}'),
            "bidi control survived: {error}"
        );
        assert!(!error.contains('\n') && !error.contains('\r'), "{error}");
        assert!(
            !error.contains("evil.example"),
            "OSC payload survived: {error}"
        );
        assert!(
            !error.contains("\"code\"") && !error.contains("\"message\""),
            "raw error envelope leaked: {error}"
        );
        assert!(
            !error.contains("instabox exec request failed"),
            "HTTP status was mapped to a transport error: {error}"
        );
        assert_eq!(server.requests.lock().unwrap().len(), 1);
    }

    #[test]
    fn malformed_and_oversized_error_bodies_have_no_raw_fallback() {
        let secret = "sk-live-raw-secret";
        let server = MockServer::start(
            "500 Internal Server Error",
            &format!("<html>token={secret}</html>"),
        );
        let error = exec(&host(), &server.base, secret, "status", 20).unwrap_err();
        assert!(error.contains("HTTP 500"), "{error}");
        assert!(!error.contains("html"), "raw body leaked: {error}");
        assert!(!error.contains(secret), "raw secret leaked: {error}");

        let body = format!(
            r#"{{"error":{{"code":"too_big","message":"{}"}}}}"#,
            "x".repeat(MAX_EXEC_ERROR_BODY_BYTES as usize)
        );
        let server = MockServer::start("400 Bad Request", &body);
        let error = exec(&host(), &server.base, "key", "status", 20).unwrap_err();
        assert_eq!(error, "host s1: instabox exec returned HTTP 400");
    }

    #[test]
    fn redirects_are_not_followed_and_the_post_is_not_retried() {
        let server = MockServer::start("302 Found", "");
        let error =
            exec_with_stdin(&host(), &server.base, "test-key", "apply", "bundle", 20).unwrap_err();
        assert!(error.contains("HTTP 302"), "{error}");
        assert_eq!(
            server.requests.lock().unwrap().len(),
            1,
            "the mutation must be sent exactly once"
        );
    }

    #[test]
    fn sanitizes_escape_sequences_and_credentials() {
        let secret = "sk-live-super-secret";
        let bearer = "abcdefghijkl\nnext";
        let raw = format!(
            "{secret}\n\u{1b}[8mhidden\u{1b}[0m\t\u{202e}rtl \
             Authorization: Bearer {bearer}"
        );
        let clean = sanitize_error_field(&raw, secret, 500);
        assert!(!clean.contains(secret), "{clean}");
        assert!(!clean.contains(bearer), "{clean}");
        assert!(!clean.contains('\u{1b}'), "{clean}");
        assert!(!clean.contains('\u{202e}'), "{clean}");
        assert!(!clean.contains('\n') && !clean.contains('\t'), "{clean}");
        assert!(clean.contains("[redacted]"), "{clean}");
        assert!(clean.contains("hidden") && clean.contains("rtl"), "{clean}");

        let truncated = sanitize_error_field(&"é".repeat(100), "key", 10);
        assert!(truncated.chars().count() <= 13, "{truncated}");
    }
}
