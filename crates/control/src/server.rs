//! Local socket / named pipe transport with newline-delimited JSON-RPC 2.0.
//!
//! The socket is a Unix-domain socket in `$XDG_RUNTIME_DIR` on Unix and a
//! named pipe on Windows. A random token is written to a `0600` file next to
//! the socket; every request must carry it and it is compared in constant
//! time. Requests are capped at [`MAX_REQUEST_BYTES`].

use std::{
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use interprocess::local_socket::{
    Listener as LocalSocketListener, ListenerNonblockingMode, ListenerOptions, Name,
    Stream as LocalSocketStream,
    traits::{Listener as _, Stream as _},
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{Call, ControlHandler, token};

/// Maximum size of one incoming control request (16 MiB).
pub const MAX_REQUEST_BYTES: usize = 16 * 1024 * 1024;
/// Maximum size of one response line; renders can be several megabytes.
pub(crate) const MAX_RESPONSE_BYTES: usize = 64 * 1024 * 1024;

/// Filesystem anchor and token file for the control socket.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SocketSpec {
    /// Unix socket path (or, on Windows, the anchor used to place the token).
    pub path: PathBuf,
    /// Token file created next to the socket.
    pub token_file: PathBuf,
}

/// The well-known per-user socket location.
pub fn default_socket_spec() -> io::Result<SocketSpec> {
    let dir = runtime_dir()?;
    ensure_runtime_dir(&dir)?;
    Ok(SocketSpec {
        path: dir.join("animathio-control.sock"),
        token_file: dir.join("animathio-control.token"),
    })
}

/// A bound control server. `serve` runs the accept loop; `spawn` moves it onto
/// a dedicated thread.
pub struct ControlServer {
    spec: SocketSpec,
    listener: LocalSocketListener,
    token: String,
}

impl ControlServer {
    /// Bind the socket, claim the well-known path and write the token file.
    pub fn bind(spec: SocketSpec) -> io::Result<Self> {
        if let Some(parent) = spec.path.parent().filter(|p| !p.as_os_str().is_empty()) {
            ensure_runtime_dir(parent)?;
        }
        let token = token::generate()?;
        let listener = bind_listener(&spec.path)?;
        token::write_file(&spec.token_file, &token)?;
        Ok(Self {
            spec,
            listener,
            token,
        })
    }

    /// The socket path this server listens on.
    #[must_use]
    pub fn socket_path(&self) -> &Path {
        &self.spec.path
    }

    /// The token file path.
    #[must_use]
    pub fn token_file(&self) -> &Path {
        &self.spec.token_file
    }

    /// Serve connections until `shutdown` is set. The listener is nonblocking
    /// so shutdown is observed promptly between connections.
    pub fn serve<H: ControlHandler + Send + 'static>(
        &mut self,
        handler: H,
        shutdown: &Arc<AtomicBool>,
    ) -> io::Result<()> {
        self.listener
            .set_nonblocking(ListenerNonblockingMode::Accept)?;
        let handler = Arc::new(Mutex::new(handler));
        let mut clients: Vec<JoinHandle<()>> = Vec::new();
        while !shutdown.load(Ordering::Relaxed) {
            clients.retain(|client| !client.is_finished());
            match self.listener.accept() {
                Ok(stream) if clients.len() < 8 => {
                    // Windows named pipes cannot be polled this way: in
                    // `PIPE_NOWAIT` mode an empty `ReadFile` fails with
                    // `ERROR_NO_DATA`, which `interprocess` folds into EOF, so
                    // every idle connection would look closed. Windows
                    // connection threads therefore use blocking I/O and notice
                    // shutdown when their client disconnects.
                    #[cfg(not(windows))]
                    stream.set_nonblocking(true)?;
                    let handler = Arc::clone(&handler);
                    let shutdown = Arc::clone(shutdown);
                    let token = self.token.clone();
                    clients.push(thread::spawn(move || {
                        let mut stream = InterruptibleStream { stream, shutdown };
                        let result = (|| -> io::Result<()> {
                            let mut buffer = Vec::new();
                            while let Some(message) =
                                read_message(&mut stream, &mut buffer, MAX_REQUEST_BYTES)?
                            {
                                let response = respond_with(&token, &message, |call| {
                                    let reply = handler
                                        .lock()
                                        .map_err(|_| {
                                            crate::ControlError::Other(
                                                "control handler poisoned".into(),
                                            )
                                        })?
                                        .defer(call);
                                    reply()
                                });
                                stream.write_all(&response)?;
                                stream.write_all(b"\n")?;
                                stream.flush()?;
                            }
                            Ok(())
                        })();
                        if let Err(error) = result {
                            eprintln!("control connection: {error}");
                        }
                    }));
                }
                Ok(_) => eprintln!("control connection rejected: eight clients already connected"),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(error) => {
                    eprintln!("control accept: {error}");
                    thread::sleep(Duration::from_millis(10));
                }
            }
        }
        // Client I/O observes shutdown. Do not wait for application handlers:
        // the UI may already have stopped servicing their replies.
        Ok(())
    }

    /// Serve exactly one connection, blocking until it closes.
    pub fn serve_once<H: ControlHandler>(&mut self, handler: &mut H) -> io::Result<()> {
        let stream = self.listener.accept()?;
        self.serve_connection(stream, handler)
    }

    /// Move the server onto a dedicated thread and return its handle.
    pub fn spawn<H: ControlHandler + Send + 'static>(
        self,
        handler: H,
    ) -> io::Result<RunningServer> {
        let path = self.spec.path.clone();
        let token_file = self.spec.token_file.clone();
        let shutdown = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&shutdown);
        let handle = thread::Builder::new()
            .name("animathio-control".to_owned())
            .spawn(move || {
                let mut server = self;
                if let Err(error) = server.serve(handler, &flag) {
                    eprintln!("control server: {error}");
                }
            })?;
        Ok(RunningServer {
            handle: Some(handle),
            shutdown,
            path,
            token_file,
        })
    }

    fn serve_connection<H: ControlHandler>(
        &mut self,
        stream: LocalSocketStream,
        handler: &mut H,
    ) -> io::Result<()> {
        let mut stream = stream;
        let mut buffer = Vec::new();
        loop {
            let Some(message) = read_message(&mut stream, &mut buffer, MAX_REQUEST_BYTES)? else {
                return Ok(());
            };
            let response = respond(handler, &self.token, &message);
            stream.write_all(&response)?;
            stream.write_all(b"\n")?;
            stream.flush()?;
        }
    }
}

