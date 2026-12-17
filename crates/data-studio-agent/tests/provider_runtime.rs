#![cfg(all(feature = "sqlite-storage", feature = "net"))]

use data_studio_agent::harness::*;
use serde_json::json;

fn mock(status: u16, body: &str) -> String {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let body = body.to_owned();
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let _ = stream.read(&mut [0; 8192]).unwrap();
        let size = body.len();
        write!(stream, "HTTP/1.1 {status} Test\r\nContent-Type: application/json\r\nContent-Length: {size}\r\nConnection: close\r\n\r\n{body}").unwrap();
    });
    url
}

#[tokio::test]
async fn invalid_manual_proxy_fails_before_any_provider_request() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let proxy = "bad proxy";
    let validation = validate_llm_config(
        "openai-compatible".into(),
        "fake-key".into(),
        "test".into(),
        Some(proxy.into()),
        Some("manual".into()),
        Some(url.clone()),
    )
    .await;
    let listing = list_llm_models(
        "openai-compatible".into(),
        "fake-key".into(),
        Some(proxy.into()),
        Some("manual".into()),
        Some(url.clone()),
    )
    .await;
    let strict =
        validate_llm_settings(&json!({"httpProxy":proxy,"proxyMode":"manual","baseUrl":url})).await;
    assert!(
        validation.is_err() && listing.is_err() && !strict.valid,
        "validate={validation:?}, list={listing:?}, strict={strict:?}"
    );
    for provider in ["anthropic", "openai"] {
        let step = run_agent_step(
            provider.into(),
            "test".into(),
            vec![json!({"role":"user","content":"test"})],
            vec![],
            Some(proxy.into()),
            Some("manual".into()),
            "fake-key".into(),
            Some(url.clone()),
        )
        .await
        .unwrap_err();
        assert!(step.to_lowercase().contains("proxy"));
    }
    listener.set_nonblocking(true).unwrap();
    assert_eq!(listener.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
}

