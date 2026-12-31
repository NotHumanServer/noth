//! Gemini の generateContent の provider。リクエスト構築・応答解析は `wire` の純粋関数に分けてある
mod pricing;
mod wire;

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use gcp_auth::{CustomServiceAccount, TokenProvider};
use noth_core::registry::{ModuleCtx, Registry};
use noth_core::traits::{Completion, LayeredPrompt, Provider};
use noth_core::types::CompletionParams;
use noth_core::{Error, Result};
use reqwest::StatusCode;
use serde::Deserialize;

const AI_STUDIO_BASE_URL: &str = "https://generativelanguage.googleapis.com/v1beta";
const OPENCODE_GO_BASE_URL: &str = "https://opencode.ai/inference/go/google/v1beta";
/// usage とモデル一覧は provider ごとの base_url ではなく、この下にある
const OPENCODE_GO_HEALTH_BASE_URL: &str = "https://opencode.ai/inference/go/v1";
const CLOUD_PLATFORM_SCOPE: &str = "https://www.googleapis.com/auth/cloud-platform";
const BACKOFF_CAP: Duration = Duration::from_secs(30);

pub fn register(reg: &mut Registry) {
    reg.register_provider("provider-google", factory);
}

#[derive(Deserialize)]
struct Settings {
    model: String,
    api_key: Option<String>,
    preset: Option<String>,
    project: Option<String>,
    #[serde(default = "default_location")]
    location: String,
    credentials_file: Option<String>,
    thinking_level: Option<String>,
    /// 1 回の試行の上限。非ストリーミングなので無通信だけを見る idle_timeout は持たない
    request_timeout_secs: Option<u64>,
    timeout_secs: Option<u64>,
    /// 非ストリーミングなので使わない。設定されていたら警告する
    idle_timeout_secs: Option<u64>,
    #[serde(default)]
    pricing: pricing::Overrides,
}

fn default_location() -> String {
    "global".into()
}

const DEFAULT_REQUEST_TIMEOUT_SECS: u64 = 120;

/// request_timeout_secs と旧名 timeout_secs は同時に指定できない。0 は即タイムアウトになるので弾く
fn request_timeout(
    request_timeout_secs: Option<u64>,
    timeout_secs: Option<u64>,
) -> Result<Option<u64>> {
    if request_timeout_secs.is_some() && timeout_secs.is_some() {
        return Err(Error::Config(
            "provider.google: request_timeout_secs と timeout_secs は同時に指定できません(timeout_secs は旧名です)".into(),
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
            "provider.google: {key} は 1 以上にしてください"
        )));
    }
    Ok(secs)
}

/// 接続先と認証に要る設定。ファイルの読み込みは含めず、検証と URL 組み立てを純粋に保つ
#[derive(PartialEq, Eq)]
enum Target {
    ApiKey {
        base_url: &'static str,
        api_key: String,
    },
    AgentPlatform {
        project: String,
        location: String,
        credentials_file: String,
    },
}

impl std::fmt::Debug for Target {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ApiKey { base_url, .. } => f
                .debug_struct("ApiKey")
                .field("base_url", base_url)
                .field("api_key", &"***")
                .finish(),
            Self::AgentPlatform {
                project,
                location,
                credentials_file,
            } => f
                .debug_struct("AgentPlatform")
                .field("project", project)
                .field("location", location)
                .field("credentials_file", credentials_file)
                .finish(),
        }
    }
}

/// URL に埋め込む値は検証する。`@` や `/` を含む値で認証付きリクエストが別ホストへ向くのを防ぐ
fn validate_part(name: &str, v: &str, allowed: impl Fn(char) -> bool) -> Result<()> {
    if v.is_empty() || !v.chars().all(allowed) {
        return Err(Error::Config(format!(
            "provider.google: {name} に使えない文字が含まれています(`{v}`)"
        )));
    }
    Ok(())
}

fn normalize_model(model: &str) -> Result<String> {
    let model = model.strip_prefix("models/").unwrap_or(model);
    validate_part("model", model, |c| {
        c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')
    })?;
    Ok(model.to_string())
}

