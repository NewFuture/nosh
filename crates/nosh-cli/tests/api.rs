//! End-to-end CLI tests for the OpenAI-compatible external API backend.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

struct RecordedRequest {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: Value,
}

struct MockServer {
    base_url: String,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl MockServer {
    fn start(replies: Vec<Vec<Value>>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let sink = requests.clone();
        let handle = std::thread::spawn(move || {
            for chunks in replies {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let request = read_request(&mut stream);
                sink.lock().unwrap().push(request);
                let header = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
                let _ = stream.write_all(header.as_bytes());
                for chunk in chunks {
                    let _ = stream.write_all(
                        format!("data: {}\n\n", serde_json::to_string(&chunk).unwrap()).as_bytes(),
                    );
                }
                let _ = stream.write_all(b"data: [DONE]\n\n");
                let _ = stream.flush();
            }
        });
        Self {
            base_url: format!("http://{addr}/v1"),
            requests,
            handle: Some(handle),
        }
    }

    fn take_requests(&mut self) -> Vec<RecordedRequest> {
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        std::mem::take(&mut *self.requests.lock().unwrap())
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn read_request(stream: &mut std::net::TcpStream) -> RecordedRequest {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let path = parts.next().unwrap_or("").to_string();
    let mut headers = HashMap::new();
    let mut content_length = 0usize;
    loop {
        line.clear();
        reader.read_line(&mut line).unwrap();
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
        reader.read_exact(&mut body_bytes).unwrap();
    }
    let body = if body_bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&body_bytes).unwrap_or(Value::Null)
    };
    RecordedRequest {
        method,
        path,
        headers,
        body,
    }
}

fn nosh(home: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_nosh"));
    command
        .env("NOSH_HOME", home)
        .env("NOSH_LANG", "en")
        .env_remove("NOSH_MODEL")
        .env_remove("NOSH_MODEL_PATH")
        .env_remove("NOSH_API_BASE")
        .env_remove("NOSH_API_KEY")
        .env_remove("NOSH_DISABLE_AI")
        .env_remove("NOSH_EVAL_WORKER")
        .env_remove("NOSH_EVAL_TRACE")
        .stdin(Stdio::null());
    command
}

#[test]
fn suggest_and_doctor_work_with_offline_flag_and_api_key_env() {
    let home = tempfile::tempdir().unwrap();
    let mut server = MockServer::start(vec![vec![json!({
        "choices":[{
            "index":0,
            "delta":{"content":"printf hello"},
            "finish_reason":"stop"
        }],
        "usage":{"prompt_tokens":42,"completion_tokens":4,"total_tokens":46}
    })]]);

    std::fs::write(
        home.path().join("config.toml"),
        format!(
            "[model]\nid = \"LFM3-1.7B\"\napi_base = \"{}\"\napi_key_env = \"TEST_LOCAL_API_KEY\"\n",
            server.base_url
        ),
    )
    .unwrap();

    let doctor = nosh(home.path())
        .env("TEST_LOCAL_API_KEY", "secret-token")
        .args(["--offline", "doctor"])
        .output()
        .unwrap();
    assert!(
        doctor.status.success(),
        "{}",
        String::from_utf8_lossy(&doctor.stderr)
    );
    let doctor_err = String::from_utf8_lossy(&doctor.stderr);
    assert!(doctor_err.contains("LFM3-1.7B"), "{doctor_err}");
    assert!(doctor_err.contains("TEST_LOCAL_API_KEY"), "{doctor_err}");
    assert!(!doctor_err.contains("secret-token"), "{doctor_err}");

    let suggest = nosh(home.path())
        .env("TEST_LOCAL_API_KEY", "secret-token")
        .args(["--offline", "-s", "print hello"])
        .output()
        .unwrap();
    assert!(
        suggest.status.success(),
        "{}",
        String::from_utf8_lossy(&suggest.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&suggest.stdout).trim(),
        "printf hello"
    );

    let reqs = server.take_requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].method, "POST");
    assert_eq!(reqs[0].path, "/v1/chat/completions");
    assert_eq!(reqs[0].body["model"], "LFM3-1.7B");
    assert_eq!(
        reqs[0].headers.get("authorization").map(String::as_str),
        Some("Bearer secret-token")
    );
}

#[test]
fn agent_executes_tool_calls_through_api_backend_and_preserves_approval_and_trace() {
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let trace = home.path().join("trace.jsonl");
    std::fs::write(workspace.path().join("note.txt"), "hello from workspace\n").unwrap();

    let mut server = MockServer::start(vec![
        // Turn 1: model calls read_file (auto-allowed safe read).
        vec![json!({
            "choices":[{
                "index":0,
                "delta":{"tool_calls":[{"index":0,"id":"call_read","type":"function","function":{"name":"read_file","arguments":"{\"path\":\"note.txt\"}"}}]},
                "finish_reason":"tool_calls"
            }],
            "usage":{"prompt_tokens":80,"completion_tokens":12,"total_tokens":92}
        })],
        // Turn 2: model summarizes file content.
        vec![json!({
            "choices":[{
                "index":0,
                "delta":{"content":"note.txt says: hello from workspace"},
                "finish_reason":"stop"
            }],
            "usage":{"prompt_tokens":120,"completion_tokens":10,"total_tokens":130}
        })],
    ]);

    std::fs::write(
        home.path().join("config.toml"),
        format!(
            "[model]\napi_base = \"{}\"\nid = \"local-test\"\n",
            server.base_url
        ),
    )
    .unwrap();

    let output = nosh(home.path())
        .current_dir(workspace.path())
        .env("NOSH_EVAL_TRACE", &trace)
        .args(["--offline", "-a", "read note.txt"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("hello from workspace"), "{stdout}");

    let trace_text = std::fs::read_to_string(&trace).unwrap();
    assert!(trace_text.contains("\"backend\":\"api\""), "{trace_text}");
    assert!(
        trace_text.contains("\"model\":\"local-test\""),
        "{trace_text}"
    );

    let reqs = server.take_requests();
    assert_eq!(reqs.len(), 2);
    let msgs2 = reqs[1].body["messages"].as_array().unwrap();
    assert!(msgs2.iter().any(|m| {
        m["role"] == "tool"
            && m["tool_call_id"] == "call_read"
            && m["content"]
                .as_str()
                .is_some_and(|c| c.contains("hello from workspace"))
    }));
}

#[test]
fn missing_api_key_env_and_missing_model_fail_explicitly() {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("config.toml"),
        "[model]\nid = \"local-test\"\napi_base = \"http://127.0.0.1:1/v1\"\napi_key_env = \"NOSH_TEST_UNSET_KEY\"\n",
    )
    .unwrap();

    let missing_auth = nosh(home.path())
        .args(["-s", "list files"])
        .output()
        .unwrap();
    assert_eq!(missing_auth.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&missing_auth.stderr);
    assert!(stderr.contains("NOSH_TEST_UNSET_KEY"), "{stderr}");

    let missing_model = nosh(home.path())
        .env("NOSH_API_BASE", "http://127.0.0.1:1/v1")
        .args(["-s", "list files"])
        .output()
        .unwrap();
    assert_eq!(missing_model.status.code(), Some(2));
}
