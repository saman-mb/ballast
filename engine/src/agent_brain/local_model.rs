//! Keyless loopback context classifier. Only aggregate counts reach the model.

use crate::agent_client::{bounded_text, validate_prompt_no_scaffold_ceilings};
use crate::config::AgentConfig;
use reqwest::{Client, Url};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Omlx,
    LlamaCpp,
    LmStudio,
    Openai,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Provider {
    pub kind: Kind,
    pub base_url: String,
    pub model: Option<String>,
}

fn safe_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 120
        && !id.starts_with('/')
        && !id.starts_with("sk-")
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_-.:/@".contains(&c))
}

impl Provider {
    pub(crate) fn validate(&self) -> Result<(), &'static str> {
        let error = "expected an http://loopback:port/v1 local provider";
        let url = Url::parse(&self.base_url).map_err(|_| error)?;
        if url.scheme() != "http"
            || !matches!(url.host_str(), Some("127.0.0.1" | "[::1]"))
            || url.port().is_none()
            || url.path() != "/v1"
            || self.base_url != url.as_str()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || self.model.as_deref().is_some_and(|s| !safe_id(s))
        {
            return Err(error);
        }
        Ok(())
    }

    async fn discover(&self, http: &Client) -> Result<String, &'static str> {
        self.validate()?;
        let root = self.base_url.trim_end_matches("/v1");
        let path = match self.kind {
            Kind::Omlx => "/v1/models/status",
            Kind::LlamaCpp => "/models",
            Kind::LmStudio => "/api/v1/models",
            Kind::Openai => "/v1/models",
        };
        let body = response_json(http.get(format!("{root}{path}"))).await?;
        let models = body
            .get("data")
            .or_else(|| body.get("models"))
            .and_then(Value::as_array)
            .ok_or("bad discovery response")?;
        let mut eligible = models.iter().filter_map(|row| {
            let id = match self.kind {
                Kind::LmStudio => {
                    let instances = row["loaded_instances"].as_array()?;
                    if instances.len() != 1 || row["type"] != "llm" {
                        return None;
                    }
                    instances[0]["id"].as_str()?
                }
                _ => {
                    if row["loaded"] != true && row["status"]["value"] != "loaded" {
                        return None;
                    }
                    row["id"].as_str()?
                }
            };
            (safe_id(id) && self.model.as_deref().is_none_or(|wanted| id == wanted)).then_some(id)
        });
        let id = eligible.next().ok_or("no confirmed resident model")?;
        if eligible.next().is_some() {
            return Err("multiple models, configure one model ID");
        }
        Ok(id.to_owned())
    }

    async fn infer(
        &self,
        http: &Client,
        model: &str,
        features: &ContextFeatures,
    ) -> Result<Action, &'static str> {
        let prompt = features.prompt()?;
        let body=response_json(http.post(format!("{}/chat/completions",self.base_url)).json(&json!({
            "model":model,"temperature":0,"stream":false,"max_tokens":catalog()?.max_output_tokens,
            "messages":[{"role":"user","content":prompt}],
            "chat_template_kwargs":{"enable_thinking":false},
            "response_format":{"type":"json_schema","json_schema":{"name":"context","strict":true,
                "schema":{"type":"object","additionalProperties":false,"required":["action"],
                    "properties":{"action":{"type":"string","enum":catalog()?.action_names()}}}}}
        }))).await?;
        let choices = body["choices"].as_array().ok_or("missing choices")?;
        if choices.len() != 1
            || body.get("model").is_some_and(|m| m != model)
            || choices[0].get("finish_reason").is_some_and(|x| x != "stop")
            || choices[0]["message"]["tool_calls"].is_array()
        {
            return Err("invalid completion");
        }
        parse_action(
            choices[0]["message"]["content"]
                .as_str()
                .ok_or("missing content")?,
        )
    }
}

fn client(timeout_ms: u64) -> Result<Client, &'static str> {
    Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_millis(timeout_ms.clamp(1, 5000)))
        .connect_timeout(Duration::from_millis(500))
        .build()
        .map_err(|_| "client unavailable")
}