impl Target {
    fn from_settings(s: &Settings) -> Result<Self> {
        let require = |name: &str, v: &Option<String>| match v.as_deref() {
            Some(v) if !v.is_empty() => Ok(v.to_string()),
            _ => Err(Error::Config(format!("provider.google: {name} は必須です"))),
        };
        match s.preset.as_deref() {
            None => Ok(Self::ApiKey {
                base_url: AI_STUDIO_BASE_URL,
                api_key: require("api_key", &s.api_key)?,
            }),
            Some("opencode-go") => Ok(Self::ApiKey {
                base_url: OPENCODE_GO_BASE_URL,
                api_key: require("api_key", &s.api_key)?,
            }),
            Some("agent-platform") => {
                let project = require("project", &s.project)?;
                let id_char = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-';
                validate_part("project", &project, id_char)?;
                validate_part("location", &s.location, id_char)?;
                Ok(Self::AgentPlatform {
                    project,
                    location: s.location.clone(),
                    credentials_file: require("credentials_file", &s.credentials_file)?,
                })
            }
            Some(other) => Err(Error::Config(format!(
                "provider.google: 未知の preset `{other}`"
            ))),
        }
    }

    fn model_url(&self, model: &str) -> String {
        match self {
            Self::ApiKey { base_url, .. } => format!("{base_url}/models/{model}"),
            Self::AgentPlatform {
                project, location, ..
            } => {
                let host = if location == "global" {
                    "aiplatform.googleapis.com".to_string()
                } else {
                    format!("{location}-aiplatform.googleapis.com")
                };
                format!(
                    "https://{host}/v1/projects/{project}/locations/{location}/publishers/google/models/{model}"
                )
            }
        }
    }
}

enum Auth {
    ApiKey(String),
    ServiceAccount(Box<CustomServiceAccount>),
}

fn factory(ctx: &ModuleCtx) -> Result<Arc<dyn Provider>> {
    let s: Settings = ctx
        .section
        .clone()
        .try_into()
        .map_err(|e| Error::Config(format!("provider.google: {e}")))?;
    let thinking_level = s
        .thinking_level
        .as_deref()
        .map(wire::parse_thinking_level)
        .transpose()?;
    let model = normalize_model(&s.model)?;
    let target = Target::from_settings(&s)?;
    let auth = match &target {
        Target::ApiKey { api_key, .. } => Auth::ApiKey(api_key.clone()),
        // gcp_auth::provider() は GOOGLE_APPLICATION_CREDENTIALS を環境変数から読む。
        // Noth は NOTH_HOME 以外の環境変数を読まない方針なので、設定のパスから直接読み込む。
        // 起動時に読んでおくと、パスや JSON の誤りが最初のリクエストでなく起動時に分かる
        Target::AgentPlatform {
            credentials_file, ..
        } => Auth::ServiceAccount(Box::new(
            CustomServiceAccount::from_file(Path::new(credentials_file)).map_err(|e| {
                Error::Config(format!(
                    "provider.google: credentials_file を読み込めません: {e}"
                ))
            })?,
        )),
    };
    let request_timeout = request_timeout(s.request_timeout_secs, s.timeout_secs)?
        .unwrap_or(DEFAULT_REQUEST_TIMEOUT_SECS);
    if s.idle_timeout_secs.is_some() {
        tracing::warn!(
            "provider.google: idle_timeout_secs は非ストリーミングの provider では使いません。request_timeout_secs を使ってください"
        );
    }
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(request_timeout))
        .build()
        .map_err(|e| {
            Error::Config(format!(
                "provider.google: HTTP クライアントを作れません: {e}"
            ))
        })?;
    let opencode_go_health_base_url = (s.preset.as_deref() == Some("opencode-go"))
        .then(|| OPENCODE_GO_HEALTH_BASE_URL.to_string());
    Ok(Arc::new(GoogleProvider {
        client,
        target,
        auth,
        model,
        thinking_level,
        retry_max: ctx.config.context.retry_max,
        preset: s.preset,
        opencode_go_health_base_url,
        pricing: s.pricing,
    }))
}

