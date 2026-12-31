//! Anthropic Messages API の provider。リクエスト構築・応答解析は `wire` の純粋関数に分けてある
mod pricing;
mod wire;

use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use noth_core::registry::{ModuleCtx, Registry};
use noth_core::traits::{Completion, LayeredPrompt, Provider};
use noth_core::types::CompletionParams;
use noth_core::{Error, Result};
use reqwest::StatusCode;
use serde::Deserialize;

const DEFAULT_BASE_URL: &str = "https://api.anthropic.com/v1";
const OPENCODE_GO_BASE_URL: &str = "https://opencode.ai/inference/go/anthropic/v1";
const ANTHROPIC_VERSION: &str = "2023-06-01";
const BACKOFF_CAP: Duration = Duration::from_secs(30);

pub fn register(reg: &mut Registry) {
    reg.register_provider("provider-anthropic", factory);
}

#[derive(Deserialize)]
struct Settings {
    api_key: String,
    model: String,
    #[serde(default = "default_cache_ttl")]
    cache_ttl: String,
    preset: Option<String>,
    base_url: Option<String>,
    /// 1 回の試行の上限。非ストリーミングなので無通信だけを見る idle_timeout は持たない
    request_timeout_secs: Option<u64>,
    timeout_secs: Option<u64>,
    /// 非ストリーミングなので使わない。設定されていたら警告する
    idle_timeout_secs: Option<u64>,
    effort: Option<String>,
    #[serde(default)]
    pricing: pricing::Overrides,
}

fn default_cache_ttl() -> String {
    "5m".into()
}

const DEFAULT_REQUEST_TIMEOUT_SECS: u64 = 120;

/// request_timeout_secs と旧名 timeout_secs は同時に指定できない。0 は即タイムアウトになるので弾く
fn request_timeout(
    request_timeout_secs: Option<u64>,
    timeout_secs: Option<u64>,
) -> Result<Option<u64>> {
    if request_timeout_secs.is_some() && timeout_secs.is_some() {
        return Err(Error::Config(
            "provider.anthropic: request_timeout_secs と timeout_secs は同時に指定できません(timeout_secs は旧名です)".into(),
        ));
    }
    positive_secs(
        "request_timeout_secs",
        request_timeout_secs.or(timeout_secs),
    )
}

fn positive_secs(key: &str, secs: Option<u64>) -> Result<Option<u64>> {
    if secs == Some(0) {
        return Err(Error::Config(format!(
            "provider.anthropic: {key} は 1 以上にしてください"
        )));
    }
    Ok(secs)
}

fn factory(ctx: &ModuleCtx) -> Result<Arc<dyn Provider>> {
    let s: Settings = ctx
        .section
        .clone()
        .try_into()
        .map_err(|e| Error::Config(format!("provider.anthropic: {e}")))?;
    let ttl = wire::CacheTtl::parse(&s.cache_ttl)?;
    let effort = s.effort.as_deref().map(wire::parse_effort).transpose()?;
    let preset_url = match s.preset.as_deref() {
        None => DEFAULT_BASE_URL,
        Some("opencode-go") => OPENCODE_GO_BASE_URL,
        Some(other) => {
            return Err(Error::Config(format!(
                "provider.anthropic: 未知の preset `{other}`"
            )));
        }
    };
    let base_url = s
        .base_url
        .unwrap_or_else(|| preset_url.to_string())
        .trim_end_matches('/')
        .to_string();
    let request_timeout = request_timeout(s.request_timeout_secs, s.timeout_secs)?
        .unwrap_or(DEFAULT_REQUEST_TIMEOUT_SECS);
    if s.idle_timeout_secs.is_some() {
        tracing::warn!(
            "provider.anthropic: idle_timeout_secs は非ストリーミングの provider では使いません。request_timeout_secs を使ってください"
        );
    }
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(request_timeout))
        .build()
        .map_err(|e| {
            Error::Config(format!(
                "provider.anthropic: HTTP クライアントを作れません: {e}"
            ))
        })?;
    Ok(Arc::new(AnthropicProvider {
        client,
        base_url,
        api_key: s.api_key,
        model: s.model,
        ttl,
        effort,
        pricing: s.pricing,
        retry_max: ctx.config.context.retry_max,
        preset: s.preset,
    }))
}

struct AnthropicProvider {
    client: reqwest::Client,
    base_url: String,
    api_key: String,
    model: String,
    ttl: wire::CacheTtl,
    effort: Option<&'static str>,
    pricing: pricing::Overrides,
    retry_max: u32,
    preset: Option<String>,
}

