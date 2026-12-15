#![forbid(unsafe_code)]

//! Generic OpenAI-compatible client configuration, spool queue, prompt guard,
//! and `check-agent` contract tests for issue #27.

use ballast_engine::agent_client::{
    meta_filter_request_payload, prompt_contains_scaffold_ceilings,
    validate_prompt_no_scaffold_ceilings, CheckAgentReport, FeatureSnapshotV1, MetaFilterAction,
    MetaFilterResponseV1, OpenAiMetaFilterClient, SignalDocumentV1, SignalHorizon, SignalIntent,
    SignalSource, SpoolQueue, DEFAULT_SPOOL_MAX_ENTRIES, META_FILTER_SYSTEM_PROMPT,
};
use ballast_engine::config::{load_agent_config_yaml, AgentConfig, AgentMode};
use ballast_engine::regime::Regime;
use ballast_engine::signal::{Side, Venue};
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tempfile::tempdir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

fn snapshot() -> FeatureSnapshotV1 {
    FeatureSnapshotV1 {
        feature_schema_version: 1,
        symbol: "BTC/GBP".to_owned(),
        regime: Regime::Trend,
        strategy_id: "strategy_a_trend_breakout".to_owned(),
        candle_close_utc: "2026-12-12T18:00:00Z".to_owned(),
        spread_bps: "5".to_owned(),
        expected_move_bps: 150,
        round_trip_cost_bps: 50,
        day_pnl_bps: 10,
        open_positions: 0,
        indicators: BTreeMap::new(),
    }
}

fn sample_signal(id: &str, emitted_at: &str) -> SignalDocumentV1 {
    SignalDocumentV1 {
        signal_id: id.to_owned(),
        emitted_at: emitted_at.to_owned(),
        source: SignalSource::Api,
        venue: Venue::Paper,
        symbol: "BTC/GBP".to_owned(),
        base_asset: "BTC".to_owned(),
        quote_asset: "GBP".to_owned(),
        side: Side::Buy,
        intent: SignalIntent::Enter,
        confidence: 0.75,
        horizon: SignalHorizon::Intraday,
        rationale: "spool fixture signal".to_owned(),
        suggested_notional_quote: Some("100.00".to_owned()),
    }
}

fn agent_config(mode: AgentMode, base_url: &str, spool_dir: &Path) -> AgentConfig {
    AgentConfig {
        mode,
        base_url: base_url.to_owned(),
        model: "generic-openai-model".to_owned(),
        api_key_env: String::new(),
        spool_dir: spool_dir.to_string_lossy().into_owned(),
        feature_schema_version: 1,
        timeout_ms: 250,
        ..AgentConfig::default()
    }
}

#[derive(Clone)]
enum MockReply {
    Decision {
        action: &'static str,
        multiplier: &'static str,
        prompt_tokens: u64,
        completion_tokens: u64,
    },
    RawBody {
        status: &'static str,
        body: &'static str,
        delay: Duration,
    },
}

async fn spawn_mock(reply: MockReply) -> (SocketAddr, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_server = Arc::clone(&hits);
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let hits = Arc::clone(&hits_server);
            let reply = reply.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await;
                hits.fetch_add(1, Ordering::SeqCst);
                let (status, body) = match reply {
                    MockReply::Decision {
                        action,
                        multiplier,
                        prompt_tokens,
                        completion_tokens,
                    } => {
                        let inner = serde_json::json!({
                            "feature_schema_version": 1,
                            "action": action,
                            "size_multiplier": multiplier,
                            "confidence": "0.9",
                            "rationale": "fixture decision"
                        })
                        .to_string();
                        let body = serde_json::json!({
                            "choices": [{"message": {"content": inner}}],
                            "usage": {
                                "prompt_tokens": prompt_tokens,
                                "completion_tokens": completion_tokens
                            }
                        })
                        .to_string();
                        ("200 OK", body)
                    }
                    MockReply::RawBody {
                        status,
                        body,
                        delay,
                    } => {
                        if !delay.is_zero() {
                            tokio::time::sleep(delay).await;
                        }
                        (status, body.to_owned())
                    }
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });
    (addr, hits)
}

