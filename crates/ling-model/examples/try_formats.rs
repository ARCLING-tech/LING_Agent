//! 用真服务试三种新格式：一句话问答 + 一次工具调用来回。
//! 用法：TRY_KEY=… cargo run -p ling-model --example try_formats -- <kind> <base_url> <model> [effort]
//! 例：DeepSeek 的 Anthropic 接口 `anthropic https://api.deepseek.com/anthropic/v1 deepseek-flash high`
use ling_model::{Client, Event, Item, Request};
use ling_store::Config;
use serde_json::json;
use tokio_util::sync::CancellationToken;

async fn ask(client: &Client, request: Request) -> anyhow::Result<(String, Vec<Item>, serde_json::Value)> {
    let mut stream = client.stream(request, CancellationToken::new());
    let mut text = String::new();
    while let Some(event) = stream.recv().await {
        match event? {
            Event::Text(t) => text.push_str(&t),
            Event::Retry(n) => { eprintln!("  （重试第 {n} 次）"); text.clear(); }
            Event::Completed { items, usage } => return Ok((text, items, usage)),
            Event::Reasoning(_) => {}
        }
    }
    anyhow::bail!("流提前结束")
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [kind, base, model] = [&args[0], &args[1], &args[2]];
    let effort = args.get(3).cloned().unwrap_or_else(|| "low".into());
    let key = std::env::var("TRY_KEY")?;
    let home = tempfile::tempdir()?;
    std::fs::write(home.path().join("key"), key)?;
    std::fs::write(home.path().join("config.toml"), format!(
        "[modules]\nchatgpt_web = false\n\n[[providers]]\nname = \"p\"\nkind = \"{kind}\"\nbase_url = \"{base}\"\nkey_file = \"key\"\n\n[models.front]\nprovider = \"p\"\nmodel = \"{model}\"\neffort = \"{effort}\"\n"))?;
    let cfg = Config::load(home.path())?;
    let client = Client::configured(&cfg, &cfg.models.front);
    let request = |input: Vec<Item>, tools: Vec<serde_json::Value>| Request {
        instructions: "你是测试助手，用中文简短回答。".into(), input, tools, model: model.clone(), effort: effort.clone(), max_output_tokens: 2048, cache_key: "try".into() };

    println!("== {kind} · {model} · effort {effort}");
    let (text, items, usage) = ask(&client, request(vec![Item::message("user", "一句话：天空为什么是蓝的？")], vec![])).await?;
    println!("[问答] {text}\n  条目 {} 条，用量 {usage}", items.len());

    let tool = json!({"type":"function","name":"get_time","description":"查现在的时间","parameters":{"type":"object","properties":{},"required":[],"additionalProperties":false}});
    let mut history = vec![Item::message("user", "先调用 get_time 查时间，再告诉我现在几点。")];
    let (_, items, _) = ask(&client, request(history.clone(), vec![tool.clone()])).await?;
    let call = items.iter().find_map(|i| match i { Item::Call { id, .. } => Some(id.clone()), _ => None });
    let kinds: Vec<String> = items.iter().map(|i| match i { Item::Call { name, .. } => format!("调用 {name}"), Item::ProviderItem { value } => value["type"].as_str().unwrap_or("?").to_string(), _ => "其他".into() }).collect();
    println!("[工具第 1 步] 条目：{kinds:?}");
    let Some(id) = call else { anyhow::bail!("模型没有调用工具") };
    history.extend(items);
    history.push(Item::ToolResult { id, content: json!("2026-12-18 15:42") });
    let (text, _, usage) = ask(&client, request(history, vec![tool])).await?;
    println!("[工具第 2 步] {text}\n  用量 {usage}");
    Ok(())
}