enum Attempt {
    Retry {
        err: Error,
        retry_after: Option<Duration>,
    },
    Fatal(Error),
}

impl AnthropicProvider {
    fn request(
        &self,
        method: reqwest::Method,
        path: &str,
        cache_session: Option<&str>,
    ) -> reqwest::RequestBuilder {
        let req = self
            .client
            .request(method, format!("{}{path}", self.base_url))
            .header("x-api-key", &self.api_key)
            .header("anthropic-version", ANTHROPIC_VERSION);
        // base_url を上書きしていても、preset の指定だけで決める
        if self.preset.as_deref() != Some("opencode-go") {
            return req;
        }
        opencode_headers(cache_session)
            .into_iter()
            .fold(req, |r, (k, v)| r.header(k, v))
    }

    async fn post_once(
        &self,
        body: &serde_json::Value,
        cache_session: Option<&str>,
    ) -> std::result::Result<serde_json::Value, Attempt> {
        let resp = self
            .request(reqwest::Method::POST, "/messages", cache_session)
            .json(body)
            .send()
            .await
            .map_err(|e| {
                let err = Error::Transport(e.to_string());
                // リクエストを組み立てられない失敗は何度送っても直らない
                if e.is_builder() {
                    Attempt::Fatal(err)
                } else {
                    Attempt::Retry {
                        err,
                        retry_after: None,
                    }
                }
            })?;
        let status = resp.status();
        let retry_after = resp
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<u64>().ok())
            .map(Duration::from_secs);
        if status.is_success() {
            // 本文を読み切れない通信断は再試行で直るが、200 で JSON が壊れているのは直らない
            let bytes = resp.bytes().await.map_err(|e| Attempt::Retry {
                err: Error::Transport(e.to_string()),
                retry_after: None,
            })?;
            return serde_json::from_slice(&bytes).map_err(|e| Attempt::Fatal(Error::Json(e)));
        }
        let err = Error::Api {
            status: status.as_u16(),
            body: error_body(status.as_u16(), &resp.text().await.unwrap_or_default()),
        };
        if is_retryable(status) {
            Err(Attempt::Retry { err, retry_after })
        } else {
            Err(Attempt::Fatal(err))
        }
    }
}

// 529 は Anthropic 固有の overloaded。標準の 5xx 判定に含まれる
fn is_retryable(status: StatusCode) -> bool {
    status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error()
}

/// Retry-After が上限より長いなら、早めに再送しても弾かれるだけなので待たずに諦める
fn backoff(attempt: u32, retry_after: Option<Duration>) -> Option<Duration> {
    match retry_after {
        Some(d) if d > BACKOFF_CAP => None,
        Some(d) => Some(d),
        None => Some(Duration::from_secs(1u64 << attempt.min(5)).min(BACKOFF_CAP)),
    }
}

/// API のエラー JSON があれば message を使い、無ければ生の本文を 1 行に潰して短くする。
/// status 接頭辞は Error::Api の表示と二重になるため外す
fn error_body(status: u16, raw: &str) -> String {
    const MAX_CHARS: usize = 200;
    let message = serde_json::from_str::<serde_json::Value>(raw)
        .ok()
        .and_then(|v| v["error"]["message"].as_str().map(str::to_string))
        .unwrap_or_else(|| raw.to_string());
    let one_line = message.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = one_line
        .strip_prefix(&format!("{status}:"))
        .map_or(one_line.as_str(), str::trim_start);
    match trimmed.char_indices().nth(MAX_CHARS) {
        Some((i, _)) => format!("{}...", &trimmed[..i]),
        None => trimmed.to_string(),
    }
}

