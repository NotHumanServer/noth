//! OpenAI の Chat Completions / Responses API の provider。リクエスト構築・応答解析は `wire` の純粋関数に分けてある
pub mod codex_auth;
#[cfg(test)]
mod prefix_tests;
mod pricing;
mod reuse;
mod wire;

use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use noth_core::registry::{ModuleCtx, Registry};
use noth_core::traits::{Completion, LayeredPrompt, Provider};
use noth_core::types::Billing;
use noth_core::types::CompletionParams;
use noth_core::{Error, Result};
use reqwest::StatusCode;
use serde::Deserialize;
use serde_json::Value;

const DEFAULT_BASE_URL: &str = "https://api.openai.com/v1";
const CODEX_BASE_URL: &str = "https://chatgpt.com/backend-api/codex";
const OPENCODE_GO_BASE_URL: &str = "https://opencode.ai/inference/go/openai/v1";
/// usage とモデル一覧は provider ごとの base_url ではなく、この下にある
const OPENCODE_GO_HEALTH_BASE_URL: &str = "https://opencode.ai/inference/go/v1";
const BACKOFF_CAP: Duration = Duration::from_secs(30);

pub fn register(reg: &mut Registry) {
    reg.register_provider("provider-openai", factory);
}

#[derive(Deserialize)]
struct Settings {
    /// codex preset では使わない(トークンは codex-auth.json から読む)
    api_key: Option<String>,
    model: String,
    format: Option<String>,
    preset: Option<String>,
    base_url: Option<String>,
    /// 1 回の試行全体の上限。進んでいても超えれば切って再試行する。旧名 timeout_secs はどちらか一方だけ
    request_timeout_secs: Option<u64>,
    timeout_secs: Option<u64>,
    /// codex preset の SSE で、バイトが 1 つも届かない時間の上限
    idle_timeout_secs: Option<u64>,
    effort: Option<String>,
    #[serde(default)]
    pricing: pricing::Overrides,
}

const DEFAULT_TIMEOUT_SECS: u64 = 120;
/// Codex は SSE を最後まで読み切ってから解析するので、通常より長くとる
const CODEX_TIMEOUT_SECS: u64 = 300;
/// 止まった接続に 5 分付き合わず早めに再試行へ回すため、全体上限とは別に無通信だけを短く見る
const DEFAULT_IDLE_TIMEOUT_SECS: u64 = 45;

/// request_timeout_secs と旧名 timeout_secs は同時に指定できない。0 は即タイムアウトになるので弾く
fn request_timeout(
    request_timeout_secs: Option<u64>,
    timeout_secs: Option<u64>,
) -> Result<Option<u64>> {
    if request_timeout_secs.is_some() && timeout_secs.is_some() {
        return Err(Error::Config(
            "provider.openai: request_timeout_secs と timeout_secs は同時に指定できません(timeout_secs は旧名です)".into(),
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
            "provider.openai: {key} は 1 以上にしてください"
        )));
    }
    Ok(secs)
}

fn resolve_base_url(preset: Option<&str>, base_url: Option<&str>) -> Result<String> {
    let preset_url = match preset {
        None => DEFAULT_BASE_URL,
        Some("codex") => CODEX_BASE_URL,
        Some("opencode-go") => OPENCODE_GO_BASE_URL,
        Some(other) => {
            return Err(Error::Config(format!(
                "provider.openai: 未知の preset `{other}`"
            )));
        }
    };
    Ok(base_url
        .unwrap_or(preset_url)
        .trim_end_matches('/')
        .to_string())
}