// Preserve partially received messages while polling shutdown on nonblocking I/O.
struct InterruptibleStream {
    stream: LocalSocketStream,
    shutdown: Arc<AtomicBool>,
}

impl InterruptibleStream {
    fn retry<T>(
        &mut self,
        mut operation: impl FnMut(&mut LocalSocketStream) -> io::Result<T>,
    ) -> io::Result<T> {
        loop {
            if self.shutdown.load(Ordering::Relaxed) {
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionAborted,
                    "control server shut down",
                ));
            }
            match operation(&mut self.stream) {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                result => return result,
            }
        }
    }
}
impl Read for InterruptibleStream {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.retry(|stream| stream.read(bytes))
    }
}
impl Write for InterruptibleStream {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.retry(|stream| stream.write(bytes))
    }
    fn flush(&mut self) -> io::Result<()> {
        self.retry(Write::flush)
    }
}

impl Drop for ControlServer {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.spec.token_file);
    }
}

/// Handle to a control server running on its own thread.
pub struct RunningServer {
    handle: Option<JoinHandle<()>>,
    shutdown: Arc<AtomicBool>,
    path: PathBuf,
    token_file: PathBuf,
}

impl RunningServer {
    /// The socket path.
    #[must_use]
    pub fn socket_path(&self) -> &Path {
        &self.path
    }

    /// The token file path.
    #[must_use]
    pub fn token_file(&self) -> &Path {
        &self.token_file
    }

    /// Request that the accept loop stop.
    pub fn shutdown(&self) {
        self.shutdown.store(true, Ordering::Relaxed);
    }

