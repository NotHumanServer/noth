use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::Result;

use noth_core::config::{Config, Paths, lookup, masked_raw_table};

use super::edit;
use super::status::notify_restart_needed;
use super::{ConfigCmd, load, message, paths};

pub async fn run(cfg: Option<&Path>, cmd: ConfigCmd) -> Result<ExitCode> {
    match cmd {
        ConfigCmd::Show => {
            let p = paths(cfg)?;
            match Config::load(p.clone()) {
                Ok(c) => print!("{}", c.to_masked_string()),
                Err(e) => {
                    eprintln!("警告: 変数が解決できないため、${{…}} を含む値は伏せて表示します");
                    eprintln!("{}", message(&e));
                    let masked = masked_raw_table(&p).map_err(|e| anyhow::anyhow!(message(&e)))?;
                    print!("{}", toml::to_string_pretty(&masked)?);
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        ConfigCmd::Path => {
            let p = paths(cfg)?;
            println!("設定:  {}", p.config.display());
            println!(".env:  {}", p.env.display());
            Ok(ExitCode::SUCCESS)
        }
        ConfigCmd::Check => {
            let result = load(cfg).and_then(|c| {
                crate::registry()
                    .build(&c)
                    .map(drop)
                    .map_err(|e| anyhow::anyhow!(message(&e)))
            });
            match result {
                Ok(()) => {
                    println!("問題ありません");
                    Ok(ExitCode::SUCCESS)
                }
                Err(e) => {
                    eprintln!("{e:#}");
                    Ok(ExitCode::from(1))
                }
            }
        }
        ConfigCmd::Get { key, json, reveal } => {
            let p = paths(cfg)?;
            let value = if reveal {
                let config = Config::load(p).map_err(|e| anyhow::anyhow!(message(&e)))?;
                config.get(&key).cloned()
            } else {
                lookup(
                    &masked_raw_table(&p).map_err(|e| anyhow::anyhow!(message(&e)))?,
                    &key,
                )
                .cloned()
            };
            let Some(value) = value else {
                eprintln!("キーが見つかりません: {key}");
                return Ok(ExitCode::from(1));
            };
            if json {
                println!("{}", serde_json::to_string_pretty(&value)?);
            } else if let Some(s) = value.as_str() {
                println!("{s}");
            } else {
                println!("{value}");
            }
            Ok(ExitCode::SUCCESS)
        }
        ConfigCmd::Set { key, value, string } => {
            let p = paths(cfg)?;
            let lock = edit::lock(&p)?;
            if edit::is_env_key(&key) {
                let text = edit::read_env(&p.env)?;
                edit::write_atomic(&p.env, &edit::env_set(&text, &key, &value)?, Some(0o600))?;
                println!("{} に {key} を設定しました", p.env.display());
            } else {
                let mut doc = edit::parse_doc(&p.config)?;
                let before = doc.to_string();
                let typed = edit::typed_value(&key, &value, string)?;
                if edit::is_literal_secret(&key, &typed) {
                    eprintln!(
                        "警告: {key} に値そのものを書きました。シークレットは .env に置き、`${{VAR}}` で参照してください(例: `noth config set MY_API_KEY <値>` のあと `noth config set {key} '${{MY_API_KEY}}'`)"
                    );
                }
                edit::set_key(&mut doc, &key, typed)?;
                write_config_checked(&p, &before, &doc.to_string())?;
                println!("{} の {key} を設定しました", p.config.display());
                if key == "worker.timeout_secs"
                    && let Some(msg) = super::service::timeout_mismatch_notice(cfg)
                {
                    println!("注意: {msg}");
                }
            }
            drop(lock);
            notify_restart_needed(cfg).await;
            Ok(ExitCode::SUCCESS)
        }
        ConfigCmd::Unset { key } => {
            let p = paths(cfg)?;
            let lock = edit::lock(&p)?;
            let removed = if edit::is_env_key(&key) {
                let text = edit::read_env(&p.env)?;
                let (out, found) = edit::env_unset(&text, &key);
                if found {
                    edit::write_atomic(&p.env, &out, Some(0o600))?;
                }
                found
            } else {
                let mut doc = edit::parse_doc(&p.config)?;
                let before = doc.to_string();
                let found = edit::unset_key(&mut doc, &key)?;
                if found {
                    write_config_checked(&p, &before, &doc.to_string())?;
                }
                found
            };
            drop(lock);
            if !removed {
                eprintln!("キーが見つかりません: {key}");
                return Ok(ExitCode::from(1));
            }
            println!("{key} を削除しました");
            notify_restart_needed(cfg).await;
            Ok(ExitCode::SUCCESS)
        }
    }
}

const UNRESOLVED_MARK: &str = "未定義または空";

/// `config check` と同じ検証(ネットワークなし)で見つかった問題の行。
/// `${VAR}` が未解決なだけの行は `soft` に分ける(.env は後から埋められるため)
#[derive(Default)]
struct Problems {
    hard: Vec<String>,
    soft: Vec<String>,
}

/// 検証用の一時ファイル。途中で抜けても残さない
struct Probe(PathBuf);

impl Probe {
    fn write(p: &Paths, ext: &str, text: &str) -> Result<Self> {
        let name = format!(".noth-config-check.{}.{ext}", std::process::id());
        let probe = Self(p.home.join(name));
        edit::write_atomic(&probe.0, text, Some(0o600))?;
        Ok(probe)
    }
}

impl Drop for Probe {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn problems(p: &Paths, text: &str) -> Problems {
    let mut out = Problems::default();
    // Config::load はファイルからしか読めないので、同じディレクトリに検証用の一時ファイルを置く
    let probe = match Probe::write(p, "toml", text) {
        Ok(probe) => probe,
        Err(e) => {
            out.hard.push(format!("{e:#}"));
            return out;
        }
    };
    let load = |env: &Path| {
        Config::load(Paths {
            home: p.home.clone(),
            config: probe.0.clone(),
            env: env.to_path_buf(),
        })
    };
    let mut loaded = load(&p.env);
    if let Err(e) = &loaded {
        let msg = message(e);
        let unresolved: Vec<&str> = msg
            .lines()
            .filter(|l| l.contains(UNRESOLVED_MARK))
            .collect();
        if !unresolved.is_empty() {
            out.soft.extend(unresolved.iter().map(|l| l.to_string()));
            // 未解決の変数があると型の検査まで進まないので、仮の値で埋めて再検証する
            let mut env = std::fs::read_to_string(&p.env).unwrap_or_default();
            for var in unresolved.iter().flat_map(|l| referenced_vars(l)) {
                if let Ok(next) = edit::env_set(&env, var, "x") {
                    env = next;
                }
            }
            if let Ok(probe_env) = Probe::write(p, "env", &env) {
                loaded = load(&probe_env.0);
            }
        }
    }
    match loaded {
        Ok(c) => {
            if let Err(e) = crate::registry().build(&c) {
                out.hard.extend(message(&e).lines().map(String::from));
            }
        }
        Err(e) => {
            out.hard.extend(
                message(&e)
                    .lines()
                    .filter(|l| !l.contains(UNRESOLVED_MARK))
                    .map(String::from),
            );
        }
    }
    out
}

/// `... が参照する ${VAR} が .env で未定義または空` から VAR を取り出す
fn referenced_vars(line: &str) -> impl Iterator<Item = &str> {
    line.split("${")
        .skip(1)
        .filter_map(|rest| rest.split_once('}').map(|(name, _)| name))
}

/// 編集後の config.toml が新たに不正になるなら書かない。変更前から出ていた問題は止めない
/// (壊れた設定を `config set` で直せなくなるため)
fn write_config_checked(p: &Paths, before: &str, after: &str) -> Result<()> {
    let old = problems(p, before);
    let new = problems(p, after);
    let introduced: Vec<&String> = new.hard.iter().filter(|l| !old.hard.contains(l)).collect();
    if !introduced.is_empty() {
        let lines: Vec<&str> = introduced.iter().map(|s| s.as_str()).collect();
        anyhow::bail!(
            "この変更で設定が不正になるため書き込みませんでした:\n{}",
            lines.join("\n")
        );
    }
    edit::write_atomic(&p.config, after, None)?;
    for line in new.soft.iter().filter(|l| !old.soft.contains(l)) {
        eprintln!("警告: {line}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_home(name: &str) -> PathBuf {
        let home =
            std::env::temp_dir().join(format!("noth-config-cmd-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&home);
        fs::create_dir_all(home.join("data")).unwrap();
        fs::write(
            home.join("config.toml"),
            noth_core::config::template_config(),
        )
        .unwrap();
        home
    }

    fn set(key: &str, value: &str) -> ConfigCmd {
        ConfigCmd::Set {
            key: key.into(),
            value: value.into(),
            string: false,
        }
    }

    #[tokio::test]
    async fn unreadable_env_is_not_overwritten() {
        let home = temp_home("unreadable");
        let config = home.join("config.toml");
        let env = home.join(".env");
        let broken = b"A=1\nB=\xff\n";
        fs::write(&env, broken).unwrap();
        assert!(run(Some(&config), set("C", "2")).await.is_err());
        assert!(
            run(Some(&config), ConfigCmd::Unset { key: "A".into() })
                .await
                .is_err()
        );
        assert_eq!(fs::read(&env).unwrap(), broken);

        fs::remove_file(&env).unwrap();
        run(Some(&config), set("C", "2")).await.unwrap();
        assert_eq!(fs::read_to_string(&env).unwrap(), "C=2\n");
        fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn concurrent_edits_are_all_kept() {
        let home = temp_home("concurrent");
        let config = home.join("config.toml");
        // 常駐の lock が取られていても編集できる
        let _running = crate::cli::lock::acquire(&home.join("data/noth.lock")).unwrap();
        std::thread::scope(|s| {
            for i in 0..4 {
                let config = &config;
                s.spawn(move || {
                    let rt = tokio::runtime::Runtime::new().unwrap();
                    rt.block_on(run(Some(config), set(&format!("KEY_{i}"), "v")))
                        .unwrap();
                    rt.block_on(run(Some(config), set(&format!("extra.key_{i}"), "1")))
                        .unwrap();
                });
            }
            s.spawn(|| {
                let rt = tokio::runtime::Runtime::new().unwrap();
                let cmd =
                    crate::cli::module::set_enabled(Some(&config), "tool-shell", false, false);
                rt.block_on(cmd).unwrap();
            });
        });
        let env = fs::read_to_string(home.join(".env")).unwrap();
        let doc = edit::parse_doc(&config).unwrap();
        for i in 0..4 {
            assert!(env.contains(&format!("KEY_{i}=v\n")), "{env}");
            assert!(doc["extra"].get(format!("key_{i}")).is_some(), "{doc}");
        }
        assert!(!edit::enabled_list(&doc).contains(&"tool-shell".to_string()));
        let left: Vec<_> = fs::read_dir(&home)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| n.starts_with(".noth-config-check") || n.ends_with(".tmp"))
            .collect();
        assert!(left.is_empty(), "{left:?}");
        fs::remove_dir_all(&home).unwrap();
    }
}
