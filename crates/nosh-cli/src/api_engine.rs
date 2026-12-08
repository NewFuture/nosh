//! OpenAI-compatible Chat Completions [`ChatEngine`] for external local
//! inference servers such as llama.cpp (`llama-server`), vLLM, SGLang or Ollama.

use std::collections::{BTreeMap, HashMap};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use nosh_engine::{
    CallError, CallErrorKind, CancelHandle, ChatEngine, EngineError, Event, Message, SessionId,
    SessionSpec, StepOutcome, StopReason, ToolCall, ToolChoice, ToolSpec, Usage,
    shorten_tool_result,
};
use serde_json::{Map, Value, json};
use ureq::unversioned::resolver::DefaultResolver;
use ureq::unversioned::transport::{
    Buffers, ConnectProxyConnector, ConnectionDetails, Connector, Either, LazyBuffers, NextTimeout,
    RustlsConnector, Transport,
};

const USER_AGENT: &str = concat!("nosh/", env!("CARGO_PKG_VERSION"));
const TOOL_DEF_SEP: &str = "<tool_def_sep>";
const ERROR_BODY_LIMIT: u64 = 16 * 1024;
const JSON_BODY_LIMIT: u64 = 16 * 1024 * 1024;
const SSE_LINE_LIMIT: usize = 4 * 1024 * 1024;
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);
const CANCEL_POLL: Duration = Duration::from_millis(25);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiEndpoint {
    display_base: String,
    chat_url: String,
    loopback: bool,
}

impl ApiEndpoint {
    pub fn parse(raw: &str) -> Result<Self, String> {
        if raw.is_empty() {
            return Err("api_base must not be empty".into());
        }
        if raw.chars().any(|ch| ch.is_whitespace() || ch.is_control()) {
            return Err("api_base must not contain whitespace or control characters".into());
        }
        if raw.contains('?') || raw.contains('#') {
            return Err("api_base must not contain query parameters or fragments".into());
        }
        let (scheme, rest) = if let Some(rest) = raw.strip_prefix("http://") {
            ("http://", rest)
        } else if let Some(rest) = raw.strip_prefix("https://") {
            ("https://", rest)
        } else {
            return Err("api_base must start with http:// or https://".into());
        };
        let (authority, raw_path) = match rest.find('/') {
            Some(index) => (&rest[..index], &rest[index..]),
            None => (rest, ""),
        };
        if authority.is_empty() {
            return Err("api_base must include a host".into());
        }
        if authority.contains('@') {
            return Err(
                "api_base must not embed credentials; use model.api_key_env or NOSH_API_KEY".into(),
            );
        }
        let host = if let Some(rest) = authority.strip_prefix('[') {
            rest.split_once(']')
                .map(|(h, _)| h)
                .filter(|h| !h.is_empty())
                .ok_or_else(|| "api_base has an invalid IPv6 host".to_string())?
        } else {
            authority.split_once(':').map_or(authority, |(h, _)| h)
        };
        if host.is_empty() {
            return Err("api_base must include a host".into());
        }
        let loopback = host.eq_ignore_ascii_case("localhost")
            || host
                .parse::<std::net::IpAddr>()
                .is_ok_and(|addr| addr.is_loopback());
        let path = raw_path.trim_end_matches('/');
        let base = format!("{scheme}{authority}{path}");
        let chat_url = if base.ends_with("/chat/completions") {
            base.clone()
        } else if path.is_empty() {
            format!("{base}/v1/chat/completions")
        } else {
            format!("{base}/chat/completions")
        };
        Ok(Self {
            display_base: base,
            chat_url,
            loopback,
        })
    }

    pub fn display_base(&self) -> &str {
        &self.display_base
    }

    pub fn chat_url(&self) -> &str {
        &self.chat_url
    }

    pub fn is_loopback(&self) -> bool {
        self.loopback
    }
}

/// Bearer token kept out of debug output and error messages.
#[derive(Clone)]
pub struct ApiAuth {
    token: String,
    source: String,
}

impl std::fmt::Debug for ApiAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApiAuth")
            .field("source", &self.source)
            .field("token", &"<redacted>")
            .finish()
    }
}

pub fn validate_env_name(raw: &str) -> Result<String, String> {
    let name = raw.trim();
    if name.is_empty()
        || name.contains('=')
        || name.chars().any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return Err("expected a valid environment variable name".into());
    }
    Ok(name.to_string())
}

impl ApiAuth {
    pub fn resolve(api_key_env: Option<&str>) -> Result<Option<Self>, String> {
        Self::resolve_with(api_key_env, |name| std::env::var(name).ok())
    }

    fn resolve_with(
        api_key_env: Option<&str>,
        env: impl Fn(&str) -> Option<String>,
    ) -> Result<Option<Self>, String> {
        if let Some(raw) = api_key_env {
            let name = validate_env_name(raw).map_err(|err| format!("api_key_env: {err}"))?;
            let Some(token) = env(&name).filter(|value| !value.trim().is_empty()) else {
                return Err(format!(
                    "API key environment variable '{name}' is not set or empty"
                ));
            };
            return Ok(Some(Self {
                token,
                source: name,
            }));
        }
        Ok(env("NOSH_API_KEY")
            .filter(|value| !value.trim().is_empty())
            .map(|token| Self {
                token,
                source: "NOSH_API_KEY".into(),
            }))
    }

    pub fn source(&self) -> &str {
        &self.source
    }

    fn header_value(&self) -> String {
        format!("Bearer {}", self.token)
    }

    fn redact(&self, text: &str) -> String {
        let mut out = text.replace(&self.token, "<redacted>");
        let trimmed = self.token.trim();
        if !trimmed.is_empty() && trimmed != self.token {
            out = out.replace(trimmed, "<redacted>");
        }
        out
    }
}

fn redact_auth(auth: Option<&ApiAuth>, text: String) -> String {
    match auth {
        Some(auth) => auth.redact(&text),
        None => text,
    }
}

#[derive(Debug, Clone)]
pub struct ApiSetup {
    pub endpoint: ApiEndpoint,
    pub model: String,
    pub api_key_env: Option<String>,
    pub context_length: usize,
    pub seed: Option<u64>,
}

#[derive(Debug)]
pub enum ApiError {
    Config(String),
    Transport {
        url: String,
        message: String,
    },
    Http {
        url: String,
        status: u16,
        message: String,
    },
    Protocol(String),
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Config(message) => f.write_str(message),
            Self::Transport { url, message } => write!(f, "API request failed ({url}): {message}"),
            Self::Http {
                url,
                status,
                message,
            } => write!(f, "API returned HTTP {status} ({url}): {message}"),
            Self::Protocol(message) => write!(f, "API response protocol error: {message}"),
        }
    }
}

impl std::error::Error for ApiError {}

#[derive(Default)]
struct RequestCancel {
    cancelled: AtomicBool,
    sockets: Mutex<Vec<TcpStream>>,
}

impl std::fmt::Debug for RequestCancel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RequestCancel")
            .field("cancelled", &self.is_cancelled())
            .finish()
    }
}

impl RequestCancel {
    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        let sockets = std::mem::take(&mut *self.sockets.lock().unwrap_or_else(|e| e.into_inner()));
        for stream in sockets {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }

    fn register(&self, stream: &TcpStream) -> io::Result<()> {
        let cloned = stream.try_clone()?;
        let mut guard = self.sockets.lock().unwrap_or_else(|e| e.into_inner());
        if self.is_cancelled() {
            let _ = cloned.shutdown(Shutdown::Both);
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "request cancelled",
            ));
        }
        guard.push(cloned);
        Ok(())
    }
}

const READ_SLICE: Duration = Duration::from_millis(100);

#[derive(Debug)]
struct CancellableTcpConnector {
    cancel: Arc<RequestCancel>,
}

impl<In: Transport> Connector<In> for CancellableTcpConnector {
    type Out = Either<In, CancellableTcpTransport>;

