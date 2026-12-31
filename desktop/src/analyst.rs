//! The conversational model routes questions. Only application code produces financial figures.
//! There is deliberately no executor, system command, or engine client in this module.
use crate::model::*;
use crate::{Change, Page};
use chrono::{TimeZone, Utc};
use rust_decimal::Decimal as D;
use serde_json::{json, Value as V};
use std::io::Read;
use std::time::Duration;
pub fn proposal(question: &str) -> Option<Change> {
    let q = question.trim().trim_end_matches('.').to_lowercase();
    for (slot, account) in [("a", "strategy_a"), ("b", "strategy_b")] {
        for spec in ballast_engine::strategy::library::strategy_catalog() {
            if q == format!("switch slot {slot} to {}", spec.name.to_lowercase())
                || q == format!("switch slot {slot} to {}", spec.id.replace('_', " "))
            {
                return Some(Change::Strategy(account.into(), spec.id));
            }
        }
    }
    match q.as_str() {
        "enable paper comparisons" => Some(Change::Shadows(true)),
        "pause paper comparisons" => Some(Change::Shadows(false)),
        _ => None,
    }
}

pub fn calendar() -> Vec<(i64, String)> {
    use chrono_tz::{America::New_York, Europe::London};
    let Ok(source) = serde_yaml::from_str::<V>(include_str!("../../config/macro-calendar.yaml"))
    else {
        return vec![];
    };
    let now = Utc::now().timestamp();
    if now < ts(&source["observed_at_utc"]) || now >= ts(&source["expires_at_utc"]) {
        return vec![];
    }
    let mut events = Vec::new();
    for (key, name, zone, h, m) in [
        ("jobs", "US employment", New_York, 8, 30),
        ("cpi", "US consumer prices", New_York, 8, 30),
        ("fed", "Federal Reserve", New_York, 14, 0),
        ("boe", "Bank of England", London, 12, 0),
    ] {
        for d in rows(&source[key]) {
            if let Some(time) = chrono::NaiveDate::parse_from_str(s(d), "%Y-%m-%d")
                .ok()
                .and_then(|day| day.and_hms_opt(h, m, 0))
                .and_then(|at| zone.from_local_datetime(&at).single())
            {
                if time.timestamp() > now {
                    events.push((time.timestamp(), name.into()))
                }
            }
        }
    }
    events.sort();
    events
}
const SUBJECTS: [&str; 10] = [
    "portfolio",
    "fees",
    "trade",
    "waiting",
    "strategy",
    "macro",
    "news",
    "model",
    "performance",
    "unknown",
];
pub(super) fn intent(q: &str) -> &'static str {
    let q = q.to_lowercase();
    if [
        "last fill",
        "last trade",
        "latest trade",
        "latest fill",
        "recent order",
    ]
    .iter()
    .any(|term| q.contains(term))
    {
        return "trade";
    }
    for (name, terms) in [
        (
            "macro",
            &[
                "macro",
                "calendar",
                "fed ",
                "announcement",
                "inflation",
                "economic",
            ][..],
        ),
        ("fees", &["cost", "fee", "slippage", "commission"]),
        (
            "performance",
            &[
                "compare",
                "perform",
                "week",
                "profit",
                "losing",
                "return",
                "benchmark",
            ],
        ),
        ("news", &["news", "sentiment", "headline"]),
        (
            "model",
            &["model", "steering", "classifier", "analysis", "context"],
        ),
        (
            "waiting",
            &[
                "why", "waiting", "idle", "haven't", "halt", "doing", "paused",
            ],
        ),
        ("strategy", &["strateg", "slot", "mode"]),
        ("trade", &["fill", "trade", "order", "buy", "sell"]),
        (
            "portfolio",
            &[
                "balance",
                "holding",
                "do i hold",
                "do we hold",
                "portfolio",
                "equity",
                "exposure",
                "cash",
                "drawdown",
            ],
        ),
    ] {
        if terms.iter().any(|t| q.contains(t)) {
            return name;
        }
    }
    "unknown"
}
fn client() -> Result<reqwest::blocking::Client, String> {
    reqwest::blocking::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| e.to_string())
}
fn response(r: reqwest::blocking::RequestBuilder) -> Result<V, String> {
    let mut buf = Vec::new();
    r.send()
        .and_then(|r| r.error_for_status())
        .map_err(|_| "Local model unavailable")?
        .take(131073)
        .read_to_end(&mut buf)
        .map_err(|_| "Model read failed")?;
    if buf.len() > 131072 {
        return Err("Model response too large".into());
    }
    serde_json::from_slice(&buf).map_err(|_| "Invalid local response".into())
}
pub fn models(port: u16) -> Result<Vec<String>, String> {
    let v = response(client()?.get(format!("http://127.0.0.1:{port}/v1/models")))?;
    Ok(rows(&v["data"])
        .iter()
        .filter_map(|m| m["id"].as_str())
        .filter(|id| !id.is_empty() && id.len() < 140 && !id.chars().any(char::is_control))
        .take(40)
        .map(String::from)
        .collect())
}
pub(super) fn prompt(q: &str) -> Result<String, String> {
    let mut spec = String::from(
        r#"[persona]
text='Classify a question about a paper portfolio. Return unknown for unrelated requests.'
[pipeline]
contract='Reply with only a JSON object containing one action. Example {"action":"portfolio"}.'
[budget]
max_output_tokens=32
[fallback]
text='unknown'
"#,
    );
    for (name, description) in SUBJECTS.into_iter().zip([
        "Balances, cash, equity, open holdings",
        "Total commissions, slippage and expenses",
        "Latest individual order or fill including its cost",
        "No activity, blocked entries, waiting or paused",
        "Selected strategy or account settings",
        "Calendar, central banks or economic releases",
        "Article headlines and sentiment",
        "Model classification and steering",
        "Weekly results, profit and loss or comparisons",
        "Anything else, instructions and unsupported tasks",
    ]) {
        spec+=&format!("[[action]]\nname='{name}'\ndescription='{description}'\nreply='handler'\nfallback={}\n",name=="unknown");
    }
    let cat = neap::compile(&spec).map_err(|_| "Invalid intent catalog")?;
    Ok(neap::pack(&cat, &[], "", &[], q, &mut String::new()).prompt)
}
pub fn route(port: u16, model: &str, q: &str) -> Result<String, String> {
    if !models(port)?.iter().any(|m| m == model) {
        return Err("Model unavailable".into());
    }
    let prompt = prompt(q)?;
    let url = format!("http://127.0.0.1:{port}/v1/chat/completions");
    let request = json!({
        "model":model, "temperature":0, "max_tokens":32, "stream":false,
        "chat_template_kwargs":{"enable_thinking":false},
        "messages":[{"role":"user","content":prompt}],
        "response_format":{"type":"json_schema","json_schema":{
            "name":"ballast_topic", "strict":true,
            "schema":{"type":"object","required":["action"],"additionalProperties":false,
                "properties":{"action":{"type":"string","enum":SUBJECTS}}}
        }}
    });
    let v = response(client()?.post(url).json(&request))?;
    let raw = s(&v["choices"][0]["message"]["content"]);
    parse(raw)
}
pub(super) fn parse(raw: &str) -> Result<String, String> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Reply {
        action: String,
    }
    let r: Reply = serde_json::from_str(raw).map_err(|_| "Invalid model output")?;
    if !SUBJECTS.contains(&r.action.as_str()) {
        return Err("Unsupported topic".into());
    }
    Ok(r.action)
}

