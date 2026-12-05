//! Run a renderer as a child process with a deadline and bounded log capture.
//!
//! The child gets no stdin, its own process group on Unix (so a timeout also stops
//! helpers it spawned, such as ffmpeg), and only the last [`LOG_TAIL_BYTES`] of each
//! output stream are kept. Lines starting with [`MARKER`] are collected separately so
//! the bridge's own Blender setup code can report the scene frame rate and size.

use std::{
    ffi::OsString,
    io::{self, Read},
    path::PathBuf,
    process::{Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use serde::Serialize;

/// Bytes of stdout and of stderr kept for the result.
pub const LOG_TAIL_BYTES: usize = 16 * 1024;
/// Prefix of the machine-readable lines the bridge's injected code prints.
pub const MARKER: &str = "ANIMATHIO_BRIDGE ";
/// Marker lines kept per run.
const MAX_MARKERS: usize = 32;
/// Longest marker line kept; longer lines are dropped.
const MAX_MARKER_LINE: usize = 1024;
/// How long to wait for the output pipes to close after the child exits.
const PIPE_GRACE: Duration = Duration::from_secs(5);

/// One renderer invocation.
#[derive(Clone, Debug)]
pub struct RunSpec {
    /// Program to run (a path, or a name looked up on `PATH`).
    pub program: PathBuf,
    /// Arguments, passed without a shell.
    pub args: Vec<OsString>,
    /// Working directory.
    pub cwd: Option<PathBuf>,
    /// Wall-clock limit; the process group is killed when it passes.
    pub timeout: Duration,
}

/// What a run did.
#[derive(Clone, Debug, Serialize)]
pub struct RunOutput {
    /// Exit code, when the process exited normally.
    pub exit_code: Option<i32>,
    /// Whether it exited with status zero before the deadline.
    pub success: bool,
    /// Whether the deadline killed it.
    pub timed_out: bool,
    /// Wall-clock duration in milliseconds.
    pub duration_ms: u64,
    /// Last bytes of stdout (lossy UTF-8; untrusted renderer output).
    pub stdout_tail: String,
    /// Last bytes of stderr (lossy UTF-8; untrusted renderer output).
    pub stderr_tail: String,
    /// Marker lines (without the prefix), in output order.
    #[serde(skip)]
    pub markers: Vec<String>,
}

/// Run `spec` to completion or until its deadline.
pub fn run(spec: &RunSpec) -> io::Result<RunOutput> {
    let mut command = Command::new(&spec.program);
    command
        .args(&spec.args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(cwd) = &spec.cwd {
        command.current_dir(cwd);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let started = Instant::now();
    let mut child = command.spawn().map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("could not start {}: {error}", spec.program.display()),
        )
    })?;
    let (tx, rx) = mpsc::channel();
    let stdout = child
        .stdout
        .take()
        .map(|pipe| reader(pipe, true, tx.clone()));
    let stderr = child.stderr.take().map(|pipe| reader(pipe, false, tx));

    let deadline = started + spec.timeout;
    let mut timed_out = false;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            timed_out = true;
            kill(&mut child);
            break child.wait()?;
        }
        thread::sleep(Duration::from_millis(25));
    };

    // A helper that outlived the child may still hold a pipe open; never wait on it forever.
    let mut out = (String::new(), String::new(), Vec::new());
    let expected = usize::from(stdout.is_some()) + usize::from(stderr.is_some());
    let grace = Instant::now() + PIPE_GRACE;
    for _ in 0..expected {
        let left = grace.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok(Captured {
                stdout: true,
                tail,
                markers,
            }) => {
                out.0 = tail;
                out.2 = markers;
            }
            Ok(Captured { tail, .. }) => out.1 = tail,
            Err(_) => break,
        }
    }
    Ok(RunOutput {
        exit_code: status.code(),
        success: status.success() && !timed_out,
        timed_out,
        duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        stdout_tail: out.0,
        stderr_tail: out.1,
        markers: out.2,
    })
}

struct Captured {
    stdout: bool,
    tail: String,
    markers: Vec<String>,
}

fn reader(
    mut pipe: impl Read + Send + 'static,
    stdout: bool,
    tx: mpsc::Sender<Captured>,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let mut tail = Vec::new();
        let mut line = Vec::new();
        let mut line_overflow = false;
        let mut markers = Vec::new();
        let mut chunk = [0u8; 8192];
        loop {
            let n = match pipe.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            tail.extend_from_slice(&chunk[..n]);
            if tail.len() > 2 * LOG_TAIL_BYTES {
                tail.drain(..tail.len() - LOG_TAIL_BYTES);
            }
            for &byte in &chunk[..n] {
                if byte == b'\n' {
                    if !line_overflow {
                        push_marker(&line, &mut markers);
                    }
                    line.clear();
                    line_overflow = false;
                } else if line.len() < MAX_MARKER_LINE {
                    line.push(byte);
                } else {
                    line_overflow = true;
                }
            }
        }
        if !line_overflow {
            push_marker(&line, &mut markers);
        }
        if tail.len() > LOG_TAIL_BYTES {
            tail.drain(..tail.len() - LOG_TAIL_BYTES);
        }
        let _ = tx.send(Captured {
            stdout,
            tail: String::from_utf8_lossy(&tail).into_owned(),
            markers,
        });
    })
}

fn push_marker(line: &[u8], markers: &mut Vec<String>) {
    let line = String::from_utf8_lossy(line);
    if let Some(rest) = line.trim_end_matches('\r').strip_prefix(MARKER)
        && markers.len() < MAX_MARKERS
    {
        markers.push(rest.to_owned());
    }
}

fn kill(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        use rustix::process::{Pid, Signal, kill_process_group};
        if let Some(pid) = i32::try_from(child.id()).ok().and_then(Pid::from_raw) {
            let _ = kill_process_group(pid, Signal::KILL);
        }
    }
    let _ = child.kill();
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn sh(script: &str, timeout: Duration) -> RunOutput {
        run(&RunSpec {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), script.into()],
            cwd: None,
            timeout,
        })
        .unwrap()
    }

    #[test]
    fn captures_tail_and_markers() {
        let out = sh(
            "echo hello; echo 'ANIMATHIO_BRIDGE fps=24/1.0'; echo oops >&2; exit 3",
            Duration::from_secs(10),
        );
        assert_eq!(out.exit_code, Some(3));
        assert!(!out.success);
        assert!(out.stdout_tail.contains("hello"));
        assert!(out.stderr_tail.contains("oops"));
        assert_eq!(out.markers, vec!["fps=24/1.0"]);
    }

    #[test]
    fn keeps_only_the_tail() {
        let out = sh(
            "head -c 200000 /dev/zero | tr '\\0' a; echo END",
            Duration::from_secs(10),
        );
        assert!(out.success);
        assert!(out.stdout_tail.len() <= LOG_TAIL_BYTES);
        assert!(out.stdout_tail.ends_with("END\n"));
    }

    #[test]
    fn timeout_kills_the_process_group() {
        let started = Instant::now();
        // The background sleep keeps the pipes open; killing the group closes them.
        let out = sh("sleep 30 & sleep 30", Duration::from_millis(300));
        assert!(out.timed_out);
        assert!(!out.success);
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn missing_program_is_an_error() {
        let error = run(&RunSpec {
            program: "/nonexistent/blender".into(),
            args: Vec::new(),
            cwd: None,
            timeout: Duration::from_secs(1),
        })
        .unwrap_err();
        assert!(error.to_string().contains("could not start"));
    }
}