#[tokio::test]
async fn default_config_is_off_and_off_mode_opens_no_socket() {
    assert_eq!(AgentConfig::default().mode, AgentMode::Off);
    let example = load_agent_config_yaml(Path::new("../config/agent.example.yaml")).unwrap();
    assert_eq!(example.mode, AgentMode::Off);

    let dir = tempdir().unwrap();
    let (addr, hits) = spawn_mock(MockReply::Decision {
        action: "approve",
        multiplier: "1",
        prompt_tokens: 10,
        completion_tokens: 5,
    })
    .await;
    let cfg = agent_config(AgentMode::Off, &format!("http://{addr}/v1"), dir.path());
    let client = OpenAiMetaFilterClient::new(cfg).unwrap();
    let out = client.evaluate_with_usage(&snapshot()).await.unwrap();
    assert_eq!(out.response.action, MetaFilterAction::Approve);
    assert_eq!(out.usage.total_tokens(), 0);
    let report = client.check_agent_report(false).await;
    assert!(report.disabled);
    assert!(!report.reachable);
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "mode off must not make any outbound HTTP call"
    );
}

#[test]
fn generic_openai_config_parses_base_url_model_and_key_reference_only() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("agent.yaml");
    std::fs::write(
        &path,
        "mode: meta_filter\nbase_url: \"http://127.0.0.1:11434/v1\"\nmodel: \"llama3.1:8b\"\napi_key_env: \"BALLAST_TEST_MODEL_KEY\"\n",
    )
    .unwrap();
    let cfg = load_agent_config_yaml(&path).unwrap();
    assert_eq!(cfg.mode, AgentMode::MetaFilter);
    assert_eq!(cfg.base_url, "http://127.0.0.1:11434/v1");
    assert_eq!(cfg.model, "llama3.1:8b");
    assert_eq!(cfg.api_key_env, "BALLAST_TEST_MODEL_KEY");

    // A literal secret field is not part of the config schema and is rejected.
    let literal = dir.path().join("literal.yaml");
    std::fs::write(
        &literal,
        "mode: meta_filter\nbase_url: \"http://127.0.0.1:11434/v1\"\nmodel: \"m\"\napi_key: \"fixture-not-a-real-key\"\n",
    )
    .unwrap();
    assert!(load_agent_config_yaml(&literal).is_err());

    // A credential-looking api_key_env value is likewise rejected.
    let secret_ref = dir.path().join("secret-ref.yaml");
    std::fs::write(
        &secret_ref,
        "mode: meta_filter\nbase_url: \"http://127.0.0.1:11434/v1\"\nmodel: \"m\"\napi_key_env: \"fixture=not-a-real-key\"\n",
    )
    .unwrap();
    assert!(load_agent_config_yaml(&secret_ref).is_err());

    let example = std::fs::read_to_string("../config/agent.example.yaml").unwrap();
    assert!(!example.contains("sk-"));
    assert!(example.contains("api_key_env"));
    let env_example = std::fs::read_to_string("../config/.env.example").unwrap();
    assert!(env_example.contains("BALLAST_SIGNAL_SPOOL=agent/spool"));
    assert!(env_example.contains("BALLAST_MODEL_KEYCHAIN_ACCOUNT"));
    assert!(!env_example.contains("sk-"));
}

