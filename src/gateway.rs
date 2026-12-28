//! Model gateway: one call interface over OpenAI-compatible Chat Completions and the
//! Anthropic Messages API, with tier-based model selection, fallback and cost accounting.
//!
//! "OpenAI-compatible" covers OpenAI, OpenRouter, LiteLLM, Ollama, vLLM, LM Studio and the
//! OpenAI-compatible endpoints of other providers, so most hosted and local models fit.
//! API keys are read from environment variables named in the config — never stored in it.

use crate::routing::Tier;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::fmt;
use std::fs;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Anthropic API version header value.
pub const ANTHROPIC_VERSION: &str = "2026-10-21";
/// Beta that enables server-side fallback on refusals (Anthropic).
pub const ANTHROPIC_FALLBACK_BETA: &str = "server-side-fallback-2026-07-01";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    /// OpenAI-compatible `POST {base_url}/chat/completions`.
    Openai,
    /// Anthropic `POST {base_url}/v1/messages`.
    Anthropic,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelSpec {
    /// Name used in logs and `--model`.
    pub id: String,
    pub provider: Provider,
    pub base_url: String,
    /// Model name sent to the provider.
    pub model: String,
    pub tier: Tier,
    /// Name of the environment variable that holds the credential (YAML: `api_key_env`);
    /// omit for keyless local servers. Only the variable's name is stored, never its value.
    #[serde(default, rename = "api_key_env")]
    pub credential_env: Option<String>,
    /// Runs on infrastructure you control (allowed for sensitive work).
    #[serde(default)]
    pub local: bool,
    /// Hosted, but covered by an agreement that allows sensitive data.
    #[serde(default)]
    pub compliant: bool,
    /// USD per 1M input tokens.
    #[serde(default)]
    pub price_in: Option<f64>,
    /// USD per 1M output tokens.
    #[serde(default)]
    pub price_out: Option<f64>,
    /// OpenAI-compatible only: name of the output-limit field (default `max_tokens`).
    #[serde(default)]
    pub max_tokens_param: Option<String>,
    /// Anthropic only: send `fallbacks: "default"` with the server-side fallback beta.
    #[serde(default)]
    pub server_fallback: bool,
    /// Override global `retries` for this model.
    #[serde(default)]
    pub retries: Option<u32>,
    /// Override global `retry_ambiguous` for this model.
    #[serde(default)]
    pub retry_ambiguous: Option<bool>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub models: Vec<ModelSpec>,
    #[serde(default = "default_timeout")]
    pub timeout_secs: u64,
    /// Global default retries per model on transient errors (default 0).
    #[serde(default)]
    pub retries: u32,
    /// Base exponential backoff delay in milliseconds (default 500).
    #[serde(default = "default_retry_base_ms")]
    pub retry_base_ms: u64,
    /// Maximum exponential backoff delay in milliseconds (default 30_000).
    #[serde(default = "default_retry_max_ms")]
    pub retry_max_ms: u64,
    /// Hard cap on total HTTP attempts across all candidates and retries.
    #[serde(default)]
    pub max_attempts: Option<u32>,
    /// Hard cap on total elapsed seconds across all candidates and retries (defaults to `timeout_secs`).
    #[serde(default)]
    pub max_elapsed_secs: Option<u64>,
    /// Allow replaying ambiguous failures (e.g. post-send timeouts) where provider billing is uncertain.
    #[serde(default)]
    pub retry_ambiguous: bool,
}

fn default_timeout() -> u64 {
    600
}

fn default_retry_base_ms() -> u64 {
    500
}

fn default_retry_max_ms() -> u64 {
    30_000
}

fn format_attempts(attempts: &[Attempt]) -> String {
    attempts
        .iter()
        .map(|a| {
            format!(
                "  {}: {} (retry {}, {})",
                a.model_id, a.error, a.retry, a.class
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[derive(Debug, thiserror::Error)]
pub enum GatewayError {
    #[error("cannot read {path}: {source}")]
    Io {
        path: String,
        source: std::io::Error,
    },
    #[error("invalid gateway config: {0}")]
    Config(String),
    #[error("no configured model for tier {tier}{}", if *.local_only { " that is local or compliant" } else { "" })]
    NoCandidate { tier: Tier, local_only: bool },
    #[error("unknown model {id:?}")]
    UnknownModel { id: String },
    #[error("model {id:?} is not local or compliant")]
    NotSensitiveSafe { id: String },
    #[error("stopped on refusal or content filter:\n{}", format_attempts(attempts))]
    Stopped { attempts: Vec<Attempt> },
    #[error("uncertain outcome (not replayed):\n{}", format_attempts(attempts))]
    Uncertain { attempts: Vec<Attempt> },
    #[error("retry budget exhausted ({reason}):\n{}", format_attempts(attempts))]
    BudgetExhausted {
        reason: String,
        attempts: Vec<Attempt>,
    },
    #[error("all models failed:\n{}", format_attempts(attempts))]
    AllFailed { attempts: Vec<Attempt> },
}

pub fn load_config(path: &Path) -> Result<Config, GatewayError> {
    let text = fs::read_to_string(path).map_err(|source| GatewayError::Io {
        path: path.display().to_string(),
        source,
    })?;
    let cfg: Config =
        serde_norway::from_str(&text).map_err(|e| GatewayError::Config(e.to_string()))?;
    let mut ids = HashSet::new();
    for m in &cfg.models {
        if !ids.insert(m.id.as_str()) {
            return Err(GatewayError::Config(format!(
                "duplicate model id {:?}",
                m.id
            )));
        }
        if !(m.base_url.starts_with("http://") || m.base_url.starts_with("https://")) {
            return Err(GatewayError::Config(format!(
                "{}: base_url must start with http:// or https://",
                m.id
            )));
        }
    }
    if cfg.models.is_empty() {
        return Err(GatewayError::Config("no models configured".into()));
    }
    if cfg.timeout_secs == 0 {
        return Err(GatewayError::Config(
            "timeout_secs must be at least 1".into(),
        ));
    }
    if cfg.max_attempts == Some(0) {
        return Err(GatewayError::Config(
            "max_attempts must be at least 1".into(),
        ));
    }
    if cfg.max_elapsed_secs == Some(0) {
        return Err(GatewayError::Config(
            "max_elapsed_secs must be at least 1".into(),
        ));
    }
    if cfg.retry_base_ms > cfg.retry_max_ms {
        return Err(GatewayError::Config(
            "retry_base_ms cannot exceed retry_max_ms".into(),
        ));
    }
    Ok(cfg)
}

/// What to ask a model.
#[derive(Debug, Clone)]
pub struct Request {
    pub system: Option<String>,
    pub prompt: String,
    pub max_tokens: u32,
}

/// A provider-specific HTTP request, before sending.
#[derive(Debug, Clone, PartialEq)]
pub struct HttpRequest {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Value,
}

impl HttpRequest {
    /// Same request with credential headers masked, for display and logs.
    pub fn redacted(&self) -> HttpRequest {
        let mut r = self.clone();
        for (k, v) in &mut r.headers {
            if k.eq_ignore_ascii_case("authorization") || k.eq_ignore_ascii_case("x-api-key") {
                *v = "***".into();
            }
        }
        r
    }
}

pub fn build(spec: &ModelSpec, req: &Request, api_key: Option<&str>) -> HttpRequest {
    let base = spec.base_url.trim_end_matches('/');
    let mut headers = vec![("content-type".to_string(), "application/json".to_string())];
    match spec.provider {
        Provider::Openai => {
            if let Some(k) = api_key {
                headers.push(("authorization".into(), format!("Bearer {k}")));
            }
            let mut messages = Vec::new();
            if let Some(s) = &req.system {
                messages.push(json!({"role": "system", "content": s}));
            }
            messages.push(json!({"role": "user", "content": req.prompt}));
            let mut body = json!({"model": spec.model, "messages": messages});
            let param = spec.max_tokens_param.as_deref().unwrap_or("max_tokens");
            body[param] = json!(req.max_tokens);
            HttpRequest {
                url: format!("{base}/chat/completions"),
                headers,
                body,
            }
        }
        Provider::Anthropic => {
            if let Some(k) = api_key {
                headers.push(("x-api-key".into(), k.into()));
            }
            headers.push(("anthropic-version".into(), ANTHROPIC_VERSION.into()));
            let mut body = json!({
                "model": spec.model,
                "max_tokens": req.max_tokens,
                "messages": [{"role": "user", "content": req.prompt}],
            });
            if let Some(s) = &req.system {
                body["system"] = json!(s);
            }
            if spec.server_fallback {
                headers.push(("anthropic-beta".into(), ANTHROPIC_FALLBACK_BETA.into()));
                body["fallbacks"] = json!("default");
            }
            HttpRequest {
                url: format!("{base}/v1/messages"),
                headers,
                body,
            }
        }
    }
}

/// A successful model answer.
#[derive(Debug, Clone, PartialEq)]
pub struct Completion {
    pub model_id: String,
    pub tier: Tier,
    pub text: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// None when the model has no prices configured.
    pub cost_usd: Option<f64>,
}

/// Structured classification of why a single model attempt failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureClass {
    /// HTTP 429 rate limit (without quota/billing exhaustion).
    RateLimited,
    /// Quota, credit, or billing exhausted (402, or 429 with quota/credit error).
    QuotaExhausted,
    /// Retryable HTTP 5xx (500, 502, 503, 529) or pre-send transport error.
    Transient,
    /// Post-send timeout/disconnect or HTTP 408/504 where provider billing is uncertain.
    Ambiguous,
    /// Non-retryable client/config error (400, 401, 403, 404, 422, invalid URI, etc.).
    Permanent,
    /// Provider safety/policy refusal (`stop_reason: refusal`).
    Refused,
    /// Provider output blocked by content filter (`finish_reason: content_filter`).
    ContentFilter,
    /// 2xx response had invalid JSON or empty text (outcome uncertain).
    InvalidResponse,
    /// Configured credential env var is unset or empty (no HTTP request sent).
    MissingCredential,
}

impl fmt::Display for FailureClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            FailureClass::RateLimited => "rate-limited",
            FailureClass::QuotaExhausted => "quota-exhausted",
            FailureClass::Transient => "transient",
            FailureClass::Ambiguous => "ambiguous",
            FailureClass::Permanent => "permanent",
            FailureClass::Refused => "refused",
            FailureClass::ContentFilter => "content-filter",
            FailureClass::InvalidResponse => "invalid-response",
            FailureClass::MissingCredential => "missing-credential",
        })
    }
}

