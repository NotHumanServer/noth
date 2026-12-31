//! `config.toml` と `.env` を、コメントや並びを保ったまま書き換える
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use anyhow::{Context, Result, bail};
use noth_core::config::Paths;
use toml_edit::{DocumentMut, Item, Table, Value};

mod env;
mod modules;
#[cfg(test)]
mod tests;
mod value;

pub use env::{env_set, env_unset, env_value, is_env_key};
pub use modules::{disable_module, enable_module, enabled_list, replace_module};
pub use value::{is_literal_secret, typed_value};

/// 設定の編集どうしの排他。読み込みから書き込みまで保持する。
/// 常駐の lock とは別のファイルなので、noth の稼働中でも編集できる
pub struct EditLock {
    _file: fs::File,
}

/// 他の編集が終わるまで待つ
pub fn lock(p: &Paths) -> Result<EditLock> {
    let path = p.home.join(".noth-edit.lock");
    let file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&path)
        .with_context(|| format!("{} を開けません", path.display()))?;
    file.lock()
        .with_context(|| format!("{} をロックできません", path.display()))?;
    Ok(EditLock { _file: file })
}

/// `.env` の本文。無ければ空。読めないだけのファイルを空とみなすと、書き戻しで他のキーが消える
pub fn read_env(path: &Path) -> Result<String> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(text),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(e).with_context(|| format!("{} を読めません", path.display())),
    }
}

pub fn parse_doc(path: &Path) -> Result<DocumentMut> {
    let text =
        fs::read_to_string(path).with_context(|| format!("{} を読めません", path.display()))?;
    text.parse()
        .with_context(|| format!("{} の構文エラー", path.display()))
}

fn split_key(key: &str) -> Result<Vec<&str>> {
    let segs: Vec<&str> = key.split('.').collect();
    if segs.iter().any(|s| s.is_empty()) {
        bail!("キーが不正です: `{key}`(`a.b.c` の形式で指定してください)");
    }
    Ok(segs)
}

/// 親のテーブルが無ければ `[a.b]` 形式で作る。値が変わっても行末のコメントは残す
pub fn set_key(doc: &mut DocumentMut, key: &str, mut value: Value) -> Result<()> {
    let segs = split_key(key)?;
    let (last, parents) = segs.split_last().expect("split_key は空を返さない");
    let mut table: &mut dyn toml_edit::TableLike = doc.as_table_mut();
    for seg in parents {
        let item = table.entry(seg).or_insert_with(|| {
            let mut t = Table::new();
            // 子だけのテーブルに `[a]` の見出しを出さない
            t.set_implicit(true);
            Item::Table(t)
        });
        table = item
            .as_table_like_mut()
            .with_context(|| format!("`{seg}` はテーブルではないため、`{key}` を作れません"))?;
    }
    match table.get(last) {
        Some(Item::Value(old)) => *value.decor_mut() = old.decor().clone(),
        Some(_) => bail!("`{key}` はテーブルのため、値を設定できません"),
        None => {}
    }
    table.insert(last, Item::Value(value));
    Ok(())
}

/// 消したら true、元から無ければ false
pub fn unset_key(doc: &mut DocumentMut, key: &str) -> Result<bool> {
    let segs = split_key(key)?;
    let (last, parents) = segs.split_last().expect("split_key は空を返さない");
    let mut table: &mut dyn toml_edit::TableLike = doc.as_table_mut();
    for seg in parents {
        let Some(item) = table.get_mut(seg) else {
            return Ok(false);
        };
        let Some(next) = item.as_table_like_mut() else {
            return Ok(false);
        };
        table = next;
    }
    if table.get(last).is_some_and(Item::is_table_like) {
        bail!("`{key}` はテーブルのため削除できません(配下のキーを個別に削除してください)");
    }
    Ok(table.remove(last).is_some())
}

/// `.` と `..` を字句的に畳む(循環検出で同じパスを同じ表記にそろえるため)
fn normalize_path(path: &Path) -> std::path::PathBuf {
    use std::path::{Component, PathBuf};
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                let last_is_normal =
                    matches!(out.components().next_back(), Some(Component::Normal(_)));
                if last_is_normal {
                    out.pop();
                } else if !out.is_absolute() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        out.push(".");
    }
    out
}

/// リンクの連鎖をたどった先のパスを返す。先がまだ無くても、最後のリンク先を返す。
/// 循環は辿り直しを検出してエラーにし、表記ゆれで検出できない形は回数で打ち切る
fn resolve_link(path: &Path) -> Result<std::path::PathBuf> {
    let mut current = path.to_path_buf();
    let mut visited = Vec::new();
    // OS がリンクをたどれる回数(40)を上限にする
    for _ in 0..40 {
        let md = match fs::symlink_metadata(&current) {
            Ok(md) => md,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(current),
            Err(e) => {
                return Err(e).with_context(|| format!("{} を確認できません", current.display()));
            }
        };
        if !md.file_type().is_symlink() {
            return Ok(current);
        }
        let normalized = normalize_path(&current);
        if visited.contains(&normalized) {
            bail!("{} のシンボリックリンクが循環しています", path.display());
        }
        visited.push(normalized);
        let target = fs::read_link(&current)
            .with_context(|| format!("{} のリンク先を読めません", current.display()))?;
        current = if target.is_absolute() {
            target
        } else {
            match current.parent() {
                Some(parent) => parent.join(target),
                None => target,
            }
        };
    }
    bail!("{} のシンボリックリンクが循環しています", path.display())
}

/// 同じディレクトリの一時ファイルに書いてから rename する。途中で落ちても元のファイルが壊れない。
/// 対象がシンボリックリンクなら、リンク自体ではなくリンク先を更新する(rename でリンクを潰さないため)。
/// `mode` が None なら既存ファイルの権限を引き継ぎ、無ければ 0644 にする(シークレットは Some(0o600))
pub fn write_atomic(path: &Path, text: &str, mode: Option<u32>) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let target = resolve_link(path)?;
    let mode = mode
        .unwrap_or_else(|| fs::metadata(&target).map_or(0o644, |m| m.permissions().mode() & 0o777));
    let name = target
        .file_name()
        .context("ファイル名がありません")?
        .to_string_lossy();
    let tmp = target.with_file_name(format!(".{name}.{}.tmp", std::process::id()));
    let result = (|| -> Result<()> {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&tmp)
            .with_context(|| format!("{} を作れません", tmp.display()))?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
        fs::rename(&tmp, &target).with_context(|| format!("{} を更新できません", target.display()))
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}
