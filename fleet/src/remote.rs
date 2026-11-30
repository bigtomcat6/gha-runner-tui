//! Running the node CLI over SSH.

use std::fs::OpenOptions;
use std::io::{self, ErrorKind, Read, Write};
use std::ops::Deref;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::config::HostConfig;

pub const CONNECT_TIMEOUT_SECONDS: u64 = 10;

/// OpenSSH uses 255 for its own failures, and also forwards a remote command
/// that itself exited 255. The status alone therefore cannot prove that the
/// remote command did not run.
pub const SSH_CLIENT_FAILURE_EXIT_CODE: i32 = 255;

static SSH_CLIENT_LOG_SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone)]
pub struct RawReply {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// The diagnostics of a failed ssh invocation, with the two records kept
/// distinct.
///
/// `text` is for humans: OpenSSH's own log (captured with `ssh -E`) followed by
/// the remote command's stderr, which ssh forwards unchanged.
///
/// `gateway_channel_rejection` is computed only from the local `-E` log, and
/// only when both the remote stdout and stderr are empty. A remote command can
/// print anything to its own stderr, including a fake channel refusal, so
/// remote text never sets this flag.
#[derive(Debug, Clone)]
pub struct SshFailure {
    text: String,
    gateway_channel_rejection: bool,
}

impl SshFailure {
    fn from_ssh(client_log: &str, remote_stderr: &str, stdout_empty: bool) -> Self {
        let gateway_channel_rejection = stdout_empty
            && remote_stderr.is_empty()
            && gateway_channel_refusal_in_client_log(client_log);
        let mut text = String::with_capacity(client_log.len() + remote_stderr.len() + 1);
        text.push_str(client_log);
        if !remote_stderr.is_empty() {
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str(remote_stderr);
        }
        Self {
            text,
            gateway_channel_rejection,
        }
    }
}

impl Deref for SshFailure {
    type Target = str;

    fn deref(&self) -> &str {
        &self.text
    }
}

/// Unit tests in `commands` build a failure directly from what they want the
/// ssh client to have logged; production code always goes through
/// `SshFailure::from_ssh` so untrusted remote text cannot reach the flag.
#[cfg(test)]
impl From<&str> for SshFailure {
    fn from(value: &str) -> Self {
        Self {
            text: value.to_string(),
            gateway_channel_rejection: gateway_channel_refusal_in_client_log(value),
        }
    }
}

#[derive(Debug, Clone)]
pub enum RemoteError {
    /// `ssh` could not be started locally; no remote command was dispatched.
    Spawn(String),
    Timeout {
        seconds: u64,
        stderr: String,
    },
    Signal(Option<i32>),
    /// The node's stdout could not be decoded or was not valid UTF-8.
    InvalidOutput(String),
    /// ssh itself exited 255. ssh reports a remote command that exited 255 the
    /// same way, so the status alone cannot prove that the command never
    /// started. Only a channel refusal recorded in ssh's own `-E` log, with
    /// empty remote stdout and stderr, is treated as a gateway refusal.
    SshClientFailure {
        stderr: SshFailure,
    },
    /// Waiting for or communicating with the local ssh process failed.
    Wait(String),
}

/// Single-quote an argv element for the remote POSIX shell.
pub fn shell_quote(arg: &str) -> String {
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('\'');
    for c in arg.chars() {
        if c == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(c);
        }
    }
    out.push('\'');
    out
}

pub fn execute(
    host: &HostConfig,
    remote_args: &[String],
    stdin: Option<&str>,
) -> Result<RawReply, RemoteError> {
    let mut words = vec!["sudo".to_string(), "-n".to_string(), shell_quote(&host.cli)];
    words.extend(remote_args.iter().map(|arg| shell_quote(arg)));
    execute_ssh(&host.ssh, &words, stdin, host.timeout_seconds)
}