/// Structured failure from parsing an HTTP response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedFailure {
    pub class: FailureClass,
    pub message: String,
    pub retry_after: Option<Duration>,
}

/// Parses a provider response body (without response headers). `Err` is a human-readable message.
pub fn parse(spec: &ModelSpec, status: u16, body: &str) -> Result<Completion, String> {
    let resp = HttpResponse {
        status,
        headers: Vec::new(),
        body: body.to_string(),
    };
    parse_response(spec, &resp, UNIX_EPOCH).map_err(|f| f.message)
}

/// Parses and classifies a structured [`HttpResponse`].
pub fn parse_response(
    spec: &ModelSpec,
    resp: &HttpResponse,
    now_utc: SystemTime,
) -> Result<Completion, ParsedFailure> {
    if !(200..300).contains(&resp.status) {
        let (class, message) = classify_http_error(resp.status, &resp.body);
        let retry_after = matches!(class, FailureClass::RateLimited | FailureClass::Transient)
            .then(|| resp.header("retry-after"))
            .flatten()
            .and_then(|v| parse_retry_after(v, now_utc));
        return Err(ParsedFailure {
            class,
            message: format!("HTTP {}: {message}", resp.status),
            retry_after,
        });
    }
    let v: Value = serde_json::from_str(&resp.body).map_err(|_| ParsedFailure {
        class: FailureClass::InvalidResponse,
        message: "invalid JSON: malformed body".into(),
        retry_after: None,
    })?;
    let (text, input, output) = match spec.provider {
        Provider::Openai => {
            let choice = &v["choices"][0];
            if choice["finish_reason"] == "content_filter" {
                return Err(ParsedFailure {
                    class: FailureClass::ContentFilter,
                    message: "output blocked by content filter".into(),
                    retry_after: None,
                });
            }
            if let Some(refusal) = choice["message"]["refusal"].as_str()
                && !refusal.trim().is_empty()
            {
                return Err(ParsedFailure {
                    class: FailureClass::Refused,
                    message: "refused by provider".into(),
                    retry_after: None,
                });
            }
            if choice["finish_reason"] == "refusal" {
                return Err(ParsedFailure {
                    class: FailureClass::Refused,
                    message: "refused by provider".into(),
                    retry_after: None,
                });
            }
            (
                choice["message"]["content"]
                    .as_str()
                    .unwrap_or("")
                    .to_string(),
                v["usage"]["prompt_tokens"].as_u64().unwrap_or(0),
                v["usage"]["completion_tokens"].as_u64().unwrap_or(0),
            )
        }
        Provider::Anthropic => {
            if v["stop_reason"] == "refusal" {
                let category = allowlisted_refusal_category(v["stop_details"]["category"].as_str());
                return Err(ParsedFailure {
                    class: FailureClass::Refused,
                    message: format!("refused (category: {category})"),
                    retry_after: None,
                });
            }
            // Thinking blocks may precede the answer; keep only text blocks.
            let text = v["content"]
                .as_array()
                .map(|blocks| {
                    blocks
                        .iter()
                        .filter(|b| b["type"] == "text")
                        .filter_map(|b| b["text"].as_str())
                        .collect::<Vec<_>>()
                        .join("")
                })
                .unwrap_or_default();
            (
                text,
                v["usage"]["input_tokens"].as_u64().unwrap_or(0),
                v["usage"]["output_tokens"].as_u64().unwrap_or(0),
            )
        }
    };
    if text.is_empty() {
        return Err(ParsedFailure {
            class: FailureClass::InvalidResponse,
            message: "empty response".into(),
            retry_after: None,
        });
    }
    Ok(Completion {
        model_id: spec.id.clone(),
        tier: spec.tier,
        text,
        input_tokens: input,
        output_tokens: output,
        cost_usd: cost(spec, input, output),
    })
}

const ALLOWLISTED_ERROR_IDS: &[&str] = &[
    "insufficient_quota",
    "quota_exceeded",
    "billing_error",
    "billing_hard_limit_reached",
    "credit_balance_too_low",
    "insufficient_credits",
    "usage_limit_exceeded",
    "rate_limit_error",
    "rate_limit_exceeded",
    "overloaded_error",
    "authentication_error",
    "permission_error",
    "invalid_request_error",
    "not_found_error",
    "request_too_large",
    "model_not_found",
    "context_length_exceeded",
    "api_error",
    "server_error",
    "timeout_error",
    "conflict_error",
];

fn allowlisted_error_id(parsed: Option<&Value>) -> Option<&'static str> {
    let v = parsed?;
    for key in ["code", "type"] {
        if let Some(raw) = v["error"][key].as_str()
            && let Some(&allowed) = ALLOWLISTED_ERROR_IDS
                .iter()
                .find(|id| id.eq_ignore_ascii_case(raw))
        {
            return Some(allowed);
        }
    }
    None
}

fn allowlisted_refusal_category(raw: Option<&str>) -> &'static str {
    const CATEGORIES: &[&str] = &[
        "cyber",
        "bio",
        "chem",
        "weapons",
        "csam",
        "self_harm",
        "harassment",
        "violence",
        "unspecified",
    ];
    raw.and_then(|c| {
        CATEGORIES
            .iter()
            .copied()
            .find(|a| a.eq_ignore_ascii_case(c))
    })
    .unwrap_or("unspecified")
}

fn status_diagnostic(status: u16, class: FailureClass) -> &'static str {
    match status {
        400 => "bad request",
        401 => "unauthorized",
        402 => "payment required",
        403 => "forbidden",
        404 => "not found",
        408 => "request timeout",
        413 => "payload too large",
        422 => "unprocessable entity",
        429 => {
            if class == FailureClass::QuotaExhausted {
                "quota exhausted"
            } else {
                "rate limited"
            }
        }
        500 => "internal server error",
        502 => "bad gateway",
        503 => "service unavailable",
        504 => "gateway timeout",
        529 => "overloaded",
        _ if (400..500).contains(&status) => "client error",
        _ if (500..600).contains(&status) => "server error",
        _ => "unexpected status",
    }
}

fn classify_http_error(status: u16, body: &str) -> (FailureClass, String) {
    let parsed = serde_json::from_str::<Value>(body).ok();
    let class = match status {
        402 => FailureClass::QuotaExhausted,
        429 => {
            if is_quota_exhausted(parsed.as_ref()) {
                FailureClass::QuotaExhausted
            } else {
                FailureClass::RateLimited
            }
        }
        408 | 504 => FailureClass::Ambiguous,
        500 | 502 | 503 | 529 => FailureClass::Transient,
        _ => FailureClass::Permanent,
    };
    let label =
        allowlisted_error_id(parsed.as_ref()).unwrap_or_else(|| status_diagnostic(status, class));
    (class, label.to_string())
}

fn is_quota_exhausted(parsed: Option<&Value>) -> bool {
    let Some(v) = parsed else {
        return false;
    };
    const QUOTA_MARKERS: &[&str] = &[
        "insufficient_quota",
        "quota_exceeded",
        "billing_error",
        "billing_hard_limit_reached",
        "credit_balance_too_low",
        "insufficient_credits",
        "usage_limit_exceeded",
    ];
    for key in ["code", "type"] {
        if let Some(val) = v["error"][key].as_str()
            && QUOTA_MARKERS.iter().any(|m| val.eq_ignore_ascii_case(m))
        {
            return true;
        }
    }
    // Some OpenAI-compatible proxies omit error.code/type and put quota info in error.message.
    if v["error"]["code"].is_null()
        && v["error"]["type"].is_null()
        && let Some(msg) = v["error"]["message"].as_str()
    {
        let lower = msg.to_ascii_lowercase();
        return [
            "insufficient quota",
            "exceeded your current quota",
            "credit balance",
            "out of credits",
            "billing hard limit",
        ]
        .iter()
        .any(|p| lower.contains(p));
    }
    false
}

/// Parses `Retry-After` header in either delay-seconds (`"12"`) or HTTP-date
/// (`"Wed, 21 Oct 2015 07:28:00 GMT"`, RFC 850, or asctime) format.
pub fn parse_retry_after(value: &str, now_utc: SystemTime) -> Option<Duration> {
    let s = value.trim();
    if s.is_empty() {
        return None;
    }
    if s.bytes().all(|b| b.is_ascii_digit()) {
        return s.parse::<u64>().ok().map(Duration::from_secs);
    }
    let target = parse_http_date(s)?;
    Some(target.duration_since(now_utc).unwrap_or(Duration::ZERO))
}