#[tokio::test]
async fn meta_filter_mock_covers_approve_scale_veto_and_rejects_scale_up() {
    let dir = tempdir().unwrap();
    let (addr, hits) = spawn_mock(MockReply::Decision {
        action: "scale",
        multiplier: "0.5",
        prompt_tokens: 120,
        completion_tokens: 30,
    })
    .await;
    let cfg = agent_config(
        AgentMode::MetaFilter,
        &format!("http://{addr}/v1"),
        dir.path(),
    );
    let client = OpenAiMetaFilterClient::new(cfg.clone()).unwrap();
    let eval = client.evaluate_with_usage(&snapshot()).await.unwrap();
    assert_eq!(eval.response.action, MetaFilterAction::Scale);
    assert_eq!(
        eval.response.validated_multiplier().unwrap(),
        rust_decimal::Decimal::new(5, 1)
    );
    assert_eq!(eval.usage.prompt_tokens, 120);
    assert_eq!(eval.usage.completion_tokens, 30);
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    // Scale-up above strategy intent is rejected by the client and by the
    // quantity helper, never increasing size.
    let (up_addr, _) = spawn_mock(MockReply::Decision {
        action: "scale",
        multiplier: "1.5",
        prompt_tokens: 1,
        completion_tokens: 1,
    })
    .await;
    let up_cfg = agent_config(
        AgentMode::MetaFilter,
        &format!("http://{up_addr}/v1"),
        dir.path(),
    );
    let up_client = OpenAiMetaFilterClient::new(up_cfg).unwrap();
    assert!(up_client.evaluate(&snapshot()).await.is_err());
    let response = MetaFilterResponseV1 {
        feature_schema_version: 1,
        action: MetaFilterAction::Scale,
        size_multiplier: "1.5".to_owned(),
        confidence: "1".to_owned(),
        rationale: "scale up".to_owned(),
    };
    assert!(ballast_engine::agent_client::filtered_quantity(
        rust_decimal::Decimal::new(10, 0),
        &response
    )
    .is_err());
}

#[tokio::test]
async fn transport_failures_are_errors_and_never_leak_the_api_key() {
    let dir = tempdir().unwrap();
    let (addr, _) = spawn_mock(MockReply::RawBody {
        status: "200 OK",
        body: "not-json",
        delay: Duration::ZERO,
    })
    .await;
    let cfg = agent_config(
        AgentMode::MetaFilter,
        &format!("http://{addr}/v1"),
        dir.path(),
    );
    let client = OpenAiMetaFilterClient::new(cfg).unwrap();
    assert!(client.evaluate(&snapshot()).await.is_err());

    let (slow_addr, _) = spawn_mock(MockReply::RawBody {
        status: "200 OK",
        body: "{}",
        delay: Duration::from_millis(400),
    })
    .await;
    let slow_cfg = agent_config(
        AgentMode::MetaFilter,
        &format!("http://{slow_addr}/v1"),
        dir.path(),
    );
    let slow_client = OpenAiMetaFilterClient::new(slow_cfg).unwrap();
    assert!(slow_client.evaluate(&snapshot()).await.is_err());

    // Connection failure: bind then drop the listener.
    let dead_addr = {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        listener.local_addr().unwrap()
    };
    let dead_cfg = agent_config(
        AgentMode::MetaFilter,
        &format!("http://{dead_addr}/v1"),
        dir.path(),
    );
    let dead_client = OpenAiMetaFilterClient::new(dead_cfg).unwrap();
    assert!(dead_client.evaluate(&snapshot()).await.is_err());

    // A server error must not echo the secret key in its message.
    let key_var = "BALLAST_TEST_SECRET_ECHO_KEY";
    std::env::set_var(key_var, "fixture-key-value-not-real");
    let (err_addr, _) = spawn_mock(MockReply::RawBody {
        status: "401 Unauthorized",
        body: "{\"error\":\"denied\"}",
        delay: Duration::ZERO,
    })
    .await;
    let mut err_cfg = agent_config(
        AgentMode::MetaFilter,
        &format!("http://{err_addr}/v1"),
        dir.path(),
    );
    err_cfg.api_key_env = key_var.to_owned();
    let err_client = OpenAiMetaFilterClient::new(err_cfg).unwrap();
    let err = err_client.evaluate(&snapshot()).await.unwrap_err();
    assert!(!err.contains("fixture-key-value-not-real"));
    std::env::remove_var(key_var);
}

