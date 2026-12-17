#![cfg(all(feature = "sqlite-storage", feature = "net"))]

use std::sync::atomic::{AtomicUsize, Ordering};

use data_studio_agent::{
    compact::{filter_to_post_boundary, run_compact_manual},
    harness::{
        list_llm_models_from_settings, probe_llm_model, validate_llm_config, validate_llm_settings,
    },
    loop_runner::{confirm_tool_call, run_agent_loop},
    storage::{db, session_store::SqliteSessionStore},
    tool_executor::{ToolEnvelope, ToolExecutor, ToolResultMetadata},
    traits::{ConfirmMap, EventEmitter, SessionStore},
};
use serde_json::{json, Value};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    task::JoinHandle,
};

async fn mock(status: u16, mime: &'static str, body: String) -> (String, JoinHandle<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let request = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut stream = BufReader::new(socket);
        let mut headers = String::new();
        while !headers.ends_with("\r\n\r\n") {
            assert_ne!(stream.read_line(&mut headers).await.unwrap(), 0);
        }
        let size = headers
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().unwrap())
            })
            .unwrap_or(0);
        stream.read_exact(&mut vec![0; size]).await.unwrap();
        let reply = format!(
            "HTTP/1.1 {status} Test\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()
        );
        stream.write_all(reply.as_bytes()).await.unwrap();
        headers
    });
    (url, request)
}

async fn provider(body: Value) -> (String, JoinHandle<String>) {
    mock(200, "application/json", body.to_string()).await
}

#[tokio::test]
async fn reject_a_cross_origin_catalog_before_sending_provider_credentials() {
    let (url, request) = provider(json!({"data":[]})).await;
    let settings = json!({
        "baseUrl":"http://127.0.0.1:1", "modelsUrl":url, "proxyMode":"none",
        "apiKey":"synthetic", "customHeaders":{"X-Tenant":"dummy-tenant"}
    });
    assert!(list_llm_models_from_settings(&settings).await.is_err());
    assert!(!validate_llm_settings(&settings).await.valid);
    assert!(!request.is_finished());
}

#[tokio::test]
async fn invalid_manual_proxy_must_block_legacy_validation() {
    let (url, request) = provider(json!({"data":[]})).await;
    let result = validate_llm_config(
        "openai-compatible".into(),
        "synthetic".into(),
        "test-model".into(),
        Some("bad proxy".into()),
        Some("manual".into()),
        Some(url),
    )
    .await;
    assert!(result.unwrap_err().to_lowercase().contains("proxy"));
    assert!(!request.is_finished());
}

#[tokio::test]
async fn redact_before_truncation_in_catalog_and_probe_diagnostics() {
    let secret = "synthetic-secret-key-0000";
    for probe in [false, true] {
        let (url, request) = mock(403, "text/plain", format!("{}{secret}", "x".repeat(224))).await;
        let settings =
            json!({"baseUrl":url, "proxyMode":"none", "customHeaders":{"x-tenant":secret}});
        let message = if probe {
            probe_llm_model(&settings, "test-model", 5000).await.error
        } else {
            validate_llm_settings(&settings).await.error
        }
        .unwrap();
        assert!(request.await.unwrap().contains(secret));
        assert!(message.contains("403") && !message.contains("synthetic-secret"));
    }
}

#[tokio::test]
async fn http_success_alone_does_not_validate_models() {
    let (catalog, _) = mock(200, "text/html", "<html>login</html>".into()).await;
    let (model, _) = provider(json!({"error":{"message":"invalid model"}})).await;
    let catalog_status =
        validate_llm_settings(&json!({"baseUrl":catalog, "proxyMode":"none"})).await;
    let probe =
        probe_llm_model(&json!({"baseUrl":model, "proxyMode":"none"}), "test-model", 5000).await;
    assert!(!catalog_status.valid);
    assert_eq!(probe.status, "failed");
}

fn session() -> (tempfile::TempDir, SqliteSessionStore) {
    let temp = tempfile::tempdir().unwrap();
    let db = db::open(&temp.path().join("agent.sqlite")).unwrap();
    db::migrate(&db).unwrap();
    db.0.lock()
        .unwrap()
        .execute_batch(
            "INSERT INTO agent_sessions (id,title,created_at,updated_at) VALUES ('s','Chat',1,1);",
        )
        .unwrap();
    (temp, SqliteSessionStore::new(db))
}

#[derive(Default)]
struct TestHost {
    confirms: ConfirmMap,
    calls: AtomicUsize,
}