#[tokio::test]
async fn same_origin_allows_custom_paths_and_empty_catalogs() {
    let url = mock(200, r#"{"data":[]}"#);
    let settings = json!({
        "proxyMode":"none",
        "baseUrl":format!("{url}/v1"),
        "modelsUrl":format!("{url}/custom/catalog"),
        "apiKey":"synthetic"
    });
    let result = validate_llm_settings(&settings).await;
    assert!(result.valid);
    assert_eq!(result.model_count, Some(0));
}

#[tokio::test]
async fn catalog_userinfo_is_not_allowed() {
    let settings = json!({
        "baseUrl":"http://127.0.0.1:1",
        "modelsUrl":"http://test:synthetic@127.0.0.1:1/models",
        "proxyMode":"none"
    });
    let result = validate_llm_settings(&settings).await;
    assert_eq!(result.error_category, Some(ErrorCategory::InvalidConfig));
    assert!(!result.error.unwrap().contains("synthetic"));
}

#[tokio::test]
async fn html_login_page_is_not_a_valid_catalog() {
    let v = validate_llm_settings(
        &json!({"baseUrl":mock(200,"<html>login</html>"),"proxyMode":"none"}),
    )
    .await;
    assert!(!v.valid, "{v:?}");
}

#[tokio::test]
async fn successful_http_status_does_not_mask_a_model_error() {
    let v = probe_llm_model(
        &json!({"baseUrl":mock(200,r#"{"error":{"message":"invalid model"}}"#),"proxyMode":"none"}),
        "test",
        5000,
    )
    .await;
    assert_ne!(v.status, "ok", "{v:?}");
}

#[tokio::test]
async fn sanitize_secrets_before_truncating_diagnostics() {
    let key = "synthetic-secret-key-0000";
    let v = validate_llm_settings(&json!({
        "baseUrl": mock(403, &format!("{}{key}", "x".repeat(224))),
        "proxyMode": "none",
        "customHeaders": {"x-tenant":key}
    }))
    .await;
    assert!(!v.error.unwrap().contains("synthetic-secret"));
}

#[tokio::test]
async fn cross_origin_catalog_never_receives_credentials() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let settings = json!({"baseUrl":"http://127.0.0.1:1","modelsUrl":url,"apiKey":"synthetic","proxyMode":"none"});
    assert!(list_llm_models_from_settings(&settings).await.is_err());
    assert!(!validate_llm_settings(&settings).await.valid);
    listener.set_nonblocking(true).unwrap();
    assert_eq!(listener.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
}

#[tokio::test]
async fn upgrade_desktop_v2() {
    use data_studio_agent::{
        storage::{db, session_store::SqliteSessionStore},
        traits::SessionStore,
    };
    let temp = tempfile::tempdir().unwrap();
    let db = db::open(&temp.path().join("agent.sqlite")).unwrap();
    db.0.lock().unwrap().execute_batch(
        "CREATE TABLE agent_sessions (
            id TEXT PRIMARY KEY, title TEXT NOT NULL, status TEXT NOT NULL DEFAULT 'idle',
            created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL,
            sources TEXT NOT NULL DEFAULT '[]', permissions_mode TEXT NOT NULL DEFAULT 'Ask',
            model_id TEXT, pinned_at INTEGER, archived_at INTEGER, title_customized INTEGER NOT NULL DEFAULT 0
        );
        INSERT INTO agent_sessions(id,title,created_at,updated_at,pinned_at) VALUES ('s1','Original',1,2,3);
        PRAGMA user_version=2;"
    ).unwrap();
    db::migrate(&db).unwrap();
    db::migrate(&db).unwrap();
    assert_eq!(db::get_schema_version(&db).unwrap(), 3);
    let store = SqliteSessionStore::new(db);
    let sessions = store.list_sessions(None, true).await.unwrap();
    assert_eq!(sessions[0].title, "Original");
    assert_eq!(sessions[0].pinned_at, Some(3));
    let audit = store.list_audit_entries(Default::default()).await;
    assert!(audit.unwrap().is_empty());
}
struct Sink;
impl data_studio_agent::traits::EventEmitter for Sink {
    fn emit(&self, _: &str, _: serde_json::Value) {}
}

#[tokio::test]
async fn repeated_compaction_keeps_the_four_recent_turns() {
    use data_studio_agent::{
        compact::{filter_to_post_boundary, run_compact_manual},
        storage::{db, session_store::SqliteSessionStore},
        traits::SessionStore,
    };
    let temp = tempfile::tempdir().unwrap();
    let db = db::open(&temp.path().join("agent.sqlite")).unwrap();
    db::migrate(&db).unwrap();
    let store = SqliteSessionStore::new(db);
    store.create_session("s", "Test", None, "Ask", None).await.unwrap();
    for n in 1..=5 {
        store.write_message(&format!("u{n}"), "s", "user", &format!("ask {n}")).await.unwrap();
        store
            .write_message(&format!("a{n}"), "s", "assistant", &format!("reply {n}"))
            .await
            .unwrap();
    }
    for _ in 1..=2 {
        let settings = json!({"baseUrl":mock(200,r#"{"choices":[{"message":{"content":"summary"}}]}"#),"proxyMode":"none"});
        run_compact_manual("s", &settings, &store, &Sink).await.unwrap().unwrap();
        let active = filter_to_post_boundary(store.load_all_messages("s").await.unwrap());
        let users: Vec<_> =
            active.iter().filter(|m| m.role == "user").map(|m| m.id.as_str()).collect();
        assert_eq!(users, vec!["u2", "u3", "u4", "u5"]);
    }
}

#[tokio::test]
async fn refused_manual_proxy_is_classified_as_proxy_error() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    let v = validate_llm_settings(
        &json!({"baseUrl":"http://127.0.0.1:1","proxyMode":"manual","httpProxy":proxy}),
    )
    .await;
    assert_eq!(v.error_category, Some(ErrorCategory::Proxy), "{v:?}");
}

#[test]
fn prompt_cache_opt_in() {
    use data_studio_agent::chat_formatter::{
        AnthropicChatFormatter, ChatFormatter, ChatRequestOptions,
    };
    let opts = ChatRequestOptions::from_settings(
        &json!({"provider":"anthropic","apiCompatibility":"anthropic"}),
    );
    let body = AnthropicChatFormatter.build_request_with_options(
        "claude-sonnet-4",
        Some("test"),
        &[],
        None,
        true,
        &opts,
    );
    assert!(!body.to_string().contains("cache_control"), "{body}");
}

#[test]
fn usage_is_requested_only_for_known_or_opted_in_providers() {
    use data_studio_agent::chat_formatter::{
        ChatFormatter, ChatRequestOptions, OpenAIChatFormatter,
    };
    for (settings, expected) in [
        (json!({"provider":"local","apiCompatibility":"local"}), false),
        (json!({"provider":"openai-compatible"}), false),
        (json!({"provider":"openai"}), true),
        (json!({"provider":"openai","includeUsage":false}), false),
        (json!({"provider":"custom","includeUsage":true}), true),
    ] {
        let opts = ChatRequestOptions::from_settings(&settings);
        let body = OpenAIChatFormatter::new().build_request_with_options(
            "test",
            None,
            &[],
            None,
            true,
            &opts,
        );
        assert_eq!(body.get("stream_options").is_some(), expected, "{body}");
    }
}