    /// Join the server thread.
    pub fn join(&mut self) {
        if let Some(handle) = self.handle.take()
            && let Err(error) = handle.join()
        {
            eprintln!("control server thread panicked: {error:?}");
        }
    }
}

impl Drop for RunningServer {
    fn drop(&mut self) {
        self.shutdown();
        self.join();
    }
}

#[derive(Deserialize)]
struct RawRequest {
    #[serde(default)]
    jsonrpc: Option<String>,
    #[serde(default)]
    id: Value,
    method: String,
    #[serde(default)]
    params: Value,
    #[serde(default)]
    token: Option<String>,
}

fn respond<H: ControlHandler>(handler: &mut H, expected_token: &str, message: &[u8]) -> Vec<u8> {
    respond_with(expected_token, message, |call| handler.handle(call))
}

fn respond_with(
    expected_token: &str,
    message: &[u8],
    handle: impl FnOnce(Call) -> Result<Value, crate::ControlError>,
) -> Vec<u8> {
    let Ok(request) = serde_json::from_slice::<RawRequest>(message) else {
        return json!({
            "jsonrpc": "2.0",
            "id": Value::Null,
            "error": {"code": -32_700, "message": "parse error"},
        })
        .to_string()
        .into_bytes();
    };
    let id = request.id;
    if !token::matches(request.token.as_deref(), expected_token) {
        return error_response(&id, -32_001, "authentication failed");
    }
    if request.jsonrpc.as_deref() != Some("2.0") {
        return error_response(&id, -32_600, "invalid JSON-RPC version");
    }
    let parse = |params: &Value| {
        serde_json::from_value::<Call>(json!({
            "method": request.method,
            "params": params,
        }))
    };
    // Methods without parameters also accept the `{}` / `[]` many JSON-RPC
    // clients always send.
    let empty = matches!(&request.params, Value::Object(map) if map.is_empty())
        || matches!(&request.params, Value::Array(items) if items.is_empty());
    let Ok(call) = parse(&request.params).or_else(|error| {
        if empty {
            parse(&Value::Null)
        } else {
            Err(error)
        }
    }) else {
        // Probe with empty params: only a method name outside the protocol fails as an
        // unknown variant, so a newer client calling an older server gets -32601.
        if parse(&Value::Null)
            .err()
            .is_some_and(|error| error.to_string().contains("unknown variant"))
        {
            return error_response(
                &id,
                -32_601,
                &format!("method not found: {}", request.method),
            );
        }
        return error_response(&id, -32_602, "invalid params");
    };
    match handle(call) {
        Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result})
            .to_string()
            .into_bytes(),
        Err(error) => error_response(&id, error.code(), &error.to_string()),
    }
}

fn error_response(id: &Value, code: i64, message: &str) -> Vec<u8> {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {"code": code, "message": message},
    })
    .to_string()
    .into_bytes()
}

/// Read one newline-delimited message, without buffering more than `limit`
/// bytes per message. Bytes after the first newline stay in `buffer` for the
/// next call, so a client may pipeline several requests in one write.
pub(crate) fn read_message(
    reader: &mut impl Read,
    buffer: &mut Vec<u8>,
    limit: usize,
) -> io::Result<Option<Vec<u8>>> {
    let mut chunk = [0_u8; 8192];
    let mut searched = 0;
    loop {
        if let Some(offset) = buffer[searched..].iter().position(|&byte| byte == b'\n') {
            let position = searched + offset;
            if position > limit {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "control message exceeds size limit",
                ));
            }
            let mut message: Vec<u8> = buffer.drain(..=position).collect();
            message.truncate(message.len() - 1); // the newline
            if message.last() == Some(&b'\r') {
                message.pop();
            }
            return Ok(Some(message));
        }
        if buffer.len() > limit {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "control message exceeds size limit",
            ));
        }
        searched = buffer.len();
        let read = reader.read(&mut chunk)?;
        if read == 0 {
            if buffer.is_empty() {
                return Ok(None);
            }
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated control message",
            ));
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
}

