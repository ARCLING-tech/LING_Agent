//! 密码库：本人的网站密码等存在 数据目录下的 secrets.json（只有本人可读写）。
//! 模型只写 {{secret:名字}}，工具执行前才换成真实值；工具结果里出现的真实值换回占位符，
//! 所以聊天记录、任务日志和模型上下文里都只有名字。支付密码和加密货币助记词不收。
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::PathBuf};

fn file() -> PathBuf {
    if let Ok(path) = std::env::var("LING_SECRETS") { return path.into(); }
    ling_store::home().unwrap_or_default().join("secrets.json")
}

pub fn load() -> BTreeMap<String, String> {
    std::fs::read_to_string(file()).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
}

fn store(all: &BTreeMap<String, String>) -> Result<()> {
    let path = file();
    if let Some(dir) = path.parent() { std::fs::create_dir_all(dir)?; }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(all)?)?;
    #[cfg(unix)]
    { use std::os::unix::fs::PermissionsExt; std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?; }
    std::fs::rename(tmp, path)?;
    Ok(())
}

fn name_ok(name: &str) -> bool {
    !name.is_empty() && name.len() <= 60 && name.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
}

/// 12～24 个小写英文单词：像钱包助记词，不收
fn looks_like_mnemonic(value: &str) -> bool {
    let words: Vec<_> = value.split_whitespace().collect();
    words.len() >= 12 && words.len() <= 24 && words.iter().all(|w| w.len() >= 3 && w.len() <= 8 && w.bytes().all(|c| c.is_ascii_lowercase()))
}

fn forbidden(name: &str, note: &str, value: &str) -> bool {
    let text = format!("{name} {note}").to_lowercase();
    looks_like_mnemonic(value) || ["支付", "付款", "pay", "助记词", "mnemonic", "seed", "钱包", "wallet"].iter().any(|k| text.contains(k))
}

pub fn save(name: &str, value: &str, note: &str) -> Result<Value> {
    ensure!(name_ok(name), "名字只能用小写英文、数字和连字符，例如 cet-password");
    ensure!(!value.is_empty() && value.chars().count() <= 500, "密码不能为空，也不能超过 500 字");
    if forbidden(name, note, value) { bail!("支付密码和加密货币助记词不存"); }
    let mut all = load();
    all.insert(name.into(), value.into());
    if !note.trim().is_empty() { all.insert(format!("{name}.note"), note.trim().into()); }
    store(&all)?;
    Ok(json!({"saved":name,"use":format!("{{{{secret:{name}}}}}")}))
}

pub fn delete(name: &str) -> Result<Value> {
    let mut all = load();
    let removed = all.remove(name).is_some();
    all.remove(&format!("{name}.note"));
    store(&all)?;
    Ok(json!({"deleted":removed}))
}

/// 只列名字和备注，不给值
pub fn list() -> Value {
    let all = load();
    let items: Vec<_> = all.keys().filter(|k| !k.ends_with(".note")).map(|k| json!({"name":k,"note":all.get(&format!("{k}.note")).cloned().unwrap_or_default()})).collect();
    json!({"secrets":items,"use":"在要填写的文字里写 {{secret:名字}}，工具执行时换成真实值"})
}

fn values() -> Vec<(String, String)> {
    let mut v: Vec<_> = load().into_iter().filter(|(k, v)| !k.ends_with(".note") && v.chars().count() >= 4).collect();
    v.sort_by(|a, b| b.1.len().cmp(&a.1.len()));
    v
}

fn fill_text(text: &str, all: &BTreeMap<String, String>) -> Result<String> {
    let mut out = String::new();
    let mut rest = text;
    while let Some(start) = rest.find("{{secret:") {
        out.push_str(&rest[..start]);
        let tail = &rest[start + 9..];
        let end = tail.find("}}").context("{{secret:名字}} 少了结尾的 }}")?;
        let name = &tail[..end];
        out.push_str(all.get(name).filter(|_| !name.ends_with(".note")).with_context(|| format!("密码库里没有 {name}，先用 secret_list 看有哪些"))?);
        rest = &tail[end + 2..];
    }
    out.push_str(rest);
    Ok(out)
}

/// 把参数里所有 {{secret:名字}} 换成真实值（只在交给工具执行的那一刻用）
pub fn fill(args: &Value) -> Result<Value> {
    if !args.to_string().contains("{{secret:") { return Ok(args.clone()); }
    let all = load();
    fn walk(v: &Value, all: &BTreeMap<String, String>) -> Result<Value> {
        Ok(match v {
            Value::String(s) => Value::String(fill_text(s, all)?),
            Value::Array(a) => Value::Array(a.iter().map(|x| walk(x, all)).collect::<Result<_>>()?),
            Value::Object(o) => Value::Object(o.iter().map(|(k, x)| Ok((k.clone(), walk(x, all)?))).collect::<Result<_>>()?),
            other => other.clone(),
        })
    }
    walk(args, &all)
}

/// 工具结果里出现的真实密码换回占位符
pub fn redact_text(text: &str) -> String {
    let mut out = text.to_owned();
    for (name, value) in values() { if out.contains(&value) { out = out.replace(&value, &format!("{{{{secret:{name}}}}}")); } }
    out
}

pub fn redact(value: Value) -> Value {
    let secrets = values();
    if secrets.is_empty() { return value; }
    fn walk(v: Value, s: &[(String, String)]) -> Value {
        match v {
            Value::String(mut t) => { for (n, x) in s { if t.contains(x.as_str()) { t = t.replace(x.as_str(), &format!("{{{{secret:{n}}}}}")); } } Value::String(t) }
            Value::Array(a) => Value::Array(a.into_iter().map(|x| walk(x, s)).collect()),
            Value::Object(o) => Value::Object(o.into_iter().map(|(k, x)| { let skip = matches!(x, Value::String(ref t) if t.starts_with("data:image/")); (k, if skip { x } else { walk(x, s) }) }).collect()),
            other => other,
        }
    }
    walk(value, &secrets)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fill_redact_and_refusals() {
        let dir = tempfile::tempdir().unwrap();
        unsafe { std::env::set_var("LING_SECRETS", dir.path().join("s.json")); }
        save("cet-password", "Abc!2345", "四六级报名网").unwrap();
        assert!(save("alipay", "123456", "").is_err());
        assert!(save("x", "abandon ability able about above absent absorb abstract absurd abuse access accident", "").is_err());
        assert!(save("Bad Name", "x", "").is_err());
        let filled = fill(&json!({"fields":[{"value":"{{secret:cet-password}}"}]})).unwrap();
        assert_eq!(filled["fields"][0]["value"], "Abc!2345");
        assert!(fill(&json!("{{secret:nope}}")).is_err());
        assert_eq!(redact(json!({"t":"填了 Abc!2345"}))["t"], "填了 {{secret:cet-password}}");
        assert!(!list().to_string().contains("Abc!2345"));
        delete("cet-password").unwrap();
        assert!(list()["secrets"].as_array().unwrap().is_empty());
    }
}