fn factory(ctx: &ModuleCtx) -> Result<Arc<dyn Provider>> {
    let s: Settings = ctx
        .section
        .clone()
        .try_into()
        .map_err(|e| Error::Config(format!("provider.openai: {e}")))?;
    let codex = s.preset.as_deref() == Some("codex");
    let format = match (codex, s.format.as_deref()) {
        (true, None | Some("responses")) => wire::Format::Responses,
        (true, Some(other)) => {
            return Err(Error::Config(format!(
                "provider.openai: preset \"codex\" は format = \"responses\" 固定です(`{other}` が指定されています)"
            )));
        }
        (false, f) => wire::Format::parse(f.unwrap_or("chat"))?,
    };
    // トークンを任意の URL へ送らないよう、Codex の宛先は固定する
    if codex && s.base_url.is_some() {
        return Err(Error::Config(
            "provider.openai: preset \"codex\" では base_url を指定できません".into(),
        ));
    }
    let effort = s.effort.as_deref().map(wire::parse_effort).transpose()?;
    let request_timeout = request_timeout(s.request_timeout_secs, s.timeout_secs)?;
    let idle_timeout = positive_secs("idle_timeout_secs", s.idle_timeout_secs)?;
    let base_url = resolve_base_url(s.preset.as_deref(), s.base_url.as_deref())?;
    // base_url を明示した場合は従来の確認にするため、preset のときだけ有効にする
    let opencode_go_health_base_url = (s.preset.as_deref() == Some("opencode-go")
        && s.base_url.is_none())
    .then(|| OPENCODE_GO_HEALTH_BASE_URL.to_string());
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(request_timeout.unwrap_or(if codex {
            CODEX_TIMEOUT_SECS
        } else {
            DEFAULT_TIMEOUT_SECS
        })))
        .build()
        .map_err(|e| {
            Error::Config(format!(
                "provider.openai: HTTP クライアントを作れません: {e}"
            ))
        })?;
    let auth = if codex {
        let path = ctx.config.paths.codex_auth();
        // 未ログインを実行時の初回リクエストまで持ち越さず、起動時に気づかせる
        codex_auth::load(&path)?;
        Auth::Codex(codex_auth::TokenStore::new(path, client.clone()))
    } else {
        let key = s
            .api_key
            .ok_or_else(|| Error::Config("provider.openai: api_key が設定されていません".into()))?;
        Auth::ApiKey(key)
    };
    Ok(Arc::new(OpenAiProvider {
        client,
        base_url,
        auth,
        pricing: s.pricing,
        model: s.model,
        format,
        effort,
        retry_max: ctx.config.context.retry_max,
        streaming: codex,
        idle_timeout: Duration::from_secs(idle_timeout.unwrap_or(DEFAULT_IDLE_TIMEOUT_SECS)),
        opencode_go: s.preset.as_deref() == Some("opencode-go"),
        opencode_go_health_base_url,
        compat: s.preset.is_some() || s.base_url.is_some(),
        reuse: reuse::ReuseTracker::default(),
    }))
}

struct OpenAiProvider {
    client: reqwest::Client,
    base_url: String,
    auth: Auth,
    pricing: pricing::Overrides,
    model: String,
    format: wire::Format,
    effort: Option<&'static str>,
    retry_max: u32,
    /// SSE で受け取る(codex)。本文を chunk ごとに読み、idle_timeout だけ何も来なければその試行を捨てる
    streaming: bool,
    idle_timeout: Duration,
    /// preset / base_url 指定時。互換サーバー向けの挙動に切り替える
    compat: bool,
    /// base_url を上書きしていても、preset の指定だけで決める
    opencode_go: bool,
    /// preset = "opencode-go" かつ base_url 未指定のときだけ Some(usage とモデル一覧の接続先)
    opencode_go_health_base_url: Option<String>,
    reuse: reuse::ReuseTracker,
}

enum Auth {
    ApiKey(String),
    Codex(codex_auth::TokenStore),
}

enum Attempt {
    Retry {
        err: Error,
        retry_after: Option<Duration>,
    },
    Fatal(Error),
}

impl OpenAiProvider {
    async fn request(
        &self,
        method: reqwest::Method,
        path: &str,
    ) -> Result<reqwest::RequestBuilder> {
        let req = self
            .client
            .request(method, format!("{}{path}", self.base_url));
        Ok(match &self.auth {
            Auth::ApiKey(key) => req.bearer_auth(key),
            Auth::Codex(store) => {
                let token = store.access_token().await?;
                codex_auth::request_headers(&token)
                    .into_iter()
                    .fold(req.bearer_auth(&token), |r, (k, v)| r.header(k, v))
            }
        })
    }

    /// OpenCode Go の疎通確認。生成を伴わずにキーと契約を確かめる usage の後で、モデル一覧に設定のモデルがあるか確かめる
    async fn opencode_go_health_check(&self, base_url: &str) -> Result<String> {
        let Auth::ApiKey(api_key) = &self.auth else {
            return Err(Error::Other(
                "OpenCode Go の疎通確認には API キーが要ります".into(),
            ));
        };
        let get = |path: &str| {
            opencode_headers(None).into_iter().fold(
                self.client
                    .get(format!("{base_url}{path}"))
                    .bearer_auth(api_key.as_str()),
                |req, (k, v)| req.header(k, v),
            )
        };
        let detail = |status: StatusCode, raw: &str| {
            // サーバーの応答にキーが混じっても、エラー文やログに出さない
            error_body(status.as_u16(), &raw.replace(api_key.as_str(), "***"))
        };
        let resp = get("/usage")
            .send()
            .await
            .map_err(|e| Error::Transport(e.to_string()))?;
        let status = resp.status();
        if !status.is_success() {
            let reason = match status {
                StatusCode::UNAUTHORIZED => "OpenCode Go の API キーが無効です",
                StatusCode::FORBIDDEN => "この API キーは OpenCode Go の契約の対象外です",
                _ => "OpenCode Go の usage 確認に失敗しました",
            };
            let found = detail(status, &resp.text().await.unwrap_or_default());
            let body = if found.is_empty() {
                reason.to_string()
            } else {
                format!("{reason}: {found}")
            };
            return Err(Error::Api {
                status: status.as_u16(),
                body,
            });
        }
        let resp = get("/models")
            .send()
            .await
            .map_err(|e| Error::Transport(e.to_string()))?;
        let status = resp.status();
        if !status.is_success() {
            let found = detail(status, &resp.text().await.unwrap_or_default());
            let body = if found.is_empty() {
                "OpenCode Go のモデル一覧の確認に失敗しました".to_string()
            } else {
                format!("OpenCode Go のモデル一覧の確認に失敗しました: {found}")
            };
            return Err(Error::Api {
                status: status.as_u16(),
                body,
            });
        }
        let text = resp
            .text()
            .await
            .map_err(|e| Error::Transport(e.to_string()))?;
        let v: Value = serde_json::from_str(&text)
            .map_err(|e| Error::Other(format!("OpenCode Go のモデル一覧を解析できません: {e}")))?;
        let found = v["data"]
            .as_array()
            .map(|models| {
                models
                    .iter()
                    .any(|m| m["id"].as_str() == Some(self.model.as_str()))
            })
            .unwrap_or(false);
        if !found {
            return Err(Error::Other(format!(
                "OpenCode Go のモデル一覧に model `{}` がありません",
                self.model
            )));
        }
        Ok(format!("model {} ok", self.model))
    }

