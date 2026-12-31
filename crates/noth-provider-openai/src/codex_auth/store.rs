use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use noth_core::{Error, Result};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use super::jwt::{jwt_exp, now_secs};
use super::oauth::refresh;
use super::{RELOGIN_HINT, needs_refresh};

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredTokens {
    pub access_token: String,
    pub refresh_token: String,
    pub last_refresh: String,
}

// ログやパニック出力に認証情報を出さない
impl std::fmt::Debug for StoredTokens {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoredTokens")
            .field("access_token", &"***")
            .field("refresh_token", &"***")
            .field("last_refresh", &self.last_refresh)
            .finish()
    }
}

pub fn load(path: &Path) -> Result<StoredTokens> {
    let raw = std::fs::read_to_string(path).map_err(|e| {
        Error::Config(format!(
            "provider.openai: Codex の認証ファイル {} を読めません({e})。{RELOGIN_HINT}",
            path.display()
        ))
    })?;
    serde_json::from_str(&raw).map_err(|e| {
        Error::Config(format!(
            "provider.openai: Codex の認証ファイルが壊れています({e})。{RELOGIN_HINT}"
        ))
    })
}

fn save_err(e: std::io::Error) -> Error {
    Error::Other(format!("Codex の認証ファイルを保存できません: {e}"))
}

fn create_store_dir(path: &Path) -> Result<()> {
    if let Some(dir) = path.parent() {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(dir).map_err(save_err)?;
    }
    Ok(())
}

/// ログイン直後の保存用。常駐側が更新の途中なら終わるのを待ち、古い系統のトークンで上書きされないようにする
pub(super) async fn save_locked(path: &Path, tokens: &StoredTokens) -> Result<()> {
    // 初回のログインではロックファイルを置くディレクトリがまだ無い
    create_store_dir(path)?;
    let _file_lock = FileLock::acquire(path).await?;
    save(path, tokens)
}

/// 更新中のクラッシュで refresh_token ごと失うと再ログインになるため、一時ファイル経由で置き換える
pub fn save(path: &Path, tokens: &StoredTokens) -> Result<()> {
    use std::io::Write;
    create_store_dir(path)?;
    let mut tmp_name = path.file_name().unwrap_or_default().to_os_string();
    tmp_name.push(format!(".tmp{}", std::process::id()));
    let tmp = path.with_file_name(tmp_name);
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    let body = serde_json::to_vec_pretty(tokens)?;
    let written = opts.open(&tmp).and_then(|mut f| {
        f.write_all(&body)?;
        f.sync_all()
    });
    if let Err(e) = written.and_then(|()| std::fs::rename(&tmp, path)) {
        let _ = std::fs::remove_file(&tmp);
        return Err(save_err(e));
    }
    Ok(())
}

/// 別プロセス(常駐サービスと `noth doctor` など)が同時に更新して、使い切りの refresh_token を
/// 二重に使わないための排他。排他作成したファイルをロックとみなす
pub(super) struct FileLock {
    path: PathBuf,
    /// ロックファイルに書く一意な値。古いとみなされて奪われたあとに、次の所有者のロックを消さないため
    owner: String,
}

fn lock_owner() -> String {
    static N: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    format!(
        "{}-{nanos}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    )
}

/// 更新リクエストのタイムアウト(`post_form`)より長くし、生きているプロセスのロックは奪わない
const LOCK_STALE: Duration = Duration::from_secs(90);
const LOCK_WAIT: Duration = Duration::from_secs(60);

impl FileLock {
    pub(super) async fn acquire(target: &Path) -> Result<Self> {
        use std::io::Write;
        let lock_err =
            |e: std::io::Error| Error::Other(format!("Codex の認証ロックを作れません: {e}"));
        let mut name = target.file_name().unwrap_or_default().to_os_string();
        name.push(".lock");
        let path = target.with_file_name(name);
        let deadline = tokio::time::Instant::now() + LOCK_WAIT;
        loop {
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(mut f) => {
                    let owner = lock_owner();
                    if let Err(e) = f.write_all(owner.as_bytes()) {
                        let _ = std::fs::remove_file(&path);
                        return Err(lock_err(e));
                    }
                    return Ok(Self { path, owner });
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    // 保持側がクラッシュしたロックは mtime で見切って奪う
                    let stale = std::fs::metadata(&path)
                        .and_then(|m| m.modified())
                        .ok()
                        .and_then(|t| t.elapsed().ok())
                        .is_some_and(|age| age > LOCK_STALE);
                    if stale {
                        let _ = std::fs::remove_file(&path);
                        continue;
                    }
                }
                Err(e) => return Err(lock_err(e)),
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(Error::Transport(
                    "Codex の認証ロックを取得できませんでした(別プロセスが更新中)".into(),
                ));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        if std::fs::read_to_string(&self.path).is_ok_and(|s| s == self.owner) {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// 更新に成功したがファイルへ保存できなかったトークン
pub(super) struct Unsaved {
    pub(super) tokens: StoredTokens,
    /// 保存に失敗したときファイルに残っていたトークン。ファイルがこれと違えば、
    /// その後に `noth auth codex` などで書き直されている
    pub(super) stale: StoredTokens,
}

/// worker と main が同じトークンを共有するため、更新はロックして1回にまとめる
pub struct TokenStore {
    path: PathBuf,
    client: reqwest::Client,
    /// 旧 refresh_token は使用済みで、ファイルから読み直すと再ログインになるため、
    /// 保存に成功するかファイルが書き直されるまでメモリで持ち続ける
    pub(super) state: Mutex<Option<Unsaved>>,
}

impl TokenStore {
    pub fn new(path: PathBuf, client: reqwest::Client) -> Self {
        Self {
            path,
            client,
            state: Mutex::new(None),
        }
    }

    fn current(&self, pending: &mut Option<Unsaved>) -> Result<StoredTokens> {
        // 再ログインで書き直されたファイルを、メモリに残った古い系統で上書きしない
        pending.take_if(|p| load(&self.path).is_ok_and(|t| t != p.stale));
        match pending {
            Some(p) => Ok(p.tokens.clone()),
            None => load(&self.path),
        }
    }

    /// 期限が近ければ更新して保存し、有効な access_token を返す
    pub async fn access_token(&self) -> Result<String> {
        let mut pending = self.state.lock().await;
        let tokens = self.current(&mut pending)?;
        if !needs_refresh(jwt_exp(&tokens.access_token), now_secs()) {
            return Ok(tokens.access_token);
        }
        let _file_lock = FileLock::acquire(&self.path).await?;
        // ロック待ちの間に他プロセスが更新済みのことがあるので、取得後に読み直して判定し直す
        let tokens = self.current(&mut pending)?;
        if !needs_refresh(jwt_exp(&tokens.access_token), now_secs()) {
            return Ok(tokens.access_token);
        }
        let fresh = refresh(&self.client, &tokens).await?;
        match save(&self.path, &fresh) {
            Ok(()) => *pending = None,
            Err(e) => {
                tracing::warn!(%e, "更新した Codex トークンを保存できませんでした。メモリ上で使い続けます");
                let stale = pending.take().map_or(tokens, |p| p.stale);
                *pending = Some(Unsaved {
                    tokens: fresh.clone(),
                    stale,
                });
            }
        }
        Ok(fresh.access_token)
    }
}