    fn connect(
        &self,
        details: &ConnectionDetails,
        chained: Option<In>,
    ) -> Result<Option<Self::Out>, ureq::Error> {
        if let Some(transport) = chained {
            return Ok(Some(Either::A(transport)));
        }
        if self.cancel.is_cancelled() {
            return Err(ureq::Error::Io(io::Error::new(
                io::ErrorKind::Interrupted,
                "request cancelled",
            )));
        }
        let per_addr = details
            .timeout
            .not_zero()
            .map(|d| *d)
            .unwrap_or(Duration::from_secs(10));
        let mut last_err = None;
        for addr in &details.addrs {
            if self.cancel.is_cancelled() {
                return Err(ureq::Error::Io(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "request cancelled",
                )));
            }
            match TcpStream::connect_timeout(addr, per_addr) {
                Ok(stream) => {
                    if details.config.no_delay() {
                        let _ = stream.set_nodelay(true);
                    }
                    self.cancel.register(&stream)?;
                    let buffers = LazyBuffers::new(
                        details.config.input_buffer_size(),
                        details.config.output_buffer_size(),
                    );
                    return Ok(Some(Either::B(CancellableTcpTransport {
                        stream,
                        buffers,
                        cancel: self.cancel.clone(),
                    })));
                }
                Err(error) => last_err = Some(error),
            }
        }
        Err(ureq::Error::Io(last_err.unwrap_or_else(|| {
            io::Error::new(io::ErrorKind::ConnectionRefused, "connection refused")
        })))
    }
}

struct CancellableTcpTransport {
    stream: TcpStream,
    buffers: LazyBuffers,
    cancel: Arc<RequestCancel>,
}

impl std::fmt::Debug for CancellableTcpTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CancellableTcpTransport").finish()
    }
}

impl Transport for CancellableTcpTransport {
    fn buffers(&mut self) -> &mut dyn Buffers {
        &mut self.buffers
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), ureq::Error> {
        if self.cancel.is_cancelled() {
            return Err(ureq::Error::Io(io::Error::new(
                io::ErrorKind::Interrupted,
                "request cancelled",
            )));
        }
        let limit = timeout.not_zero().map(|d| *d);
        let _ = self.stream.set_write_timeout(limit);
        let output = &self.buffers.output()[..amount];
        match self.stream.write_all(output) {
            Ok(()) => Ok(()),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) =>
            {
                Err(ureq::Error::Timeout(timeout.reason))
            }
            Err(e) => Err(ureq::Error::Io(e)),
        }
    }

    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, ureq::Error> {
        let deadline = timeout.not_zero().map(|d| Instant::now() + *d);
        loop {
            if self.cancel.is_cancelled() {
                return Err(ureq::Error::Io(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "request cancelled",
                )));
            }
            let slice = match deadline {
                Some(end) => {
                    let Some(remaining) = end.checked_duration_since(Instant::now()) else {
                        return Err(ureq::Error::Timeout(timeout.reason));
                    };
                    remaining.min(READ_SLICE)
                }
                None => READ_SLICE,
            };
            let _ = self
                .stream
                .set_read_timeout(Some(slice.max(Duration::from_millis(1))));
            let input = self.buffers.input_append_buf();
            match self.stream.read(input) {
                Ok(amount) => {
                    self.buffers.input_appended(amount);
                    return Ok(amount > 0);
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::TimedOut
                            | io::ErrorKind::WouldBlock
                            | io::ErrorKind::Interrupted
                    ) =>
                {
                    continue;
                }
                Err(e) => return Err(ureq::Error::Io(e)),
            }
        }
    }

    fn is_open(&mut self) -> bool {
        false
    }
}

fn build_agent(
    endpoint: &ApiEndpoint,
    timeout: Duration,
    cancel: Arc<RequestCancel>,
) -> ureq::Agent {
    let mut builder = ureq::Agent::config_builder()
        .user_agent(USER_AGENT)
        .timeout_connect(Some(Duration::from_secs(10).min(timeout)))
        .timeout_recv_response(Some(timeout))
        .timeout_recv_body(Some(timeout))
        .http_status_as_error(false)
        .max_redirects(0);
    if endpoint.is_loopback() {
        builder = builder.proxy(None);
    }
    let config = builder.build();
    let connector =
        ().chain(ConnectProxyConnector::default())
            .chain(CancellableTcpConnector { cancel })
            .chain(RustlsConnector::default());
    ureq::Agent::with_parts(config, connector, DefaultResolver::default())
}

fn read_bounded(mut reader: impl Read, limit: u64) -> std::io::Result<Vec<u8>> {
    let mut out = Vec::new();
    reader.by_ref().take(limit + 1).read_to_end(&mut out)?;
    if out.len() as u64 > limit {
        out.truncate(limit as usize);
    }
    Ok(out)
}

fn extract_error_message(body: &str) -> String {
    let trimmed = body.trim();
    if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
        if let Some(message) = value.as_str() {
            return message.to_string();
        }
        if let Some(message) = value.get("error").and_then(|error| {
            error
                .get("message")
                .and_then(Value::as_str)
                .or_else(|| error.as_str())
        }) {
            return message.to_string();
        }
        if let Some(message) = value.get("message").and_then(Value::as_str) {
            return message.to_string();
        }
    }
    if trimmed.is_empty() {
        "empty response body".into()
    } else {
        trimmed.chars().take(300).collect()
    }
}