#[test]
fn prompt_guard_rejects_scaffold_ceilings_fixture_and_built_prompt_is_clean() {
    let unsafe_prompt = include_str!("../../tests/fixtures/prompt-with-ceilings.txt");
    assert!(prompt_contains_scaffold_ceilings(unsafe_prompt));
    assert!(validate_prompt_no_scaffold_ceilings(unsafe_prompt).is_err());
    assert!(!prompt_contains_scaffold_ceilings(
        META_FILTER_SYSTEM_PROMPT
    ));
    assert!(validate_prompt_no_scaffold_ceilings(META_FILTER_SYSTEM_PROMPT).is_ok());

    let cfg = AgentConfig {
        mode: AgentMode::MetaFilter,
        base_url: "http://127.0.0.1:8080/v1".to_owned(),
        ..AgentConfig::default()
    };
    let payload = meta_filter_request_payload(&cfg, &snapshot()).unwrap();
    let text = payload.to_string();
    assert!(!text.contains("max_position_notional"));
    assert!(!text.contains("max_gross_exposure"));
    assert!(!text.contains("max_daily_drawdown"));
    assert!(!text.contains("allowlist"));
    assert!(!text.contains("500.00"));
    assert!(!text.contains("1000.00"));
}

#[test]
fn spool_enqueue_dequeue_bound_and_recovery() {
    let dir = tempdir().unwrap();
    let spool_dir = dir.path().join("spool");
    let queue = SpoolQueue::new(&spool_dir, DEFAULT_SPOOL_MAX_ENTRIES);

    let first = sample_signal(
        "3f1a6c2e-7b14-4d0a-9c2e-6a1b8d4e0f77",
        "2026-12-12T18:00:00Z",
    );
    let mut second = sample_signal(
        "4f1a6c2e-7b14-4d0a-9c2e-6a1b8d4e0f77",
        "2026-12-12T18:05:00Z",
    );
    second.suggested_notional_quote = None;
    first.validate().unwrap();
    second.validate().unwrap();

    queue.enqueue(&first).unwrap();
    queue.enqueue(&second).unwrap();
    assert_eq!(queue.len(), 2);

    // Files are schema-shaped JSON documents in the spool directory.
    let mut files: Vec<_> = std::fs::read_dir(&spool_dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("json"))
        .collect();
    files.sort();
    assert_eq!(files.len(), 2);
    let raw: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&files[0]).unwrap()).unwrap();
    assert_eq!(raw["source"], "api");
    assert_eq!(raw["venue"], "paper");
    assert_eq!(raw["side"], "buy");
    assert_eq!(raw["intent"], "enter");
    assert_eq!(raw["horizon"], "intraday");
    assert!(matches!(raw["source"].as_str(), Some("api" | "strategy")));

    // Deterministic FIFO dequeue consumes the oldest file.
    let popped = queue.dequeue().unwrap().unwrap();
    assert_eq!(popped.signal_id, first.signal_id);
    let second_signal = queue.dequeue().unwrap().unwrap();
    assert_eq!(second_signal.signal_id, second.signal_id);
    assert!(queue.dequeue().unwrap().is_none());

    // Bounded queue evicts the oldest entries to stay at the cap.
    let bounded_dir = dir.path().join("bounded");
    let bounded = SpoolQueue::new(&bounded_dir, 2);
    for (i, id) in [
        "11111111-1111-4111-8111-111111111111",
        "22222222-2222-4222-8222-222222222222",
        "33333333-3333-4333-8333-333333333333",
    ]
    .iter()
    .enumerate()
    {
        let mut doc = sample_signal(id, &format!("2026-12-12T18:0{i}:00Z"));
        doc.rationale = format!("bounded {i}");
        bounded.enqueue(&doc).unwrap();
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(bounded.len(), 2);

    // Recovery removes abandoned temp files and quarantines corrupt JSON
    // without blocking a deterministic drain of valid entries.
    let recover_dir = dir.path().join("recover");
    std::fs::create_dir_all(&recover_dir).unwrap();
    std::fs::write(recover_dir.join(".abandoned.tmp"), "{partial").unwrap();
    std::fs::write(
        recover_dir.join("00000000000000000001-bad.json"),
        "not-json",
    )
    .unwrap();
    let queue = SpoolQueue::new(&recover_dir, 8);
    let valid = sample_signal(
        "55555555-5555-4555-8555-555555555555",
        "2026-12-12T18:10:00Z",
    );
    queue.enqueue(&valid).unwrap();
    let report = queue.recover().unwrap();
    assert_eq!(report.removed_temp_files, 1);
    assert_eq!(report.quarantined_invalid, 1);
    assert_eq!(report.remaining, 1);
    assert!(!recover_dir.join(".abandoned.tmp").exists());
    assert!(recover_dir.join("rejected").exists());
    let drained = queue.drain();
    assert_eq!(drained.len(), 1);
    assert_eq!(drained[0].signal_id, valid.signal_id);
    assert_eq!(queue.len(), 0);

    // A broken spool path fails open on drain instead of panicking.
    let not_a_dir = dir.path().join("not-a-dir");
    std::fs::write(&not_a_dir, "file").unwrap();
    let broken = SpoolQueue::new(&not_a_dir, 4);
    assert!(broken.drain().is_empty());

    // A malformed document never validates.
    let mut bad = sample_signal("not-a-uuid", "2026-12-12T18:00:00Z");
    assert!(bad.validate().is_err());
    bad.signal_id = "3f1a6c2e-7b14-4d0a-9c2e-6a1b8d4e0f77".to_owned();
    bad.confidence = 1.5;
    assert!(bad.validate().is_err());
}