struct GoogleProvider {
    client: reqwest::Client,
    target: Target,
    auth: Auth,
    model: String,
    thinking_level: Option<&'static str>,
    retry_max: u32,
    preset: Option<String>,
    /// preset = "opencode-go" のときだけ Some(usage とモデル一覧の接続先)
    opencode_go_health_base_url: Option<String>,
    pricing: pricing::Overrides,
}

enum Attempt {
    Retry {
        err: Error,
        retry_after: Option<Duration>,
    },
    Fatal(Error),
}

impl GoogleProvider {
    async fn request(
        &self,
        method: reqwest::Method,
        url: String,
        cache_session: Option<&str>,
    ) -> Result<reqwest::RequestBuilder> {
        let mut req = self.client.request(method, url);
        if self.preset.as_deref() == Some("opencode-go") {
            for (k, v) in opencode_headers(cache_session) {
                req = req.header(k, v);
            }
        }
        Ok(match &self.auth {
            Auth::ApiKey(key) => req.header("x-goog-api-key", key),
            // トークンの再利用と更新は gcp_auth 側が持つので、リクエストごとに取る
            Auth::ServiceAccount(sa) => {
                let token = sa.token(&[CLOUD_PLATFORM_SCOPE]).await.map_err(|e| {
                    let message = format!("Google の認証トークンを取れません: {e}");
                    // 接続できなかったのは通信の問題。資格情報の誤りや拒否は待っても直らない
                    match e {
                        gcp_auth::Error::Http(..) => Error::Transport(message),
                        _ => Error::Other(message),
                    }
                })?;
                req.bearer_auth(token.as_str())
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
            wire::format_error(status.as_u16(), &raw.replace(api_key.as_str(), "***"))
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
        let v: serde_json::Value = serde_json::from_str(&text)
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
        body: &serde_json::Value,
        cache_session: Option<&str>,
    ) -> std::result::Result<serde_json::Value, Attempt> {
        let url = format!("{}:generateContent", self.target.model_url(&self.model));
        let req = self
            .request(reqwest::Method::POST, url, cache_session)
            .await
            // request が失敗するのはトークン取得だけ。通信断なら再試行で直るが、資格情報の失敗は直らない
            .map_err(|err| match err {
                Error::Transport(_) => Attempt::Retry {
                    err,
                    retry_after: None,
                },
                err => Attempt::Fatal(err),
            })?;
        let resp = req.json(body).send().await.map_err(|e| {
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
        let header_retry_after = resp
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
        let raw = resp.text().await.unwrap_or_default();
        let retry_after = header_retry_after.or_else(|| wire::parse_error(&raw).retry_delay());
        let err = Error::Api {
            status: status.as_u16(),
            body: wire::format_error(status.as_u16(), &raw),
        };
        if is_retryable(status, &raw) {
            Err(Attempt::Retry { err, retry_after })
        } else {
            Err(Attempt::Fatal(err))
        }
    }
}

/// 429 のうち上限到達(クォータ枯渇)は待っても回復しないため再試行しない。
/// RESOURCE_EXHAUSTED は短期のレート制限も同じ名前で返すので、枯渇と判定できないものだけ再試行する
fn is_retryable(status: StatusCode, raw: &str) -> bool {
    match status.as_u16() {
        429 => !wire::parse_error(raw).is_quota_exhausted(),
        408 | 500 | 502 | 503 | 504 => true,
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
impl Provider for GoogleProvider {
    async fn complete(
        &self,
        prompt: &LayeredPrompt,
        params: &CompletionParams,
    ) -> Result<Completion> {
        let body = wire::build_request(prompt, params, self.thinking_level)?;
        let started = Instant::now();
        let mut attempt = 0;
        loop {
            match self.post_once(&body, prompt.cache_session.as_deref()).await {
                Ok(resp) => {
                    let cost_ctx = wire::CostContext {
                        request_model: &self.model,
                        // 単価を確認できているのは AI Studio だけ
                        priced: self.preset.is_none(),
                        overrides: &self.pricing,
                        purpose: params.purpose,
                        run_id: params.run_id.clone(),
                    };
                    let completion = match wire::parse_response(&resp, &cost_ctx) {
                        Ok(c) => c,
                        Err(err) => {
                            tracing::warn!(
                                provider = "google",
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
                        provider = "google",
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
                        provider = "google",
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
                            provider = "google",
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
                        provider = "google",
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
        // agent-platform には課金なしで叩ける軽い GET が無いため、トークン取得だけで認証を確かめる
        if let Target::AgentPlatform {
            project, location, ..
        } = &self.target
        {
            let _ = self
                .request(reqwest::Method::GET, String::new(), None)
                .await?;
            return Ok(format!("project {project} / location {location} 認証 ok"));
        }
        if let Some(base_url) = &self.opencode_go_health_base_url {
            return self.opencode_go_health_check(base_url).await;
        }
        let req = self
            .request(
                reqwest::Method::GET,
                self.target.model_url(&self.model),
                None,
            )
            .await?;
        let resp = req
            .send()
            .await
            .map_err(|e| Error::Transport(e.to_string()))?;
        let status = resp.status();
        if status.is_success() {
            return Ok(format!("model {} ok", self.model));
        }
        let body = wire::format_error(status.as_u16(), &resp.text().await.unwrap_or_default());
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

    fn settings(toml_src: &str) -> Settings {
        toml::from_str(toml_src).unwrap()
    }

    fn target(toml_src: &str) -> Result<Target> {
        Target::from_settings(&settings(toml_src))
    }

    #[test]
    fn ai_studio_url_and_requirements() {
        let t = target("model = \"gemini-x\"\napi_key = \"k\"").unwrap();
        assert_eq!(
            t.model_url("gemini-x"),
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-x"
        );
        assert!(target("model = \"m\"").is_err());
        assert!(target("model = \"m\"\napi_key = \"\"").is_err());
    }

    #[test]
    fn opencode_go_url() {
        let t = target("model = \"m\"\napi_key = \"k\"\npreset = \"opencode-go\"").unwrap();
        assert_eq!(
            t.model_url("m"),
            "https://opencode.ai/inference/go/google/v1beta/models/m"
        );
        assert!(target("model = \"m\"\npreset = \"opencode-go\"").is_err());
    }

    #[test]
    fn agent_platform_global_and_regional_urls() {
        let base = "model = \"m\"\npreset = \"agent-platform\"\nproject = \"p\"\ncredentials_file = \"/c.json\"\n";
        assert_eq!(
            target(base).unwrap().model_url("m"),
            "https://aiplatform.googleapis.com/v1/projects/p/locations/global/publishers/google/models/m"
        );
        let regional = format!("{base}location = \"us-central1\"");
        assert_eq!(
            target(&regional).unwrap().model_url("m"),
            "https://us-central1-aiplatform.googleapis.com/v1/projects/p/locations/us-central1/publishers/google/models/m"
        );
    }

    #[test]
    fn agent_platform_requires_project_and_credentials() {
        assert!(
            target("model = \"m\"\npreset = \"agent-platform\"\ncredentials_file = \"/c\"")
                .is_err()
        );
        assert!(target("model = \"m\"\npreset = \"agent-platform\"\nproject = \"p\"").is_err());
    }

    #[test]
    fn unknown_preset_is_rejected() {
        assert!(target("model = \"m\"\napi_key = \"k\"\npreset = \"x\"").is_err());
    }

    #[test]
    fn model_is_required() {
        assert!(toml::from_str::<Settings>("api_key = \"k\"").is_err());
    }

    #[test]
    fn url_parts_are_validated() {
        let ap = |extra: &str| {
            target(&format!(
                "model = \"m\"\npreset = \"agent-platform\"\ncredentials_file = \"/c\"\n{extra}"
            ))
        };
        assert!(ap("project = \"p\"\nlocation = \"x@evil.com/\"").is_err());
        assert!(ap("project = \"p/../q\"").is_err());
        assert!(ap("project = \"P\"").is_err());
        assert!(ap("project = \"p-1\"\nlocation = \"us-central1\"").is_ok());
    }

    #[test]
    fn model_is_normalized_and_validated() {
        assert_eq!(
            normalize_model("models/gemini-3.1-pro").unwrap(),
            "gemini-3.1-pro"
        );
        assert_eq!(normalize_model("gemini_x").unwrap(), "gemini_x");
        assert!(normalize_model("a/b").is_err());
        assert!(normalize_model("a@b").is_err());
        assert!(normalize_model("a:generateContent").is_err());
        assert!(normalize_model("").is_err());
    }

    #[test]
    fn debug_masks_api_key() {
        let t = target("model = \"m\"\napi_key = \"secret-key\"").unwrap();
        let s = format!("{t:?}");
        assert!(!s.contains("secret-key"));
        assert!(s.contains("***"));
    }

    #[test]
    fn retryable_statuses() {
        let r = |code: u16, raw: &str| is_retryable(StatusCode::from_u16(code).unwrap(), raw);
        for code in [408u16, 429, 500, 502, 503, 504] {
            assert!(r(code, ""), "{code}");
        }
        for code in [400u16, 401, 402, 403, 404] {
            assert!(!r(code, ""), "{code}");
        }
        assert!(r(
            429,
            r#"{"error":{"code":429,"message":"m","status":"RESOURCE_EXHAUSTED"}}"#
        ));
        assert!(!r(
            429,
            r#"{"error":{"code":"quota_exceeded","message":"m"}}"#
        ));
        assert!(!r(
            429,
            r#"{"error":{"code":429,"message":"m","status":"RESOURCE_EXHAUSTED","details":[{"@type":"type.googleapis.com/google.rpc.QuotaFailure"}]}}"#
        ));
        assert!(!r(
            429,
            r#"{"error":{"code":429,"message":"You exceeded your current quota","status":"RESOURCE_EXHAUSTED"}}"#
        ));
    }

    #[test]
    fn backoff_is_exponential_and_capped() {
        assert_eq!(backoff(0, None), Some(Duration::from_secs(1)));
        assert_eq!(backoff(10, None), Some(Duration::from_secs(30)));
        assert_eq!(backoff(0, Some(Duration::from_secs(300))), None);
    }

    #[test]
    fn timeout_settings_are_validated() {
        assert_eq!(request_timeout(None, Some(30)).unwrap(), Some(30));
        assert!(request_timeout(Some(30), Some(60)).is_err());
        assert!(request_timeout(Some(0), None).is_err());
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

    fn go_provider(url: &str, health_base_url: Option<String>) -> GoogleProvider {
        GoogleProvider {
            client: reqwest::Client::builder().no_proxy().build().unwrap(),
            target: Target::ApiKey {
                base_url: Box::leak(url.to_string().into_boxed_str()),
                api_key: "test-secret-key".into(),
            },
            auth: Auth::ApiKey("test-secret-key".into()),
            model: "target-model".into(),
            thinking_level: None,
            retry_max: 0,
            preset: health_base_url.as_ref().map(|_| "opencode-go".to_string()),
            opencode_go_health_base_url: health_base_url,
            pricing: pricing::Overrides::default(),
        }
    }

    async fn sent_heads(preset: Option<&str>) -> Vec<String> {
        let (url, seen) = recording_server(
            r#"{"candidates":[{"content":{"parts":[{"text":"ok"}]},"finishReason":"STOP"}]}"#,
        )
        .await;
        let provider = GoogleProvider {
            client: reqwest::Client::builder().no_proxy().build().unwrap(),
            target: Target::ApiKey {
                base_url: url.leak(),
                api_key: "k".into(),
            },
            auth: Auth::ApiKey("k".into()),
            model: "m".into(),
            thinking_level: None,
            retry_max: 0,
            preset: preset.map(str::to_string),
            opencode_go_health_base_url: None,
            pricing: pricing::Overrides::default(),
        };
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
        let heads = sent_heads(Some("opencode-go")).await;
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
        for head in sent_heads(None).await {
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