/// OpenCode Go は会話ごとに固定した `x-opencode-session` と、自分の名前を名乗る User-Agent を求め、session が無いと 400 を返す。
/// Worker は main の base を複製するので同じ値になり、Compactor は別の値になる
fn opencode_headers(cache_session: Option<&str>) -> [(&'static str, String); 2] {
    // 会話に紐づかない呼び出し(疎通確認など)でも空にしない
    let session = cache_session.filter(|s| !s.is_empty()).unwrap_or("default");
    [
        ("x-opencode-session", format!("noth-{session}")),
        ("User-Agent", format!("noth/{}", env!("CARGO_PKG_VERSION"))),
    ]
}

#[async_trait]
impl Provider for AnthropicProvider {
    async fn complete(
        &self,
        prompt: &LayeredPrompt,
        params: &CompletionParams,
    ) -> Result<Completion> {
        let mut body = wire::build_request(&self.model, prompt, params, self.ttl)?;
        if let Some(effort) = self.effort {
            body["output_config"] = serde_json::json!({ "effort": effort });
        }
        let started = Instant::now();
        let mut attempt = 0;
        loop {
            match self.post_once(&body, prompt.cache_session.as_deref()).await {
                Ok(resp) => {
                    let cost_ctx = wire::CostContext {
                        request_model: &self.model,
                        ttl: self.ttl,
                        overrides: &self.pricing,
                    };
                    let completion = match wire::parse_response(&resp, &cost_ctx) {
                        Ok(c) => c,
                        Err(err) => {
                            tracing::warn!(
                                provider = "anthropic",
                                model = %self.model,
                                purpose = params.purpose.as_str(),
                                reason = %err,
                                attempts = attempt + 1,
                                elapsed_ms = started.elapsed().as_millis() as u64,
                                "provider が再試行できないエラーを返しました"
                            );
                            return Err(err);
                        }
                    };
                    tracing::info!(
                        provider = "anthropic",
                        model = %self.model,
                        purpose = params.purpose.as_str(),
                        elapsed_ms = started.elapsed().as_millis() as u64,
                        attempts = attempt + 1,
                        "provider の応答を受け取りました"
                    );
                    return Ok(completion);
                }
                Err(Attempt::Fatal(err)) => {
                    tracing::warn!(
                        provider = "anthropic",
                        model = %self.model,
                        purpose = params.purpose.as_str(),
                        reason = %err,
                        attempts = attempt + 1,
                        elapsed_ms = started.elapsed().as_millis() as u64,
                        "provider が再試行できないエラーを返しました"
                    );
                    return Err(err);
                }
                Err(Attempt::Retry { err, retry_after }) => {
                    let wait = (attempt < self.retry_max)
                        .then(|| backoff(attempt, retry_after))
                        .flatten();
                    let Some(wait) = wait else {
                        tracing::warn!(
                            provider = "anthropic",
                            model = %self.model,
                            purpose = params.purpose.as_str(),
                            reason = %err,
                            attempts = attempt + 1,
                            elapsed_ms = started.elapsed().as_millis() as u64,
                            "provider の応答を得られず諦めます"
                        );
                        return Err(err);
                    };
                    tracing::warn!(
                        provider = "anthropic",
                        model = %self.model,
                        purpose = params.purpose.as_str(),
                        reason = %err,
                        attempt = format!("{}/{}", attempt + 1, self.retry_max + 1),
                        ?wait,
                        "provider の試行に失敗したため再試行します"
                    );
                    tokio::time::sleep(wait).await;
                    attempt += 1;
                }
            }
        }
    }

    fn label(&self) -> String {
        self.model.clone()
    }

    async fn health_check(&self) -> Result<String> {
        let resp = self
            .request(
                reqwest::Method::GET,
                &format!("/models/{}", self.model),
                None,
            )
            .send()
            .await
            .map_err(|e| Error::Transport(e.to_string()))?;
        let status = resp.status();
        if status.is_success() {
            return Ok(format!("model {} ok", self.model));
        }
        let body = error_body(status.as_u16(), &resp.text().await.unwrap_or_default());
        let hint = if status == StatusCode::NOT_FOUND && self.preset.is_some() {
            " (preset のエンドポイントでは models 確認が使えない可能性があります)"
        } else {
            ""
        };
        Err(Error::Api {
            status: status.as_u16(),
            body: format!("{body}{hint}"),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_is_exponential_and_capped() {
        assert_eq!(backoff(0, None), Some(Duration::from_secs(1)));
        assert_eq!(backoff(2, None), Some(Duration::from_secs(4)));
        assert_eq!(backoff(10, None), Some(Duration::from_secs(30)));
        assert_eq!(
            backoff(0, Some(Duration::from_secs(7))),
            Some(Duration::from_secs(7))
        );
        assert_eq!(
            backoff(0, Some(Duration::from_secs(30))),
            Some(Duration::from_secs(30))
        );
    }

    #[test]
    fn retry_after_over_cap_gives_up() {
        assert_eq!(backoff(0, Some(Duration::from_secs(300))), None);
    }

    #[test]
    fn error_body_formats() {
        assert_eq!(error_body(401, "401: Unauthorized"), "Unauthorized");
        assert_eq!(
            error_body(
                400,
                r#"{"type":"error","error":{"type":"invalid_request_error","message":"bad\nmodel"}}"#
            ),
            "bad model"
        );
        assert_eq!(error_body(500, &"x".repeat(300)).chars().count(), 203);
    }

    #[test]
    fn retryable_statuses() {
        for code in [429u16, 500, 503, 529] {
            assert!(is_retryable(StatusCode::from_u16(code).unwrap()), "{code}");
        }
        for code in [400u16, 401, 404] {
            assert!(!is_retryable(StatusCode::from_u16(code).unwrap()), "{code}");
        }
    }

    #[test]
    fn timeout_settings_are_validated() {
        assert_eq!(request_timeout(None, Some(30)).unwrap(), Some(30));
        assert!(request_timeout(Some(30), Some(60)).is_err());
        assert!(request_timeout(Some(0), None).is_err());
    }

    /// `base_url` をモックに向けた設定で、factory から作る
    fn build(section: &str) -> Arc<dyn Provider> {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "noth-anthropic-{}-{}",
            std::process::id(),
            N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, "[modules]\nenabled = []\n").unwrap();
        let config = noth_core::config::Config::load(
            noth_core::config::Paths::resolve(Some(&path)).unwrap(),
        )
        .unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        factory(&ModuleCtx {
            name: "provider-anthropic",
            section: toml::Value::Table(section.parse().unwrap()),
            config: &config,
        })
        .unwrap()
    }

    /// 受け取ったリクエストのヘッダ部(小文字)を記録し、どれにも `body` を 200 で返すサーバー
    async fn recording_server(body: &'static str) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let record = seen.clone();
        tokio::spawn(async move {
            loop {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = Vec::new();
                // 本文を読み残して閉じると RST になり応答が届かないので、最後まで読む
                loop {
                    let mut chunk = [0u8; 8192];
                    let n = sock.read(&mut chunk).await.unwrap();
                    buf.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&buf).to_lowercase();
                    let Some((head, _)) = text.split_once("\r\n\r\n") else {
                        assert!(n > 0, "ヘッダの途中で切れた");
                        continue;
                    };
                    let length: usize = head
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length: "))
                        .map_or(0, |v| v.parse().unwrap());
                    let head_len = buf.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
                    if n == 0 || buf.len() >= head_len + length {
                        record.lock().unwrap().push(head.to_string());
                        break;
                    }
                }
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        });
        (url, seen)
    }

    fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
        head.lines()
            .find_map(|l| l.strip_prefix(name)?.strip_prefix(": "))
    }

    async fn sent_heads(extra: &str) -> Vec<String> {
        let (url, seen) = recording_server(
            r#"{"content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn"}"#,
        )
        .await;
        let provider = build(&format!(
            "api_key = \"k\"\nmodel = \"m\"\nbase_url = \"{url}\"\n{extra}"
        ));
        for session in [Some("42"), Some("42"), Some("compactor-42"), None] {
            let prompt = LayeredPrompt {
                active_log: vec![noth_core::types::Turn {
                    id: None,
                    role: noth_core::types::Role::User,
                    kind: noth_core::types::TurnKind::Buffer,
                    text: "hi".into(),
                    chunk_id: None,
                }],
                cache_session: session.map(str::to_string),
                ..Default::default()
            };
            provider
                .complete(&prompt, &CompletionParams::default())
                .await
                .unwrap();
        }
        provider.health_check().await.unwrap();
        let heads = seen.lock().unwrap().clone();
        assert_eq!(heads.len(), 5);
        heads
    }

    #[tokio::test]
    async fn opencode_go_sends_session_and_user_agent() {
        let heads = sent_heads("preset = \"opencode-go\"").await;
        let sessions: Vec<_> = heads
            .iter()
            .map(|h| header(h, "x-opencode-session").unwrap())
            .collect();
        assert_eq!(
            sessions,
            [
                "noth-42",
                "noth-42",
                "noth-compactor-42",
                "noth-default",
                "noth-default"
            ]
        );
        for head in &heads {
            assert_eq!(
                header(head, "user-agent"),
                Some(concat!("noth/", env!("CARGO_PKG_VERSION")))
            );
        }
    }

    #[tokio::test]
    async fn other_destinations_do_not_get_opencode_headers() {
        for head in sent_heads("").await {
            assert_eq!(header(&head, "x-opencode-session"), None);
            assert_eq!(header(&head, "user-agent"), None);
        }
    }
}