#[tokio::test]
async fn spool_mode_writes_schema_valid_signal_and_opens_no_socket() {
    let dir = tempdir().unwrap();
    let spool_dir = dir.path().join("spool");
    let (addr, hits) = spawn_mock(MockReply::Decision {
        action: "approve",
        multiplier: "1",
        prompt_tokens: 1,
        completion_tokens: 1,
    })
    .await;
    let cfg = agent_config(AgentMode::Spool, &format!("http://{addr}/v1"), &spool_dir);
    let client = OpenAiMetaFilterClient::new(cfg).unwrap();
    let eval = client.evaluate_with_usage(&snapshot()).await.unwrap();
    assert_eq!(eval.response.action, MetaFilterAction::Veto);
    assert_eq!(hits.load(Ordering::SeqCst), 0, "spool mode opens no socket");

    let queue = SpoolQueue::new(&spool_dir, DEFAULT_SPOOL_MAX_ENTRIES);
    assert_eq!(queue.len(), 1);
    let doc = queue.dequeue().unwrap().unwrap();
    doc.validate().unwrap();
    assert_eq!(doc.source, SignalSource::Api);
    assert_eq!(doc.symbol, "BTC/GBP");
    assert_eq!(doc.base_asset, "BTC");
    assert_eq!(doc.quote_asset, "GBP");
    assert_eq!(doc.venue, Venue::Paper);
    assert_eq!(doc.emitted_at, "2026-12-12T18:00:00Z");
}