fn parse_http_date(s: &str) -> Option<SystemTime> {
    // 1. IMF-fixdate: "Wed, 21 Oct 2015 07:28:00 GMT"
    // 2. RFC 850:     "Sunday, 06-Nov-94 08:49:37 GMT"
    // 3. asctime:     "Sun Nov  6 08:49:37 1994"
    let (year, month, day, hms) = if let Some((_, rest)) = s.split_once(", ") {
        let parts: Vec<&str> = rest.split_whitespace().collect();
        if parts.len() == 5 && parts[4].eq_ignore_ascii_case("GMT") {
            let day: u32 = parts[0].parse().ok()?;
            let month = parse_month(parts[1])?;
            let year: i64 = parts[2].parse().ok()?;
            (year, month, day, parts[3])
        } else if parts.len() == 3 && parts[2].eq_ignore_ascii_case("GMT") {
            let dmy: Vec<&str> = parts[0].split('-').collect();
            if dmy.len() != 3 {
                return None;
            }
            let day: u32 = dmy[0].parse().ok()?;
            let month = parse_month(dmy[1])?;
            let yy: i64 = dmy[2].parse().ok()?;
            if !(0..=99).contains(&yy) || dmy[2].len() != 2 {
                return None;
            }
            let year = if yy >= 70 { 1900 + yy } else { 2000 + yy };
            (year, month, day, parts[1])
        } else {
            return None;
        }
    } else {
        let parts: Vec<&str> = s.split_whitespace().collect();
        if parts.len() != 5 {
            return None;
        }
        let month = parse_month(parts[1])?;
        let day: u32 = parts[2].parse().ok()?;
        let year: i64 = parts[4].parse().ok()?;
        (year, month, day, parts[3])
    };

    let hms: Vec<&str> = hms.split(':').collect();
    if hms.len() != 3 {
        return None;
    }
    let hour: u64 = hms[0].parse().ok()?;
    let minute: u64 = hms[1].parse().ok()?;
    let second: u64 = hms[2].parse().ok()?;
    if hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    if !(1..=12).contains(&month) || day < 1 || day > days_in_month(year, month) {
        return None;
    }
    let days = days_from_civil(year, month, day);
    let secs =
        days.checked_mul(86_400)? + i64::try_from(hour * 3600 + minute * 60 + second).ok()?;
    if secs < 0 {
        Some(UNIX_EPOCH)
    } else {
        Some(UNIX_EPOCH + Duration::from_secs(secs as u64))
    }
}

fn parse_month(s: &str) -> Option<u32> {
    match s {
        "Jan" => Some(1),
        "Feb" => Some(2),
        "Mar" => Some(3),
        "Apr" => Some(4),
        "May" => Some(5),
        "Jun" => Some(6),
        "Jul" => Some(7),
        "Aug" => Some(8),
        "Sep" => Some(9),
        "Oct" => Some(10),
        "Nov" => Some(11),
        "Dec" => Some(12),
        _ => None,
    }
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// Days since 1970-01-01 (Howard Hinnant's civil-from-epoch inverse).
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let m = i64::from(month);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

pub fn cost(spec: &ModelSpec, input: u64, output: u64) -> Option<f64> {
    match (spec.price_in, spec.price_out) {
        (Some(pi), Some(po)) => Some((input as f64 * pi + output as f64 * po) / 1_000_000.0),
        _ => None,
    }
}

/// Models to try, in order: the requested tier first, then higher tiers
/// (never lower — a weaker model should not silently take a harder task).
/// `local_only` keeps only local or compliant models.
pub fn candidates(cfg: &Config, tier: Tier, local_only: bool) -> Vec<&ModelSpec> {
    let order: &[Tier] = match tier {
        Tier::T3 => &[Tier::T3, Tier::T2, Tier::T1],
        Tier::T2 => &[Tier::T2, Tier::T1],
        Tier::T1 => &[Tier::T1],
    };
    order
        .iter()
        .flat_map(|t| cfg.models.iter().filter(move |m| m.tier == *t))
        .filter(|m| !local_only || m.local || m.compliant)
        .collect()
}

/// Finds a configured model by id, enforcing `local_only` when set.
pub fn select_model<'a>(
    cfg: &'a Config,
    id: &str,
    local_only: bool,
) -> Result<&'a ModelSpec, GatewayError> {
    let spec = cfg
        .models
        .iter()
        .find(|m| m.id == id)
        .ok_or_else(|| GatewayError::UnknownModel { id: id.to_string() })?;
    if local_only && !spec.local && !spec.compliant {
        return Err(GatewayError::NotSensitiveSafe { id: id.to_string() });
    }
    Ok(spec)
}

/// Like [`select_model`], but returns a copy with provider-side fallback turned
/// off, so an explicitly requested model is the only model that can answer.
pub fn pinned_model(cfg: &Config, id: &str, local_only: bool) -> Result<ModelSpec, GatewayError> {
    let mut spec = select_model(cfg, id, local_only)?.clone();
    spec.server_fallback = false;
    Ok(spec)
}

/// One attempt at a model that didn't produce an answer.
#[derive(Debug, Clone, PartialEq)]
pub struct Attempt {
    pub model_id: String,
    /// 0 for the initial attempt on this model, 1..=N for retries.
    pub retry: u32,
    pub class: FailureClass,
    pub error: String,
}

/// Structured HTTP response returned by a [`Transport`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl HttpResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// Structured category for transport-level failures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportErrorKind {
    /// Failed before sending request data (DNS, connect, TLS, connection refused).
    PreSend,
    /// Timed out or disconnected after sending began (provider billing uncertain).
    Ambiguous,
    /// Local configuration, URI, or HTTP protocol failure.
    Permanent,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransportError {
    pub kind: TransportErrorKind,
    pub message: String,
}

impl fmt::Display for TransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

/// Sends HTTP requests; a trait so tests can run without a network.
pub trait Transport {
    /// Returns structured HTTP response; `Err` only for transport failures.
    /// `timeout` is the remaining deadline budget for this attempt.
    fn post(&self, req: &HttpRequest, timeout: Duration) -> Result<HttpResponse, TransportError>;
}

pub struct HttpTransport {
    agent: ureq::Agent,
    timeout: Duration,
}

impl HttpTransport {
    pub fn new(timeout: Duration) -> Self {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(timeout))
            .http_status_as_error(false)
            .build()
            .into();
        HttpTransport { agent, timeout }
    }
}

fn classify_ureq_error(err: &ureq::Error) -> (TransportErrorKind, &'static str) {
    match err {
        ureq::Error::HostNotFound => (TransportErrorKind::PreSend, "host not found"),
        ureq::Error::ConnectionFailed => (TransportErrorKind::PreSend, "connection failed"),
        ureq::Error::Tls(_) | ureq::Error::Rustls(_) | ureq::Error::Pem(_) => {
            (TransportErrorKind::PreSend, "TLS error")
        }
        ureq::Error::Timeout(ureq::Timeout::Resolve) => {
            (TransportErrorKind::PreSend, "DNS resolve timed out")
        }
        ureq::Error::Timeout(ureq::Timeout::Connect) => {
            (TransportErrorKind::PreSend, "connect timed out")
        }
        ureq::Error::Timeout(_) => (TransportErrorKind::Ambiguous, "request timed out"),
        ureq::Error::Io(io_err) => match io_err.kind() {
            io::ErrorKind::ConnectionRefused => (TransportErrorKind::PreSend, "connection refused"),
            io::ErrorKind::AddrNotAvailable => {
                (TransportErrorKind::PreSend, "address not available")
            }
            io::ErrorKind::NetworkUnreachable => {
                (TransportErrorKind::PreSend, "network unreachable")
            }
            io::ErrorKind::HostUnreachable => (TransportErrorKind::PreSend, "host unreachable"),
            io::ErrorKind::TimedOut => (TransportErrorKind::Ambiguous, "I/O timed out"),
            io::ErrorKind::ConnectionReset => (TransportErrorKind::Ambiguous, "connection reset"),
            io::ErrorKind::ConnectionAborted => {
                (TransportErrorKind::Ambiguous, "connection aborted")
            }
            io::ErrorKind::UnexpectedEof => (TransportErrorKind::Ambiguous, "unexpected EOF"),
            io::ErrorKind::BrokenPipe => (TransportErrorKind::Ambiguous, "broken pipe"),
            _ => (TransportErrorKind::Ambiguous, "I/O error"),
        },
        ureq::Error::BadUri(_) => (TransportErrorKind::Permanent, "invalid URL"),
        ureq::Error::Http(_) => (TransportErrorKind::Permanent, "HTTP error"),
        ureq::Error::InvalidProxyUrl => (TransportErrorKind::Permanent, "invalid proxy URL"),
        ureq::Error::RequireHttpsOnly(_) => (TransportErrorKind::Permanent, "HTTPS required"),
        ureq::Error::BodyExceedsLimit(_) => {
            (TransportErrorKind::Permanent, "request body exceeds limit")
        }
        // These happen after contacting the server, so the request may already have been processed.
        ureq::Error::RedirectFailed => (TransportErrorKind::Ambiguous, "redirect failed"),
        ureq::Error::TooManyRedirects => (TransportErrorKind::Ambiguous, "too many redirects"),
        ureq::Error::LargeResponseHeader(_, _) => {
            (TransportErrorKind::Ambiguous, "response header too large")
        }
        ureq::Error::Protocol(_) => (TransportErrorKind::Ambiguous, "HTTP protocol error"),
        _ => (TransportErrorKind::Ambiguous, "transport error"),
    }
}