fn bind_listener(path: &Path) -> io::Result<LocalSocketListener> {
    let name = local_name(path)?;
    match ListenerOptions::new().name(name.clone()).create_sync() {
        Ok(listener) => Ok(listener),
        Err(first) if first.kind() == io::ErrorKind::AddrInUse => {
            // Either a corpse socket from a crashed process or a live editor.
            // Connecting distinguishes them: a live server accepts the probe.
            if LocalSocketStream::connect(name.clone()).is_ok() {
                return Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    "another editor already owns the control socket",
                ));
            }
            // Windows named pipes have no filesystem entry to clean up, so
            // stale-socket removal is a Unix-only concept.
            #[cfg(unix)]
            remove_stale_socket(path)?;
            ListenerOptions::new().name(name).create_sync()
        }
        Err(other) => Err(other),
    }
}

pub(crate) fn local_name(path: &Path) -> io::Result<Name<'static>> {
    #[cfg(unix)]
    {
        use interprocess::local_socket::{GenericFilePath, ToFsName};
        path.to_fs_name::<GenericFilePath>().map(Name::into_owned)
    }
    #[cfg(windows)]
    {
        use interprocess::local_socket::{GenericNamespaced, ToNsName};
        windows_pipe_name(path)
            .to_ns_name::<GenericNamespaced>()
            .map(Name::into_owned)
    }
}

#[cfg(windows)]
fn windows_pipe_name(path: &Path) -> String {
    // Named pipes have no filesystem entry, so derive a stable per-path name
    // (FNV-1a over the encoded path bytes). Distinct socket paths — the
    // per-user default and each test's temp dir — must not share a pipe, and
    // both client and server derive the same name from the same path.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in path.as_os_str().as_encoded_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("animathio-control-{hash:016x}")
}

#[cfg(unix)]
fn remove_stale_socket(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

#[cfg(unix)]
fn runtime_dir() -> io::Result<PathBuf> {
    let base = directories::BaseDirs::new().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "no per-user home directory available for the control socket",
        )
    })?;
    // Prefer the per-user runtime directory; never fall back to a shared
    // world-writable /tmp. `ensure_runtime_dir` verifies the result is private.
    if let Some(runtime) = base.runtime_dir() {
        return Ok(runtime.join("animathio"));
    }
    Ok(base.cache_dir().join("animathio").join("run"))
}

#[cfg(windows)]
fn runtime_dir() -> io::Result<PathBuf> {
    let base = directories::BaseDirs::new().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "no local app data directory available for the control socket",
        )
    })?;
    Ok(base.data_local_dir().join("animathio"))
}

#[cfg(unix)]
fn ensure_runtime_dir(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};

    let mut builder = fs::DirBuilder::new();
    builder.recursive(true).mode(0o700);
    builder.create(dir)?;

    let meta = fs::symlink_metadata(dir)?;
    if meta.file_type().is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "control socket directory {} is a symlink; refusing to use it",
                dir.display()
            ),
        ));
    }
    if !meta.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("control socket path {} is not a directory", dir.display()),
        ));
    }
    let uid = rustix::process::getuid().as_raw();
    if meta.uid() != uid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "control socket directory {} is owned by uid {}, not {uid}",
                dir.display(),
                meta.uid()
            ),
        ));
    }
    if meta.mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "control socket directory {} has mode {:o}; it must be private (0700)",
                dir.display(),
                meta.mode() & 0o7777
            ),
        ));
    }
    Ok(())
}