impl EventEmitter for TestHost {
    fn emit(&self, event: &str, payload: Value) {
        if event == "agent-loop-tool-call" {
            confirm_tool_call(payload["tool_call_id"].as_str().unwrap(), true, &self.confirms)
                .unwrap();
        }
    }
}

#[async_trait::async_trait]
impl ToolExecutor for TestHost {
    async fn execute(&self, name: &str, _: &Value, _: &Value) -> Result<ToolEnvelope, String> {
        assert_eq!(name, "lookup");
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(ToolEnvelope {
            summary: "ok".into(),
            full_result: "ok".into(),
            metadata: ToolResultMetadata {
                tool_name: "lookup".into(),
                duration_ms: 0,
                truncated: false,
            },
        })
    }
}

#[tokio::test]
async fn incomplete_summary_preserves_all_turns_and_writes_no_boundary() {
    let (_temp, store) = session();
    for n in 1..=5 {
        store.write_message(&format!("u{n}"), "s", "user", &format!("ask {n}")).await.unwrap();
        store
            .write_message(&format!("a{n}"), "s", "assistant", &format!("reply {n}"))
            .await
            .unwrap();
    }
    let (url, request) = provider(json!({
        "object":"response","status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},
        "output":[{"type":"message","role":"assistant","status":"incomplete",
            "content":[{"type":"output_text","text":"## What We Were"}]}]
    })).await;
    let settings =
        json!({"baseUrl":url,"apiStyle":"responses","proxyMode":"none","model":"test-model"});
    let result = run_compact_manual("s", &settings, &store, &TestHost::default()).await;
    assert!(request.await.unwrap().starts_with("POST /v1/responses "));
    assert!(result.is_err());
    let history = store.load_all_messages("s").await.unwrap();
    assert_eq!(history.len(), 10);
    let active = filter_to_post_boundary(history);
    let users: Vec<_> = active.iter().filter(|m| m.role == "user").map(|m| m.id.as_str()).collect();
    assert_eq!(users, ["u1", "u2", "u3", "u4", "u5"]);
}

async fn count_calls(arguments: &str, terminal: &str) -> usize {
    let (_temp, store) = session();
    let host = TestHost::default();
    let events = [
        json!({"type":"response.output_item.added", "output_index":0, "item":{"type":"reasoning"}}),
        json!({"type":"response.output_item.added", "output_index":1,
            "item":{"type":"function_call","name":"lookup","call_id":"call_1","arguments":""}}),
        json!({"type":"response.function_call_arguments.delta", "output_index":1, "delta":arguments}),
    ];
    let mut data: String = events.iter().map(|e| format!("data: {e}\r\n\r\n")).collect();
    data.push_str(terminal);
    let (url, request) = mock(200, "text/event-stream", data).await;
    let settings = json!({
        "baseUrl":url,"apiStyle":"responses","proxyMode":"none","model":"test-model",
        "autoCompact":false,"maxIterations":1,
        "tools":[{"type":"function","function":{"name":"lookup","parameters":{"type":"object","properties":{}}}}]
    });
    let cancel_map = Default::default();
    let run = run_agent_loop(
        "s",
        "test",
        &settings,
        &store,
        &host,
        &host,
        Default::default(),
        json!({}),
        &host.confirms,
        &cancel_map,
        &|_| false,
        &|_, _| false,
    );
    let result = tokio::time::timeout(std::time::Duration::from_secs(15), run).await.unwrap();
    assert!(request.await.unwrap().starts_with("POST /v1/responses "));
    if terminal == COMPLETED && arguments == "{}" {
        result.unwrap();
    }
    host.calls.load(Ordering::SeqCst)
}

const COMPLETED: &str = r#"data: {"type":"response.completed","response":{"status":"completed"}}"#;

#[tokio::test]
async fn only_complete_responses_can_dispatch_valid_tool_calls() {
    assert_eq!(count_calls("{}", COMPLETED).await, 1);
    for terminal in [
        r#"data: {"type":"response.failed","response":{"error":{"message":"test"}}}"#,
        r#"data: {"type":"response.cancelled"}"#,
        r#"data: {"type":"response.incomplete"}"#,
        r#"data: {"type":"response.completed","response":{"status":"incomplete"}}"#,
        "data: [DONE]",
        "",
    ] {
        assert_eq!(count_calls("{}", terminal).await, 0, "{terminal}");
    }
    for args in ["", "{", "null", "[]"] {
        assert_eq!(count_calls(args, COMPLETED).await, 0, "{args}");
    }
}