/// Run a fixed remote program without sudo. The center wrapper uses this; no
/// path or flag comes from a submission.
pub fn execute_program(
    target: &str,
    program: &str,
    args: &[String],
    stdin: Option<&str>,
    timeout_seconds: u64,
) -> Result<RawReply, RemoteError> {
    let mut words = vec![shell_quote(program)];
    words.extend(args.iter().map(|arg| shell_quote(arg)));
    execute_ssh(target, &words, stdin, timeout_seconds)
}

fn execute_ssh(
    target: &str,
    remote_argv: &[String],
    stdin: Option<&str>,
    timeout_seconds: u64,
) -> Result<RawReply, RemoteError> {
    let client_log = SshClientLog::create()
        .map_err(|e| RemoteError::Spawn(format!("create ssh client log: {e}")))?;
    let mut command = Command::new("ssh");
    command
        // Keep OpenSSH's own diagnostics away from the remote command's
        // stderr, which ssh otherwise forwards to the same pipe.
        .arg("-E")
        .arg(client_log.path())
        // Keep the stock refusal record without peer-controlled debug text.
        .args(["-o", "LogLevel=INFO"])
        // Keep channel 0 for this command's session, not forwarding or mux.
        .args(["-o", "ClearAllForwardings=yes", "-S", "none"])
        .arg("-o")
        .arg("BatchMode=yes")
        .arg("-o")
        .arg(format!("ConnectTimeout={CONNECT_TIMEOUT_SECONDS}"))
        .arg("--")
        .arg(target);
    for word in remote_argv {
        command.arg(word);
    }
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let deadline = Instant::now() + Duration::from_secs(timeout_seconds);
    let mut child = command
        .spawn()
        .map_err(|e| RemoteError::Spawn(format!("spawn ssh: {e}")))?;
    let mut stdout_bytes = Vec::new();
    let mut stderr_bytes = Vec::new();
    let status = exchange(
        &mut child,
        stdin.unwrap_or_default().as_bytes(),
        deadline,
        &mut stdout_bytes,
        &mut stderr_bytes,
    );
    if !matches!(status, Ok(Some(_))) {
        // The pipes are already closed. Only signal our direct child, and
        // don't extend the deadline waiting for the OS to reap it.
        let _ = child.kill();
        if matches!(child.try_wait(), Ok(None)) {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
    }
    let stderr_text = String::from_utf8_lossy(&stderr_bytes).into_owned();
    let Some(status) =
        status.map_err(|e| RemoteError::Wait(format!("communicate with ssh: {e}")))?
    else {
        return Err(RemoteError::Timeout {
            seconds: timeout_seconds,
            stderr: stderr_text,
        });
    };
    let Some(exit_code) = status.code() else {
        return Err(RemoteError::Signal(status.signal()));
    };
    if exit_code == SSH_CLIENT_FAILURE_EXIT_CODE {
        let client_log_text = client_log.read_lossy();
        return Err(RemoteError::SshClientFailure {
            stderr: SshFailure::from_ssh(&client_log_text, &stderr_text, stdout_bytes.is_empty()),
        });
    }
    let stdout_text = match String::from_utf8(stdout_bytes) {
        Ok(text) => text,
        Err(_) => {
            return Err(RemoteError::InvalidOutput(
                "node stdout is not valid UTF-8".to_string(),
            ))
        }
    };

    Ok(RawReply {
        exit_code,
        stdout: stdout_text,
        stderr: stderr_text,
    })
}

/// A per-invocation file for OpenSSH's `-E` log.
///
/// The file is created with `create_new` before ssh starts, so a stale or
/// attacker-planted path can never be followed. OpenSSH appends its own
/// diagnostics here; the remote command's stderr keeps using the pipe.
struct SshClientLog {
    path: PathBuf,
}

impl SshClientLog {
    fn create() -> io::Result<Self> {
        loop {
            let sequence = SSH_CLIENT_LOG_SEQUENCE.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "gha-fleet-ssh-log-{}-{sequence}.log",
                std::process::id()
            ));
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)
            {
                Ok(file) => {
                    drop(file);
                    return Ok(Self { path });
                }
                Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn read_lossy(&self) -> String {
        std::fs::read(&self.path)
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .unwrap_or_default()
    }
}

impl Drop for SshClientLog {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Own all pipe ends here so they close on timeout, even if an SSH descendant
/// keeps the other ends open after the direct child exits.
fn exchange(
    child: &mut Child,
    mut input: &[u8],
    deadline: Instant,
    stdout: &mut Vec<u8>,
    stderr: &mut Vec<u8>,
) -> io::Result<Option<ExitStatus>> {
    let mut stdin_pipe = child.stdin.take().filter(|_| !input.is_empty());
    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    for fd in [
        pipe_fd(&stdin_pipe),
        pipe_fd(&stdout_pipe),
        pipe_fd(&stderr_pipe),
    ] {
        if fd >= 0 {
            set_nonblocking(fd)?;
        }
    }

    let mut status = None;
    let mut buffer = [0; 16 * 1024];
    while Instant::now() < deadline {
        if status.is_none() {
            status = child.try_wait()?;
        }
        if stdin_pipe.is_none()
            && stdout_pipe.is_none()
            && stderr_pipe.is_none()
            && status.is_some()
        {
            return Ok(status);
        }

        let mut fds = [
            libc::pollfd {
                fd: pipe_fd(&stdin_pipe),
                events: libc::POLLOUT,
                revents: 0,
            },
            libc::pollfd {
                fd: pipe_fd(&stdout_pipe),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: pipe_fd(&stderr_pipe),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // Wake periodically to check the child even if no fd becomes ready.
        let remaining = deadline.saturating_duration_since(Instant::now());
        let wait_ms = remaining.as_millis().clamp(1, 10) as libc::c_int;
        // SAFETY: poll receives a live array of exactly fds.len() entries.
        if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, wait_ms) } < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        if Instant::now() >= deadline {
            break;
        }
        if let Some(pipe) = stdin_pipe.as_mut().filter(|_| fds[0].revents != 0) {
            match pipe.write(&input[..input.len().min(buffer.len())]) {
                Ok(0) => stdin_pipe = None,
                Ok(n) => {
                    input = &input[n..];
                    if input.is_empty() {
                        stdin_pipe = None;
                    }
                }
                // The node can reject before reading all input. Keep its reply.
                Err(e) if e.kind() == ErrorKind::BrokenPipe => stdin_pipe = None,
                Err(e) if retry_io(&e) => (),
                Err(e) => return Err(e),
            }
        }
        if fds[1].revents != 0 {
            read_pipe(&mut stdout_pipe, stdout, &mut buffer)?;
        }
        if fds[2].revents != 0 {
            read_pipe(&mut stderr_pipe, stderr, &mut buffer)?;
        }
    }
    Ok(None)
}

fn pipe_fd(pipe: &Option<impl AsRawFd>) -> libc::c_int {
    pipe.as_ref().map_or(-1, AsRawFd::as_raw_fd)
}

fn set_nonblocking(fd: libc::c_int) -> io::Result<()> {
    // SAFETY: fd is a live parent-owned pipe end; these commands take no
    // pointer arguments and only change the flags on that end.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags < 0 || libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

fn retry_io(error: &io::Error) -> bool {
    matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted)
}

fn read_pipe(
    pipe: &mut Option<impl Read>,
    output: &mut Vec<u8>,
    buffer: &mut [u8],
) -> io::Result<()> {
    if let Some(reader) = pipe {
        match reader.read(buffer) {
            Ok(0) => *pipe = None,
            Ok(n) => output.extend_from_slice(&buffer[..n]),
            Err(e) if retry_io(&e) => (),
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

pub fn stderr_tail(stderr: &str) -> Option<String> {
    stderr
        .lines()
        .map(str::trim)
        .rfind(|line| {
            !line.is_empty() && !line.starts_with("debug1:") && !line.starts_with("OpenSSH_")
        })
        .map(|line| line.chars().take(300).collect())
}

/// The instabox gateway refuses to open an SSH channel for a machine that is
/// sleeping or cooling down:
///
/// ```text
/// channel 0: open failed: administratively prohibited: ... cooling it down ...
/// ```
///
/// That refusal happens before the remote command is dispatched, so unlike a
/// generic ssh exit 255 it proves the command never ran. It is the one 255
/// case the centre may report as `unreachable` instead of `unknown`.
///
/// Only OpenSSH's own log, captured separately with `-E`, is inspected. The
/// remote command's stderr shares ssh's stderr pipe and can imitate this text,
/// and a non-empty remote stdout proves the command ran, so neither can make
/// this return true.
///
/// A refusal reported by a `ProxyJump`/`ProxyCommand` child can bypass the
/// direct client's `-E` log, so those failures stay `unknown`.
pub fn is_gateway_channel_rejection(failure: &SshFailure) -> bool {
    failure.gateway_channel_rejection
}

fn gateway_channel_refusal_in_client_log(client_log: &str) -> bool {
    for line in client_log.lines() {
        if let Some(reason) = line.strip_prefix("channel 0: open failed: ") {
            return reason == "administratively prohibited"
                || reason.starts_with("administratively prohibited: ");
        }
        // OpenSSH can log multiline peer text. Don't treat a continuation
        // of a disconnect, negotiation error, or LogVerbose-tagged log as proof.
        if line.starts_with("Received disconnect from ")
            || line.starts_with("Unable to negotiate with ")
            || line.starts_with("debug")
            || line.contains("():")
        {
            break;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::{
        gateway_channel_refusal_in_client_log, is_gateway_channel_rejection, shell_quote,
        SshFailure,
    };

    #[test]
    fn quotes_plain_and_embedded_single_quotes() {
        assert_eq!(shell_quote("abc"), "'abc'");
        assert_eq!(shell_quote("a b"), "'a b'");
        assert_eq!(shell_quote("a'b"), "'a'\\''b'");
        assert_eq!(shell_quote("$(x)"), "'$(x)'");
    }

    #[test]
    fn gateway_channel_refusal_is_detected() {
        assert!(gateway_channel_refusal_in_client_log(
            "channel 0: open failed: administratively prohibited: cooling it down\r\n\
             Received disconnect from 192.0.2.1 port 22:11: closed\r\n"
        ));
        assert!(!gateway_channel_refusal_in_client_log(
            "channel 1: open failed: administratively prohibited: other channel\r\n"
        ));
        assert!(!gateway_channel_refusal_in_client_log(
            "channel 0: open failed: connect failed: administratively prohibited\r\n"
        ));
        assert!(!gateway_channel_refusal_in_client_log(
            "Received disconnect from 192.0.2.1 port 22:11: closed\r\n\
             channel 0: open failed: administratively prohibited\r\n"
        ));
        assert!(!gateway_channel_refusal_in_client_log(
            "open failed\nadministratively prohibited"
        ));
        assert!(!gateway_channel_refusal_in_client_log(
            "node: open failed for profile a"
        ));
        assert!(!gateway_channel_refusal_in_client_log(
            "node: administratively prohibited"
        ));
        assert!(!gateway_channel_refusal_in_client_log(
            "ssh: connect to host s1 port 22: Connection refused"
        ));
        assert!(!gateway_channel_refusal_in_client_log(""));
    }

    #[test]
    fn only_empty_remote_output_with_a_client_log_refusal_proves_no_execution() {
        let refusal = "channel 0: open failed: administratively prohibited: cooling it down\n";

        let proven = SshFailure::from_ssh(refusal, "", true);
        assert!(is_gateway_channel_rejection(&proven));

        // Remote stderr can mimic the client log, so it never proves refusal.
        let remote_imitation = SshFailure::from_ssh(
            refusal,
            "channel 0: open failed: administratively prohibited: fake\n",
            true,
        );
        assert!(!is_gateway_channel_rejection(&remote_imitation));

        // Remote stdout proves the command ran, even if the log contains a
        // refusal line.
        let with_stdout = SshFailure::from_ssh(refusal, "", false);
        assert!(!is_gateway_channel_rejection(&with_stdout));
    }
}