impl Transport for HttpTransport {
    fn post(&self, req: &HttpRequest, timeout: Duration) -> Result<HttpResponse, TransportError> {
        let effective_timeout = self.timeout.min(timeout);
        let mut r = self
            .agent
            .post(&req.url)
            .config()
            .timeout_global(Some(effective_timeout))
            .build();
        for (k, v) in &req.headers {
            r = r.header(k, v);
        }
        let mut resp = r.send(req.body.to_string()).map_err(|e| {
            let (kind, message) = classify_ureq_error(&e);
            TransportError {
                kind,
                message: message.to_string(),
            }
        })?;
        let status = resp.status().as_u16();
        let headers = resp
            .headers()
            .iter()
            .filter_map(|(k, v)| {
                v.to_str()
                    .ok()
                    .map(|val| (k.as_str().to_string(), val.to_string()))
            })
            .collect();
        let body = resp.body_mut().read_to_string().map_err(|e| {
            let (_, message) = classify_ureq_error(&e);
            TransportError {
                // Response headers already arrived, so any body-read failure is post-send/ambiguous.
                kind: TransportErrorKind::Ambiguous,
                message: message.to_string(),
            }
        })?;
        Ok(HttpResponse {
            status,
            headers,
            body,
        })
    }
}

/// Time, sleep, and jitter source so retry timing is deterministic in unit tests.
pub trait Clock {
    fn now_mono(&self) -> Duration;
    fn now_utc(&self) -> SystemTime;
    fn sleep(&self, dur: Duration);
    /// Returns jitter in `0..=max_ms`.
    fn jitter_ms(&self, max_ms: u64) -> u64;
}

pub struct SystemClock {
    start: Instant,
    rng: AtomicU64,
}

impl SystemClock {
    pub fn new() -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0x9e37_79b9_7f4a_7c15, |d| d.as_nanos() as u64);
        let pid = u64::from(std::process::id());
        let seed = nanos ^ (pid << 16) ^ 0x9e37_79b9_7f4a_7c15;
        Self {
            start: Instant::now(),
            rng: AtomicU64::new(if seed == 0 { 1 } else { seed }),
        }
    }
}

impl Default for SystemClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for SystemClock {
    fn now_mono(&self) -> Duration {
        self.start.elapsed()
    }

    fn now_utc(&self) -> SystemTime {
        SystemTime::now()
    }

    fn sleep(&self, dur: Duration) {
        if !dur.is_zero() {
            std::thread::sleep(dur);
        }
    }

    fn jitter_ms(&self, max_ms: u64) -> u64 {
        if max_ms == 0 {
            return 0;
        }
        let mut x = self.rng.load(Ordering::Relaxed);
        loop {
            let mut next = x;
            next ^= next << 13;
            next ^= next >> 7;
            next ^= next << 17;
            match self
                .rng
                .compare_exchange_weak(x, next, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => {
                    return if max_ms == u64::MAX {
                        next
                    } else {
                        next % (max_ms + 1)
                    };
                }
                Err(cur) => x = cur,
            }
        }
    }
}

/// CLI-level overrides for retry policy (takes precedence over model and global config).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RetryOverrides {
    pub retries: Option<u32>,
    pub retry_ambiguous: Option<bool>,
}

