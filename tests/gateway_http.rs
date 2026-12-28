//! End-to-end gateway tests: the real `orchnes` binary and HTTP client (ureq) against a
//! tiny local HTTP server that plays the providers. No external network is used.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::process::{Command, Output};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

/// What the fake provider received.
struct Seen {
    request_line: String,
    headers: Vec<(String, String)>,
    body: String,
}

impl Seen {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// Serves `replies` (status, body) to consecutive connections; returns base URL + receiver.
fn fake_provider(replies: Vec<(u16, &'static str)>) -> (String, mpsc::Receiver<Seen>) {
    fake_provider_headers(
        replies
            .into_iter()
            .map(|(status, body)| (status, Vec::new(), body.to_string()))
            .collect(),
    )
}

/// Status code, extra response headers, and body for one mock HTTP reply.
type Reply = (u16, Vec<(&'static str, &'static str)>, String);

/// Serves `replies` (status, extra headers, body) with an optional pre-response delay.
fn fake_provider_delayed(replies: Vec<(Duration, Reply)>) -> (String, mpsc::Receiver<Seen>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for (delay, (status, extra_headers, body)) in replies {
            let Ok((stream, _)) = listener.accept() else {
                break;
            };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request_line = String::new();
            if reader.read_line(&mut request_line).is_err() {
                continue;
            }
            let mut headers = Vec::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).is_err() {
                    break;
                }
                let line = line.trim_end();
                if line.is_empty() {
                    break;
                }
                if let Some((k, v)) = line.split_once(':') {
                    headers.push((k.trim().to_string(), v.trim().to_string()));
                }
            }
            let len: usize = headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                .map_or(0, |(_, v)| v.parse().unwrap());
            let mut buf = vec![0; len];
            let _ = reader.read_exact(&mut buf);
            let _ = tx.send(Seen {
                request_line: request_line.trim_end().to_string(),
                headers,
                body: String::from_utf8_lossy(&buf).into_owned(),
            });
            if !delay.is_zero() {
                thread::sleep(delay);
            }
            let mut extra = String::new();
            for (k, v) in extra_headers {
                extra.push_str(&format!("{k}: {v}\r\n"));
            }
            let mut stream = stream;
            let _ = write!(
                stream,
                "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\n{extra}content-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    (base, rx)
}

/// Serves `replies` (status, extra headers, body) to consecutive connections.
fn fake_provider_headers(replies: Vec<Reply>) -> (String, mpsc::Receiver<Seen>) {
    fake_provider_delayed(replies.into_iter().map(|r| (Duration::ZERO, r)).collect())
}

fn orchnes(args: &[&str], envs: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_orchnes"));
    cmd.args(args).env_remove("RUST_BACKTRACE");
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd.output().expect("run orchnes")
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

const ANTHROPIC_OVERLOADED: &str =
    r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#;
const OPENAI_OK: &str = r#"{"choices":[{"message":{"content":"Merhaba!"},"finish_reason":"stop"}],"usage":{"prompt_tokens":40,"completion_tokens":2}}"#;

#[test]
fn ask_falls_back_over_real_http_and_logs() {
    let (base, rx) = fake_provider(vec![(529, ANTHROPIC_OVERLOADED), (200, OPENAI_OK)]);
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("orchnes.yaml");
    fs::write(
        &cfg,
        format!(
            "timeout_secs: 10\nmodels:\n\
             \x20 - {{id: claude, provider: anthropic, base_url: '{base}', model: claude-sonnet-5-5, tier: T2, api_key_env: FAKE_ANTHROPIC_KEY, server_fallback: true}}\n\
             \x20 - {{id: local, provider: openai, base_url: '{base}/v1', model: qwen3:8b, tier: T2, local: true, price_in: 1.0, price_out: 2.0}}\n"
        ),
    )
    .unwrap();
    let log = dir.path().join("run.log");
    let o = orchnes(
        &[
            "ask",
            "--config",
            cfg.to_str().unwrap(),
            "--tier",
            "T2",
            "--max-tokens",
            "64",
            "--log",
            log.to_str().unwrap(),
            "Selam",
        ],
        &[("FAKE_ANTHROPIC_KEY", "sk-test-123")],
    );
    assert!(o.status.success(), "stderr: {}", text(&o.stderr));
    assert_eq!(text(&o.stdout), "Merhaba!\n");
    let err = text(&o.stderr);
    assert!(
        err.contains("tried claude: HTTP 529: overloaded_error"),
        "{err}"
    );
    assert!(
        err.contains("model=local tier=T2 tokens in=40 out=2 $0.000044"),
        "{err}"
    );

    let first = rx.recv().unwrap();
    assert_eq!(first.request_line, "POST /v1/messages HTTP/1.1");
    assert_eq!(first.header("x-api-key"), Some("sk-test-123"));
    assert_eq!(first.header("anthropic-version"), Some("2026-10-21"));
    assert_eq!(
        first.header("anthropic-beta"),
        Some("server-side-fallback-2026-07-01")
    );
    let body: serde_json::Value = serde_json::from_str(&first.body).unwrap();
    assert_eq!(body["model"], "claude-sonnet-5-5");
    assert_eq!(body["max_tokens"], 64);
    assert_eq!(body["fallbacks"], "default");

    let second = rx.recv().unwrap();
    assert_eq!(second.request_line, "POST /v1/chat/completions HTTP/1.1");
    assert_eq!(second.header("authorization"), None, "keyless local model");
    let body: serde_json::Value = serde_json::from_str(&second.body).unwrap();
    assert_eq!(
        body["messages"][0],
        serde_json::json!({"role": "user", "content": "Selam"})
    );

    let line = fs::read_to_string(&log).unwrap();
    assert!(line.contains("| ASK | ask | model=local T2 | - | 1 failed before success | 42 tok | $0.000044 | why tier T2 requested"), "{line}");
}

#[test]
fn sensitive_requests_never_reach_hosted_models() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("g.yaml");
    fs::write(
        &cfg,
        "models:\n  - {id: hosted, provider: anthropic, base_url: 'http://127.0.0.1:9', model: m, tier: T1, api_key_env: K}\n",
    )
    .unwrap();
    let o = orchnes(
        &[
            "ask",
            "--config",
            cfg.to_str().unwrap(),
            "--tier",
            "T1",
            "--sensitive",
            "x",
        ],
        &[("K", "secret")],
    );
    assert!(!o.status.success());
    assert!(text(&o.stderr).contains("no configured model for tier T1 that is local or compliant"));
}

#[test]
fn dry_run_and_models_never_print_keys() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("g.yaml");
    fs::write(
        &cfg,
        "models:\n  - {id: a, provider: anthropic, base_url: 'https://api.anthropic.com', model: claude-haiku-5-5, tier: T3, api_key_env: SECRET_KEY_VAR}\n  - {id: b, provider: openai, base_url: 'https://example.test/v1', model: m, tier: T2, api_key_env: OTHER_KEY_VAR}\n",
    )
    .unwrap();
    let envs = [("SECRET_KEY_VAR", "sk-should-not-appear")];
    let o = orchnes(
        &[
            "ask",
            "--config",
            cfg.to_str().unwrap(),
            "--complexity",
            "1",
            "--risk",
            "1",
            "--context",
            "1",
            "--capability",
            "1",
            "--dry-run",
            "hi",
        ],
        &envs,
    );
    let out = text(&o.stdout);
    assert!(o.status.success(), "{}", text(&o.stderr));
    assert!(out.contains("model: a (tier T3"), "{out}");
    assert!(out.contains("order: a → b"), "{out}");
    assert!(out.contains("x-api-key: ***"), "{out}");
    assert!(!out.contains("sk-should-not-appear"));

    let o = orchnes(&["models", "--config", cfg.to_str().unwrap()], &envs);
    let out = text(&o.stdout);
    assert!(out.contains("env SECRET_KEY_VAR: set"), "{out}");
    assert!(out.contains("env OTHER_KEY_VAR: MISSING"), "{out}");
    assert!(!out.contains("sk-should-not-appear"));
}

#[test]
fn ask_model_is_strict_and_supports_dry_run_and_log() {
    // The third reply would answer a fallback request; the test asserts it is never used.
    let (base, rx) = fake_provider(vec![
        (200, OPENAI_OK),
        (529, ANTHROPIC_OVERLOADED),
        (200, OPENAI_OK),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("g.yaml");
    fs::write(
        &cfg,
        format!(
            "models:\n\
             \x20 - {{id: first, provider: openai, base_url: '{base}/v1', model: m1, tier: T3, price_in: 1.0, price_out: 2.0}}\n\
             \x20 - {{id: second, provider: anthropic, base_url: '{base}', model: m2, tier: T2, api_key_env: K, server_fallback: true}}\n\
             \x20 - {{id: peer, provider: openai, base_url: '{base}/v1', model: m3, tier: T2}}\n"
        ),
    )
    .unwrap();
    let cfg_str = cfg.to_str().unwrap();

    // --dry-run shows only the requested model and makes no HTTP request.
    let o = orchnes(
        &[
            "ask",
            "--config",
            cfg_str,
            "--model",
            "second",
            "--dry-run",
            "hi",
        ],
        &[("K", "secret")],
    );
    let out = text(&o.stdout);
    assert!(o.status.success(), "{}", text(&o.stderr));
    assert!(
        out.contains("model: second (tier T2, model second requested)"),
        "{out}"
    );
    assert!(out.contains("order: second\n"), "{out}");
    assert!(!out.contains("fallbacks"), "{out}");
    assert!(!out.contains("anthropic-beta"), "{out}");
    assert!(!out.contains("first"));
    assert!(!out.contains("peer"));
    assert!(!out.contains("secret"));

    // Successful --model call writes --log with existing format.
    let log = dir.path().join("run.log");
    let o = orchnes(
        &[
            "ask",
            "--config",
            cfg_str,
            "--model",
            "first",
            "--log",
            log.to_str().unwrap(),
            "hi",
        ],
        &[],
    );
    assert!(o.status.success(), "{}", text(&o.stderr));
    assert_eq!(text(&o.stdout), "Merhaba!\n");
    let seen = rx.recv().unwrap();
    assert_eq!(seen.request_line, "POST /v1/chat/completions HTTP/1.1");
    let line = fs::read_to_string(&log).unwrap();
    assert!(
        line.contains("| ASK | ask | model=first T3 | - | 0 failed before success | 42 tok | $0.000044 | why model first requested"),
        "{line}"
    );

    // Failed --model call does not fall back to `first`.
    let o = orchnes(
        &["ask", "--config", cfg_str, "--model", "second", "hi"],
        &[("K", "secret")],
    );
    assert!(!o.status.success());
    let err = text(&o.stderr);
    assert!(err.contains("second: HTTP 529: overloaded_error"), "{err}");
    assert!(!err.contains("first"), "{err}");
    assert!(!err.contains("peer"), "{err}");
    let seen = rx.recv().unwrap();
    assert_eq!(seen.request_line, "POST /v1/messages HTTP/1.1");
    assert!(!seen.body.contains("fallbacks"), "{}", seen.body);
    assert!(
        !seen
            .headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("anthropic-beta"))
    );
    assert!(
        rx.recv_timeout(Duration::from_millis(500)).is_err(),
        "no fallback request should be sent"
    );
}

#[test]
fn ask_model_rejects_unknown_id_and_routing_conflicts() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("g.yaml");
    fs::write(
        &cfg,
        "models:\n  - {id: local, provider: openai, base_url: 'http://127.0.0.1:9/v1', model: m, tier: T3, local: true}\n",
    )
    .unwrap();
    let cfg_str = cfg.to_str().unwrap();

    let o = orchnes(&["ask", "--config", cfg_str, "--model", "nope", "hi"], &[]);
    assert!(!o.status.success());
    assert!(
        text(&o.stderr).contains("unknown model \"nope\""),
        "{}",
        text(&o.stderr)
    );

    for conflict in [
        &[
            "ask", "--config", cfg_str, "--model", "local", "--tier", "T3", "hi",
        ][..],
        &[
            "ask",
            "--config",
            cfg_str,
            "--model",
            "local",
            "--complexity",
            "1",
            "hi",
        ][..],
        &[
            "ask", "--config", cfg_str, "--model", "local", "--risk", "1", "hi",
        ][..],
    ] {
        let o = orchnes(conflict, &[]);
        assert!(!o.status.success());
        assert!(
            text(&o.stderr).contains("--model cannot be combined with --tier or routing flags"),
            "{}",
            text(&o.stderr)
        );
    }
}

#[test]
fn ask_retries_transient_errors_and_respects_retry_after_and_precedence() {
    let (base, rx) = fake_provider_headers(vec![
        (
            429,
            vec![("Retry-After", "0")],
            r#"{"error":{"type":"rate_limit_error","message":"slow down"}}"#.into(),
        ),
        (503, Vec::new(), "overloaded".into()),
        (200, Vec::new(), OPENAI_OK.into()),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("g.yaml");
    fs::write(
        &cfg,
        format!(
            "retries: 1\nretry_base_ms: 1\nretry_max_ms: 2\nmodels:\n\
             \x20 - {{id: first, provider: openai, base_url: '{base}/v1', model: m1, tier: T3, retries: 0}}\n\
             \x20 - {{id: second, provider: openai, base_url: '{base}/v1', model: m2, tier: T2, api_key_env: K}}\n"
        ),
    )
    .unwrap();
    let cfg_str = cfg.to_str().unwrap();

    // --dry-run reflects precedence (model retries=0 overrides global=1; CLI --retries=2 overrides both).
    let o = orchnes(
        &[
            "ask",
            "--config",
            cfg_str,
            "--tier",
            "T3",
            "--dry-run",
            "hi",
        ],
        &[],
    );
    assert!(o.status.success(), "{}", text(&o.stderr));
    assert!(
        text(&o.stdout).contains("retries: 0\n"),
        "{}",
        text(&o.stdout)
    );

    let o = orchnes(
        &[
            "ask",
            "--config",
            cfg_str,
            "--model",
            "first",
            "--retries",
            "2",
            "--dry-run",
            "hi",
        ],
        &[],
    );
    assert!(o.status.success(), "{}", text(&o.stderr));
    assert!(
        text(&o.stdout).contains("retries: 2\n"),
        "{}",
        text(&o.stdout)
    );

    // Pinned model retries 2 times via CLI override, recovers on 3rd attempt, and logs diagnostics to stderr only.
    let o = orchnes(
        &[
            "ask",
            "--config",
            cfg_str,
            "--model",
            "first",
            "--retries",
            "2",
            "secret-prompt",
        ],
        &[],
    );
    assert!(o.status.success(), "{}", text(&o.stderr));
    assert_eq!(text(&o.stdout), "Merhaba!\n");
    let err = text(&o.stderr);
    assert!(
        err.contains("tried first: HTTP 429: rate_limit_error (retry 0, rate-limited)"),
        "{err}"
    );
    assert!(
        err.contains("tried first: HTTP 503: service unavailable (retry 1, transient)"),
        "{err}"
    );
    assert!(!err.contains("secret-prompt"), "{err}");
    for _ in 0..3 {
        assert!(rx.recv().is_ok());
    }
    assert!(rx.try_recv().is_err());
}

#[test]
fn ask_stops_on_refusal_deadline_and_redacts_secrets_and_prompt() {
    let (base, rx) = fake_provider_headers(vec![
        (
            429,
            vec![("Retry-After", "120")],
            "rate limited secret-prompt sk-secret-value".into(),
        ),
        (
            401,
            Vec::new(),
            r#"{"error":{"message":"bad key sk-secret-value for secret-prompt"}}"#.into(),
        ),
        (
            200,
            Vec::new(),
            r#"{"content":[],"stop_reason":"refusal","stop_details":{"type":"refusal","category":"cyber"}}"#.into(),
        ),
        (200, Vec::new(), OPENAI_OK.into()),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("g.yaml");
    let log = dir.path().join("run.log");
    fs::write(
        &cfg,
        format!(
            "retries: 2\nmax_elapsed_secs: 5\nmodels:\n\
             \x20 - {{id: a, provider: anthropic, base_url: '{base}', model: claude, tier: T2, api_key_env: SECRET_K}}\n\
             \x20 - {{id: b, provider: anthropic, base_url: '{base}', model: claude-opus, tier: T1, local: true}}\n\
             \x20 - {{id: c, provider: openai, base_url: '{base}/v1', model: local, tier: T1, local: true}}\n"
        ),
    )
    .unwrap();
    let cfg_str = cfg.to_str().unwrap();

    // 1. Retry-After > deadline stops immediately without sleeping 120s or falling back to `b`.
    let o = orchnes(
        &[
            "ask",
            "--config",
            cfg_str,
            "--tier",
            "T2",
            "--log",
            log.to_str().unwrap(),
            "secret-prompt",
        ],
        &[("SECRET_K", "sk-secret-value")],
    );
    assert!(!o.status.success());
    let err = text(&o.stderr);
    assert!(err.contains("retry budget exhausted"), "{err}");
    assert!(err.contains("Retry-After"), "{err}");
    assert!(!err.contains("sk-secret-value"), "{err}");
    assert!(!err.contains("secret-prompt"), "{err}");
    assert!(!log.exists(), "failed request must not leak into run log");
    let _ = rx.recv().unwrap();

    // 2. Permanent 401 is not retried on `a`, strips echoed prompt & key, falls back to `b`, and `b` stops on refusal.
    let o = orchnes(
        &[
            "ask",
            "--config",
            cfg_str,
            "--tier",
            "T2",
            "--log",
            log.to_str().unwrap(),
            "secret-prompt",
        ],
        &[("SECRET_K", "sk-secret-value")],
    );
    assert!(!o.status.success());
    let err = text(&o.stderr);
    assert!(
        err.contains("stopped on refusal or content filter"),
        "{err}"
    );
    assert!(
        err.contains("a: HTTP 401: unauthorized (retry 0, permanent)"),
        "{err}"
    );
    assert!(
        err.contains("b: refused (category: cyber) (retry 0, refused)"),
        "{err}"
    );
    assert!(!err.contains("sk-secret-value"), "{err}");
    assert!(!err.contains("secret-prompt"), "{err}");
    assert!(!log.exists());
    let _ = rx.recv().unwrap();
    let _ = rx.recv().unwrap();
    // The 4th queued OPENAI_OK must never be requested (refusal stopped before any retry or fallback).
    assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());
}

#[test]
fn ask_redacts_echoed_prompt_and_secret_when_fallback_succeeds_with_log() {
    let (base, rx) = fake_provider_headers(vec![
        (
            503,
            Vec::new(),
            r#"{"error":{"message":"echo secret-prompt sk-secret-value"}}"#.into(),
        ),
        (200, Vec::new(), OPENAI_OK.into()),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("g.yaml");
    let log = dir.path().join("run.log");
    fs::write(
        &cfg,
        format!(
            "retries: 0\nmodels:\n\
             \x20 - {{id: a, provider: openai, base_url: '{base}/v1', model: m1, tier: T2, api_key_env: SECRET_K}}\n\
             \x20 - {{id: b, provider: openai, base_url: '{base}/v1', model: m2, tier: T1, local: true}}\n"
        ),
    )
    .unwrap();
    let o = orchnes(
        &[
            "ask",
            "--config",
            cfg.to_str().unwrap(),
            "--tier",
            "T2",
            "--log",
            log.to_str().unwrap(),
            "secret-prompt",
        ],
        &[("SECRET_K", "sk-secret-value")],
    );
    assert!(o.status.success(), "{}", text(&o.stderr));
    let err = text(&o.stderr);
    assert!(
        err.contains("tried a: HTTP 503: service unavailable (retry 0, transient)"),
        "{err}"
    );
    assert!(!err.contains("secret-prompt"), "{err}");
    assert!(!err.contains("sk-secret-value"), "{err}");
    let run_log = fs::read_to_string(&log).unwrap();
    assert!(!run_log.contains("secret-prompt"), "{run_log}");
    assert!(!run_log.contains("sk-secret-value"), "{run_log}");
    assert!(rx.recv().is_ok());
    assert!(rx.recv().is_ok());
}

#[test]
fn ask_enforces_deadline_on_slow_http_and_does_not_replay_ambiguous_on_next_candidate() {
    let (base, rx) = fake_provider_delayed(vec![
        (Duration::from_secs(3), (200, Vec::new(), OPENAI_OK.into())),
        (Duration::ZERO, (200, Vec::new(), OPENAI_OK.into())),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("g.yaml");
    fs::write(
        &cfg,
        format!(
            "timeout_secs: 600\nmax_elapsed_secs: 1\nretries: 2\nmodels:\n\
             \x20 - {{id: slow, provider: openai, base_url: '{base}/v1', model: m1, tier: T2, local: true}}\n\
             \x20 - {{id: backup, provider: openai, base_url: '{base}/v1', model: m2, tier: T1, local: true}}\n"
        ),
    )
    .unwrap();
    let start = std::time::Instant::now();
    let o = orchnes(
        &[
            "ask",
            "--config",
            cfg.to_str().unwrap(),
            "--tier",
            "T2",
            "hi",
        ],
        &[],
    );
    let took = start.elapsed();
    assert!(!o.status.success());
    assert!(
        took < Duration::from_millis(2500),
        "request ignored max_elapsed_secs and waited {took:?}"
    );
    let err = text(&o.stderr);
    assert!(err.contains("uncertain outcome"), "{err}");
    assert!(err.contains("retry 0, ambiguous"), "{err}");
    assert!(!err.contains("backup"), "{err}");
    let _ = rx.recv().unwrap();
    assert!(
        rx.recv_timeout(Duration::from_millis(200)).is_err(),
        "ambiguous timeout must not replay on backup candidate"
    );
}

#[test]
fn ask_stops_on_openai_structured_refusal() {
    let (base, rx) = fake_provider_headers(vec![
        (
            200,
            Vec::new(),
            r#"{"choices":[{"message":{"content":null,"refusal":"refused secret-prompt"},"finish_reason":"stop"}]}"#.into(),
        ),
        (200, Vec::new(), OPENAI_OK.into()),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("g.yaml");
    fs::write(
        &cfg,
        format!(
            "retries: 2\nmodels:\n\
             \x20 - {{id: a, provider: openai, base_url: '{base}/v1', model: m1, tier: T2, local: true}}\n\
             \x20 - {{id: b, provider: openai, base_url: '{base}/v1', model: m2, tier: T1, local: true}}\n"
        ),
    )
    .unwrap();
    let o = orchnes(
        &[
            "ask",
            "--config",
            cfg.to_str().unwrap(),
            "--tier",
            "T2",
            "secret-prompt",
        ],
        &[],
    );
    assert!(!o.status.success());
    let err = text(&o.stderr);
    assert!(
        err.contains("stopped on refusal or content filter"),
        "{err}"
    );
    assert!(
        err.contains("refused by provider (retry 0, refused)"),
        "{err}"
    );
    assert!(!err.contains("secret-prompt"), "{err}");
    let _ = rx.recv().unwrap();
    assert!(
        rx.recv_timeout(Duration::from_millis(200)).is_err(),
        "OpenAI refusal must not route to next candidate"
    );
}

#[test]
fn ask_halts_on_malformed_200_and_failed_body_read_without_calling_backup() {
    // 1. Malformed HTTP 200 body must halt as uncertain; backup must receive zero requests.
    let (base, rx) = fake_provider_headers(vec![
        (200, Vec::new(), "not-json secret-prompt".into()),
        (200, Vec::new(), OPENAI_OK.into()),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("g1.yaml");
    fs::write(
        &cfg,
        format!(
            "retries: 2\nmodels:\n\
             \x20 - {{id: a, provider: openai, base_url: '{base}/v1', model: m1, tier: T2, local: true}}\n\
             \x20 - {{id: b, provider: openai, base_url: '{base}/v1', model: m2, tier: T1, local: true}}\n"
        ),
    )
    .unwrap();
    let o = orchnes(
        &[
            "ask",
            "--config",
            cfg.to_str().unwrap(),
            "--tier",
            "T2",
            "secret-prompt",
        ],
        &[],
    );
    assert!(!o.status.success());
    let err = text(&o.stderr);
    assert!(err.contains("uncertain outcome"), "{err}");
    assert!(err.contains("invalid-response"), "{err}");
    assert!(!err.contains("secret-prompt"), "{err}");
    assert!(!err.contains("not-json"), "{err}");
    let _ = rx.recv().unwrap();
    assert!(
        rx.recv_timeout(Duration::from_millis(200)).is_err(),
        "malformed 200 must not replay on backup candidate"
    );

    // 2. Body-read protocol error after HTTP 200 headers arrived must halt as uncertain; backup gets zero requests.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let raw_base = format!("http://{}", listener.local_addr().unwrap());
    let (tx, raw_rx) = mpsc::channel();
    thread::spawn(move || {
        for i in 0..2 {
            let Ok((stream, _)) = listener.accept() else {
                break;
            };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            let mut content_len = 0usize;
            while reader.read_line(&mut line).is_ok() {
                let trimmed = line.trim_end();
                if trimmed.is_empty() {
                    break;
                }
                if let Some((k, v)) = trimmed.split_once(':')
                    && k.eq_ignore_ascii_case("content-length")
                {
                    content_len = v.trim().parse().unwrap_or(0);
                }
                line.clear();
            }
            let mut buf = vec![0; content_len];
            let _ = reader.read_exact(&mut buf);
            let _ = tx.send(i);
            let mut stream = stream;
            if i == 0 {
                // Invalid chunk-size header after 200 headers triggers a protocol error during read_to_string().
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\nZZ\r\n"
                );
            } else {
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{OPENAI_OK}",
                    OPENAI_OK.len()
                );
            }
        }
    });
    let cfg2 = dir.path().join("g2.yaml");
    fs::write(
        &cfg2,
        format!(
            "retries: 2\nmodels:\n\
             \x20 - {{id: a, provider: openai, base_url: '{raw_base}/v1', model: m1, tier: T2, local: true}}\n\
             \x20 - {{id: b, provider: openai, base_url: '{raw_base}/v1', model: m2, tier: T1, local: true}}\n"
        ),
    )
    .unwrap();
    let o = orchnes(
        &[
            "ask",
            "--config",
            cfg2.to_str().unwrap(),
            "--tier",
            "T2",
            "hi",
        ],
        &[],
    );
    assert!(!o.status.success());
    let err = text(&o.stderr);
    assert!(err.contains("uncertain outcome"), "{err}");
    assert!(err.contains("ambiguous"), "{err}");
    assert!(!err.contains("backup"), "{err}");
    assert_eq!(raw_rx.recv().unwrap(), 0);
    assert!(
        raw_rx.recv_timeout(Duration::from_millis(200)).is_err(),
        "failed body read after 200 headers must not replay on backup candidate"
    );
}
