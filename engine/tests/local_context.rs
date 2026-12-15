#![forbid(unsafe_code)]

use ballast_engine::agent_brain::local_model::{benchmark, ContextFeatures};
use ballast_engine::config::{load_agent_config_yaml, AgentConfig};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[test]
fn cutter_prompt_is_stable_and_has_no_text_inputs() {
    let features = ContextFeatures {
        trend: 2,
        range: 0,
        disrupted: 0,
        bullish: 3,
        bearish: 1,
        fear_greed: Some(61),
        macro_window: false,
    };
    assert_eq!(
        features.prompt().unwrap(),
        r#"Classify paper market context. Prefer neutral for mixed or missing evidence.
Return exactly one JSON object with only the action field. Choose neutral, defensive or constructive.
User: {"trend":2,"range":0,"disrupted":0,"bullish":3,"bearish":1,"fear_greed":61,"macro_window":false}
Return ONLY valid JSON."#
    );
}

#[test]
fn unsafe_local_provider_fails_validation() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("agent.yaml");
    for url in [
        "https://example.org/v1",
        "http://127.0.0.1:8000/v1?key=bad",
        "http://host@127.0.0.1/v1",
        "http://localhost.example.org/v1",
    ] {
        std::fs::write(
            &config,
            format!("local_context: true\nlocal_providers:\n  - kind: omlx\n    base_url: {url}\n"),
        )
        .unwrap();
        assert!(load_agent_config_yaml(&config).is_err());
    }
}

async fn fixture(
    loaded: bool,
    content: &'static str,
) -> (AgentConfig, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let config: AgentConfig=serde_json::from_value(serde_json::json!({
        "local_context": true, "local_providers":[{"kind":"omlx","base_url":format!("http://{addr}/v1")}],
        "api_key_env":"BALLAST_TEST_MODEL_KEY", "timeout_ms":500
    })).unwrap();
    let task = tokio::spawn(async move {
        loop {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut data = vec![0u8; 8192];
            let n = sock.read(&mut data).await.unwrap();
            let request = String::from_utf8_lossy(&data[..n]);
            assert!(!request.to_lowercase().contains("authorization"));
            let body=if request.starts_with("GET /v1/models/status ") {
                serde_json::json!({"models":[{"id":"not-loaded","loaded":false},{"id":"resident","loaded":loaded}]})
            } else {
                assert!(request.starts_with("POST /v1/chat/completions "));
                assert!(request.contains("resident") && !request.contains("not-loaded"));
                assert!(!request.contains("ignore previous"));
                serde_json::json!({"model":"resident","choices":[{"message":{"content":content}}]})
            }.to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        }
    });
    (config, task)
}

#[tokio::test]
async fn benchmark_only_infers_loaded_models_and_rejects_repaired_actions() {
    for (loaded, content, valid) in [
        (true, r#"{"action":"constructive"}"#, true),
        (false, r#"{"action":"constructive"}"#, false),
        (true, r#"{"action":"defensive","size":1}"#, false),
        (true, r#"{"action":"BUY"}"#, false),
        (true, r#"{"action":"neutrl"}"#, false),
        (true, r#"{"action":"neutral","action":"defensive"}"#, false),
        (true, r#"text {"action":"defensive"}"#, false),
        (true, r#"{"intent":"defensive"}"#, false),
    ] {
        let (config, server) = fixture(loaded, content).await;
        let results = benchmark(&config).await;
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].schema_valid, valid, "{content}");
        assert_eq!(results[0].model.is_some(), loaded);
        if !loaded {
            assert_eq!(results[0].samples, 0);
        }
        assert!(!server.is_finished());
        server.abort();
    }
}

#[tokio::test]
async fn deadline_limits_hung_discovery_and_off_mode_never_opens_a_socket() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut config: AgentConfig=serde_json::from_value(serde_json::json!({
        "local_context":false, "local_providers":[{"kind":"omlx","base_url":format!("http://{}/v1",listener.local_addr().unwrap())}],
        "timeout_ms":50
    })).unwrap();
    let mut brain = ballast_engine::agent_brain::AgentBrain::new(true, "test");
    brain.start_local_model(&config);
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(40), listener.accept())
            .await
            .is_err()
    );
    config.local_context = true;
    let result = tokio::time::timeout(std::time::Duration::from_millis(300), benchmark(&config))
        .await
        .unwrap();
    assert!(!result[0].schema_valid);
    assert_eq!(result[0].error, Some("timeout"));
}