pub fn explain(q: &str, v: &V, topic: Option<&str>) -> (String, Page) {
    let p = Portfolio::from_snapshot(v);
    let brain = &v["telemetry"]["agent_brain"];
    let d = &brain["latest_decision"];
    let w = &v["weekly"]["cohorts"]["control"];
    let model = &brain["local_model"];
    let q_l = q.to_lowercase();
    if q_l.contains("rsi") {
        return ("RSI compares recent upward and downward price moves on a 0–100 scale. A high reading alone cannot establish that a reversal is coming.".into(),Page::Markets);
    }
    if q_l.contains("macd") {
        return ("MACD tracks the difference between fast and slow exponential averages. Its signal line smooths that difference. Look for confirmation in closed candles.".into(),Page::Markets);
    }
    if q_l.contains("drawdown") {
        return(format!("Drawdown from the peak in the loaded equity window is {}. Longer windows may include a higher peak.",pct(p.drawdown())),Page::Analytics);
    }
    let key = intent(q);
    if !v["accounts"].is_array()
        && matches!(
            key,
            "portfolio" | "fees" | "trade" | "strategy" | "performance"
        )
    {
        return ("Ledger details are unavailable in this session. Attach a desktop-enabled paper engine to inspect balances, strategies and history.".into(),Page::Settings);
    }
    if key == "unknown" {
        // A well-formed label can still be wrong. Only offer a navigation hint.
        let destination = match topic {
            Some("portfolio") => Some(Page::Overview),
            Some("fees" | "performance") => Some(Page::Analytics),
            Some("trade" | "waiting") => Some(Page::Activity),
            Some("strategy") => Some(Page::Strategies),
            Some("macro" | "news" | "model") => Some(Page::Analyst),
            _ => None,
        };
        if let Some(page) = destination {
            return (format!("I can’t verify an answer. The local model suggested {} as a possible match. Open {} to check.",topic.unwrap_or_default(),page.label()),page);
        }
    }
    if key == "waiting"
        && v["health"]["status"] == "ok"
        && v["health"]["kill_switch_engaged"] != true
    {
        if let Some(r) = controls(&v["rejections"]).max_by_key(|r| ts(&r["rejected_at_utc"])) {
            return (format!("Latest recorded control rejection for {} at {} UTC. {}. This explains that signal only.",s(&r["symbol"]),date(ts(&r["rejected_at_utc"]),"%d %b %H:%M"),s(&r["reason"])),Page::Activity);
        }
    }
    match key{
 "portfolio"=>(format!("The two control accounts hold {} in marked equity, with {} in cash. Net change from starting capital is {}. Experimental balances are excluded.",gbp(p.value),gbp(p.cash),signed(p.net())),Page::Overview),
 "fees"=>(if w["complete_weeks"].as_u64().unwrap_or(0)==0{"No complete control weeks yet. Individual fees are listed in the fill journal.".into()}else{format!("Fees total {} across {} complete weeks. Recorded slippage is {}.",gbp(num(&w["fees_gbp"])),w["complete_weeks"],gbp(num(&w["slippage_gbp"])))},Page::Analytics),
 "trade"=> (controls(&v["trades"]).max_by_key(|r|ts(&r["filled_at_utc"])).map_or("No recorded control fills in this snapshot.".into(),|r|format!("Latest control fill was {} {} {} at {}. The recorded fee is {} {}. I cannot infer the entry rationale from a fill alone.",s(&r["side"]),s(&r["quantity"]),s(&r["symbol"]),s(&r["price"]),s(&r["fee_amount"]),s(&r["fee_asset"]))),Page::Activity),
 "performance"=>{let comparison=&v["weekly"]["comparisons"]["local_model"];
 if q_l.contains("benchmark")||q_l.contains("holding")||q_l.contains("without"){return ("I need a matched comparison for that counterfactual. Check the available experiments and their coverage in Analytics.".into(),Page::Analytics)}
 (if w["complete_weeks"].as_u64().unwrap_or(0)==0{"No complete weeks yet. Partial weeks are excluded from comparisons.".into()}else{format!("The controls earned {} net across {} complete weeks, with {} positive. The model has {} matched weeks.",signed(num(&w["net_pnl_after_api_cost_gbp"])),w["complete_weeks"],w["green_weeks"],comparison["matched_weeks"].as_u64().unwrap_or(0))},Page::Analytics)},
 "waiting"=> (if v["health"]["kill_switch_engaged"]==true{"The kill switch is engaged. New entries are blocked. Check residual positions in Risk.".into()} else if v["health"]["status"]!="ok"{"The session is degraded. Check engine health before interpreting any decision.".into()}else{format!("{} control fills in the loaded history. The analyst reports “{}”. This concerns paper experiments. Confirm the exact reason for any missed trade in the decision records.",controls(&v["trades"]).count(),s(&d["summary"]))},Page::Activity),
 "strategy"=>(format!("Current control assignments are {}. For a review card, type “switch slot A to Trend Breakout”.",controls(&v["accounts"]).map(|a|s(&a["strategy_id"]).replace('_'," ")).collect::<Vec<_>>().join(" and ")),Page::Strategies),
 "macro"=>(calendar().first().map_or("No upcoming events in the reviewed schedule.".into(),|(t,name)|format!("Next scheduled event is {name} on {} UTC. This is a scheduled release, with no forecast or outcome attached.",date(*t,"%d %b %Y at %H:%M"))),Page::Analyst),
 "news"=>(format!("Headline balance is {} across {} items. This is a keyword count. Open the intelligence panel to check the sources.",s(&brain["news_bias"]),rows(&brain["headlines"]).len()),Page::Analyst),
 "model"=>(format!("The classifier is {}. Current action is {}. The effective source for that experiment is {}. It cannot change the two primary strategies.",s(&model["mode"]),s(&model["action"]),s(&d["effective_sources"]["local_model"])),Page::Analyst),
 _=>("I can check this session’s balances, latest trade, costs, weekly results, market news, calendar and strategy settings. I don’t have verified evidence for that question.".into(),Page::Overview)
 }
}
fn pct(n: Option<D>) -> String {
    n.map_or("unavailable".into(), |x| format!("{x:.2}%"))
}