async fn response_json(request: reqwest::RequestBuilder) -> Result<Value, &'static str> {
    let response = request.send().await.map_err(|e| {
        if e.is_timeout() {
            "timeout"
        } else {
            "unreachable"
        }
    })?;
    let text = bounded_text(response, 128 * 1024)
        .await
        .ok_or("invalid HTTP response")?;
    serde_json::from_str(&text).map_err(|_| "invalid JSON")
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContextFeatures {
    pub trend: usize,
    pub range: usize,
    pub disrupted: usize,
    pub bullish: usize,
    pub bearish: usize,
    pub fear_greed: Option<u8>,
    pub macro_window: bool,
}

fn catalog() -> Result<&'static neap::Compiled, &'static str> {
    static CATALOG: LazyLock<Option<neap::Compiled>> =
        LazyLock::new(|| neap::compile(include_str!("../../../config/context.neap.toml")).ok());
    CATALOG.as_ref().ok_or("catalog unavailable")
}

impl ContextFeatures {
    pub fn prompt(&self) -> Result<String, &'static str> {
        let text = serde_json::to_string(self).map_err(|_| "invalid features")?;
        let packed = neap::pack(catalog()?, &[], "", &[], &text, &mut String::new());
        validate_prompt_no_scaffold_ceilings(&packed.prompt).map_err(|_| "unsupported features")?;
        Ok(packed.prompt)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    #[default]
    Neutral,
    Defensive,
    Constructive,
}

pub fn parse_action(raw: &str) -> Result<Action, &'static str> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Reply {
        action: Action,
    }
    if raw.len() > 128 {
        return Err("oversized reply");
    }
    // Parse raw JSON first so duplicate fields, prose and aliases cannot become valid via salvage.
    let reply: Reply = serde_json::from_str(raw).map_err(|_| "invalid action")?;
    let catalog = catalog()?;
    let parsed = neap::salvage(catalog, raw).map_err(|_| "invalid action")?;
    if !parsed.notes.is_empty()
        || !catalog
            .action_names()
            .contains(&parsed.value["action"].as_str().unwrap_or(""))
    {
        return Err("action outside catalog");
    }
    Ok(reply.action)
}

#[derive(Debug, Clone, Serialize)]
pub struct BenchmarkResult {
    pub provider: Kind,
    pub model: Option<String>,
    pub samples: usize,
    pub schema_valid: bool,
    pub latency_ms: Vec<u128>,
    pub actions: Vec<Action>,
    pub error: Option<&'static str>,
}

/// Explicit diagnostic. Never loads a model or writes any runtime settings.
pub async fn benchmark(config: &AgentConfig) -> Vec<BenchmarkResult> {
    let mut reports = Vec::new();
    for provider in config.local_providers.iter().take(4) {
        let mut report = BenchmarkResult {
            provider: provider.kind,
            model: None,
            samples: 0,
            schema_valid: false,
            latency_ms: vec![],
            actions: vec![],
            error: None,
        };
        let result = async {
            let http = client(config.timeout_ms)?;
            for features in [
                ContextFeatures::default(),
                ContextFeatures {
                    disrupted: 3,
                    bearish: 4,
                    macro_window: true,
                    ..Default::default()
                },
                ContextFeatures {
                    trend: 3,
                    bullish: 4,
                    fear_greed: Some(61),
                    ..Default::default()
                },
            ] {
                let model = provider.discover(&http).await?;
                if report.model.as_ref().is_some_and(|id| *id != model) {
                    return Err("resident model changed");
                }
                report.model = Some(model.clone());
                report.samples += 1;
                let start = Instant::now();
                let reply = provider.infer(&http, &model, &features).await;
                report.latency_ms.push(start.elapsed().as_millis());
                report.actions.push(reply?);
            }
            Ok(())
        }
        .await;
        report.error = result.err();
        report.schema_valid = report.error.is_none();
        reports.push(report);
    }
    reports
}
