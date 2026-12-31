use anyhow::{Context, Result};
use toml_edit::{Array, DocumentMut, Item, Value};

pub fn enabled_list(doc: &DocumentMut) -> Vec<String> {
    doc.get("modules")
        .and_then(|m| m.get("enabled"))
        .and_then(Item::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

fn enabled_array(doc: &mut DocumentMut) -> Result<&mut Array> {
    doc.get_mut("modules")
        .and_then(|m| m.get_mut("enabled"))
        .and_then(Item::as_array_mut)
        .context("config.toml に [modules] enabled がありません")
}

/// `enabled` 配列の 1 要素。toml_edit は要素間の空白とコメントを前後の要素の decor に持つので、
/// 付け外しのたびに壊れないよう、いったん要素単位のコメントに分解して組み直す
struct ModuleEntry {
    /// 要素の直前にあるコメント行(`# ...`)。その要素に付いた注意書きとして一緒に動かす
    lead: Vec<String>,
    name: String,
    /// カンマの後ろの行末コメント。桁揃えの空白ごと保つ
    trail: Option<String>,
}

fn decor_text(s: Option<&toml_edit::RawString>) -> String {
    s.and_then(|r| r.as_str()).unwrap_or("").to_string()
}

fn comment_lines(text: &str) -> impl Iterator<Item = String> + '_ {
    text.lines()
        .map(str::trim)
        .filter(|l| l.starts_with('#'))
        .map(String::from)
}

struct Entries {
    /// `[` と同じ行にあるコメント。桁揃えの空白ごと保つ
    head: String,
    items: Vec<ModuleEntry>,
    /// 最後の要素より後ろのコメント行
    dangling: Vec<String>,
}

/// 1 行に収まる配列(`["a", "b"]`)は None。コメントを持てないので toml_edit の整形に任せる
fn split_entries(arr: &Array) -> Option<Entries> {
    // 要素の間の文字列。カンマの前のコメントは前の要素の suffix に入る
    let mut gaps = vec![String::new()];
    for v in arr.iter() {
        if let Some(gap) = gaps.last_mut() {
            gap.push_str(&decor_text(v.decor().prefix()));
        }
        gaps.push(decor_text(v.decor().suffix()));
    }
    if let Some(gap) = gaps.last_mut() {
        gap.push_str(arr.trailing().as_str().unwrap_or(""));
    }
    if !gaps.iter().any(|g| g.contains('\n')) {
        return None;
    }
    // 先頭行は直前の要素(先頭なら `[`)の行末コメント、以降が次の要素の直前コメント
    let mut gaps = gaps.iter().map(|gap| {
        let (first, rest) = gap.split_once('\n').unwrap_or((gap, ""));
        let trail = first.contains('#').then(|| first.trim_end().to_string());
        (trail, comment_lines(rest).collect::<Vec<_>>())
    });
    let (head, mut lead) = gaps.next()?;
    let mut items: Vec<ModuleEntry> = Vec::new();
    for (v, (trail, next_lead)) in arr.iter().zip(gaps) {
        items.push(ModuleEntry {
            lead: std::mem::replace(&mut lead, next_lead),
            name: v.as_str()?.to_string(),
            trail,
        });
    }
    Some(Entries {
        head: head.unwrap_or_default(),
        items,
        dangling: lead,
    })
}

fn write_entries(arr: &mut Array, entries: &Entries) {
    let mut new = Array::new();
    let mut prev_trail = entries.head.as_str();
    for e in &entries.items {
        let mut v = Value::from(e.name.as_str());
        let leads: String = e.lead.iter().map(|l| format!("  {l}\n")).collect();
        v.decor_mut().set_prefix(format!("{prev_trail}\n{leads}  "));
        new.push_formatted(v);
        prev_trail = e.trail.as_deref().unwrap_or("");
    }
    let dangling: String = entries
        .dangling
        .iter()
        .map(|l| format!("  {l}\n"))
        .collect();
    new.set_trailing(format!("{prev_trail}\n{dangling}"));
    new.set_trailing_comma(!new.is_empty());
    *new.decor_mut() = arr.decor().clone();
    *arr = new;
}

/// 追加したら true、既に有効なら false
pub fn enable_module(doc: &mut DocumentMut, name: &str) -> Result<bool> {
    if enabled_list(doc).iter().any(|m| m == name) {
        return Ok(false);
    }
    let arr = enabled_array(doc)?;
    match split_entries(arr) {
        Some(mut entries) => {
            // 末尾の宙に浮いたコメントは、直前に外した要素の注意書きなので新しい末尾要素に戻す
            entries.items.push(ModuleEntry {
                lead: std::mem::take(&mut entries.dangling),
                name: name.to_string(),
                trail: None,
            });
            write_entries(arr, &entries);
        }
        None => arr.push(name),
    }
    Ok(true)
}

/// 並びとコメントを保ったまま `old` を `new` に置き換える。`old` が無ければ false
pub fn replace_module(doc: &mut DocumentMut, old: &str, new: &str) -> Result<bool> {
    let arr = enabled_array(doc)?;
    let Some(idx) = arr.iter().position(|v| v.as_str() == Some(old)) else {
        return Ok(false);
    };
    arr.replace(idx, new);
    Ok(true)
}

/// 外したら true、元から無効なら false
pub fn disable_module(doc: &mut DocumentMut, name: &str) -> Result<bool> {
    let arr = enabled_array(doc)?;
    let Some(idx) = arr.iter().position(|v| v.as_str() == Some(name)) else {
        return Ok(false);
    };
    match split_entries(arr) {
        Some(mut entries) => {
            let removed = entries.items.remove(idx);
            // 外した要素の直前コメント(注意書き)は捨てず、次の要素の前、無ければ末尾に残す。行末コメントは要素と一緒に消える
            match entries.items.get_mut(idx) {
                Some(next) => next.lead.splice(0..0, removed.lead).for_each(drop),
                None => entries.dangling.splice(0..0, removed.lead).for_each(drop),
            }
            write_entries(arr, &entries);
        }
        None => {
            arr.remove(idx);
            arr.fmt();
        }
    }
    Ok(true)
}