#[cfg(windows)]
fn ensure_runtime_dir(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::HeadlessHandler;
    use std::io::Cursor;

    fn call(params: &str) -> Value {
        let mut handler = HeadlessHandler::new();
        let message = format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"project.get","token":"secret"{params}}}"#
        );
        serde_json::from_slice(&respond(&mut handler, "secret", message.as_bytes())).unwrap()
    }

    #[test]
    fn methods_without_params_accept_empty_params() {
        for params in [
            "",
            r#","params":null"#,
            r#","params":{}"#,
            r#","params":[]"#,
        ] {
            let response = call(params);
            assert!(response.get("result").is_some(), "{params}: {response}");
        }
        let response = call(r#","params":{"unexpected":1}"#);
        assert_eq!(response["error"]["code"], -32_602, "{response}");
    }

    #[test]
    fn unknown_method_is_method_not_found_and_bad_params_stay_invalid() {
        let mut handler = HeadlessHandler::new();
        let ask = |handler: &mut HeadlessHandler, method: &str, params: &str| -> Value {
            let message = format!(
                r#"{{"jsonrpc":"2.0","id":1,"method":"{method}","token":"secret","params":{params}}}"#
            );
            serde_json::from_slice(&respond(handler, "secret", message.as_bytes())).unwrap()
        };
        let response = ask(&mut handler, "elements.nope", "{}");
        assert_eq!(response["error"]["code"], -32_601, "{response}");
        // A known method with malformed params is still an invalid-params error.
        let response = ask(&mut handler, "render.frame", r#"{"width":"wide"}"#);
        assert_eq!(response["error"]["code"], -32_602, "{response}");
    }

    #[test]
    fn read_message_splits_two_messages_delivered_in_one_read() {
        let mut reader = Cursor::new(b"{\"a\":1}\n{\"b\":2}\n".to_vec());
        let mut buffer = Vec::new();
        assert_eq!(
            read_message(&mut reader, &mut buffer, 1024)
                .unwrap()
                .unwrap(),
            b"{\"a\":1}".to_vec()
        );
        // The second reply comes from the bytes held over, not from the reader.
        assert_eq!(
            read_message(&mut reader, &mut buffer, 1024)
                .unwrap()
                .unwrap(),
            b"{\"b\":2}".to_vec()
        );
        assert_eq!(read_message(&mut reader, &mut buffer, 1024).unwrap(), None);
    }

    #[test]
    fn read_message_strips_crlf_and_holds_an_unterminated_tail() {
        let wire: &[u8] = b"first\r\nsecond";
        let mut reader = wire;
        let mut buffer = Vec::new();
        assert_eq!(
            read_message(&mut reader, &mut buffer, 1024)
                .unwrap()
                .unwrap(),
            b"first".to_vec()
        );
        // A tail without a newline is a truncated message at EOF, not silence.
        assert!(matches!(
            read_message(&mut reader, &mut buffer, 1024),
            Err(ref error) if error.kind() == io::ErrorKind::UnexpectedEof
        ));
    }

    #[test]
    fn read_message_handles_fragmentation_and_exact_limit() {
        // Every read ends before the newline, including an exact-limit frame.
        struct Fragmented<'a>(&'a [u8]);
        impl Read for Fragmented<'_> {
            fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
                let count = out.len().min(1);
                self.0.read(&mut out[..count])
            }
        }
        let mut reader = Fragmented(b"1234\nxy\n");
        let mut buffer = Vec::new();
        assert_eq!(
            read_message(&mut reader, &mut buffer, 4).unwrap().unwrap(),
            b"1234"
        );
        assert_eq!(
            read_message(&mut reader, &mut buffer, 4).unwrap().unwrap(),
            b"xy"
        );
        assert!(read_message(&mut reader, &mut buffer, 4).unwrap().is_none());
    }

    #[test]
    fn read_message_keeps_the_per_message_size_cap() {
        let wire: &[u8] = &b"x".repeat(64);
        let mut reader = wire;
        let mut buffer = Vec::new();
        assert!(matches!(
            read_message(&mut reader, &mut buffer, 32),
            Err(ref error) if error.kind() == io::ErrorKind::InvalidData
        ));
        // An oversized message pipelined behind a small one is rejected when
        // it reaches the front of the buffer.
        let wire: Vec<u8> = b"ok\n"
            .iter()
            .copied()
            .chain(std::iter::repeat_n(b'y', 64))
            .chain(std::iter::once(b'\n'))
            .collect();
        let mut reader = wire.as_slice();
        let mut buffer = Vec::new();
        assert_eq!(
            read_message(&mut reader, &mut buffer, 32).unwrap().unwrap(),
            b"ok".to_vec()
        );
        assert!(matches!(
            read_message(&mut reader, &mut buffer, 32),
            Err(ref error) if error.kind() == io::ErrorKind::InvalidData
        ));
    }
}
