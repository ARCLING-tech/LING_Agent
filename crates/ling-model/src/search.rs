//! 联网搜索：按设置用模型服务自带的搜索，或另配的搜索服务。
//!
//! 各家模型自带搜索的开法不一样，这里按接口格式和服务地址认出是哪一家，再按那家的写法单独发一次请求，
//! 把带来源网址的摘要交回给调用的模型。用过自带搜索的回复很多家不让续写，所以不放进正常对话里。
use crate::ModelError;
use ling_store::{Config, Kind, SearchMode};
use serde_json::{Value, json};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// 带上今天的日期：模型自己不知道今天几号，问「今天」「最新」会搜到旧网页
fn instructions() -> String {
    format!("今天是 {}。请先联网搜索再回答。问的是今天、最近、最新的事，只用这个日期附近的资料，旧资料要注明日期。只给查到的要点和对应来源的完整网址；查不到可靠资料就直说。",
        chrono::Local::now().format("%Y-%m-%d"))
}
const RESULTS: usize = 8;
const TIMEOUT: Duration = Duration::from_secs(120);

/// 一家模型服务自带搜索的开法
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Wire {
    /// OpenAI Responses 格式：tools 里放这一项
    Responses(Value),
    /// Chat Completions 格式：tools 里放一项，或请求体顶层加一个字段
    Chat { tool: Option<Value>, extra: Option<(&'static str, Value)> },
    /// Anthropic Messages 格式：tools 里放这一项
    Anthropic(Value),
    /// Gemini 原生格式：google_search
    Gemini,
}

/// 按接口格式和地址认出服务商；认不出或那家不支持就是 None
pub(crate) fn wire(kind: Kind, base: &str) -> Option<(&'static str, Wire)> {
    let host = base.to_ascii_lowercase();
    let has = |names: &[&str]| names.iter().any(|n| host.contains(n));
    let web = || json!({"type":"web_search"});
    let messages_2025 = || json!({"type":"web_search_20250305","name":"web_search"});
    if kind == Kind::Gemini { return Some(("Gemini", Wire::Gemini)); }
    if has(&["api.deepseek.com"]) {
        let tool = json!({"type":"deepseek_web_search"});
        return Some(("DeepSeek", match kind {
            Kind::ChatCompletions => Wire::Chat { tool: Some(tool), extra: None },
            Kind::OpenaiCompatible => Wire::Responses(tool),
            Kind::Anthropic => Wire::Anthropic(json!({"type":"deepseek_web_search","name":"deepseek_web_search"})),
            _ => return None,
        }));
    }
    if has(&["xiaomimimo.com"]) && matches!(kind, Kind::ChatCompletions | Kind::OpenaiCompatible) {
        return Some(("小米 MiMo", Wire::Chat { tool: Some(json!({"type":"web_search","max_keyword":3,"limit":5,"force_search":true})), extra: None }));
    }
    if has(&["bigmodel.cn", "api.z.ai"]) && matches!(kind, Kind::ChatCompletions | Kind::OpenaiCompatible) {
        return Some(("智谱 GLM", Wire::Chat { tool: Some(json!({"type":"web_search","web_search":{"enable":true,"search_engine":"search_std","search_result":true}})), extra: None }));
    }
    if has(&["dashscope"]) {
        return Some(("通义千问", match kind {
            Kind::OpenaiCompatible => Wire::Responses(web()),
            Kind::ChatCompletions => Wire::Chat { tool: None, extra: Some(("enable_search", json!(true))) },
            _ => return None,
        }));
    }
    if has(&["volces.com"]) {
        return Some(("豆包", match kind {
            Kind::OpenaiCompatible => Wire::Responses(web()),
            Kind::ChatCompletions => Wire::Chat { tool: None, extra: Some(("web_search_options", json!({}))) },
            Kind::Anthropic => Wire::Anthropic(messages_2025()),
            _ => return None,
        }));
    }
    if has(&["minimaxi.com", "minimax.cn", "minimax.io"]) {
        return Some(("MiniMax", match kind {
            Kind::Anthropic => Wire::Anthropic(messages_2025()),
            Kind::OpenaiCompatible => Wire::Responses(web()),
            _ => return None,
        }));
    }
    if has(&["api.x.ai"]) && kind == Kind::OpenaiCompatible { return Some(("Grok", Wire::Responses(web()))); }
    if has(&["api.openai.com"]) && kind == Kind::OpenaiCompatible { return Some(("OpenAI", Wire::Responses(web()))); }
    if has(&["anthropic.com"]) && kind == Kind::Anthropic {
        return Some(("Claude", Wire::Anthropic(json!({"type":"web_search_20260318","name":"web_search","max_uses":5}))));
    }
    None
}

/// 这家模型服务自带搜索时返回服务商名字（引导页显示用）
pub fn builtin_search(kind: Kind, base: &str) -> Option<&'static str> { wire(kind, base).map(|(name, _)| name) }

#[derive(Clone, Debug)]
pub(crate) enum Plan {
    Model { base: String, key: String, model: String, wire: Wire },
    Service { id: String, key: String },
}
impl Plan {
    pub(crate) fn from_config(config: &Config) -> Option<Self> {
        match config.search.mode {
            SearchMode::Off => None,
            SearchMode::Service => Some(Self::Service { id: config.search.service.clone(), key: config.search.key().to_owned() }),
            SearchMode::Model => {
                // 先用子模型那家，不支持再看主模型那家
                for role in [&config.models.worker, &config.models.front] {
                    let Some(b) = config.backend(role) else { continue };
                    if b.web() || role.model.trim().is_empty() { continue; }
                    let Some((name, wire)) = wire(b.kind, &b.base_url) else { continue };
                    let model = match b.search_model() {
                        Some(m) => m.to_owned(),
                        // DeepSeek 的自带搜索只有 deepseek-flash 支持
                        None if name == "DeepSeek" => "deepseek-flash".into(),
                        None => role.model.trim().into(),
                    };
                    return Some(Self::Model { base: b.base_url.trim_end_matches('/').into(), key: b.key().into(), model, wire });
                }
                // 旧配置：某家写了 search = "模型名"，按它的接口格式用通用写法
                config.backends().into_iter().filter(|b| !b.web()).find_map(|b| {
                    let model = b.search_model()?.to_owned();
                    let wire = match b.kind {
                        Kind::OpenaiCompatible => Wire::Responses(json!({"type":"web_search"})),
                        Kind::Anthropic => Wire::Anthropic(json!({"type":"web_search_20260318","name":"web_search","max_uses":5})),
                        Kind::Gemini => Wire::Gemini,
                        _ => return None,
                    };
                    Some(Self::Model { base: b.base_url.trim_end_matches('/').into(), key: b.key().into(), model, wire })
                })
            }
        }
    }
}

/// 搜一次，返回带来源网址的文字
pub(crate) async fn run(http: &reqwest::Client, plan: &Plan, query: &str, cancel: CancellationToken) -> Result<String, ModelError> {
    let work = async {
        match plan {
            Plan::Model { base, key, model, wire } => ask_model(http, base, key, model, wire, query).await,
            Plan::Service { id, key } => ask_service(http, id, key, query).await,
        }
    };
    tokio::select! {
        _ = cancel.cancelled() => Err(ModelError::Cancelled),
        r = tokio::time::timeout(TIMEOUT, work) => r.unwrap_or(Err(ModelError::Failed("搜索两分钟没有回应".into()))),
    }
}

/// 另配的搜索服务能不能用（引导页填完密钥试一次）
pub async fn try_service(id: &str, key: &str) -> Result<(), String> {
    let http = reqwest::Client::builder().connect_timeout(Duration::from_secs(20)).build().map_err(|e| e.to_string())?;
    let plan = Plan::Service { id: id.into(), key: key.trim().into() };
    run(&http, &plan, "今天的新闻", CancellationToken::new()).await.map(|_| ()).map_err(|e| e.to_string())
}

async fn send(request: reqwest::RequestBuilder) -> Result<Value, ModelError> {
    let response = request.send().await.map_err(|_| ModelError::Transient)?;
    let status = response.status().as_u16();
    let body: Value = response.json().await.unwrap_or(Value::Null);
    match status {
        200..=299 => Ok(body),
        401 | 403 => Err(ModelError::Failed("搜索被拒绝：密钥不对，或这个账号没有开通联网搜索".into())),
        402 => Err(ModelError::Failed("搜索服务的账户余额不够".into())),
        429 => Err(ModelError::Failed("搜索太频繁或额度用完了，稍后再试".into())),
        500.. => Err(ModelError::Transient),
        _ => Err(crate::api_error(&body)),
    }
}

pub(crate) fn model_request(base: &str, model: &str, wire: &Wire, query: &str) -> (String, Value) {
    let instructions = instructions();
    match wire {
        Wire::Responses(tool) => (format!("{base}/responses"), json!({
            "model":model, "instructions":instructions, "input":[{"role":"user","content":query}], "tools":[tool], "stream":false,
        })),
        Wire::Chat { tool, extra } => {
            let mut body = json!({"model":model, "messages":[{"role":"system","content":instructions},{"role":"user","content":query}], "stream":false});
            if let Some(tool) = tool { body["tools"] = json!([tool]); }
            if let Some((k, v)) = extra { body[*k] = v.clone(); }
            (format!("{base}/chat/completions"), body)
        }
        Wire::Anthropic(tool) => (format!("{base}/messages"), json!({
            "model":model, "max_tokens":4096, "system":instructions, "messages":[{"role":"user","content":query}], "tools":[tool],
        })),
        Wire::Gemini => (format!("{base}/models/{model}:generateContent"), json!({
            "systemInstruction":{"parts":[{"text":instructions}]}, "contents":[{"role":"user","parts":[{"text":query}]}], "tools":[{"google_search":{}}],
        })),
    }
}

async fn ask_model(http: &reqwest::Client, base: &str, key: &str, model: &str, wire: &Wire, query: &str) -> Result<String, ModelError> {
    let (url, mut body) = model_request(base, model, wire, query);
    let auth = |r: reqwest::RequestBuilder| match wire {
        Wire::Anthropic(_) => r.header("x-api-key", key).header("anthropic-version", crate::formats::ANTHROPIC_VERSION),
        Wire::Gemini => r.header("x-goog-api-key", key),
        // 小米 MiMo 的文档用 api-key 头，同时带上通用的 Bearer
        _ => r.bearer_auth(key).header("api-key", key),
    };
    let mut reply = send(auth(http.post(&url)).json(&body)).await?;
    // Anthropic 格式搜得久了会先停一下（pause_turn），把已有内容接上再发，最多三次
    if matches!(wire, Wire::Anthropic(_)) {
        for _ in 0..3 {
            if reply["stop_reason"] != "pause_turn" { break; }
            if let Some(messages) = body["messages"].as_array_mut() { messages.push(json!({"role":"assistant","content":reply["content"].clone()})); }
            reply = send(auth(http.post(&url)).json(&body)).await?;
        }
    }
    let (text, sources, searched) = parse_model(wire, &reply);
    if searched == Some(false) { return Err(ModelError::Failed("模型这次没有真正联网搜索，换个说法再试".into())); }
    if text.trim().is_empty() { return Err(ModelError::Failed("搜索没有返回内容".into())); }
    Ok(with_sources(text, &sources))
}

/// 从各家回复里取出回答文字、来源（标题, 网址）、是否确实搜了（看不出来就是 None）
pub(crate) fn parse_model(wire: &Wire, v: &Value) -> (String, Vec<(String, String)>, Option<bool>) {
    let mut sources = Vec::new();
    let mut cite = |a: &Value| {
        let c = if a["url_citation"].is_object() { &a["url_citation"] } else { a };
        if let Some(url) = c["url"].as_str().or_else(|| c["link"].as_str()).or_else(|| c["uri"].as_str()) {
            sources.push((c["title"].as_str().unwrap_or_default().to_owned(), url.to_owned()));
        }
    };
    let list = |v: &Value| v.as_array().cloned().unwrap_or_default();
    match wire {
        Wire::Responses(_) => {
            let mut text = String::new();
            let mut searched = false;
            for item in list(&v["output"]) {
                if item["type"].as_str().is_some_and(|t| t.contains("search")) { searched = true; }
                // 只取回答，不要思考过程
                if item["type"].as_str().is_some_and(|t| t != "message") { continue; }
                for part in list(&item["content"]) {
                    if let Some(t) = part["text"].as_str() { text.push_str(t); }
                    for a in list(&part["annotations"]) { cite(&a); }
                }
            }
            if text.is_empty() { text = v["output_text"].as_str().unwrap_or_default().into(); }
            let deepseek = v["usage"]["server_tool_use"]["tool_search"].as_u64();
            (text, sources, Some(searched || deepseek.is_some_and(|n| n > 0)).filter(|s| *s || deepseek.is_some()))
        }
        Wire::Chat { .. } => {
            let message = &v["choices"][0]["message"];
            for a in list(&message["annotations"]) { cite(&a); }
            for a in list(&v["web_search"]) { cite(&a); }
            let searched = v["usage"]["server_tool_use"]["tool_search"].as_u64().map(|n| n > 0);
            (message["content"].as_str().unwrap_or_default().into(), sources, searched)
        }
        Wire::Anthropic(_) => {
            let mut text = String::new();
            let mut searched = false;
            for block in list(&v["content"]) {
                match block["type"].as_str().unwrap_or_default() {
                    "text" => { text.push_str(block["text"].as_str().unwrap_or_default()); for a in list(&block["citations"]) { cite(&a); } }
                    "server_tool_use" => searched = true,
                    t if t.ends_with("_tool_result") => { searched = true; for r in list(&block["content"]) { cite(&r); } }
                    _ => {}
                }
            }
            (text, sources, Some(searched))
        }
        Wire::Gemini => {
            let candidate = &v["candidates"][0];
            let text = list(&candidate["content"]["parts"]).iter().filter_map(|p| p["text"].as_str()).collect::<String>();
            let grounding = &candidate["groundingMetadata"];
            for c in list(&grounding["groundingChunks"]) { cite(&c["web"]); }
            (text, sources, Some(grounding.is_object()))
        }
    }
}

/// 回答里没写网址时，把来源列在后面（去重，最多八条）
fn with_sources(text: String, sources: &[(String, String)]) -> String {
    let mut seen = Vec::new();
    let mut lines = Vec::new();
    for (title, url) in sources {
        if seen.contains(url) || text.contains(url.as_str()) || lines.len() >= RESULTS { continue; }
        seen.push(url.clone());
        lines.push(if title.trim().is_empty() { format!("- {url}") } else { format!("- {} {url}", title.trim()) });
    }
    if lines.is_empty() { text } else { format!("{}\n\n来源：\n{}", text.trim_end(), lines.join("\n")) }
}

pub(crate) fn service_request(id: &str, query: &str) -> Option<(reqwest::Method, String, Option<Value>)> {
    Some(match id {
        "bocha" => (reqwest::Method::POST, "https://api.bochaai.com/v1/web-search".into(), Some(json!({"query":query,"summary":true,"count":RESULTS}))),
        "tavily" => (reqwest::Method::POST, "https://api.tavily.com/search".into(), Some(json!({"query":query,"max_results":RESULTS,"include_answer":"basic"}))),
        "brave" => (reqwest::Method::GET, "https://api.search.brave.com/res/v1/web/search".into(), None),
        "deepseek" => (reqwest::Method::POST, "https://api.deepseek.com/v1/tools/search".into(), Some(json!({"query":query,"count":RESULTS}))),
        _ => return None,
    })
}

async fn ask_service(http: &reqwest::Client, id: &str, key: &str, query: &str) -> Result<String, ModelError> {
    let (method, url, body) = service_request(id, query).ok_or_else(|| ModelError::Failed(format!("不认识的搜索服务 {id}")))?;
    let mut request = http.request(method, &url);
    request = match id {
        "brave" => request.header("X-Subscription-Token", key).header("Accept", "application/json").query(&[("q", query), ("count", &RESULTS.to_string())]),
        _ => request.bearer_auth(key),
    };
    if let Some(body) = body { request = request.json(&body); }
    let reply = send(request).await?;
    let text = format_service(id, &reply);
    if text.trim().is_empty() { return Err(ModelError::Failed("搜索没有找到结果".into())); }
    Ok(text)
}

/// 把搜索服务的结构化结果写成编号列表：标题（日期）、摘要、网址
pub(crate) fn format_service(id: &str, v: &Value) -> String {
    let pick = |r: &Value, keys: &[&str]| keys.iter().find_map(|k| r[*k].as_str().filter(|s| !s.trim().is_empty())).unwrap_or_default().to_owned();
    let (head, results, title, summary, date): (String, Vec<Value>, &[&str], &[&str], &[&str]) = match id {
        "bocha" => {
            let pages = if v["data"].is_object() { &v["data"]["webPages"]["value"] } else { &v["webPages"]["value"] };
            (String::new(), pages.as_array().cloned().unwrap_or_default(), &["name", "title"], &["summary", "snippet"], &["datePublished", "dateLastCrawled"])
        }
        "tavily" => (v["answer"].as_str().unwrap_or_default().to_owned(), v["results"].as_array().cloned().unwrap_or_default(), &["title"], &["content"], &["published_date"]),
        "brave" => (String::new(), v["web"]["results"].as_array().cloned().unwrap_or_default(), &["title"], &["description"], &["age", "page_age"]),
        _ => (String::new(), v["results"].as_array().cloned().unwrap_or_default(), &["title"], &["summary", "snippet", "content"], &["date"]),
    };
    let mut out = Vec::new();
    if !head.trim().is_empty() { out.push(format!("概要：{}", head.trim())); }
    for (i, r) in results.iter().take(RESULTS).enumerate() {
        let url = pick(r, &["url", "link"]);
        if url.is_empty() { continue; }
        let mut s: String = pick(r, summary).split_whitespace().collect::<Vec<_>>().join(" ");
        if s.chars().count() > 300 { s = s.chars().take(300).collect::<String>() + "…"; }
        let d = pick(r, date);
        out.push(format!("{}. {}{}\n   {}\n   {}", i + 1, pick(r, title), if d.is_empty() { String::new() } else { format!("（{d}）") }, s, url));
    }
    if out.len() == usize::from(!head.trim().is_empty()) { return String::new(); }
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_vendors_by_address_and_format() {
        let name = |k, b| builtin_search(k, b);
        assert_eq!(name(Kind::OpenaiCompatible, "https://api.deepseek.com"), Some("DeepSeek"));
        assert_eq!(name(Kind::ChatCompletions, "https://api.deepseek.com/v1"), Some("DeepSeek"));
        assert_eq!(name(Kind::ChatCompletions, "https://api.xiaomimimo.com/v1"), Some("小米 MiMo"));
        assert_eq!(name(Kind::ChatCompletions, "https://open.bigmodel.cn/api/paas/v4"), Some("智谱 GLM"));
        assert_eq!(name(Kind::ChatCompletions, "https://dashscope.aliyuncs.com/compatible-mode/v1"), Some("通义千问"));
        assert_eq!(name(Kind::Anthropic, "https://api.minimaxi.com/anthropic/v1"), Some("MiniMax"));
        assert_eq!(name(Kind::Gemini, "https://generativelanguage.googleapis.com/v1beta"), Some("Gemini"));
        assert_eq!(name(Kind::Anthropic, "https://api.anthropic.com/v1"), Some("Claude"));
        // MiniMax 的 Chat Completions、Kimi、本机模型不支持
        assert_eq!(name(Kind::ChatCompletions, "https://api.minimaxi.com/v1"), None);
        assert_eq!(name(Kind::ChatCompletions, "https://api.moonshot.cn/v1"), None);
        assert_eq!(name(Kind::ChatCompletions, "http://127.0.0.1:11434/v1"), None);
    }

    #[test]
    fn request_bodies_follow_each_vendor() {
        let (_, deepseek) = wire(Kind::OpenaiCompatible, "https://api.deepseek.com").unwrap();
        let (url, body) = model_request("https://api.deepseek.com", "deepseek-flash", &deepseek, "杭州天气");
        assert_eq!(url, "https://api.deepseek.com/responses");
        assert_eq!(body["tools"][0]["type"], "deepseek_web_search");
        let (_, qwen) = wire(Kind::ChatCompletions, "https://dashscope.aliyuncs.com/compatible-mode/v1").unwrap();
        let (url, body) = model_request("https://dashscope.aliyuncs.com/compatible-mode/v1", "qwen-plus", &qwen, "q");
        assert!(url.ends_with("/chat/completions"));
        assert_eq!(body["enable_search"], true);
        assert!(body["tools"].is_null());
        let (_, glm) = wire(Kind::ChatCompletions, "https://open.bigmodel.cn/api/paas/v4").unwrap();
        assert_eq!(model_request("b", "m", &glm, "q").1["tools"][0]["web_search"]["search_engine"], "search_std");
        let (url, body) = model_request("https://g/v1beta", "gemini-x", &Wire::Gemini, "q");
        assert_eq!(url, "https://g/v1beta/models/gemini-x:generateContent");
        assert!(body["tools"][0]["google_search"].is_object());
    }

    #[test]
    fn parses_answers_and_sources() {
        let chat = json!({"choices":[{"message":{"content":"今天多云。","annotations":[{"type":"url_citation","url":"https://a.example/1","title":"天气网"}]}}],"usage":{"server_tool_use":{"tool_search":2}}});
        let wire = Wire::Chat { tool: None, extra: None };
        let (text, sources, searched) = parse_model(&wire, &chat);
        assert_eq!((text.as_str(), searched), ("今天多云。", Some(true)));
        assert_eq!(with_sources(text, &sources), "今天多云。\n\n来源：\n- 天气网 https://a.example/1");
        let none = json!({"choices":[{"message":{"content":"x"}}],"usage":{"server_tool_use":{"tool_search":0}}});
        assert_eq!(parse_model(&wire, &none).2, Some(false));
        let responses = json!({"output":[{"type":"reasoning","content":[{"type":"reasoning_text","text":"先想想"}]},{"type":"web_search_call"},{"type":"message","content":[{"type":"output_text","text":"答案","annotations":[{"type":"url_citation","url":"https://b.example","title":"B"}]}]}]});
        let (text, sources, searched) = parse_model(&Wire::Responses(json!({})), &responses);
        assert_eq!((text.as_str(), sources.len(), searched), ("答案", 1, Some(true)));
        let anthropic = json!({"content":[{"type":"server_tool_use"},{"type":"web_search_tool_result","content":[{"url":"https://c.example","title":"C"}]},{"type":"text","text":"结果"}]});
        let (text, sources, searched) = parse_model(&Wire::Anthropic(json!({})), &anthropic);
        assert_eq!((text.as_str(), sources[0].1.as_str(), searched), ("结果", "https://c.example", Some(true)));
        let gemini = json!({"candidates":[{"content":{"parts":[{"text":"晴"}]},"groundingMetadata":{"groundingChunks":[{"web":{"uri":"https://d.example","title":"D"}}]}}]});
        assert_eq!(parse_model(&Wire::Gemini, &gemini).1[0].1, "https://d.example");
    }

    #[test]
    fn formats_search_service_results() {
        let bocha = json!({"code":200,"data":{"webPages":{"value":[{"name":"标题","url":"https://e.example","summary":"摘要  文字","datePublished":"2026-12-20"}]}}});
        assert_eq!(format_service("bocha", &bocha), "1. 标题（2026-12-20）\n   摘要 文字\n   https://e.example");
        let tavily = json!({"answer":"一句话","results":[{"title":"T","url":"https://f.example","content":"c"}]});
        assert!(format_service("tavily", &tavily).starts_with("概要：一句话\n1. T"));
        let brave = json!({"web":{"results":[{"title":"B","url":"https://g.example","description":"d"}]}});
        assert!(format_service("brave", &brave).contains("https://g.example"));
        assert_eq!(format_service("deepseek", &json!({"results":[]})), "");
        assert!(service_request("unknown", "q").is_none());
    }

    #[test]
    fn plan_prefers_worker_then_front_and_respects_mode() {
        use ling_store::{Backend, Model};
        let mut config = Config::default();
        let mut local = Backend::new("local", Kind::ChatCompletions, "http://127.0.0.1:11434/v1".into());
        local.api_key = "x".into();
        let mut deepseek = Backend::new("ds", Kind::OpenaiCompatible, "https://api.deepseek.com".into());
        deepseek.api_key = "k".into();
        config.providers = vec![local, deepseek];
        config.models.front = Model { provider: Some("ds".into()), model: "deepseek-pro".into(), effort: String::new() };
        config.models.worker = Model { provider: Some("local".into()), model: "qwen".into(), effort: String::new() };
        match Plan::from_config(&config) {
            Some(Plan::Model { model, base, .. }) => assert_eq!((model.as_str(), base.as_str()), ("deepseek-flash", "https://api.deepseek.com")),
            other => panic!("应当用主模型那家的搜索：{other:?}"),
        }
        config.search.mode = SearchMode::Off;
        assert!(Plan::from_config(&config).is_none());
        config.models.front.provider = Some("local".into());
        config.search.mode = SearchMode::Model;
        assert!(Plan::from_config(&config).is_none());
    }

    /// 真实联网试一次：DEEPSEEK_API_KEY=… cargo test -p ling-model live_deepseek -- --ignored --nocapture
    #[tokio::test]
    #[ignore]
    async fn live_deepseek() {
        let key = std::env::var("DEEPSEEK_API_KEY").expect("需要 DEEPSEEK_API_KEY");
        let http = reqwest::Client::new();
        let (_, wire) = wire(Kind::OpenaiCompatible, "https://api.deepseek.com").unwrap();
        let plan = Plan::Model { base: "https://api.deepseek.com".into(), key: key.clone(), model: "deepseek-flash".into(), wire };
        println!("== 模型自带 ==\n{}", run(&http, &plan, "今天杭州天气怎么样", CancellationToken::new()).await.unwrap());
        let plan = Plan::Service { id: "deepseek".into(), key };
        println!("== 搜索接口 ==\n{}", run(&http, &plan, "杭州 天气 预报", CancellationToken::new()).await.unwrap());
    }
}
