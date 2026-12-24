//! Blocking client for the control socket, used by the MCP sidecar and tests.

use std::io::{self, Write};

use interprocess::local_socket::traits::Stream as _;
use serde_json::{Value, json};

use crate::{
    Call, ControlError, ControlHandler,
    server::{MAX_RESPONSE_BYTES, SocketSpec, default_socket_spec, read_message},
    token,
};

/// A client connected to a running control server.
pub struct ControlClient {
    stream: interprocess::local_socket::Stream,
    /// Bytes of the next reply that arrived past its newline, kept for the
    /// next `call` (the server may pipeline replies ahead of reads).
    buffer: Vec<u8>,
    token: String,
    next_id: u64,
    /// The socket failed or closed; every later call would fail too.
    lost: bool,
}

impl ControlClient {
    /// Connect to the socket described by `spec` and read its token file.
    pub fn connect(spec: &SocketSpec) -> io::Result<Self> {
        let name = crate::server::local_name(&spec.path)?;
        let stream = interprocess::local_socket::Stream::connect(name)?;
        let token = token::read_file(&spec.token_file)?;
        Ok(Self {
            stream,
            buffer: Vec::new(),
            token,
            next_id: 1,
            lost: false,
        })
    }

    /// Connect to the well-known per-user control socket, if present.
    pub fn connect_default() -> io::Result<Self> {
        Self::connect(&default_socket_spec()?)
    }

    /// Connect with an explicit token override, for clients that already hold
    /// the token out-of-band and for auth-rejection tests.
    pub fn connect_with_token(spec: &SocketSpec, token: impl Into<String>) -> io::Result<Self> {
        let mut client = Self::connect(spec)?;
        client.token = token.into();
        Ok(client)
    }

    /// Send one call and return its JSON result.
    pub fn call(&mut self, call: Call) -> Result<Value, ControlError> {
        let request = self.build_request(call)?;
        let mut bytes = serde_json::to_vec(&request)?;
        bytes.push(b'\n');
        let response = match self.exchange(&bytes) {
            Ok(response) => response,
            Err(error) => {
                self.lost = true;
                return Err(error);
            }
        };
        let response: Value = serde_json::from_slice(&response)?;
        if let Some(error) = response.get("error") {
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("control error");
            return Err(match error.get("code").and_then(Value::as_i64) {
                Some(-32_001) => ControlError::Unauthorized,
                Some(-32_601) => ControlError::MethodNotFound(message.to_owned()),
                Some(-32_602) => ControlError::InvalidParams(message.to_owned()),
                Some(-32_003) => ControlError::NotAccepted,
                Some(-32_004) => ControlError::EditorClosed,
                Some(-32_002) => ControlError::Unsupported(message.to_owned()),
                _ => ControlError::Protocol(message.to_owned()),
            });
        }
        Ok(response.get("result").cloned().unwrap_or(Value::Null))
    }

    fn exchange(&mut self, request: &[u8]) -> Result<Vec<u8>, ControlError> {
        self.stream.write_all(request)?;
        self.stream.flush()?;
        read_message(&mut self.stream, &mut self.buffer, MAX_RESPONSE_BYTES)?.ok_or_else(|| {
            ControlError::Protocol("control server closed the connection".to_owned())
        })
    }

    fn build_request(&mut self, call: Call) -> Result<Value, ControlError> {
        let call = serde_json::to_value(call)?;
        let method = call.get("method").cloned().unwrap_or(Value::Null);
        let params = call.get("params").cloned().unwrap_or(Value::Null);
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        Ok(json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
            "token": self.token,
        }))
    }
}

impl ControlHandler for ControlClient {
    fn handle(&mut self, call: Call) -> Result<Value, ControlError> {
        self.call(call)
    }
}

/// A [`ControlClient`] for a long-lived process: after the editor went away, the next call
/// connects to the editor that is running then.
pub struct ReconnectingClient {
    spec: SocketSpec,
    client: Option<ControlClient>,
}

impl ReconnectingClient {
    /// Connect to the socket described by `spec`, which is also used to connect again.
    pub fn connect(spec: SocketSpec) -> io::Result<Self> {
        let client = Some(ControlClient::connect(&spec)?);
        Ok(Self { spec, client })
    }
}

impl ControlHandler for ReconnectingClient {
    fn handle(&mut self, call: Call) -> Result<Value, ControlError> {
        let client = match &mut self.client {
            Some(client) => client,
            None => {
                let client = ControlClient::connect(&self.spec).map_err(|error| {
                    ControlError::Other(format!(
                        "the editor is not running with its control socket ({error}); start it \
                         with `animathio --control` and call again"
                    ))
                })?;
                self.client.insert(client)
            }
        };
        let result = client.call(call);
        if !client.lost {
            if matches!(result, Err(ControlError::EditorClosed)) {
                self.client = None;
            }
            return result;
        }
        self.client = None;
        // Not sent again: the editor may have applied it before the connection went away.
        result.map_err(|error| {
            ControlError::Other(format!(
                "the connection to the editor was lost ({error}); this call may or may not have \
                 been applied. The next call connects again: check the project state first"
            ))
        })
    }
}
