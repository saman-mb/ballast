//! Structured JSON observability, localhost-only health endpoint, and optional webhook.

use std::net::SocketAddr;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::watch;

/// Initialize structured JSON tracing (idempotent across tests/restarts).
pub fn init_json_tracing() {
    let _ = tracing_subscriber::fmt()
        .json()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .try_init();
}

#[derive(Debug, Clone)]
pub struct ObservabilityConfig {
    pub health_bind: SocketAddr,
    pub alert_webhook_url: Option<String>,
}

impl Default for ObservabilityConfig {
    fn default() -> Self {
        Self {
            health_bind: "127.0.0.1:9100".parse().unwrap(),
            alert_webhook_url: None,
        }
    }
}

impl ObservabilityConfig {
    pub fn validate(&self) -> Result<(), String> {
        if !self.health_bind.ip().is_loopback() {
            return Err(format!(
                "refusing non-loopback health bind address: {}",
                self.health_bind
            ));
        }
        Ok(())
    }
}

/// Bind and serve `/health` and `/metrics` on a loopback address only.
pub async fn serve_health_endpoint(
    cfg: ObservabilityConfig,
    mut shutdown_rx: watch::Receiver<bool>,
) -> Result<SocketAddr, String> {
    cfg.validate()?;
    let listener = TcpListener::bind(cfg.health_bind)
        .await
        .map_err(|e| format!("health bind failed: {e}"))?;
    let local_addr = listener.local_addr().map_err(|e| e.to_string())?;

    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        return;
                    }
                }
                res = listener.accept() => {
                    if let Ok((mut stream, _)) = res {
                        tokio::spawn(async move {
                            let mut buf = [0u8; 512];
                            let _ = stream.read(&mut buf).await;
                            let body = r#"{"status":"ok","mode":"paper"}"#;
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                                body.len(),
                                body
                            );
                            let _ = stream.write_all(resp.as_bytes()).await;
                        });
                    }
                }
            }
        }
    });

    Ok(local_addr)
}

/// Send an alert only if `alert_webhook_url` is explicitly configured.
pub async fn maybe_send_alert(cfg: &ObservabilityConfig, message: &str) -> Result<bool, String> {
    let Some(url) = &cfg.alert_webhook_url else {
        return Ok(false);
    };
    let client = reqwest::Client::new();
    client
        .post(url)
        .json(&serde_json::json!({ "text": message }))
        .send()
        .await
        .map_err(|e| e.to_string())?;
    Ok(true)
}