/// Tries candidate models in order until one answers. `env` looks up API keys.
pub fn complete(
    cfg: &Config,
    transport: &dyn Transport,
    req: &Request,
    tier: Tier,
    local_only: bool,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<(Completion, Vec<Attempt>), GatewayError> {
    let clock = SystemClock::new();
    complete_with(
        cfg,
        transport,
        &clock,
        req,
        tier,
        local_only,
        RetryOverrides::default(),
        env,
    )
}

/// Like [`complete`], with explicit CLI retry overrides and an injectable [`Clock`].
#[allow(clippy::too_many_arguments)]
pub fn complete_with(
    cfg: &Config,
    transport: &dyn Transport,
    clock: &dyn Clock,
    req: &Request,
    tier: Tier,
    local_only: bool,
    overrides: RetryOverrides,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<(Completion, Vec<Attempt>), GatewayError> {
    let models = candidates(cfg, tier, local_only);
    if models.is_empty() {
        return Err(GatewayError::NoCandidate { tier, local_only });
    }
    complete_models(cfg, &models, transport, clock, req, overrides, env)
}

/// Calls a single configured model by id with no fallback.
pub fn complete_model(
    cfg: &Config,
    transport: &dyn Transport,
    req: &Request,
    id: &str,
    local_only: bool,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<(Completion, Vec<Attempt>), GatewayError> {
    let clock = SystemClock::new();
    complete_model_with(
        cfg,
        transport,
        &clock,
        req,
        id,
        local_only,
        RetryOverrides::default(),
        env,
    )
}

/// Like [`complete_model`], with explicit CLI retry overrides and an injectable [`Clock`].
#[allow(clippy::too_many_arguments)]
pub fn complete_model_with(
    cfg: &Config,
    transport: &dyn Transport,
    clock: &dyn Clock,
    req: &Request,
    id: &str,
    local_only: bool,
    overrides: RetryOverrides,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<(Completion, Vec<Attempt>), GatewayError> {
    let spec = pinned_model(cfg, id, local_only)?;
    complete_models(cfg, &[&spec], transport, clock, req, overrides, env)
}

fn redact_secret(msg: &str, key: Option<&str>) -> String {
    match key {
        Some(k) if !k.is_empty() => msg.replace(k, "***"),
        _ => msg.to_string(),
    }
}

fn complete_models(
    cfg: &Config,
    models: &[&ModelSpec],
    transport: &dyn Transport,
    clock: &dyn Clock,
    req: &Request,
    overrides: RetryOverrides,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<(Completion, Vec<Attempt>), GatewayError> {
    let start = clock.now_mono();
    let deadline = Duration::from_secs(cfg.max_elapsed_secs.unwrap_or(cfg.timeout_secs));
    let mut attempts = Vec::new();
    let mut http_calls: u32 = 0;

    for spec in models {
        let key = match &spec.credential_env {
            Some(var) => match env(var).filter(|k| !k.is_empty()) {
                Some(k) => Some(k),
                None => {
                    attempts.push(Attempt {
                        model_id: spec.id.clone(),
                        retry: 0,
                        class: FailureClass::MissingCredential,
                        error: format!("skipped: environment variable {var} is not set"),
                    });
                    continue;
                }
            },
            None => None,
        };

        let max_retries = overrides.retries.or(spec.retries).unwrap_or(cfg.retries);
        let allow_ambiguous = overrides
            .retry_ambiguous
            .or(spec.retry_ambiguous)
            .unwrap_or(cfg.retry_ambiguous);

        for retry in 0..=max_retries {
            if let Some(cap) = cfg.max_attempts
                && http_calls >= cap
            {
                return Err(GatewayError::BudgetExhausted {
                    reason: format!("max attempts ({cap}) reached"),
                    attempts,
                });
            }
            let elapsed = clock.now_mono().saturating_sub(start);
            if elapsed >= deadline {
                return Err(GatewayError::BudgetExhausted {
                    reason: format!(
                        "elapsed time ({:.2}s) reached deadline",
                        elapsed.as_secs_f64()
                    ),
                    attempts,
                });
            }

            let remaining = deadline.saturating_sub(elapsed);
            let http = build(spec, req, key.as_deref());
            http_calls += 1;
            let result = transport.post(&http, remaining);
            let elapsed_after = clock.now_mono().saturating_sub(start);

            let outcome = match result {
                Ok(resp) => parse_response(spec, &resp, clock.now_utc()),
                Err(te) => Err(ParsedFailure {
                    class: match te.kind {
                        TransportErrorKind::PreSend => FailureClass::Transient,
                        TransportErrorKind::Ambiguous => FailureClass::Ambiguous,
                        TransportErrorKind::Permanent => FailureClass::Permanent,
                    },
                    message: te.message,
                    retry_after: None,
                }),
            };

            let failure = match outcome {
                Ok(c) => {
                    if elapsed_after >= deadline {
                        attempts.push(Attempt {
                            model_id: spec.id.clone(),
                            retry,
                            class: FailureClass::Ambiguous,
                            error: "response arrived after deadline".into(),
                        });
                        return Err(GatewayError::BudgetExhausted {
                            reason: format!(
                                "request completed after deadline ({:.2}s >= {:.2}s)",
                                elapsed_after.as_secs_f64(),
                                deadline.as_secs_f64()
                            ),
                            attempts,
                        });
                    }
                    return Ok((c, attempts));
                }
                Err(f) => f,
            };

            let safe_msg = redact_secret(&failure.message, key.as_deref());
            attempts.push(Attempt {
                model_id: spec.id.clone(),
                retry,
                class: failure.class,
                error: safe_msg,
            });

            match failure.class {
                FailureClass::Refused | FailureClass::ContentFilter => {
                    return Err(GatewayError::Stopped { attempts });
                }
                FailureClass::Ambiguous | FailureClass::InvalidResponse if !allow_ambiguous => {
                    return Err(GatewayError::Uncertain { attempts });
                }
                FailureClass::QuotaExhausted
                | FailureClass::Permanent
                | FailureClass::MissingCredential => break,
                FailureClass::RateLimited
                | FailureClass::Transient
                | FailureClass::Ambiguous
                | FailureClass::InvalidResponse => {
                    if elapsed_after >= deadline {
                        return Err(GatewayError::BudgetExhausted {
                            reason: format!(
                                "elapsed time ({:.2}s) reached deadline",
                                elapsed_after.as_secs_f64()
                            ),
                            attempts,
                        });
                    }
                    if retry == max_retries {
                        break;
                    }
                    if let Some(cap) = cfg.max_attempts
                        && http_calls >= cap
                    {
                        return Err(GatewayError::BudgetExhausted {
                            reason: format!("max attempts ({cap}) reached"),
                            attempts,
                        });
                    }

                    let exp_ms = cfg
                        .retry_base_ms
                        .saturating_mul(1u64.checked_shl(retry).unwrap_or(u64::MAX))
                        .min(cfg.retry_max_ms);
                    let half = exp_ms / 2;
                    let backoff = Duration::from_millis(half + clock.jitter_ms(exp_ms - half));
                    let wait = failure.retry_after.unwrap_or(backoff);

                    let remaining = deadline.saturating_sub(elapsed_after);
                    if wait >= remaining {
                        let label = if failure.retry_after.is_some() {
                            "Retry-After"
                        } else {
                            "backoff"
                        };
                        return Err(GatewayError::BudgetExhausted {
                            reason: format!(
                                "{label} ({:.2}s) exceeds remaining deadline ({:.2}s)",
                                wait.as_secs_f64(),
                                remaining.as_secs_f64()
                            ),
                            attempts,
                        });
                    }
                    clock.sleep(wait);
                }
            }
        }
    }
    Err(GatewayError::AllFailed { attempts })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    fn spec(id: &str, provider: Provider, tier: Tier) -> ModelSpec {
        ModelSpec {
            id: id.into(),
            provider,
            base_url: "https://example.test/v1/".into(),
            model: format!("{id}-model"),
            tier,
            credential_env: None,
            local: false,
            compliant: false,
            price_in: None,
            price_out: None,
            max_tokens_param: None,
            server_fallback: false,
            retries: None,
            retry_ambiguous: None,
        }
    }

    fn cfg(models: Vec<ModelSpec>) -> Config {
        Config {
            models,
            timeout_secs: 5,
            retries: 0,
            retry_base_ms: 500,
            retry_max_ms: 30_000,
            max_attempts: None,
            max_elapsed_secs: None,
            retry_ambiguous: false,
        }
    }

    fn req() -> Request {
        Request {
            system: Some("Be brief.".into()),
            prompt: "Hi".into(),
            max_tokens: 100,
        }
    }

    struct Mock {
        replies: RefCell<Vec<Result<HttpResponse, TransportError>>>,
        seen: RefCell<Vec<HttpRequest>>,
        seen_timeouts: RefCell<Vec<Duration>>,
        on_post: Option<Box<dyn Fn()>>,
    }

    impl Mock {
        fn new(replies: Vec<Result<(u16, &str), &str>>) -> Self {
            Self::with_responses(
                replies
                    .into_iter()
                    .map(|r| match r {
                        Ok((status, body)) => Ok(HttpResponse {
                            status,
                            headers: Vec::new(),
                            body: body.to_string(),
                        }),
                        Err(msg) => Err(TransportError {
                            kind: TransportErrorKind::PreSend,
                            message: msg.to_string(),
                        }),
                    })
                    .collect(),
            )
        }

        fn with_responses(replies: Vec<Result<HttpResponse, TransportError>>) -> Self {
            Mock {
                replies: RefCell::new(replies.into_iter().rev().collect()),
                seen: RefCell::new(Vec::new()),
                seen_timeouts: RefCell::new(Vec::new()),
                on_post: None,
            }
        }
    }

    impl Transport for Mock {
        fn post(
            &self,
            req: &HttpRequest,
            timeout: Duration,
        ) -> Result<HttpResponse, TransportError> {
            self.seen.borrow_mut().push(req.clone());
            self.seen_timeouts.borrow_mut().push(timeout);
            if let Some(f) = &self.on_post {
                f();
            }
            self.replies.borrow_mut().pop().expect("unexpected request")
        }
    }

    struct FakeClock {
        mono: Cell<Duration>,
        utc: Cell<SystemTime>,
        sleeps: RefCell<Vec<Duration>>,
        jitter_pct: u64,
    }

    impl FakeClock {
        fn new() -> Self {
            Self {
                mono: Cell::new(Duration::ZERO),
                // 2026-12-27T00:00:00Z
                utc: Cell::new(UNIX_EPOCH + Duration::from_secs(1_798_329_600)),
                sleeps: RefCell::new(Vec::new()),
                jitter_pct: 100,
            }
        }
    }

    impl Clock for FakeClock {
        fn now_mono(&self) -> Duration {
            self.mono.get()
        }

        fn now_utc(&self) -> SystemTime {
            self.utc.get()
        }

        fn sleep(&self, dur: Duration) {
            self.sleeps.borrow_mut().push(dur);
            self.mono.set(self.mono.get() + dur);
            self.utc.set(self.utc.get() + dur);
        }

        fn jitter_ms(&self, max_ms: u64) -> u64 {
            max_ms.saturating_mul(self.jitter_pct) / 100
        }
    }

    const OPENAI_OK: &str = r#"{"choices":[{"message":{"content":"Hello!"},"finish_reason":"stop"}],"usage":{"prompt_tokens":12,"completion_tokens":3}}"#;
    const ANTHROPIC_OK: &str = r#"{"content":[{"type":"thinking","thinking":""},{"type":"text","text":"Hel"},{"type":"text","text":"lo!"}],"stop_reason":"end_turn","usage":{"input_tokens":20,"output_tokens":5}}"#;

    #[test]
    fn builds_openai_request() {
        let h = build(&spec("o", Provider::Openai, Tier::T2), &req(), Some("sk-1"));
        assert_eq!(h.url, "https://example.test/v1/chat/completions");
        assert!(
            h.headers
                .contains(&("authorization".into(), "Bearer sk-1".into()))
        );
        assert_eq!(
            h.body,
            json!({"model": "o-model", "max_tokens": 100, "messages": [
                {"role": "system", "content": "Be brief."},
                {"role": "user", "content": "Hi"}]})
        );
        let mut s = spec("o", Provider::Openai, Tier::T2);
        s.max_tokens_param = Some("max_completion_tokens".into());
        let h = build(&s, &req(), None);
        assert_eq!(h.body["max_completion_tokens"], 100);
        assert!(h.body.get("max_tokens").is_none());
        assert!(!h.headers.iter().any(|(k, _)| k == "authorization"));
    }

    #[test]
    fn builds_anthropic_request() {
        let mut s = spec("a", Provider::Anthropic, Tier::T1);
        s.base_url = "https://api.anthropic.com".into();
        let h = build(&s, &req(), Some("key"));
        assert_eq!(h.url, "https://api.anthropic.com/v1/messages");
        assert!(h.headers.contains(&("x-api-key".into(), "key".into())));
        assert!(
            h.headers
                .contains(&("anthropic-version".into(), ANTHROPIC_VERSION.into()))
        );
        assert_eq!(
            h.body,
            json!({"model": "a-model", "max_tokens": 100, "system": "Be brief.",
                   "messages": [{"role": "user", "content": "Hi"}]})
        );
        s.server_fallback = true;
        let h = build(&s, &req(), Some("key"));
        assert!(
            h.headers
                .contains(&("anthropic-beta".into(), ANTHROPIC_FALLBACK_BETA.into()))
        );
        assert_eq!(h.body["fallbacks"], "default");
        let red = h.redacted();
        assert!(red.headers.contains(&("x-api-key".into(), "***".into())));
    }

    #[test]
    fn parses_responses() {
        let mut o = spec("o", Provider::Openai, Tier::T2);
        o.price_in = Some(2.0);
        o.price_out = Some(10.0);
        let c = parse(&o, 200, OPENAI_OK).unwrap();
        assert_eq!(
            (c.text.as_str(), c.input_tokens, c.output_tokens),
            ("Hello!", 12, 3)
        );
        assert!((c.cost_usd.unwrap() - 0.000054).abs() < 1e-12);
        let a = parse(&spec("a", Provider::Anthropic, Tier::T1), 200, ANTHROPIC_OK).unwrap();
        assert_eq!(
            (a.text.as_str(), a.input_tokens, a.output_tokens),
            ("Hello!", 20, 5)
        );
        assert_eq!(a.cost_usd, None);
    }

    #[test]
    fn non_answers_are_errors() {
        let a = spec("a", Provider::Anthropic, Tier::T1);
        let refusal = r#"{"content":[],"stop_reason":"refusal","stop_details":{"type":"refusal","category":"cyber"}}"#;
        assert_eq!(
            parse(&a, 200, refusal).unwrap_err(),
            "refused (category: cyber)"
        );
        let overloaded =
            r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#;
        assert_eq!(
            parse(&a, 529, overloaded).unwrap_err(),
            "HTTP 529: overloaded_error"
        );
        let unknown_cat = r#"{"content":[],"stop_reason":"refusal","stop_details":{"type":"refusal","category":"echoed-prompt-secret"}}"#;
        assert_eq!(
            parse(&a, 200, unknown_cat).unwrap_err(),
            "refused (category: unspecified)"
        );
        let o = spec("o", Provider::Openai, Tier::T2);
        let oai_refusal = r#"{"choices":[{"message":{"content":null,"refusal":"cannot answer SECRET"},"finish_reason":"stop"}]}"#;
        let err = parse_response(
            &o,
            &HttpResponse {
                status: 200,
                headers: Vec::new(),
                body: oai_refusal.into(),
            },
            UNIX_EPOCH,
        )
        .unwrap_err();
        assert_eq!(err.class, FailureClass::Refused);
        assert!(!err.message.contains("SECRET"));
        let oai_finish_refusal =
            r#"{"choices":[{"message":{"content":null},"finish_reason":"refusal"}]}"#;
        assert_eq!(
            parse_response(
                &o,
                &HttpResponse {
                    status: 200,
                    headers: Vec::new(),
                    body: oai_finish_refusal.into(),
                },
                UNIX_EPOCH,
            )
            .unwrap_err()
            .class,
            FailureClass::Refused
        );
        let oai_finish_refusal = r#"{"choices":[{"message":{"content":null},"finish_reason":"refusal"}]}"#;
        assert_eq!(
            parse_response(
                &o,
                &HttpResponse {
                    status: 200,
                    headers: Vec::new(),
                    body: oai_finish_refusal.into(),
                },
                UNIX_EPOCH,
            )
            .unwrap_err()
            .class,
            FailureClass::Refused
        );
        let filtered =
            r#"{"choices":[{"message":{"content":null},"finish_reason":"content_filter"}]}"#;
        assert!(
            parse(&o, 200, filtered)
                .unwrap_err()
                .contains("content filter")
        );
        assert_eq!(
            parse(&o, 200, "not json").unwrap_err().split(':').next(),
            Some("invalid JSON")
        );
    }

    #[test]
    fn classifies_structured_http_errors() {
        let o = spec("o", Provider::Openai, Tier::T2);
        let rate_limited = HttpResponse {
            status: 429,
            headers: vec![("Retry-After".into(), "3".into())],
            body: r#"{"error":{"type":"rate_limit_error","message":"slow down"}}"#.into(),
        };
        let f = parse_response(&o, &rate_limited, UNIX_EPOCH).unwrap_err();
        assert_eq!(f.class, FailureClass::RateLimited);
        assert_eq!(f.retry_after, Some(Duration::from_secs(3)));

        let quota = HttpResponse {
            status: 429,
            headers: vec![("Retry-After".into(), "3".into())],
            body: r#"{"error":{"code":"insufficient_quota","type":"insufficient_quota","message":"You exceeded your current quota"}}"#.into(),
        };
        let f = parse_response(&o, &quota, UNIX_EPOCH).unwrap_err();
        assert_eq!(f.class, FailureClass::QuotaExhausted);
        assert_eq!(f.retry_after, None);

        let payment = HttpResponse {
            status: 402,
            headers: Vec::new(),
            body: "{}".into(),
        };
        assert_eq!(
            parse_response(&o, &payment, UNIX_EPOCH).unwrap_err().class,
            FailureClass::QuotaExhausted
        );

        let gateway_timeout = HttpResponse {
            status: 504,
            headers: Vec::new(),
            body: "timeout".into(),
        };
        assert_eq!(
            parse_response(&o, &gateway_timeout, UNIX_EPOCH)
                .unwrap_err()
                .class,
            FailureClass::Ambiguous
        );
        assert_eq!(
            classify_ureq_error(&ureq::Error::RedirectFailed).0,
            TransportErrorKind::Ambiguous
        );
        assert_eq!(
            classify_ureq_error(&ureq::Error::LargeResponseHeader(10, 5)).0,
            TransportErrorKind::Ambiguous
        );
        assert_eq!(
            classify_ureq_error(&ureq::Error::BadUri("bad".into())).0,
            TransportErrorKind::Permanent
        );
        assert_eq!(
            classify_ureq_error(&ureq::Error::HostNotFound).0,
            TransportErrorKind::PreSend
        );
    }

    #[test]
    fn parses_retry_after_both_formats() {
        let now = UNIX_EPOCH + Duration::from_secs(1_445_412_470); // Wed, 21 Oct 2015 07:27:50 GMT
        assert_eq!(
            parse_retry_after(" 15 ", now),
            Some(Duration::from_secs(15))
        );
        assert_eq!(parse_retry_after("0", now), Some(Duration::ZERO));
        assert_eq!(
            parse_retry_after("Wed, 21 Oct 2015 07:28:00 GMT", now),
            Some(Duration::from_secs(10))
        );
        assert_eq!(
            parse_retry_after("Wednesday, 21-Oct-15 07:28:00 GMT", now),
            Some(Duration::from_secs(10))
        );
        assert_eq!(
            parse_retry_after("Wed Oct 21 07:28:00 2015", now),
            Some(Duration::from_secs(10))
        );
        assert_eq!(
            parse_retry_after("Wed, 21 Oct 2015 07:27:00 GMT", now),
            Some(Duration::ZERO)
        );
        assert_eq!(parse_retry_after("-5", now), None);
        assert_eq!(parse_retry_after("not-a-date", now), None);
    }

    #[test]
    fn candidate_order_escalates_upward_only() {
        let mut local = spec("local", Provider::Openai, Tier::T3);
        local.local = true;
        let cfg = cfg(vec![
            spec("t1", Provider::Anthropic, Tier::T1),
            spec("t2", Provider::Openai, Tier::T2),
            local,
        ]);
        let ids = |v: Vec<&ModelSpec>| v.into_iter().map(|m| m.id.clone()).collect::<Vec<_>>();
        assert_eq!(
            ids(candidates(&cfg, Tier::T3, false)),
            ["local", "t2", "t1"]
        );
        assert_eq!(ids(candidates(&cfg, Tier::T2, false)), ["t2", "t1"]);
        assert_eq!(ids(candidates(&cfg, Tier::T1, false)), ["t1"]);
        assert_eq!(ids(candidates(&cfg, Tier::T3, true)), ["local"]);
        assert!(candidates(&cfg, Tier::T1, true).is_empty());
    }

    #[test]
    fn falls_back_and_skips_missing_keys() {
        let mut keyed = spec("keyed", Provider::Openai, Tier::T2);
        keyed.credential_env = Some("NO_SUCH_KEY".into());
        let cfg = cfg(vec![
            keyed,
            spec("busy", Provider::Anthropic, Tier::T2),
            spec("ok", Provider::Openai, Tier::T1),
        ]);
        let mock = Mock::new(vec![Ok((529, "{}")), Ok((200, OPENAI_OK))]);
        let (c, attempts) = complete(&cfg, &mock, &req(), Tier::T2, false, &|_| None).unwrap();
        assert_eq!(c.model_id, "ok");
        assert_eq!(c.tier, Tier::T1);
        assert_eq!(attempts.len(), 2);
        assert_eq!(attempts[0].class, FailureClass::MissingCredential);
        assert!(attempts[0].error.contains("NO_SUCH_KEY is not set"));
        assert_eq!(attempts[1].class, FailureClass::Transient);
        assert!(attempts[1].error.starts_with("HTTP 529"));
        assert_eq!(mock.seen.borrow().len(), 2, "no request without a key");
    }

    #[test]
    fn reports_when_everything_fails() {
        let cfg = cfg(vec![spec("x", Provider::Openai, Tier::T1)]);
        let mock = Mock::new(vec![Err("connection refused")]);
        let err = complete(&cfg, &mock, &req(), Tier::T1, false, &|_| None).unwrap_err();
        assert!(err.to_string().contains("x: connection refused"), "{err}");
        let err = complete(&cfg, &mock, &req(), Tier::T1, true, &|_| None).unwrap_err();
        assert!(matches!(
            err,
            GatewayError::NoCandidate {
                local_only: true,
                ..
            }
        ));
    }

    #[test]
    fn complete_model_is_strict_and_checks_id_and_sensitivity() {
        let mut local = spec("local", Provider::Openai, Tier::T3);
        local.local = true;
        let cfg = cfg(vec![spec("hosted", Provider::Openai, Tier::T2), local]);
        let mock = Mock::new(vec![Ok((200, OPENAI_OK))]);
        let (c, attempts) = complete_model(&cfg, &mock, &req(), "local", true, &|_| None).unwrap();
        assert_eq!(c.model_id, "local");
        assert!(attempts.is_empty());
        assert_eq!(mock.seen.borrow().len(), 1);

        // No fallback when the selected model fails, even though `local` is in config.
        let mock = Mock::new(vec![Ok((529, "{}"))]);
        let err = complete_model(&cfg, &mock, &req(), "hosted", false, &|_| None).unwrap_err();
        assert!(matches!(err, GatewayError::AllFailed { ref attempts } if attempts.len() == 1));
        assert_eq!(mock.seen.borrow().len(), 1);

        let err = complete_model(&cfg, &mock, &req(), "missing", false, &|_| None).unwrap_err();
        assert!(matches!(err, GatewayError::UnknownModel { .. }));

        let err = complete_model(&cfg, &mock, &req(), "hosted", true, &|_| None).unwrap_err();
        assert!(matches!(err, GatewayError::NotSensitiveSafe { .. }));
    }

    #[test]
    fn complete_model_disables_server_fallback_and_ignores_same_tier_models() {
        let mut pinned = spec("pinned", Provider::Anthropic, Tier::T2);
        pinned.server_fallback = true;
        let cfg = cfg(vec![pinned, spec("peer", Provider::Openai, Tier::T2)]);
        // A second reply is queued so a fallback to `peer` would succeed if it happened.
        let mock = Mock::new(vec![Ok((529, "{}")), Ok((200, OPENAI_OK))]);
        let err = complete_model(&cfg, &mock, &req(), "pinned", false, &|_| None).unwrap_err();
        assert!(matches!(err, GatewayError::AllFailed { ref attempts } if attempts.len() == 1));
        let seen = mock.seen.borrow();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].body["model"], "pinned-model");
        assert!(seen[0].body.get("fallbacks").is_none());
        assert!(!seen[0].headers.iter().any(|(k, _)| k == "anthropic-beta"));
        // The configured spec itself is unchanged; only the pinned copy is.
        assert!(select_model(&cfg, "pinned", false).unwrap().server_fallback);
        assert!(!pinned_model(&cfg, "pinned", false).unwrap().server_fallback);
    }

    #[test]
    fn retries_transient_errors_with_bounded_backoff_and_retry_after() {
        let mut c = cfg(vec![
            spec("a", Provider::Openai, Tier::T2),
            spec("b", Provider::Openai, Tier::T1),
        ]);
        c.retries = 3;
        c.retry_base_ms = 200;
        c.retry_max_ms = 500;
        c.timeout_secs = 20;

        let clock = FakeClock::new();
        let mock = Mock::with_responses(vec![
            Ok(HttpResponse {
                status: 503,
                headers: Vec::new(),
                body: "busy".into(),
            }),
            Ok(HttpResponse {
                status: 429,
                headers: vec![("Retry-After".into(), "2".into())],
                body: r#"{"error":{"type":"rate_limit_error","message":"slow"}}"#.into(),
            }),
            Ok(HttpResponse {
                status: 500,
                headers: Vec::new(),
                body: "oops".into(),
            }),
            Ok(HttpResponse {
                status: 200,
                headers: Vec::new(),
                body: OPENAI_OK.into(),
            }),
        ]);

        let (res, attempts) = complete_with(
            &c,
            &mock,
            &clock,
            &req(),
            Tier::T2,
            false,
            RetryOverrides::default(),
            &|_| None,
        )
        .unwrap();
        assert_eq!(res.model_id, "a");
        assert_eq!(attempts.len(), 3);
        assert_eq!(
            attempts
                .iter()
                .map(|a| (a.retry, a.class))
                .collect::<Vec<_>>(),
            [
                (0, FailureClass::Transient),
                (1, FailureClass::RateLimited),
                (2, FailureClass::Transient),
            ]
        );
        // retry 0 -> 200ms, retry 1 -> Retry-After 2s, retry 2 -> min(200*4, 500) = 500ms
        assert_eq!(
            *clock.sleeps.borrow(),
            vec![
                Duration::from_millis(200),
                Duration::from_secs(2),
                Duration::from_millis(500),
            ]
        );
        assert_eq!(mock.seen.borrow().len(), 4);
    }

    #[test]
    fn stops_when_retry_after_or_budget_exceeds_limit() {
        let mut c = cfg(vec![
            spec("a", Provider::Openai, Tier::T2),
            spec("b", Provider::Openai, Tier::T1),
        ]);
        c.retries = 3;
        c.timeout_secs = 10;

        // Provider asks for 30s wait on a 10s deadline: must stop rather than retry early or sleep 30s.
        let clock = FakeClock::new();
        let mock = Mock::with_responses(vec![Ok(HttpResponse {
            status: 429,
            headers: vec![("Retry-After".into(), "30".into())],
            body: "rate limit".into(),
        })]);
        let err = complete_with(
            &c,
            &mock,
            &clock,
            &req(),
            Tier::T2,
            false,
            RetryOverrides::default(),
            &|_| None,
        )
        .unwrap_err();
        assert!(matches!(err, GatewayError::BudgetExhausted { .. }), "{err}");
        assert!(err.to_string().contains("Retry-After"), "{err}");
        assert!(clock.sleeps.borrow().is_empty());
        assert_eq!(mock.seen.borrow().len(), 1);

        // Attempt budget caps total calls across candidates + retries.
        c.max_attempts = Some(2);
        let clock = FakeClock::new();
        let mock = Mock::new(vec![Ok((503, "a1")), Ok((503, "a2")), Ok((200, OPENAI_OK))]);
        let err = complete_with(
            &c,
            &mock,
            &clock,
            &req(),
            Tier::T2,
            false,
            RetryOverrides::default(),
            &|_| None,
        )
        .unwrap_err();
        assert!(
            matches!(err, GatewayError::BudgetExhausted { ref attempts, .. } if attempts.len() == 2)
        );
        assert_eq!(mock.seen.borrow().len(), 2);
    }

    #[test]
    fn skips_retry_on_permanent_quota_and_ambiguous_and_stops_on_refusal() {
        let mut c = cfg(vec![
            spec("a", Provider::Openai, Tier::T2),
            spec("b", Provider::Openai, Tier::T1),
        ]);
        c.retries = 2;

        // 1. Permanent 401 on `a` does not retry `a`, falls back to `b` once.
        let clock = FakeClock::new();
        let mock = Mock::new(vec![Ok((401, "bad key")), Ok((200, OPENAI_OK))]);
        let (res, attempts) = complete_with(
            &c,
            &mock,
            &clock,
            &req(),
            Tier::T2,
            false,
            RetryOverrides::default(),
            &|_| None,
        )
        .unwrap();
        assert_eq!(res.model_id, "b");
        assert_eq!(attempts.len(), 1);
        assert_eq!(attempts[0].class, FailureClass::Permanent);
        assert!(clock.sleeps.borrow().is_empty());

        // 2. Quota-exhausted 429 does not retry `a`.
        let clock = FakeClock::new();
        let mock = Mock::with_responses(vec![
            Ok(HttpResponse {
                status: 429,
                headers: vec![("Retry-After".into(), "1".into())],
                body: r#"{"error":{"code":"insufficient_quota","message":"no credits"}}"#.into(),
            }),
            Ok(HttpResponse {
                status: 200,
                headers: Vec::new(),
                body: OPENAI_OK.into(),
            }),
        ]);
        let (res, attempts) = complete_with(
            &c,
            &mock,
            &clock,
            &req(),
            Tier::T2,
            false,
            RetryOverrides::default(),
            &|_| None,
        )
        .unwrap();
        assert_eq!(res.model_id, "b");
        assert_eq!(attempts.len(), 1);
        assert_eq!(attempts[0].class, FailureClass::QuotaExhausted);
        assert!(clock.sleeps.borrow().is_empty());

        // 3. Ambiguous timeout MUST halt with Uncertain and NOT hit `b` by default.
        let clock = FakeClock::new();
        let mock = Mock::with_responses(vec![
            Err(TransportError {
                kind: TransportErrorKind::Ambiguous,
                message: "request timed out".into(),
            }),
            Ok(HttpResponse {
                status: 200,
                headers: Vec::new(),
                body: OPENAI_OK.into(),
            }),
        ]);
        let err = complete_with(
            &c,
            &mock,
            &clock,
            &req(),
            Tier::T2,
            false,
            RetryOverrides::default(),
            &|_| None,
        )
        .unwrap_err();
        assert!(
            matches!(err, GatewayError::Uncertain { ref attempts } if attempts.len() == 1 && attempts[0].class == FailureClass::Ambiguous),
            "{err}"
        );
        assert_eq!(
            mock.seen.borrow().len(),
            1,
            "must not replay on second candidate"
        );

        // Explicitly opting in allows replay within budget.
        let clock = FakeClock::new();
        let mock = Mock::with_responses(vec![
            Err(TransportError {
                kind: TransportErrorKind::Ambiguous,
                message: "request timed out".into(),
            }),
            Ok(HttpResponse {
                status: 200,
                headers: Vec::new(),
                body: OPENAI_OK.into(),
            }),
        ]);
        let (res, _) = complete_with(
            &c,
            &mock,
            &clock,
            &req(),
            Tier::T2,
            false,
            RetryOverrides {
                retries: None,
                retry_ambiguous: Some(true),
            },
            &|_| None,
        )
        .unwrap();
        assert_eq!(res.model_id, "a");

        // 4. OpenAI structured refusal (`message.refusal`) stops immediately without routing to `b`.
        let clock = FakeClock::new();
        let mock = Mock::new(vec![
            Ok((
                200,
                r#"{"choices":[{"message":{"content":null,"refusal":"echoed sensitive prompt"},"finish_reason":"stop"}]}"#,
            )),
            Ok((200, OPENAI_OK)),
        ]);
        let err = complete_with(
            &c,
            &mock,
            &clock,
            &req(),
            Tier::T2,
            false,
            RetryOverrides::default(),
            &|_| None,
        )
        .unwrap_err();
        assert!(
            matches!(err, GatewayError::Stopped { ref attempts } if attempts.len() == 1 && attempts[0].class == FailureClass::Refused),
            "{err}"
        );
        assert!(!err.to_string().contains("echoed sensitive prompt"));
        assert_eq!(mock.seen.borrow().len(), 1);

        // 5. Content filter stops immediately without retrying or routing around to `b`.
        let clock = FakeClock::new();
        let mock = Mock::new(vec![
            Ok((
                200,
                r#"{"choices":[{"message":{"content":null},"finish_reason":"content_filter"}]}"#,
            )),
            Ok((200, OPENAI_OK)),
        ]);
        let err = complete_with(
            &c,
            &mock,
            &clock,
            &req(),
            Tier::T2,
            false,
            RetryOverrides::default(),
            &|_| None,
        )
        .unwrap_err();
        assert!(matches!(err, GatewayError::Stopped { ref attempts } if attempts.len() == 1));
        assert_eq!(mock.seen.borrow().len(), 1);
    }

    #[test]
    fn deadline_caps_transport_timeout_and_rejects_late_completion() {
        use std::rc::Rc;
        struct SharedClock(Rc<FakeClock>);
        impl Clock for SharedClock {
            fn now_mono(&self) -> Duration {
                self.0.now_mono()
            }
            fn now_utc(&self) -> SystemTime {
                self.0.now_utc()
            }
            fn sleep(&self, dur: Duration) {
                self.0.sleep(dur)
            }
            fn jitter_ms(&self, max_ms: u64) -> u64 {
                self.0.jitter_ms(max_ms)
            }
        }

        let mut c = cfg(vec![spec("a", Provider::Openai, Tier::T2)]);
        c.timeout_secs = 600;
        c.max_elapsed_secs = Some(5);
        c.retries = 2;

        // First call takes 2s (503), second call gets remaining ~2.5s timeout and finishes late (at 6s).
        let clock = Rc::new(FakeClock::new());
        let clock_for_post = Rc::clone(&clock);
        let calls = Rc::new(Cell::new(0u32));
        let calls_for_post = Rc::clone(&calls);
        let mut mock = Mock::with_responses(vec![
            Ok(HttpResponse {
                status: 503,
                headers: Vec::new(),
                body: "busy".into(),
            }),
            Ok(HttpResponse {
                status: 200,
                headers: Vec::new(),
                body: OPENAI_OK.into(),
            }),
        ]);
        mock.on_post = Some(Box::new(move || {
            let n = calls_for_post.get();
            calls_for_post.set(n + 1);
            let delta = if n == 0 {
                Duration::from_secs(2)
            } else {
                Duration::from_secs(4)
            };
            clock_for_post.mono.set(clock_for_post.mono.get() + delta);
        }));

        let err = complete_with(
            &c,
            &mock,
            &SharedClock(Rc::clone(&clock)),
            &req(),
            Tier::T2,
            false,
            RetryOverrides::default(),
            &|_| None,
        )
        .unwrap_err();
        assert!(
            matches!(err, GatewayError::BudgetExhausted { ref attempts, .. } if attempts.len() == 2 && attempts[1].class == FailureClass::Ambiguous),
            "{err}"
        );
        let timeouts = mock.seen_timeouts.borrow();
        assert_eq!(timeouts[0], Duration::from_secs(5));
        assert_eq!(timeouts[1], Duration::from_millis(2_500));
    }

    #[test]
    fn malformed_and_empty_200_halt_as_uncertain_unless_opted_in() {
        let mut c = cfg(vec![
            spec("a", Provider::Openai, Tier::T2),
            spec("b", Provider::Openai, Tier::T1),
        ]);
        c.retries = 2;

        // 1. Malformed JSON on HTTP 200 halts with Uncertain; `b` gets zero requests.
        let clock = FakeClock::new();
        let mock = Mock::new(vec![Ok((200, "not json")), Ok((200, OPENAI_OK))]);
        let err = complete_with(
            &c,
            &mock,
            &clock,
            &req(),
            Tier::T2,
            false,
            RetryOverrides::default(),
            &|_| None,
        )
        .unwrap_err();
        assert!(
            matches!(err, GatewayError::Uncertain { ref attempts } if attempts.len() == 1 && attempts[0].class == FailureClass::InvalidResponse),
            "{err}"
        );
        assert_eq!(mock.seen.borrow().len(), 1);

        // 2. Empty content on HTTP 200 halts with Uncertain; `b` gets zero requests.
        let clock = FakeClock::new();
        let mock = Mock::new(vec![
            Ok((
                200,
                r#"{"choices":[{"message":{"content":""},"finish_reason":"stop"}]}"#,
            )),
            Ok((200, OPENAI_OK)),
        ]);
        let err = complete_with(
            &c,
            &mock,
            &clock,
            &req(),
            Tier::T2,
            false,
            RetryOverrides::default(),
            &|_| None,
        )
        .unwrap_err();
        assert!(
            matches!(err, GatewayError::Uncertain { ref attempts } if attempts.len() == 1 && attempts[0].class == FailureClass::InvalidResponse),
            "{err}"
        );
        assert_eq!(mock.seen.borrow().len(), 1);

        // 3. Explicit opt-in allows replay within budget.
        let clock = FakeClock::new();
        let mock = Mock::new(vec![Ok((200, "not json")), Ok((200, OPENAI_OK))]);
        let (res, attempts) = complete_with(
            &c,
            &mock,
            &clock,
            &req(),
            Tier::T2,
            false,
            RetryOverrides {
                retries: None,
                retry_ambiguous: Some(true),
            },
            &|_| None,
        )
        .unwrap();
        assert_eq!(res.model_id, "a");
        assert_eq!(attempts.len(), 1);
        assert_eq!(attempts[0].class, FailureClass::InvalidResponse);
    }

    #[test]
    fn config_precedence_cli_over_model_over_global_and_redaction() {
        let mut model_a = spec("a", Provider::Openai, Tier::T2);
        model_a.retries = Some(1);
        model_a.credential_env = Some("KEY_VAR".into());
        let mut c = cfg(vec![model_a]);
        c.retries = 3;

        // Model overrides global (3 -> 1, so 2 total calls).
        let clock = FakeClock::new();
        let mock = Mock::new(vec![Ok((503, "down")), Ok((503, "down"))]);
        let err = complete_model_with(
            &c,
            &mock,
            &clock,
            &req(),
            "a",
            false,
            RetryOverrides::default(),
            &|_| Some("sk-super-secret".into()),
        )
        .unwrap_err();
        assert!(matches!(err, GatewayError::AllFailed { ref attempts } if attempts.len() == 2));

        // CLI overrides model (1 -> 2, so 3 total calls), and upstream message/prompt/key are never leaked.
        let clock = FakeClock::new();
        let mock = Mock::new(vec![
            Ok((
                503,
                r#"{"error":{"message":"echoed sk-super-secret and private-prompt-text"}}"#,
            )),
            Ok((503, "raw-body private-prompt-text sk-super-secret")),
            Ok((200, OPENAI_OK)),
        ]);
        let (res, attempts) = complete_model_with(
            &c,
            &mock,
            &clock,
            &Request {
                system: None,
                prompt: "private-prompt-text".into(),
                max_tokens: 100,
            },
            "a",
            false,
            RetryOverrides {
                retries: Some(2),
                retry_ambiguous: None,
            },
            &|_| Some("sk-super-secret".into()),
        )
        .unwrap();
        assert_eq!(res.model_id, "a");
        assert_eq!(attempts.len(), 2);
        for a in &attempts {
            assert_eq!(a.error, "HTTP 503: service unavailable");
            assert!(!a.error.contains("sk-super-secret"));
            assert!(!a.error.contains("private-prompt-text"));
            assert!(!a.error.contains("raw-body"));
        }
    }

    #[test]
    fn config_validation() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("g.yaml");
        let model = "- {id: a, provider: openai, base_url: 'http://localhost:11434/v1', model: m, tier: T3, local: true}";
        fs::write(&p, format!("models:\n  {model}\n")).unwrap();
        let cfg = load_config(&p).unwrap();
        assert_eq!(cfg.timeout_secs, 600);
        assert_eq!(cfg.retries, 0);
        assert_eq!(cfg.retry_base_ms, 500);
        assert_eq!(cfg.retry_max_ms, 30_000);
        assert!(!cfg.retry_ambiguous);
        assert!(cfg.models[0].local);
        fs::write(&p, format!("models:\n  {model}\n  {model}\n")).unwrap();
        assert!(
            load_config(&p)
                .unwrap_err()
                .to_string()
                .contains("duplicate model id")
        );
        fs::write(
            &p,
            "models:\n  - {id: a, provider: openai, base_url: 'localhost', model: m, tier: T3}\n",
        )
        .unwrap();
        assert!(
            load_config(&p)
                .unwrap_err()
                .to_string()
                .contains("base_url")
        );
        fs::write(&p, "models:\n  - {id: a, provider: openai, base_url: 'http://x', model: m, tier: T3, apikey: K}\n").unwrap();
        assert!(
            load_config(&p)
                .unwrap_err()
                .to_string()
                .contains("unknown field")
        );
        fs::write(&p, format!("max_attempts: 0\nmodels:\n  {model}\n")).unwrap();
        assert!(
            load_config(&p)
                .unwrap_err()
                .to_string()
                .contains("max_attempts")
        );
        fs::write(
            &p,
            format!("retry_base_ms: 5000\nretry_max_ms: 100\nmodels:\n  {model}\n"),
        )
        .unwrap();
        assert!(
            load_config(&p)
                .unwrap_err()
                .to_string()
                .contains("retry_base_ms")
        );
    }
}