    async fn post_once(
        &self,
        path: &str,
        extra_headers: &[(&str, String)],
        body: &Value,
        max_stream_bytes: usize,
    ) -> std::result::Result<Vec<u8>, Attempt> {
        let req = self
            .request(reqwest::Method::POST, path)
            .await
            .map_err(|err| match err {
                // トークン更新の一時的な失敗は待てば直る。再ログインが要る失敗(Other)は直らない
                Error::Transport(_) => Attempt::Retry {
                    err,
                    retry_after: None,
                },
                Error::Api { status, .. } if status == 429 || status >= 500 => Attempt::Retry {
                    err,
                    retry_after: None,
                },
                err => Attempt::Fatal(err),
            })?;
        let sending = extra_headers
            .iter()
            .fold(req, |r, (k, v)| r.header(*k, v))
            .json(body)
            .send();
        let sent = if self.streaming {
            tokio::time::timeout(self.idle_timeout, sending)
                .await
                .map_err(|_| stall(self.idle_timeout))?
        } else {
            sending.await
        };
        let resp = sent.map_err(|e| {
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
            return if self.streaming {
                read_stream(resp, self.idle_timeout, max_stream_bytes).await
            } else {
                resp.bytes()
                    .await
                    .map(|b| b.to_vec())
                    .map_err(|e| Attempt::Retry {
                        err: Error::Transport(e.to_string()),
                        retry_after: None,
                    })
            };
        }
        let raw = resp.text().await.unwrap_or_default();
        let err = Error::Api {
            status: status.as_u16(),
            body: error_body(status.as_u16(), &raw),
        };
        if is_retryable(status, &raw) {
            Err(Attempt::Retry { err, retry_after })
        } else {
            Err(Attempt::Fatal(err))
        }
    }
}

fn stall(idle: Duration) -> Attempt {
    Attempt::Retry {
        err: Error::Transport(format!(
            "{} 秒間何も届かなかったため、止まった接続とみなして切りました",
            idle.as_secs_f64()
        )),
        retry_after: None,
    }
}

/// 全体のタイムアウトだけだと、止まった接続に上限いっぱいまで付き合うことになる。chunk ごとに無通信を見て早く切る
/// Codex の要求からは max_output_tokens を外すので、出力が止まらないと全体上限(300 秒)まで読み続けてしまう。
/// fakecord での評価で、output_text.delta だけが 13MB 流れ続けた。max_tokens から見て明らかに多い量で切って再試行する。
/// SSE は 1 トークンごとに 200 バイト前後のイベントになり、完了イベントに全文が重なり、reasoning の要約も流れるので、余裕を大きくとる
const STREAM_BYTES_PER_TOKEN: usize = 1024;
const STREAM_BYTES_MIN: usize = 4 * 1024 * 1024;

fn stream_byte_limit(max_tokens: u32) -> usize {
    (max_tokens as usize)
        .saturating_mul(STREAM_BYTES_PER_TOKEN)
        .max(STREAM_BYTES_MIN)
}

async fn read_stream(
    mut resp: reqwest::Response,
    idle: Duration,
    max_bytes: usize,
) -> std::result::Result<Vec<u8>, Attempt> {
    let mut buf = Vec::new();
    // 途中で切れたときに、何が流れていたかを残す。キープアライブだけが流れ続けて全体上限まで待つことがあった
    let with_context = |attempt: Attempt, buf: &[u8]| match attempt {
        Attempt::Retry {
            err: Error::Transport(msg),
            retry_after,
        } => Attempt::Retry {
            err: Error::Transport(format!("{msg}({})", stream_context(buf))),
            retry_after,
        },
        other => other,
    };
    loop {
        let chunk = match tokio::time::timeout(idle, resp.chunk()).await {
            Err(_) => return Err(with_context(stall(idle), &buf)),
            Ok(Err(e)) => {
                let attempt = Attempt::Retry {
                    err: Error::Transport(e.to_string()),
                    retry_after: None,
                };
                return Err(with_context(attempt, &buf));
            }
            Ok(Ok(c)) => c,
        };
        if buf.len() > max_bytes {
            let attempt = Attempt::Retry {
                err: Error::Transport(format!(
                    "出力が止まらないため、{} バイトで切りました",
                    max_bytes
                )),
                retry_after: None,
            };
            return Err(with_context(attempt, &buf));
        }
        match chunk {
            Some(c) => buf.extend_from_slice(&c),
            None => return Ok(buf),
        }
    }
}

/// 受信済みのバイト数と、最後に届いた SSE イベントの type(無ければキープアライブなどのコメントだけ)
fn stream_context(buf: &[u8]) -> String {
    let text = String::from_utf8_lossy(buf);
    let last_type = text
        .lines()
        .rev()
        .filter_map(|l| l.strip_prefix("data:"))
        .find_map(|d| serde_json::from_str::<Value>(d.trim()).ok())
        .and_then(|v| v["type"].as_str().map(str::to_string));
    let comments = text.lines().filter(|l| l.starts_with(':')).count();
    match last_type {
        Some(t) => format!(
            "受信 {} バイト、最後のイベント {t}、コメント行 {comments}",
            buf.len()
        ),
        None => format!(
            "受信 {} バイト、イベントなし、コメント行 {comments}",
            buf.len()
        ),
    }
}

/// 429 のうち残高・クォータ切れは待っても直らないので再試行しない
fn is_retryable(status: StatusCode, raw: &str) -> bool {
    match status.as_u16() {
        429 => {
            let v: Value = serde_json::from_str(raw).unwrap_or_default();
            let hint = format!(
                "{} {} {}",
                v["error"]["code"].as_str().unwrap_or_default(),
                v["error"]["type"].as_str().unwrap_or_default(),
                v["error"]["message"].as_str().unwrap_or_default()
            )
            .to_lowercase();
            // Codex のサブスクリプション上限は usage_limit_reached で返り、待っても直らない
            !["quota", "usage_limit", "billing", "credit"]
                .iter()
                .any(|w| hint.contains(w))
        }
        500 | 502 | 503 | 504 => true,
        _ => false,
    }
}

/// Retry-After が上限より長いなら、早めに再送しても弾かれるだけなので待たずに諦める
fn backoff(attempt: u32, retry_after: Option<Duration>) -> Option<Duration> {
    match retry_after {
        Some(d) if d > BACKOFF_CAP => None,
        Some(d) => Some(d),
        None => Some(Duration::from_secs(1u64 << attempt.min(5)).min(BACKOFF_CAP)),
    }
}

/// API のエラー JSON があれば message に code / type を添え、無ければ生の本文を 1 行に潰して短くする。
/// status は Error::Api の表示と二重になるため含めない
fn error_body(status: u16, raw: &str) -> String {
    const MAX_CHARS: usize = 200;
    let v: Value = serde_json::from_str(raw).unwrap_or_default();
    let err = &v["error"];
    let message = match err["message"].as_str() {
        Some(m) => {
            let tags: Vec<String> = [("code", "コード"), ("type", "種別")]
                .iter()
                .filter_map(|(k, label)| err[*k].as_str().map(|s| format!("{label}: {s}")))
                .collect();
            if tags.is_empty() {
                m.to_string()
            } else {
                format!("{m}({})", tags.join(", "))
            }
        }
        None => raw.to_string(),
    };
    let one_line = message.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = one_line
        .strip_prefix(&format!("{status}:"))
        .map_or(one_line.as_str(), str::trim_start);
    match trimmed.char_indices().nth(MAX_CHARS) {
        Some((i, _)) => format!("{}...", &trimmed[..i]),
        None => trimmed.to_string(),
    }
}

/// ChatGPT は session-id ヘッダからキャッシュの親和性を決める。公式 Codex は x-client-request-id に
/// リクエストごとの ID ではなくスレッド ID を入れるので、同じく prompt_cache_key と同じ固定値にそろえる
fn cache_headers(prompt: &LayeredPrompt) -> Vec<(&'static str, String)> {
    match wire::codex_cache_key(prompt) {
        Some(key) => vec![("session-id", key.clone()), ("x-client-request-id", key)],
        None => Vec::new(),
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
impl Provider for OpenAiProvider {
    async fn complete(
        &self,
        prompt: &LayeredPrompt,
        params: &CompletionParams,
    ) -> Result<Completion> {
        let codex = matches!(self.auth, Auth::Codex(_));
        let (path, body) = match self.format {
            wire::Format::Chat => (
                "/chat/completions",
                wire::build_chat_request(&self.model, prompt, params, self.effort, self.compat)?,
            ),
            wire::Format::Responses if codex => (
                "/responses",
                wire::build_codex_request(&self.model, prompt, params, self.effort)?,
            ),
            wire::Format::Responses => (
                "/responses",
                wire::build_responses_request(&self.model, prompt, params, self.effort)?,
            ),
        };
        let extra_headers = if codex {
            cache_headers(prompt)
        } else if self.opencode_go {
            opencode_headers(prompt.cache_session.as_deref()).to_vec()
        } else {
            Vec::new()
        };
        let started = Instant::now();
        let mut attempt = 0;
        loop {
            let outcome = match self
                .post_once(
                    path,
                    &extra_headers,
                    &body,
                    stream_byte_limit(params.max_tokens),
                )
                .await
            {
                Ok(bytes) => {
                    let cost_ctx = wire::CostContext {
                        request_model: &self.model,
                        billing: if codex {
                            Billing::Subscription
                        } else {
                            Billing::Metered
                        },
                        // preset / base_url の先は OpenAI 本家と価格が違うので、表の単価を当てない
                        use_table: !self.compat,
                        overrides: &self.pricing,
                    };
                    let completion = if self.streaming {
                        wire::assemble_sse(&String::from_utf8_lossy(&bytes), &cost_ctx)
                    } else {
                        serde_json::from_slice::<Value>(&bytes)
                            .map_err(Error::from)
                            .and_then(|resp| match self.format {
                                wire::Format::Chat => wire::parse_chat_response(&resp, &cost_ctx),
                                wire::Format::Responses => {
                                    wire::parse_responses_response(&resp, &cost_ctx)
                                }
                            })
                    };
                    match completion {
                        // 完了イベントなしで切れたストリームは、通信断なので再試行で直る
                        Err(err @ Error::Transport(_)) => Err(Attempt::Retry {
                            err,
                            retry_after: None,
                        }),
                        other => other.map_err(Attempt::Fatal),
                    }
                }
                Err(attempt) => Err(attempt),
            };
            match outcome {
                Ok(completion) => {
                    let usage = completion.usage;
                    let reuse = self.reuse.observe(
                        params.purpose,
                        params.run_id.as_deref(),
                        usage.input_tokens,
                        usage.cached_tokens,
                    );
                    tracing::info!(
                        provider = "openai",
                        model = %self.model,
                        purpose = params.purpose.as_str(),
                        elapsed_ms = started.elapsed().as_millis() as u64,
                        attempts = attempt + 1,
                        input_tokens = usage.input_tokens,
                        cached_tokens = usage.cached_tokens,
                        reuse_flow = reuse.map(|r| r.flow),
                        reuse_prev_input_tokens = reuse.map(|r| r.prev_input_tokens),
                        reuse_ratio = reuse.map(|r| (r.ratio * 1000.0).round() / 1000.0),
                        "provider の応答を受け取りました"
                    );
                    return Ok(completion);
                }
                Err(Attempt::Fatal(err)) => {
                    tracing::warn!(
                        provider = "openai",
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
                            provider = "openai",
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
                        provider = "openai",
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
        if let Auth::Codex(store) = &self.auth {
            // 推論は課金枠を消費するため叩かず、トークンの読み込みと更新だけ確かめる
            let token = store.access_token().await?;
            let account = codex_auth::account_id(&token)
                .map_or_else(|| "不明".to_string(), |id| codex_auth::mask_account_id(&id));
            return Ok(format!(
                "Codex 認証 ok(アカウント {account}, model {})",
                self.model
            ));
        }
        if let Some(base_url) = &self.opencode_go_health_base_url {
            return self.opencode_go_health_check(base_url).await;
        }
        let mut req = self
            .request(reqwest::Method::GET, &format!("/models/{}", self.model))
            .await?;
        if self.opencode_go {
            for (k, v) in opencode_headers(None) {
                req = req.header(k, v);
            }
        }
        let resp = req
            .send()
            .await
            .map_err(|e| Error::Transport(e.to_string()))?;
        let status = resp.status();
        if status.is_success() {
            return Ok(format!("model {} ok", self.model));
        }
        let body = error_body(status.as_u16(), &resp.text().await.unwrap_or_default());
        let hint = if status == StatusCode::NOT_FOUND && self.compat {
            " (preset / base_url のエンドポイントでは models 確認が使えない可能性があります)"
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
        assert_eq!(backoff(0, Some(Duration::from_secs(300))), None);
    }

    #[test]
    fn preset_base_url() {
        assert_eq!(
            resolve_base_url(None, None).unwrap(),
            "https://api.openai.com/v1"
        );
        assert_eq!(
            resolve_base_url(Some("opencode-go"), None).unwrap(),
            "https://opencode.ai/inference/go/openai/v1"
        );
        assert_eq!(
            resolve_base_url(Some("opencode-go"), Some("http://localhost:1/v1/")).unwrap(),
            "http://localhost:1/v1"
        );
        assert!(resolve_base_url(Some("nope"), None).is_err());
    }

    #[test]
    fn codex_headers_and_body_share_the_fixed_session_key() {
        let mut prompt = LayeredPrompt {
            harness_rules: "rules".into(),
            active_log: vec![noth_core::types::Turn {
                id: None,
                role: noth_core::types::Role::User,
                kind: noth_core::types::TurnKind::Buffer,
                text: "a".into(),
                chunk_id: None,
            }],
            cache_session: Some("42".into()),
            ..Default::default()
        };
        let params = CompletionParams {
            max_tokens: 10,
            ..Default::default()
        };
        let headers = cache_headers(&prompt);
        assert_eq!(
            headers,
            vec![
                ("session-id", "noth-openai-42".to_string()),
                ("x-client-request-id", "noth-openai-42".to_string()),
            ]
        );
        let body = wire::build_codex_request("m", &prompt, &params, None).unwrap();
        assert_eq!(body["prompt_cache_key"], "noth-openai-42");
        // リクエストが変わっても(instructions の変更、Compactor のキー)、値は session だけで決まる
        prompt.harness_rules = "changed".into();
        assert_eq!(cache_headers(&prompt), headers);
        prompt.cache_session = Some("compactor-42".into());
        assert_eq!(cache_headers(&prompt)[0].1, "noth-openai-compactor-42");
        prompt.cache_session = None;
        assert!(cache_headers(&prompt).is_empty());
    }

    #[test]
    fn error_body_formats() {
        assert_eq!(error_body(401, "401: Unauthorized"), "Unauthorized");
        assert_eq!(
            error_body(
                400,
                r#"{"error":{"message":"bad\nmodel","type":"invalid_request_error","code":"model_not_found","param":null}}"#
            ),
            "bad model(コード: model_not_found, 種別: invalid_request_error)"
        );
        assert_eq!(error_body(500, &"x".repeat(300)).chars().count(), 203);
    }

    #[test]
    fn retryable_statuses() {
        let ok = |code: u16, body: &str| is_retryable(StatusCode::from_u16(code).unwrap(), body);
        for code in [500u16, 502, 503, 504] {
            assert!(ok(code, ""), "{code}");
        }
        for code in [400u16, 401, 404, 529] {
            assert!(!ok(code, ""), "{code}");
        }
        assert!(ok(
            429,
            r#"{"error":{"code":"rate_limit_exceeded","type":"requests"}}"#
        ));
        assert!(ok(429, "not json"));
        assert!(!ok(
            429,
            r#"{"error":{"code":"insufficient_quota","type":"insufficient_quota"}}"#
        ));
        assert!(!ok(
            429,
            r#"{"error":{"code":"billing_hard_limit_reached"}}"#
        ));
        assert!(!ok(
            429,
            r#"{"error":{"type":"usage_limit_reached","message":"limit"}}"#
        ));
        assert!(!ok(
            429,
            r#"{"error":{"message":"You exceeded your current Quota"}}"#
        ));
    }

    /// ヘッダと 1 chunk だけ送って止まるサーバーを立て、受け付けた接続数を返す
    async fn stalling_server() -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let accepted = Arc::new(AtomicUsize::new(0));
        let count = accepted.clone();
        tokio::spawn(async move {
            loop {
                let (mut sock, _) = listener.accept().await.unwrap();
                count.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 65536];
                    let _ = sock.read(&mut buf).await;
                    let chunk = "data: {\"type\":\"response.created\",\"response\":{}}\n\n";
                    let head = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n{:x}\r\n{chunk}\r\n",
                        chunk.len()
                    );
                    sock.write_all(head.as_bytes()).await.unwrap();
                    tokio::time::sleep(Duration::from_secs(60)).await;
                });
            }
        });
        (url, accepted)
    }

    #[tokio::test]
    async fn stalled_stream_is_retried_then_fails() {
        use std::sync::atomic::Ordering;
        let (url, accepted) = stalling_server().await;
        let provider = OpenAiProvider {
            client: reqwest::Client::builder().no_proxy().build().unwrap(),
            base_url: url,
            auth: Auth::ApiKey("k".into()),
            pricing: pricing::Overrides::default(),
            model: "m".into(),
            format: wire::Format::Responses,
            effort: None,
            retry_max: 1,
            streaming: true,
            idle_timeout: Duration::from_millis(200),
            compat: true,
            opencode_go: false,
            opencode_go_health_base_url: None,
            reuse: reuse::ReuseTracker::default(),
        };
        let prompt = LayeredPrompt {
            active_log: vec![noth_core::types::Turn {
                id: None,
                role: noth_core::types::Role::User,
                kind: noth_core::types::TurnKind::Buffer,
                text: "hi".into(),
                chunk_id: None,
            }],
            ..Default::default()
        };
        let started = Instant::now();
        let err = provider
            .complete(&prompt, &CompletionParams::default())
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Transport(_)), "{err}");
        assert!(err.to_string().contains("止まった接続"), "{err}");
        assert_eq!(accepted.load(Ordering::SeqCst), 2);
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn timeout_settings_are_validated() {
        assert_eq!(request_timeout(Some(30), None).unwrap(), Some(30));
        assert_eq!(request_timeout(None, Some(30)).unwrap(), Some(30));
        assert_eq!(request_timeout(None, None).unwrap(), None);
        assert!(request_timeout(Some(30), Some(60)).is_err());
        assert!(request_timeout(Some(0), None).is_err());
        assert!(request_timeout(None, Some(0)).is_err());
        assert!(positive_secs("idle_timeout_secs", Some(0)).is_err());
        assert_eq!(
            positive_secs("idle_timeout_secs", Some(5)).unwrap(),
            Some(5)
        );
    }

    #[test]
    fn stream_context_names_the_last_event() {
        let buf = b"data: {\"type\":\"response.created\"}\n\ndata: {\"type\":\"response.reasoning_summary_text.delta\"}\n\n: keepalive\n\n";
        assert_eq!(
            stream_context(buf),
            format!(
                "受信 {} バイト、最後のイベント response.reasoning_summary_text.delta、コメント行 1",
                buf.len()
            )
        );
        assert_eq!(
            stream_context(b": keepalive\n\n: keepalive\n\n"),
            "受信 26 バイト、イベントなし、コメント行 2"
        );
    }

    /// idle_timeout より短い間隔で chunk を送り続け、全体では idle_timeout を超える応答を返すサーバー
    async fn progressing_server() -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 65536];
            let _ = sock.read(&mut buf).await;
            sock.write_all(
                b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n",
            )
            .await
            .unwrap();
            let completed = "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"ok\"}]}}\n\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n";
            let mut chunks = vec![": keepalive\n\n"; 5];
            chunks.push(completed);
            for chunk in chunks {
                sock.write_all(format!("{:x}\r\n{chunk}\r\n", chunk.len()).as_bytes())
                    .await
                    .unwrap();
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            sock.write_all(b"0\r\n\r\n").await.unwrap();
        });
        url
    }

    /// output_text.delta を止めずに流し続けるサーバー。クライアントが切るまで書き続ける
    async fn runaway_server() -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 65536];
            let _ = sock.read(&mut buf).await;
            sock.write_all(
                b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n",
            )
            .await
            .unwrap();
            let event =
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"あ\"}\n\n".repeat(1000);
            let chunk = format!("{:x}\r\n{event}\r\n", event.len());
            while sock.write_all(chunk.as_bytes()).await.is_ok() {}
        });
        url
    }

    #[tokio::test]
    async fn runaway_stream_is_cut_by_size() {
        let provider = OpenAiProvider {
            client: reqwest::Client::builder().no_proxy().build().unwrap(),
            base_url: runaway_server().await,
            auth: Auth::ApiKey("k".into()),
            pricing: pricing::Overrides::default(),
            model: "m".into(),
            format: wire::Format::Responses,
            effort: None,
            retry_max: 0,
            streaming: true,
            idle_timeout: Duration::from_secs(5),
            compat: true,
            opencode_go: false,
            opencode_go_health_base_url: None,
            reuse: reuse::ReuseTracker::default(),
        };
        let prompt = LayeredPrompt {
            active_log: vec![noth_core::types::Turn {
                id: None,
                role: noth_core::types::Role::User,
                kind: noth_core::types::TurnKind::Buffer,
                text: "hi".into(),
                chunk_id: None,
            }],
            ..Default::default()
        };
        let err = provider
            .complete(&prompt, &CompletionParams::default())
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("出力が止まらない"), "{err}");
        assert!(
            err.contains("最後のイベント response.output_text.delta"),
            "{err}"
        );
    }

    #[test]
    fn stream_byte_limit_has_a_floor() {
        assert_eq!(stream_byte_limit(0), STREAM_BYTES_MIN);
        assert_eq!(stream_byte_limit(8192), 8192 * STREAM_BYTES_PER_TOKEN);
    }

    #[tokio::test]
    async fn slow_but_progressing_stream_is_not_cut() {
        let provider = OpenAiProvider {
            client: reqwest::Client::builder().no_proxy().build().unwrap(),
            base_url: progressing_server().await,
            auth: Auth::ApiKey("k".into()),
            pricing: pricing::Overrides::default(),
            model: "m".into(),
            format: wire::Format::Responses,
            effort: None,
            retry_max: 0,
            streaming: true,
            idle_timeout: Duration::from_millis(300),
            compat: true,
            opencode_go: false,
            opencode_go_health_base_url: None,
            reuse: reuse::ReuseTracker::default(),
        };
        let prompt = LayeredPrompt {
            active_log: vec![noth_core::types::Turn {
                id: None,
                role: noth_core::types::Role::User,
                kind: noth_core::types::TurnKind::Buffer,
                text: "hi".into(),
                chunk_id: None,
            }],
            ..Default::default()
        };
        let started = Instant::now();
        let c = provider
            .complete(&prompt, &CompletionParams::default())
            .await
            .unwrap();
        assert_eq!(c.text.as_deref(), Some("ok"));
        assert!(started.elapsed() > Duration::from_millis(300));
    }

    /// `base_url` をモックに向けた設定で、factory から作る
    fn build(section: &str) -> Arc<dyn Provider> {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "noth-openai-{}-{}",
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
            name: "provider-openai",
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

    /// usage とモデル一覧を返す OpenCode Go 向けモック。受け取ったヘッダ部(小文字)を記録する
    async fn go_health_server(
        usage_status: u16,
        models_body: &'static str,
    ) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let record = seen.clone();
        tokio::spawn(async move {
            loop {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = Vec::new();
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
                let head = record.lock().unwrap().last().cloned().unwrap();
                let path = head
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("");
                let (status, body) = if path.ends_with("/usage") {
                    let body = if usage_status == 200 {
                        "{}"
                    } else {
                        r#"{"error":{"message":"go usage error"}}"#
                    };
                    (usage_status, body)
                } else if path.ends_with("/models") {
                    (200, models_body)
                } else if path.contains("/models/") {
                    (200, "{}")
                } else {
                    (404, "{}")
                };
                let reason = match status {
                    200 => "OK",
                    401 => "Unauthorized",
                    403 => "Forbidden",
                    _ => "Error",
                };
                let resp = format!(
                    "HTTP/1.1 {status} {reason}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        });
        (url, seen)
    }

    fn go_provider(url: &str, health_base_url: Option<String>) -> OpenAiProvider {
        OpenAiProvider {
            client: reqwest::Client::builder().no_proxy().build().unwrap(),
            base_url: url.to_string(),
            auth: Auth::ApiKey("test-secret-key".into()),
            pricing: pricing::Overrides::default(),
            model: "target-model".into(),
            format: wire::Format::Chat,
            effort: None,
            retry_max: 0,
            streaming: false,
            idle_timeout: Duration::from_secs(5),
            compat: true,
            opencode_go: health_base_url.is_some(),
            opencode_go_health_base_url: health_base_url,
            reuse: reuse::ReuseTracker::default(),
        }
    }

    async fn sent_heads(extra: &str) -> Vec<String> {
        let (url, seen) = recording_server(r#"{"choices":[{"message":{"content":"ok"},"finish_reason":"stop"}],"output":[{"type":"message","content":[{"type":"output_text","text":"ok"}]}]}"#).await;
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
        for format in ["chat", "responses"] {
            let heads =
                sent_heads(&format!("preset = \"opencode-go\"\nformat = \"{format}\"")).await;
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
    }

    #[tokio::test]
    async fn other_destinations_do_not_get_opencode_headers() {
        for head in sent_heads("").await {
            assert_eq!(header(&head, "x-opencode-session"), None);
            assert_eq!(header(&head, "user-agent"), None);
        }
    }

    #[tokio::test]
    async fn opencode_go_health_check_succeeds() {
        let (url, seen) = go_health_server(200, r#"{"data":[{"id":"target-model"}]}"#).await;
        let provider = go_provider(&url, Some(url.clone()));
        assert_eq!(
            provider.health_check().await.unwrap(),
            "model target-model ok"
        );
        let heads = seen.lock().unwrap().clone();
        assert_eq!(heads.len(), 2);
        assert!(heads[0].starts_with("get /usage "), "{}", heads[0]);
        assert!(heads[1].starts_with("get /models "), "{}", heads[1]);
        for head in &heads {
            assert_eq!(
                header(head, "authorization"),
                Some("bearer test-secret-key")
            );
            assert_eq!(header(head, "x-opencode-session"), Some("noth-default"));
            assert_eq!(
                header(head, "user-agent"),
                Some(concat!("noth/", env!("CARGO_PKG_VERSION")))
            );
        }
    }

    #[tokio::test]
    async fn opencode_go_health_check_rejects_invalid_key() {
        let (url, seen) = go_health_server(401, r#"{"data":[]}"#).await;
        let provider = go_provider(&url, Some(url.clone()));
        let err = provider.health_check().await.unwrap_err().to_string();
        assert!(err.contains("api 401"), "{err}");
        assert!(err.contains("API キーが無効"), "{err}");
        assert!(err.contains("go usage error"), "{err}");
        assert!(!err.contains("test-secret-key"), "{err}");
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn opencode_go_health_check_rejects_key_outside_go_contract() {
        let (url, seen) = go_health_server(403, r#"{"data":[]}"#).await;
        let provider = go_provider(&url, Some(url.clone()));
        let err = provider.health_check().await.unwrap_err().to_string();
        assert!(err.contains("api 403"), "{err}");
        assert!(err.contains("契約の対象外"), "{err}");
        assert!(!err.contains("test-secret-key"), "{err}");
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn opencode_go_health_check_names_a_missing_model() {
        let (url, seen) = go_health_server(200, r#"{"data":[{"id":"other"}]}"#).await;
        let provider = go_provider(&url, Some(url.clone()));
        let err = provider.health_check().await.unwrap_err().to_string();
        assert!(err.contains("target-model"), "{err}");
        assert!(err.contains("ありません"), "{err}");
        assert!(!err.contains("test-secret-key"), "{err}");
        assert_eq!(seen.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn without_opencode_go_health_check_uses_the_model_endpoint() {
        let (url, seen) = go_health_server(401, r#"{"data":[]}"#).await;
        let provider = go_provider(&url, None);
        assert_eq!(
            provider.health_check().await.unwrap(),
            "model target-model ok"
        );
        let heads = seen.lock().unwrap().clone();
        assert_eq!(heads.len(), 1);
        assert!(
            heads[0].starts_with("get /models/target-model "),
            "{}",
            heads[0]
        );
    }
}