fn write_agent_yaml(dir: &Path, mode: &str, base_url: &str, spool_dir: &Path) -> PathBuf {
    let path = dir.join("agent.yaml");
    std::fs::write(
        &path,
        format!(
            "mode: {mode}\nbase_url: \"{base_url}\"\nmodel: \"fixture-model\"\napi_key_env: \"\"\nspool_dir: \"{}\"\nfeature_schema_version: 1\ntimeout_ms: 250\napi_cost_label: \"local\"\napi_cost_table:\n  local: \"0\"\n",
            spool_dir.display()
        ),
    )
    .unwrap();
    path
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn check_agent_cli_reports_disabled_reachability_latency_and_schema() {
    let dir = tempdir().unwrap();
    let spool_dir = dir.path().join("spool");
    let bin = env!("CARGO_BIN_EXE_ballast-engine");

    let (addr, hits) = spawn_mock(MockReply::Decision {
        action: "approve",
        multiplier: "1",
        prompt_tokens: 12,
        completion_tokens: 3,
    })
    .await;
    let off_cfg = write_agent_yaml(dir.path(), "off", &format!("http://{addr}/v1"), &spool_dir);
    let off_out = tokio::task::spawn_blocking({
        let bin = bin.to_owned();
        let cfg = off_cfg.clone();
        let cwd = dir.path().to_path_buf();
        move || {
            std::process::Command::new(bin)
                .args(["check-agent", "--config", cfg.to_str().unwrap()])
                .current_dir(cwd)
                .output()
                .unwrap()
        }
    })
    .await
    .unwrap();
    assert!(off_out.status.success());
    let stdout = String::from_utf8_lossy(&off_out.stdout);
    assert!(stdout.contains("disabled"), "stdout: {stdout}");
    assert_eq!(hits.load(Ordering::SeqCst), 0, "off must not open socket");

    // Explicit probe against base_url works even when mode is off.
    let probe_out = tokio::task::spawn_blocking({
        let bin = bin.to_owned();
        let cfg = off_cfg.clone();
        let cwd = dir.path().to_path_buf();
        move || {
            std::process::Command::new(bin)
                .args(["check-agent", "--config", cfg.to_str().unwrap(), "--probe"])
                .current_dir(cwd)
                .output()
                .unwrap()
        }
    })
    .await
    .unwrap();
    let stdout = String::from_utf8_lossy(&probe_out.stdout);
    assert!(probe_out.status.success(), "stdout: {stdout}");
    assert!(stdout.contains("reachable=true"), "stdout: {stdout}");
    assert!(stdout.contains("latency_ms="), "stdout: {stdout}");
    assert!(stdout.contains("schema=pass"), "stdout: {stdout}");
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert!(
        !dir.path().join("ballast.sqlite").exists(),
        "check-agent must not open or write the trading ledger"
    );

    // Schema failure reports reachable but schema=fail and exits non-zero.
    let (bad_addr, _) = spawn_mock(MockReply::RawBody {
        status: "200 OK",
        body: "{}",
        delay: Duration::ZERO,
    })
    .await;
    let bad_cfg = write_agent_yaml(
        dir.path(),
        "meta_filter",
        &format!("http://{bad_addr}/v1"),
        &spool_dir,
    );
    let bad_out = tokio::task::spawn_blocking({
        let bin = bin.to_owned();
        let cfg = bad_cfg.clone();
        let cwd = dir.path().to_path_buf();
        move || {
            std::process::Command::new(bin)
                .args(["check-agent", "--config", cfg.to_str().unwrap()])
                .current_dir(cwd)
                .output()
                .unwrap()
        }
    })
    .await
    .unwrap();
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&bad_out.stdout),
        String::from_utf8_lossy(&bad_out.stderr)
    );
    assert!(!bad_out.status.success(), "output: {combined}");
    assert!(combined.contains("reachable=true"), "output: {combined}");
    assert!(combined.contains("schema=fail"), "output: {combined}");

    // Connection failure reports unreachable.
    let dead_addr = {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        listener.local_addr().unwrap()
    };
    let dead_cfg = write_agent_yaml(
        dir.path(),
        "meta_filter",
        &format!("http://{dead_addr}/v1"),
        &spool_dir,
    );
    let dead_client =
        OpenAiMetaFilterClient::new(load_agent_config_yaml(&dead_cfg).unwrap()).unwrap();
    let report: CheckAgentReport = dead_client.check_agent_report(false).await;
    assert!(!report.disabled);
    assert!(!report.reachable);
    assert!(!report.schema_valid);
    let rendered = report.render(&format!("http://{dead_addr}/v1"));
    assert!(rendered.contains("reachable=false"), "rendered: {rendered}");
    assert!(rendered.contains("schema=fail"), "rendered: {rendered}");
}