fn is_context_full_error(status: u16, body: &str) -> bool {
    if !matches!(status, 400 | 413 | 422) {
        return false;
    }
    let lower = body.to_ascii_lowercase();
    [
        "exceed_context_size",
        "context_length_exceeded",
        "exceeds the available context size",
        "maximum context length",
        "context window",
        "too many tokens",
        "prompt is too long",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

#[derive(Debug, Clone)]
pub struct ApiEngineInfo {
    pub model: String,
    pub endpoint: String,
    pub context_length: usize,
    pub auth_source: Option<String>,
    pub load_secs: f64,
}

#[derive(Debug, Clone)]
struct ApiToolCallRecord {
    id: String,
    name: String,
    arguments: String,
}

#[derive(Debug, Clone)]
enum StoredEntry {
    System(String),
    User(String),
    Assistant {
        content: String,
        tool_calls: Vec<ApiToolCallRecord>,
    },
    Tool(String),
    UserAnswer(String),
}

impl StoredEntry {
    fn approx_tokens(&self) -> usize {
        let bytes = match self {
            Self::System(text) | Self::User(text) | Self::Tool(text) | Self::UserAnswer(text) => {
                text.len()
            }
            Self::Assistant {
                content,
                tool_calls,
            } => {
                content.len()
                    + tool_calls
                        .iter()
                        .map(|call| call.name.len() + call.arguments.len() + 16)
                        .sum::<usize>()
            }
        };
        bytes / 3 + 4
    }
}

struct ApiSession {
    spec: SessionSpec,
    system: String,
    entries: Vec<StoredEntry>,
    tool_choice: ToolChoice,
    next_synth_id: u64,
    last_reported_tokens: Option<(usize, usize)>,
}

impl ApiSession {
    fn new(spec: SessionSpec) -> Self {
        let system = strip_tool_def_sep(&spec.system);
        Self {
            spec,
            system,
            entries: Vec::new(),
            tool_choice: ToolChoice::Auto,
            next_synth_id: 1,
            last_reported_tokens: None,
        }
    }

    fn estimated_tokens(&self) -> usize {
        let base = self.system.len() / 3 + 8;
        let tools: usize = self
            .spec
            .tools
            .iter()
            .map(|tool| {
                (tool.name.len()
                    + tool.description.len()
                    + tool.model_parameters().to_string().len())
                    / 3
                    + 8
            })
            .sum();
        base + tools
            + self
                .entries
                .iter()
                .map(StoredEntry::approx_tokens)
                .sum::<usize>()
    }

    fn context_used(&self) -> usize {
        let estimate = self.estimated_tokens();
        match self.last_reported_tokens {
            Some((reported, baseline_estimate)) if baseline_estimate > 0 => {
                if estimate == baseline_estimate {
                    reported
                } else {
                    ((reported as u128 * estimate as u128) / baseline_estimate as u128) as usize
                }
            }
            _ => estimate,
        }
    }

    fn record_reported_tokens(&mut self, total_tokens: usize) {
        let estimate = self.estimated_tokens().max(1);
        self.last_reported_tokens = Some((total_tokens, estimate));
    }

    fn append(&mut self, messages: Vec<Message>) {
        for message in messages {
            let entry = match message {
                Message::System(text) => StoredEntry::System(text),
                Message::User(text) => StoredEntry::User(text),
                Message::Tool(text) => StoredEntry::Tool(text),
                Message::UserAnswer(text) => StoredEntry::UserAnswer(text),
                Message::Assistant {
                    content,
                    tool_calls,
                } => {
                    let calls = tool_calls
                        .into_iter()
                        .map(|call| {
                            let id = format!("call_hist_{}", self.next_synth_id);
                            self.next_synth_id += 1;
                            ApiToolCallRecord {
                                id,
                                name: call.name,
                                arguments: serde_json::to_string(&Value::Object(call.args))
                                    .unwrap_or_else(|_| "{}".into()),
                            }
                        })
                        .collect();
                    StoredEntry::Assistant {
                        content,
                        tool_calls: calls,
                    }
                }
            };
            self.entries.push(entry);
        }
    }

    fn serialize_messages(&self) -> Vec<Value> {
        let mut out = Vec::new();
        if !self.system.trim().is_empty() {
            out.push(json!({"role": "system", "content": self.system}));
        }
        let mut pending_calls: Vec<(String, String)> = Vec::new();
        let mut pending_user: Vec<String> = Vec::new();

        let flush_pending_calls = |out: &mut Vec<Value>, pending: &mut Vec<(String, String)>| {
            for (id, name) in pending.drain(..) {
                out.push(json!({
                    "role": "tool",
                    "tool_call_id": id,
                    "name": name,
                    "content": "[no result]",
                }));
            }
        };
        let flush_pending_user = |out: &mut Vec<Value>, pending: &mut Vec<String>| {
            if !pending.is_empty() {
                out.push(json!({
                    "role": "user",
                    "content": pending.join("\n\n"),
                }));
                pending.clear();
            }
        };

        for entry in &self.entries {
            match entry {
                StoredEntry::Tool(content) | StoredEntry::UserAnswer(content) => {
                    if !pending_calls.is_empty() && pending_user.is_empty() {
                        let (id, name) = pending_calls.remove(0);
                        out.push(json!({
                            "role": "tool",
                            "tool_call_id": id,
                            "name": name,
                            "content": content,
                        }));
                    } else {
                        flush_pending_calls(&mut out, &mut pending_calls);
                        pending_user.push(format!("<tool_response>\n{content}\n</tool_response>"));
                    }
                }
                StoredEntry::System(content) => {
                    flush_pending_calls(&mut out, &mut pending_calls);
                    pending_user.push(format!("<context>\n{content}\n</context>"));
                }
                StoredEntry::User(content) => {
                    flush_pending_calls(&mut out, &mut pending_calls);
                    pending_user.push(content.clone());
                }
                StoredEntry::Assistant {
                    content,
                    tool_calls,
                } => {
                    flush_pending_calls(&mut out, &mut pending_calls);
                    flush_pending_user(&mut out, &mut pending_user);
                    let mut message = Map::new();
                    message.insert("role".into(), json!("assistant"));
                    if tool_calls.is_empty() {
                        message.insert("content".into(), json!(content));
                    } else {
                        if content.is_empty() {
                            message.insert("content".into(), Value::Null);
                        } else {
                            message.insert("content".into(), json!(content));
                        }
                        let serialized: Vec<Value> = tool_calls
                            .iter()
                            .map(|call| {
                                json!({
                                    "id": call.id,
                                    "type": "function",
                                    "function": {
                                        "name": call.name,
                                        "arguments": call.arguments,
                                    }
                                })
                            })
                            .collect();
                        message.insert("tool_calls".into(), Value::Array(serialized));
                        for call in tool_calls {
                            pending_calls.push((call.id.clone(), call.name.clone()));
                        }
                    }
                    out.push(Value::Object(message));
                }
            }
        }
        flush_pending_calls(&mut out, &mut pending_calls);
        flush_pending_user(&mut out, &mut pending_user);
        out
    }
}

fn strip_tool_def_sep(system: &str) -> String {
    if !system.contains(TOOL_DEF_SEP) {
        return system.to_string();
    }
    let replaced = system.replace(&format!("\n{TOOL_DEF_SEP}\n"), "\n");
    replaced
        .replace(&format!("{TOOL_DEF_SEP}\n"), "")
        .replace(&format!("\n{TOOL_DEF_SEP}"), "")
        .replace(TOOL_DEF_SEP, "")
}

pub struct ApiChatEngine {
    endpoint: ApiEndpoint,
    auth: Option<ApiAuth>,
    timeout: Duration,
    context_length: usize,
    seed: Option<u64>,
    info: ApiEngineInfo,
    sessions: HashMap<SessionId, ApiSession>,
    next_id: SessionId,
    cancel: CancelHandle,
}

impl ApiChatEngine {
    pub fn connect(setup: &ApiSetup) -> Result<Self, ApiError> {
        let started = Instant::now();
        let auth = ApiAuth::resolve(setup.api_key_env.as_deref()).map_err(ApiError::Config)?;
        let model = setup.model.trim();
        if model.is_empty() {
            return Err(ApiError::Config(
                "API backend requires a non-empty model id (set [model].id, NOSH_MODEL or --model ID)"
                    .into(),
            ));
        }
        let info = ApiEngineInfo {
            model: model.to_string(),
            endpoint: setup.endpoint.display_base().to_string(),
            context_length: setup.context_length,
            auth_source: auth.as_ref().map(|a| a.source().to_string()),
            load_secs: started.elapsed().as_secs_f64(),
        };
        Ok(Self {
            endpoint: setup.endpoint.clone(),
            auth,
            timeout: DEFAULT_TIMEOUT,
            context_length: setup.context_length,
            seed: setup.seed,
            info,
            sessions: HashMap::new(),
            next_id: 1,
            cancel: CancelHandle::default(),
        })
    }

    pub fn info(&self) -> &ApiEngineInfo {
        &self.info
    }

    fn build_request_body(
        model: &str,
        default_seed: Option<u64>,
        session: &ApiSession,
        choice: &ToolChoice,
    ) -> Value {
        let mut body = Map::new();
        body.insert("model".into(), json!(model));
        body.insert(
            "messages".into(),
            Value::Array(session.serialize_messages()),
        );
        body.insert("stream".into(), json!(true));
        body.insert("stream_options".into(), json!({"include_usage": true}));
        body.insert("max_tokens".into(), json!(session.spec.max_new_tokens));
        body.insert(
            "temperature".into(),
            json!(session.spec.sampling.temperature),
        );
        body.insert("top_p".into(), json!(session.spec.sampling.top_p));
        if let Some(seed) = session.spec.sampling.seed.or(default_seed) {
            body.insert("seed".into(), json!(seed));
        }
        if !session.spec.tools.is_empty() {
            let tools: Vec<Value> = session
                .spec
                .tools
                .iter()
                .map(|tool| {
                    json!({
                        "type": "function",
                        "function": {
                            "name": tool.name,
                            "description": tool.description,
                            "parameters": tool.model_parameters(),
                        }
                    })
                })
                .collect();
            body.insert("tools".into(), Value::Array(tools));
            let tool_choice = match choice {
                ToolChoice::Auto => json!("auto"),
                ToolChoice::None => json!("none"),
                ToolChoice::Required => json!("required"),
                ToolChoice::Named(name) => json!({
                    "type": "function",
                    "function": {"name": name}
                }),
            };
            body.insert("tool_choice".into(), tool_choice);
            if matches!(choice, ToolChoice::Required | ToolChoice::Named(_)) {
                body.insert("parallel_tool_calls".into(), json!(false));
            }
        }
        Value::Object(body)
    }
}

#[derive(Debug, Default)]
struct PendingToolCall {
    id: String,
    name: String,
    arguments: String,
}

#[derive(Debug, Default)]
struct UsageSnapshot {
    prompt_tokens: Option<usize>,
    cached_tokens: Option<usize>,
    completion_tokens: Option<usize>,
    total_tokens: Option<usize>,
}

enum StreamItem {
    Chunk(Value),
    Done,
    Error(StreamError),
}

enum StreamError {
    ContextFull,
    Api(ApiError),
}

fn spawn_stream_request(
    endpoint: ApiEndpoint,
    auth: Option<ApiAuth>,
    timeout: Duration,
    body_bytes: Vec<u8>,
    cancel: Arc<RequestCancel>,
) -> (mpsc::Receiver<StreamItem>, std::thread::JoinHandle<()>) {
    let (tx, rx) = mpsc::channel();
    let handle = std::thread::spawn(move || {
        if cancel.is_cancelled() {
            return;
        }
        let agent = build_agent(&endpoint, timeout, cancel.clone());
        let mut req = agent
            .post(endpoint.chat_url())
            .header("Content-Type", "application/json")
            .header("Accept", "text/event-stream");
        if let Some(auth) = &auth {
            req = req.header("Authorization", &auth.header_value());
        }
        let resp = match req.send(&body_bytes[..]) {
            Ok(resp) => resp,
            Err(error) => {
                if !cancel.is_cancelled() {
                    let _ = tx.send(StreamItem::Error(StreamError::Api(ApiError::Transport {
                        url: endpoint.chat_url().to_string(),
                        message: redact_auth(auth.as_ref(), error.to_string()),
                    })));
                }
                return;
            }
        };
        if cancel.is_cancelled() {
            return;
        }
        let status = resp.status().as_u16();
        let content_type = resp
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        if !(200..300).contains(&status) {
            let body =
                read_bounded(resp.into_body().into_reader(), ERROR_BODY_LIMIT).unwrap_or_default();
            let text = String::from_utf8_lossy(&body).into_owned();
            let err = if is_context_full_error(status, &text) {
                StreamError::ContextFull
            } else {
                StreamError::Api(ApiError::Http {
                    url: endpoint.chat_url().to_string(),
                    status,
                    message: redact_auth(auth.as_ref(), extract_error_message(&text)),
                })
            };
            let _ = tx.send(StreamItem::Error(err));
            return;
        }
        if content_type.contains("application/json") {
            let body = match read_bounded(resp.into_body().into_reader(), JSON_BODY_LIMIT) {
                Ok(body) => body,
                Err(error) => {
                    if !cancel.is_cancelled() {
                        let _ = tx.send(StreamItem::Error(StreamError::Api(ApiError::Transport {
                            url: endpoint.chat_url().to_string(),
                            message: redact_auth(auth.as_ref(), error.to_string()),
                        })));
                    }
                    return;
                }
            };
            match serde_json::from_slice::<Value>(&body) {
                Ok(value) => {
                    if tx.send(StreamItem::Chunk(value)).is_ok() {
                        let _ = tx.send(StreamItem::Done);
                    }
                }
                Err(error) => {
                    let _ = tx.send(StreamItem::Error(StreamError::Api(ApiError::Protocol(
                        format!("invalid JSON completion response: {error}"),
                    ))));
                }
            }
            return;
        }

        let mut reader = BufReader::new(resp.into_body().into_reader());
        let mut line = Vec::new();
        loop {
            if cancel.is_cancelled() {
                return;
            }
            line.clear();
            let n = match reader
                .by_ref()
                .take(SSE_LINE_LIMIT as u64 + 1)
                .read_until(b'\n', &mut line)
            {
                Ok(n) => n,
                Err(error) => {
                    if !cancel.is_cancelled() {
                        let _ = tx.send(StreamItem::Error(StreamError::Api(ApiError::Transport {
                            url: endpoint.chat_url().to_string(),
                            message: redact_auth(auth.as_ref(), error.to_string()),
                        })));
                    }
                    return;
                }
            };
            if n == 0 {
                break;
            }
            if line.len() > SSE_LINE_LIMIT {
                let _ = tx.send(StreamItem::Error(StreamError::Api(ApiError::Protocol(
                    "SSE event line exceeded size limit".into(),
                ))));
                return;
            }
            let text = String::from_utf8_lossy(&line);
            let trimmed = text.trim_end_matches(['\r', '\n']);
            if trimmed.is_empty() || trimmed.starts_with(':') {
                continue;
            }
            let Some(payload) = trimmed.strip_prefix("data:").map(str::trim_start) else {
                continue;
            };
            if payload == "[DONE]" {
                let _ = tx.send(StreamItem::Done);
                break;
            }
            match serde_json::from_str::<Value>(payload) {
                Ok(chunk) => {
                    if tx.send(StreamItem::Chunk(chunk)).is_err() {
                        return;
                    }
                }
                Err(error) => {
                    let _ = tx.send(StreamItem::Error(StreamError::Api(ApiError::Protocol(
                        format!("malformed SSE JSON chunk: {error}"),
                    ))));
                    return;
                }
            }
        }
    });
    (rx, handle)
}

fn json_usize(value: Option<&Value>) -> Option<usize> {
    value
        .and_then(Value::as_u64)
        .and_then(|v| usize::try_from(v).ok())
}

fn parse_usage(chunk: &Value, snapshot: &mut UsageSnapshot) {
    let Some(usage) = chunk.get("usage").and_then(Value::as_object) else {
        return;
    };
    if let Some(prompt) = json_usize(usage.get("prompt_tokens")) {
        snapshot.prompt_tokens = Some(prompt);
    }
    if let Some(cached) = json_usize(
        usage
            .get("prompt_tokens_details")
            .and_then(|details| details.get("cached_tokens")),
    ) {
        snapshot.cached_tokens = Some(cached);
    }
    if let Some(completion) = json_usize(usage.get("completion_tokens")) {
        snapshot.completion_tokens = Some(completion);
    }
    if let Some(total) = json_usize(usage.get("total_tokens")) {
        snapshot.total_tokens = Some(total);
    }
}

fn accumulate_tool_calls(values: &[Value], pending: &mut BTreeMap<usize, PendingToolCall>) {
    for (position, item) in values.iter().enumerate() {
        let index = item
            .get("index")
            .and_then(Value::as_u64)
            .and_then(|v| usize::try_from(v).ok())
            .unwrap_or(position);
        let entry = pending.entry(index).or_default();
        if let Some(id) = item.get("id").and_then(Value::as_str)
            && !id.is_empty()
        {
            entry.id.push_str(id);
        }
        if let Some(function) = item.get("function").and_then(Value::as_object) {
            if let Some(name) = function.get("name").and_then(Value::as_str) {
                entry.name.push_str(name);
            }
            if let Some(arguments) = function.get("arguments") {
                match arguments {
                    Value::String(text) => entry.arguments.push_str(text),
                    Value::Object(_) => {
                        if let Ok(serialized) = serde_json::to_string(arguments) {
                            entry.arguments.push_str(&serialized);
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}

fn finalize_tool_calls(
    pending: BTreeMap<usize, PendingToolCall>,
    specs: &[ToolSpec],
    choice: &ToolChoice,
    truncated: bool,
    next_synth_id: &mut u64,
    outcome: &mut StepOutcome,
    sink: &mut dyn FnMut(Event),
) -> Result<Vec<ApiToolCallRecord>, EngineError> {
    if pending.is_empty() {
        return Ok(Vec::new());
    }
    if *choice == ToolChoice::None {
        return Err(EngineError::Backend(Box::new(ApiError::Protocol(
            "API server returned tool calls despite tool_choice=none".into(),
        ))));
    }
    let mut valid_records = Vec::new();
    let mut error_records = Vec::new();
    let max_calls = if matches!(choice, ToolChoice::Required | ToolChoice::Named(_)) {
        1
    } else {
        usize::MAX
    };
    for (_, raw) in pending.into_iter().take(max_calls) {
        let call_id = if raw.id.is_empty() {
            let id = format!("call_api_{}", *next_synth_id);
            *next_synth_id += 1;
            id
        } else {
            raw.id
        };
        let raw_name = raw.name.trim().to_string();
        let trimmed_args = raw.arguments.trim();
        let parsed_args: Result<Map<String, Value>, CallError> = if trimmed_args.is_empty() {
            Ok(Map::new())
        } else {
            match serde_json::from_str::<Value>(trimmed_args) {
                Ok(Value::Object(map)) => Ok(map),
                Ok(_) => Err(CallError {
                    kind: CallErrorKind::Malformed,
                    message: format!("arguments for '{raw_name}' must be a JSON object"),
                    tool: (!raw_name.is_empty()).then_some(raw_name.clone()),
                }),
                Err(error) => Err(CallError {
                    kind: if truncated {
                        CallErrorKind::Truncated
                    } else {
                        CallErrorKind::Malformed
                    },
                    message: format!("invalid JSON arguments for '{raw_name}': {error}"),
                    tool: (!raw_name.is_empty()).then_some(raw_name.clone()),
                }),
            }
        };
        let validation = parsed_args.and_then(|args| {
            let Some(spec) = specs.iter().find(|spec| spec.matches_name(&raw_name)) else {
                return Err(CallError {
                    kind: CallErrorKind::UnknownTool,
                    message: format!("unknown tool '{raw_name}'"),
                    tool: (!raw_name.is_empty()).then_some(raw_name.clone()),
                });
            };
            spec.prepare_call(&ToolCall {
                name: raw_name.clone(),
                args,
            })
        });
        match validation {
            Ok(prepared) => {
                let serialized = serde_json::to_string(&Value::Object(prepared.args.clone()))
                    .unwrap_or_else(|_| "{}".into());
                valid_records.push(ApiToolCallRecord {
                    id: call_id,
                    name: prepared.name.clone(),
                    arguments: serialized,
                });
                sink(Event::ToolCall(prepared.clone()));
                outcome.tool_calls.push(prepared);
            }
            Err(error) => {
                // Keep historical tool_calls arguments valid JSON so Jinja templates
                // that parse history arguments do not crash on the repair turn.
                let safe_arguments = match serde_json::from_str::<Value>(trimmed_args) {
                    Ok(Value::Object(_)) => trimmed_args.to_string(),
                    _ if trimmed_args.is_empty() => "{}".into(),
                    _ => serde_json::to_string(&json!({"_invalid_arguments": raw.arguments}))
                        .unwrap_or_else(|_| "{}".into()),
                };
                error_records.push(ApiToolCallRecord {
                    id: call_id,
                    name: if raw_name.is_empty() {
                        "unknown".into()
                    } else {
                        raw_name
                    },
                    arguments: safe_arguments,
                });
                sink(Event::CallError(error.clone()));
                outcome.errors.push(error);
            }
        }
    }
    // Agent sends results for valid tool_calls first, then error messages for errors.
    valid_records.extend(error_records);
    Ok(valid_records)
}

impl ChatEngine for ApiChatEngine {
    fn open(&mut self, spec: SessionSpec) -> Result<SessionId, EngineError> {
        let id = self.next_id;
        self.next_id += 1;
        self.sessions.insert(id, ApiSession::new(spec));
        Ok(id)
    }

    fn set_tool_choice(&mut self, sid: SessionId, choice: ToolChoice) -> Result<(), EngineError> {
        let session = self
            .sessions
            .get_mut(&sid)
            .ok_or(EngineError::UnknownSession(sid))?;
        if matches!(choice, ToolChoice::Required | ToolChoice::Named(_))
            && session.spec.tools.is_empty()
        {
            return Err(EngineError::Config(
                "required tool choice needs at least one tool".into(),
            ));
        }
        if let ToolChoice::Named(name) = &choice
            && !session.spec.tools.iter().any(|tool| tool.name == *name)
        {
            return Err(EngineError::Config("named tool is not available".into()));
        }
        session.tool_choice = choice;
        Ok(())
    }

    fn step(
        &mut self,
        sid: SessionId,
        append: Vec<Message>,
        sink: &mut dyn FnMut(Event),
    ) -> Result<StepOutcome, EngineError> {
        let started = Instant::now();
        let (body_bytes, tools, choice) = {
            let session = self
                .sessions
                .get_mut(&sid)
                .ok_or(EngineError::UnknownSession(sid))?;
            session.append(append);
            let choice = std::mem::take(&mut session.tool_choice);
            let body = Self::build_request_body(&self.info.model, self.seed, session, &choice);
            let bytes = serde_json::to_vec(&body)
                .map_err(|error| EngineError::Config(format!("serialize API request: {error}")))?;
            (bytes, session.spec.tools.clone(), choice)
        };

        let mut outcome = StepOutcome {
            text: String::new(),
            think: String::new(),
            tool_calls: Vec::new(),
            errors: Vec::new(),
            stop: StopReason::Cancelled,
            usage: Usage {
                context_max: self.context_length,
                ..Usage::default()
            },
        };
        if self.cancel.is_cancelled() {
            outcome.usage.context_used = self.context_usage(sid).0;
            return Ok(outcome);
        }

        let req_cancel = Arc::new(RequestCancel::default());
        let (rx, worker) = spawn_stream_request(
            self.endpoint.clone(),
            self.auth.clone(),
            self.timeout,
            body_bytes,
            req_cancel.clone(),
        );

        let mut pending_calls: BTreeMap<usize, PendingToolCall> = BTreeMap::new();
        let mut usage_snapshot = UsageSnapshot::default();
        let mut finish_reason: Option<String> = None;
        let mut saw_done = false;
        let mut first_token_at: Option<Instant> = None;
        let mut cancelled = false;

        let mark_first_token = |first: &mut Option<Instant>, outcome: &mut StepOutcome| {
            if first.is_none() {
                let now = Instant::now();
                *first = Some(now);
                outcome.usage.ttft_secs = now.duration_since(started).as_secs_f64();
            }
        };

        loop {
            if self.cancel.is_cancelled() {
                req_cancel.cancel();
                cancelled = true;
                break;
            }
            match rx.recv_timeout(CANCEL_POLL) {
                Ok(StreamItem::Chunk(chunk)) => {
                    if let Some(error) = chunk.get("error") {
                        let raw = error.to_string();
                        req_cancel.cancel();
                        drop(rx);
                        let _ = worker.join();
                        if is_context_full_error(400, &raw) {
                            let used = self.context_usage(sid).0;
                            return Err(EngineError::ContextFull {
                                used,
                                max: self.context_length,
                            });
                        }
                        return Err(EngineError::Backend(Box::new(ApiError::Protocol(
                            redact_auth(self.auth.as_ref(), extract_error_message(&raw)),
                        ))));
                    }
                    parse_usage(&chunk, &mut usage_snapshot);
                    if let Some(choice_obj) = chunk
                        .get("choices")
                        .and_then(Value::as_array)
                        .and_then(|choices| choices.first())
                    {
                        if let Some(reason) =
                            choice_obj.get("finish_reason").and_then(Value::as_str)
                        {
                            finish_reason = Some(reason.to_string());
                        }
                        if let Some(delta) = choice_obj
                            .get("delta")
                            .or_else(|| choice_obj.get("message"))
                            .and_then(Value::as_object)
                        {
                            if let Some(reasoning) = delta
                                .get("reasoning_content")
                                .or_else(|| delta.get("reasoning"))
                                .and_then(Value::as_str)
                                && !reasoning.is_empty()
                            {
                                mark_first_token(&mut first_token_at, &mut outcome);
                                outcome.think.push_str(reasoning);
                                sink(Event::Think(reasoning.to_string()));
                            }
                            if let Some(content) = delta.get("content").and_then(Value::as_str)
                                && !content.is_empty()
                            {
                                mark_first_token(&mut first_token_at, &mut outcome);
                                outcome.text.push_str(content);
                                sink(Event::Text(content.to_string()));
                            }
                            if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array)
                                && !calls.is_empty()
                            {
                                mark_first_token(&mut first_token_at, &mut outcome);
                                accumulate_tool_calls(calls, &mut pending_calls);
                            }
                        }
                    }
                }
                Ok(StreamItem::Done) => {
                    saw_done = true;
                    break;
                }
                Ok(StreamItem::Error(StreamError::ContextFull)) => {
                    drop(rx);
                    let _ = worker.join();
                    let used = self.context_usage(sid).0;
                    return Err(EngineError::ContextFull {
                        used,
                        max: self.context_length,
                    });
                }
                Ok(StreamItem::Error(StreamError::Api(error))) => {
                    drop(rx);
                    let _ = worker.join();
                    return Err(EngineError::Backend(Box::new(error)));
                }
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }

        drop(rx);
        if !cancelled {
            let _ = worker.join();
        }

        let total_elapsed = started.elapsed().as_secs_f64();
        let decode_elapsed = first_token_at
            .map(|first| first.elapsed().as_secs_f64())
            .unwrap_or(0.0);
        if first_token_at.is_none() && !cancelled {
            outcome.usage.ttft_secs = total_elapsed;
        }
        outcome.usage.prefill_secs = outcome.usage.ttft_secs;
        outcome.usage.decode_secs = decode_elapsed;

        if cancelled {
            outcome.stop = StopReason::Cancelled;
            let session = self
                .sessions
                .get_mut(&sid)
                .ok_or(EngineError::UnknownSession(sid))?;
            if !outcome.text.is_empty() {
                session.entries.push(StoredEntry::Assistant {
                    content: outcome.text.clone(),
                    tool_calls: Vec::new(),
                });
            }
            outcome.usage.context_used = session.context_used();
            return Ok(outcome);
        }

        if !saw_done && finish_reason.is_none() {
            return Err(EngineError::Backend(Box::new(ApiError::Protocol(
                "API stream closed before completion".into(),
            ))));
        }

        let stop = match finish_reason.as_deref() {
            Some("length") => StopReason::MaxTokens,
            _ => StopReason::EndOfTurn,
        };
        let truncated = stop == StopReason::MaxTokens;

        let mut next_synth_id = self
            .sessions
            .get(&sid)
            .ok_or(EngineError::UnknownSession(sid))?
            .next_synth_id;
        let records = finalize_tool_calls(
            pending_calls,
            &tools,
            &choice,
            truncated,
            &mut next_synth_id,
            &mut outcome,
            sink,
        )?;

        let session = self
            .sessions
            .get_mut(&sid)
            .ok_or(EngineError::UnknownSession(sid))?;
        session.next_synth_id = next_synth_id;
        session.entries.push(StoredEntry::Assistant {
            content: outcome.text.clone(),
            tool_calls: records,
        });

        let cached = usage_snapshot.cached_tokens.unwrap_or(0);
        let total_prompt = usage_snapshot.prompt_tokens.unwrap_or(0);
        let completion = usage_snapshot.completion_tokens.unwrap_or(0);
        outcome.usage.cached_tokens = cached;
        outcome.usage.prompt_tokens = total_prompt.saturating_sub(cached);
        outcome.usage.completion_tokens = completion;
        if let Some(total) = usage_snapshot
            .total_tokens
            .or_else(|| (total_prompt > 0 || completion > 0).then_some(total_prompt + completion))
        {
            session.record_reported_tokens(total);
            outcome.usage.context_used = total;
        } else {
            outcome.usage.context_used = session.context_used();
        }
        outcome.stop = stop;
        Ok(outcome)
    }

    fn rewind(&mut self, sid: SessionId, keep: usize) -> Result<(), EngineError> {
        let session = self
            .sessions
            .get_mut(&sid)
            .ok_or(EngineError::UnknownSession(sid))?;
        if keep < session.entries.len() {
            session.entries.truncate(keep);
        }
        Ok(())
    }

    fn message_count(&self, sid: SessionId) -> usize {
        self.sessions
            .get(&sid)
            .map(|session| session.entries.len())
            .unwrap_or(0)
    }

    fn compact_tool_results(
        &mut self,
        sid: SessionId,
        keep_recent: usize,
    ) -> Result<usize, EngineError> {
        let session = self
            .sessions
            .get_mut(&sid)
            .ok_or(EngineError::UnknownSession(sid))?;
        let cutoff = session.entries.len().saturating_sub(keep_recent);
        let mut changed = 0;
        for entry in &mut session.entries[..cutoff] {
            if let StoredEntry::Tool(content) = entry {
                let shortened = shorten_tool_result(content);
                if shortened != *content {
                    *content = shortened;
                    changed += 1;
                }
            }
        }
        Ok(changed)
    }

    fn context_usage(&self, sid: SessionId) -> (usize, usize) {
        let used = self
            .sessions
            .get(&sid)
            .map(ApiSession::context_used)
            .unwrap_or(0);
        (used, self.context_length)
    }

    fn cancel_handle(&self) -> CancelHandle {
        self.cancel.clone()
    }

    fn close(&mut self, sid: SessionId) {
        self.sessions.remove(&sid);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nosh_engine::SamplingParams;
    use std::io::Write;
    use std::net::{SocketAddr, TcpListener};

    struct RecordedRequest {
        method: String,
        path: String,
        headers: HashMap<String, String>,
        body: Value,
    }

    enum ScriptedResponse {
        Json(u16, Value),
        Sse(Vec<String>),
        SseIncomplete(Vec<String>),
        SseSlow {
            first: String,
            delay: Duration,
            rest: Vec<String>,
        },
        SilentPrefill {
            disconnect_tx: mpsc::Sender<()>,
        },
    }

    struct MockApiServer {
        addr: SocketAddr,
        base_url: String,
        stop: Arc<AtomicBool>,
        requests: Arc<Mutex<Vec<RecordedRequest>>>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl MockApiServer {
        fn start(responses: Vec<ScriptedResponse>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let stop_flag = stop.clone();
            let requests = Arc::new(Mutex::new(Vec::new()));
            let recorded = requests.clone();
            let handle = std::thread::spawn(move || {
                for response in responses {
                    if stop_flag.load(Ordering::SeqCst) {
                        break;
                    }
                    let Ok((mut stream, _)) = listener.accept() else {
                        break;
                    };
                    if stop_flag.load(Ordering::SeqCst) {
                        break;
                    }
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                    let Ok(request) = read_http_request(&mut stream) else {
                        break;
                    };
                    recorded.lock().unwrap().push(request);
                    match response {
                        ScriptedResponse::Json(status, value) => {
                            let body = serde_json::to_vec(&value).unwrap();
                            let header = format!(
                                "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            );
                            let _ = stream.write_all(header.as_bytes());
                            let _ = stream.write_all(&body);
                            let _ = stream.flush();
                        }
                        ScriptedResponse::Sse(events) => {
                            let header = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
                            let _ = stream.write_all(header.as_bytes());
                            for event in events {
                                let _ = stream.write_all(format!("data: {event}\n\n").as_bytes());
                            }
                            let _ = stream.write_all(b"data: [DONE]\n\n");
                            let _ = stream.flush();
                        }
                        ScriptedResponse::SseIncomplete(events) => {
                            let header = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
                            let _ = stream.write_all(header.as_bytes());
                            for event in events {
                                let _ = stream.write_all(format!("data: {event}\n\n").as_bytes());
                            }
                            let _ = stream.flush();
                        }
                        ScriptedResponse::SseSlow { first, delay, rest } => {
                            let header = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
                            let _ = stream.write_all(header.as_bytes());
                            let _ = stream.write_all(format!("data: {first}\n\n").as_bytes());
                            let _ = stream.flush();
                            let end = Instant::now() + delay;
                            while Instant::now() < end && !stop_flag.load(Ordering::SeqCst) {
                                std::thread::sleep(Duration::from_millis(25));
                            }
                            if stop_flag.load(Ordering::SeqCst) {
                                break;
                            }
                            for event in rest {
                                if stream
                                    .write_all(format!("data: {event}\n\n").as_bytes())
                                    .is_err()
                                {
                                    break;
                                }
                            }
                            let _ = stream.write_all(b"data: [DONE]\n\n");
                            let _ = stream.flush();
                        }
                        ScriptedResponse::SilentPrefill { disconnect_tx } => {
                            // Hold the connection without writing any response bytes until
                            // the client shuts down/closes its socket.
                            let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
                            let mut buf = [0u8; 16];
                            let deadline = Instant::now() + Duration::from_secs(5);
                            while Instant::now() < deadline && !stop_flag.load(Ordering::SeqCst) {
                                match stream.read(&mut buf) {
                                    Ok(0) => {
                                        let _ = disconnect_tx.send(());
                                        break;
                                    }
                                    Ok(_) => continue,
                                    Err(e)
                                        if matches!(
                                            e.kind(),
                                            io::ErrorKind::TimedOut
                                                | io::ErrorKind::WouldBlock
                                                | io::ErrorKind::Interrupted
                                        ) =>
                                    {
                                        continue;
                                    }
                                    Err(_) => {
                                        let _ = disconnect_tx.send(());
                                        break;
                                    }
                                }
                            }
                        }
                    }
                }
            });
            Self {
                addr,
                base_url: format!("http://{addr}/v1"),
                stop,
                requests,
                handle: Some(handle),
            }
        }

        fn shutdown(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(200));
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }

        fn requests(&self) -> Vec<RecordedRequest> {
            let guard = self.requests.lock().unwrap();
            guard
                .iter()
                .map(|r| RecordedRequest {
                    method: r.method.clone(),
                    path: r.path.clone(),
                    headers: r.headers.clone(),
                    body: r.body.clone(),
                })
                .collect()
        }
    }

    impl Drop for MockApiServer {
        fn drop(&mut self) {
            self.shutdown();
        }
    }

    fn read_http_request(stream: &mut TcpStream) -> io::Result<RecordedRequest> {
        let mut reader = BufReader::new(stream.try_clone()?);
        let mut request_line = String::new();
        if reader.read_line(&mut request_line)? == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "empty request",
            ));
        }
        let mut parts = request_line.split_whitespace();
        let method = parts.next().unwrap_or("").to_string();
        let path = parts.next().unwrap_or("").to_string();
        let mut headers = HashMap::new();
        let mut content_length = 0usize;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line)? == 0 {
                break;
            }
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if trimmed.is_empty() {
                break;
            }
            if let Some((k, v)) = trimmed.split_once(':') {
                let key = k.trim().to_ascii_lowercase();
                let val = v.trim().to_string();
                if key == "content-length" {
                    content_length = val.parse().unwrap_or(0);
                }
                headers.insert(key, val);
            }
        }
        let mut body_bytes = vec![0u8; content_length];
        if content_length > 0 {
            reader.read_exact(&mut body_bytes)?;
        }
        let body = if body_bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&body_bytes).unwrap_or(Value::Null)
        };
        Ok(RecordedRequest {
            method,
            path,
            headers,
            body,
        })
    }

    fn setup(base_url: String, model: &str) -> ApiSetup {
        ApiSetup {
            endpoint: ApiEndpoint::parse(&base_url).unwrap(),
            model: model.to_string(),
            api_key_env: None,
            context_length: 8192,
            seed: Some(7),
        }
    }

    #[test]
    fn endpoint_normalization_and_validation() {
        for (input, chat, loopback) in [
            (
                "http://127.0.0.1:8000",
                "http://127.0.0.1:8000/v1/chat/completions",
                true,
            ),
            (
                "http://127.0.0.1:8000/",
                "http://127.0.0.1:8000/v1/chat/completions",
                true,
            ),
            (
                "http://localhost:11434/v1/",
                "http://localhost:11434/v1/chat/completions",
                true,
            ),
            (
                "http://[::1]:8000/v1/chat/completions",
                "http://[::1]:8000/v1/chat/completions",
                true,
            ),
            (
                "https://llm.internal:8443/openai/v1",
                "https://llm.internal:8443/openai/v1/chat/completions",
                false,
            ),
        ] {
            let endpoint = ApiEndpoint::parse(input).unwrap();
            assert_eq!(endpoint.chat_url(), chat, "{input}");
            assert_eq!(endpoint.is_loopback(), loopback, "{input}");
        }
        for invalid in [
            "",
            "127.0.0.1:8000",
            "ftp://127.0.0.1:8000",
            "http://",
            "http://user:pass@127.0.0.1:8000/v1",
            "http://127.0.0.1:8000/v1?key=secret",
            "http://127.0.0.1:8000/v1 bad",
        ] {
            assert!(ApiEndpoint::parse(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn api_auth_requires_explicit_env_and_redacts_debug() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(k, _)| *k == name)
                    .map(|(_, v)| (*v).to_string())
            }
        };
        assert!(ApiAuth::resolve_with(None, env(&[])).unwrap().is_none());
        let fallback = ApiAuth::resolve_with(None, env(&[("NOSH_API_KEY", "sk-secret")]))
            .unwrap()
            .unwrap();
        assert_eq!(fallback.source(), "NOSH_API_KEY");
        assert!(!format!("{fallback:?}").contains("sk-secret"));
        let explicit = ApiAuth::resolve_with(Some("VLLM_KEY"), env(&[("VLLM_KEY", "tok-123")]))
            .unwrap()
            .unwrap();
        assert_eq!(explicit.source(), "VLLM_KEY");
        assert!(ApiAuth::resolve_with(Some("MISSING_KEY"), env(&[])).is_err());
        assert!(ApiAuth::resolve_with(Some("EMPTY_KEY"), env(&[("EMPTY_KEY", "   ")])).is_err());
    }

    #[test]
    fn streaming_tools_normalization_and_multiturn_history() {
        let server = MockApiServer::start(vec![
            ScriptedResponse::Sse(vec![
                json!({"choices":[{"index":0,"delta":{"reasoning_content":"check path"},"finish_reason":null}]}).to_string(),
                json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"run_command","arguments":"{\"cmd\":"}}]},"finish_reason":null}]}).to_string(),
                json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"pwd\"}"}}]},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":100,"completion_tokens":20,"total_tokens":120,"prompt_tokens_details":{"cached_tokens":40}}}).to_string(),
            ]),
            ScriptedResponse::Sse(vec![
                json!({"choices":[{"index":0,"delta":{"content":"Current directory is /work."},"finish_reason":"stop"}],"usage":{"prompt_tokens":150,"completion_tokens":10,"total_tokens":160}}).to_string(),
            ]),
        ]);
        let mut engine =
            ApiChatEngine::connect(&setup(server.base_url.clone(), "test-model")).unwrap();
        let exec_tool = ToolSpec {
            name: "exec".into(),
            description: "Run shell command".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "command": {"type": "string", "x-aliases": ["cmd"]}
                },
                "required": ["command"],
                "additionalProperties": false,
                "x-name-aliases": ["run_command"]
            }),
        };
        let sid = engine
            .open(SessionSpec {
                label: "test".into(),
                system: "System header\n<tool_def_sep>\nRules.".into(),
                tools: vec![exec_tool],
                thinking: false,
                sampling: SamplingParams::default(),
                max_new_tokens: 256,
            })
            .unwrap();
        let mut events = Vec::new();
        let out = engine
            .step(
                sid,
                vec![
                    Message::System("cwd: /work".into()),
                    Message::User("show pwd".into()),
                ],
                &mut |ev| events.push(ev),
            )
            .unwrap();
        assert_eq!(out.stop, StopReason::EndOfTurn);
        assert_eq!(out.think, "check path");
        assert_eq!(out.tool_calls.len(), 1);
        assert_eq!(out.tool_calls[0].name, "exec");
        assert_eq!(out.tool_calls[0].str_arg("command"), Some("pwd"));
        assert_eq!(out.usage.cached_tokens, 40);
        assert_eq!(out.usage.prompt_tokens, 60);
        assert_eq!(out.usage.completion_tokens, 20);
        assert_eq!(engine.context_usage(sid), (120, 8192));

        engine.set_tool_choice(sid, ToolChoice::None).unwrap();
        let out2 = engine
            .step(sid, vec![Message::Tool("/work\n".into())], &mut |_| {})
            .unwrap();
        assert_eq!(out2.text, "Current directory is /work.");

        let reqs = server.requests();
        assert_eq!(reqs.len(), 2);
        // `<tool_def_sep>` removed and compatibility metadata stripped from schema.
        assert_eq!(reqs[0].body["messages"][0]["role"], "system");
        assert!(
            !reqs[0].body["messages"][0]["content"]
                .as_str()
                .unwrap()
                .contains("<tool_def_sep>")
        );
        assert!(
            reqs[0].body["tools"][0]["function"]["parameters"]
                .get("x-name-aliases")
                .is_none()
        );
        // Later Message::System and Message::User coalesced into one user turn.
        assert_eq!(reqs[0].body["messages"].as_array().unwrap().len(), 2);
        assert_eq!(reqs[0].body["messages"][1]["role"], "user");
        assert!(
            reqs[0].body["messages"][1]["content"]
                .as_str()
                .unwrap()
                .contains("<context>\ncwd: /work\n</context>")
        );
        assert!(reqs[0].body.get("chat_template_kwargs").is_none());
        assert_eq!(reqs[0].body["seed"], 7);
        // Second turn pairs tool result with call_1 and honors ToolChoice::None.
        assert_eq!(reqs[1].body["tool_choice"], "none");
        let msgs2 = reqs[1].body["messages"].as_array().unwrap();
        assert_eq!(msgs2[2]["role"], "assistant");
        assert_eq!(msgs2[2]["tool_calls"][0]["id"], "call_1");
        assert_eq!(msgs2[3]["role"], "tool");
        assert_eq!(msgs2[3]["tool_call_id"], "call_1");
        assert_eq!(msgs2[3]["content"], "/work\n");
    }

    #[test]
    fn context_full_triggers_rewind_and_compaction_preserving_user_answer() {
        let server = MockApiServer::start(vec![
            ScriptedResponse::Json(
                400,
                json!({"error":{"type":"exceed_context_size_error","message":"request exceeds the available context size"}}),
            ),
            ScriptedResponse::Json(
                200,
                json!({
                    "choices":[{"index":0,"message":{"role":"assistant","content":"recovered"},"finish_reason":"stop"}],
                    "usage":{"prompt_tokens":50,"completion_tokens":5,"total_tokens":55}
                }),
            ),
        ]);
        let mut engine =
            ApiChatEngine::connect(&setup(server.base_url.clone(), "test-model")).unwrap();
        let sid = engine
            .open(SessionSpec {
                label: "test".into(),
                system: "sys".into(),
                tools: vec![],
                thinking: false,
                sampling: SamplingParams::default(),
                max_new_tokens: 64,
            })
            .unwrap();
        let long_tool = "x".repeat(400);
        let long_answer = "u".repeat(400);
        let keep = engine.message_count(sid);
        assert_eq!(keep, 0);
        // First step hits ContextFull.
        let err = engine
            .step(
                sid,
                vec![
                    Message::Tool(long_tool.clone()),
                    Message::UserAnswer(long_answer.clone()),
                    Message::User("continue".into()),
                ],
                &mut |_| {},
            )
            .unwrap_err();
        assert!(matches!(err, EngineError::ContextFull { .. }), "{err}");
        // Compact tool results before retry; UserAnswer must remain intact.
        let changed = engine.compact_tool_results(sid, 0).unwrap();
        assert_eq!(changed, 1);
        engine.rewind(sid, 2).unwrap();
        assert_eq!(engine.message_count(sid), 2);
        let out = engine
            .step(sid, vec![Message::User("continue".into())], &mut |_| {})
            .unwrap();
        assert_eq!(out.text, "recovered");

        let reqs = server.requests();
        let sent = reqs[1].body["messages"][1]["content"].as_str().unwrap();
        assert!(sent.contains("older output omitted"), "{sent}");
        assert!(
            sent.contains(&long_answer),
            "UserAnswer must not be compacted"
        );
    }

    #[test]
    fn cancellation_stops_slow_stream_promptly() {
        let server = MockApiServer::start(vec![ScriptedResponse::SseSlow {
            first: json!({"choices":[{"index":0,"delta":{"content":"hel"},"finish_reason":null}]})
                .to_string(),
            delay: Duration::from_secs(3),
            rest: vec![
                json!({"choices":[{"index":0,"delta":{"content":"lo"},"finish_reason":"stop"}]})
                    .to_string(),
            ],
        }]);
        let mut engine =
            ApiChatEngine::connect(&setup(server.base_url.clone(), "test-model")).unwrap();
        let sid = engine
            .open(SessionSpec {
                label: "test".into(),
                system: "sys".into(),
                tools: vec![],
                thinking: false,
                sampling: SamplingParams::default(),
                max_new_tokens: 64,
            })
            .unwrap();
        let cancel = engine.cancel_handle();
        let started = Instant::now();
        let out = engine
            .step(sid, vec![Message::User("hi".into())], &mut |ev| {
                if matches!(ev, Event::Text(_)) {
                    cancel.cancel();
                }
            })
            .unwrap();
        assert_eq!(out.stop, StopReason::Cancelled);
        assert_eq!(out.text, "hel");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "cancellation waited too long: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn incomplete_stream_and_tool_choice_violation_fail_explicitly() {
        let server = MockApiServer::start(vec![
            ScriptedResponse::SseIncomplete(vec![
                json!({"choices":[{"index":0,"delta":{"content":"partial"},"finish_reason":null}]}).to_string(),
            ]),
            ScriptedResponse::Sse(vec![
                json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"c1","type":"function","function":{"name":"exec","arguments":"{\"command\":\"ls\"}"}}]},"finish_reason":"tool_calls"}]}).to_string(),
            ]),
        ]);
        let mut engine =
            ApiChatEngine::connect(&setup(server.base_url.clone(), "test-model")).unwrap();
        let sid = engine
            .open(SessionSpec {
                label: "test".into(),
                system: "sys".into(),
                tools: vec![nosh_core::tools::exec_spec()],
                thinking: false,
                sampling: SamplingParams::default(),
                max_new_tokens: 64,
            })
            .unwrap();
        let err = engine
            .step(sid, vec![Message::User("one".into())], &mut |_| {})
            .unwrap_err();
        assert!(err.to_string().contains("before completion"), "{err}");

        engine.rewind(sid, 0).unwrap();
        engine.set_tool_choice(sid, ToolChoice::None).unwrap();
        let err = engine
            .step(sid, vec![Message::User("two".into())], &mut |_| {})
            .unwrap_err();
        assert!(err.to_string().contains("tool_choice=none"), "{err}");
    }

    #[test]
    fn error_messages_redact_bearer_token_in_http_and_sse_paths() {
        let token = "sk-live-secret-token-98765";
        let server = MockApiServer::start(vec![
            ScriptedResponse::Json(
                401,
                json!({"error": {"message": format!("Invalid API key: {token}")}}),
            ),
            ScriptedResponse::Sse(vec![
                json!({"error": {"message": format!("Rejected bearer {token}")}}).to_string(),
            ]),
        ]);
        let mut engine =
            ApiChatEngine::connect(&setup(server.base_url.clone(), "test-model")).unwrap();
        engine.auth = Some(ApiAuth {
            token: token.into(),
            source: "TEST_KEY".into(),
        });
        let sid = engine
            .open(SessionSpec {
                label: "test".into(),
                system: "sys".into(),
                tools: vec![],
                thinking: false,
                sampling: SamplingParams::default(),
                max_new_tokens: 64,
            })
            .unwrap();

        let http_err = engine
            .step(sid, vec![Message::User("one".into())], &mut |_| {})
            .unwrap_err()
            .to_string();
        assert!(!http_err.contains(token), "{http_err}");
        assert!(http_err.contains("<redacted>"), "{http_err}");

        engine.rewind(sid, 0).unwrap();
        let sse_err = engine
            .step(sid, vec![Message::User("two".into())], &mut |_| {})
            .unwrap_err()
            .to_string();
        assert!(!sse_err.contains(token), "{sse_err}");
        assert!(sse_err.contains("<redacted>"), "{sse_err}");
    }

    #[test]
    fn forced_tool_choice_disables_parallel_calls_and_returns_at_most_one_call() {
        let server = MockApiServer::start(vec![ScriptedResponse::Sse(vec![
            json!({
                "choices":[{
                    "index":0,
                    "delta":{
                        "tool_calls":[
                            {"index":0,"id":"c1","type":"function","function":{"name":"exec","arguments":"{\"command\":\"pwd\"}"}},
                            {"index":1,"id":"c2","type":"function","function":{"name":"exec","arguments":"{\"command\":\"ls\"}"}}
                        ]
                    },
                    "finish_reason":"tool_calls"
                }]
            })
            .to_string(),
        ])]);
        let mut engine =
            ApiChatEngine::connect(&setup(server.base_url.clone(), "test-model")).unwrap();
        let sid = engine
            .open(SessionSpec {
                label: "test".into(),
                system: "sys".into(),
                tools: vec![nosh_core::tools::exec_spec()],
                thinking: false,
                sampling: SamplingParams::default(),
                max_new_tokens: 64,
            })
            .unwrap();
        engine.set_tool_choice(sid, ToolChoice::Required).unwrap();
        let out = engine
            .step(sid, vec![Message::User("run".into())], &mut |_| {})
            .unwrap();
        assert_eq!(out.tool_calls.len(), 1);
        assert_eq!(out.tool_calls[0].str_arg("command"), Some("pwd"));
        let reqs = server.requests();
        assert_eq!(reqs[0].body["tool_choice"], "required");
        assert_eq!(reqs[0].body["parallel_tool_calls"], false);
    }

    #[test]
    fn cancellation_during_prefill_closes_transport_and_isolates_next_request() {
        let (disconnect_tx, disconnect_rx) = mpsc::channel();
        let server = MockApiServer::start(vec![
            ScriptedResponse::SilentPrefill { disconnect_tx },
            ScriptedResponse::Sse(vec![
                json!({"choices":[{"index":0,"delta":{"content":"next ok"},"finish_reason":"stop"}]})
                    .to_string(),
            ]),
        ]);
        let mut engine =
            ApiChatEngine::connect(&setup(server.base_url.clone(), "test-model")).unwrap();
        let sid = engine
            .open(SessionSpec {
                label: "test".into(),
                system: "sys".into(),
                tools: vec![],
                thinking: false,
                sampling: SamplingParams::default(),
                max_new_tokens: 64,
            })
            .unwrap();
        let cancel = engine.cancel_handle();
        let trigger = cancel.clone();
        let timer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(80));
            trigger.cancel();
        });
        let started = Instant::now();
        let out = engine
            .step(sid, vec![Message::User("slow".into())], &mut |_| {})
            .unwrap();
        timer.join().unwrap();
        assert_eq!(out.stop, StopReason::Cancelled);
        assert!(started.elapsed() < Duration::from_secs(2));
        // Server must observe transport disconnect promptly instead of hanging on the slot.
        disconnect_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("cancelled request should close its TCP connection");

        // Resetting CancelHandle starts a clean follow-up request.
        cancel.reset();
        engine.rewind(sid, 0).unwrap();
        let next = engine
            .step(sid, vec![Message::User("next".into())], &mut |_| {})
            .unwrap();
        assert_eq!(next.stop, StopReason::EndOfTurn);
        assert_eq!(next.text, "next ok");
    }
}
