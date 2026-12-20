#[cfg(feature="chatgpt-web")]
pub mod chatgpt;
#[cfg(feature="chatgpt-web")]
mod ws;
mod formats;
use eventsource_stream::Eventsource;
use futures_util::{Stream, StreamExt};
#[cfg(feature="chatgpt-web")]
use futures_util::SinkExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// GPT 返回的条目带上这个标记存进历史：推理条目（加密内容）只能还给产生它的那家，换家时去掉
const ORIGIN: &str = "ling_origin";
use ling_store::{Backend, Config, Kind, Model};

pub fn role_window(config: &Config, role: &Model) -> usize {
    let cap = config.models.context_window;
    match config.backend(role) {
        Some(p) if p.context_window.is_some() => cap.min(p.context_window.unwrap()),
        _ => cap,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Item {
    Message { role: String, text: String },
    TaskImages { text: String, images: Vec<String> },
    Notification { text: String },
    Call { id: String, name: String, arguments: String },
    ToolResult { id: String, content: Value },
    ProviderItem { value: Value },
}
impl Item {
    pub fn message(role: &str, text: impl Into<String>) -> Self { Self::Message { role: role.into(), text: text.into() } }
    #[cfg(test)]
    fn wire(&self) -> Value { self.wire_for(false).expect("测试条目都能发") }
    /// 发给哪家就按哪家的规矩写；None = 这条不能发给这家（别家的推理条目）
    fn wire_for(&self, gpt: bool) -> Option<Value> {
        Some(match self {
            // GPT 不收 system 角色的输入条目，按 Codex 的做法写成 developer
            Self::Message { role, text } => json!({"role":if gpt && role == "system" {"developer"} else {role},"content":text}),
            Self::TaskImages { text, images } => {
                let mut content = vec![json!({"type":"input_text","text":text})];
                content.extend(images.iter().map(|url| json!({"type":"input_image","image_url":url})));
                json!({"role":"user","content":content})
            }
            // DeepSeek 以 user 条目划分推理回合，主动提醒也必须建立新回合。
            Self::Notification { text } => json!({"role":"user","content":format!("[系统通知]\n{text}")}),
            Self::Call { id, name, arguments } => json!({"type":"function_call","call_id":id,"name":name,"arguments":arguments}),
            // output 只能是字符串或内容数组；DeepSeek 收到对象会当成这个调用没有结果，整个请求被拒
            Self::ToolResult { id, content } => {
                let output = if content.is_string() || content.is_array() { content.clone() } else { Value::String(content.to_string()) };
                json!({"type":"function_call_output","call_id":id,"output":output})
            }
            Self::ProviderItem { value } => {
                let mut value = value.clone();
                // Chat Completions、Claude、Gemini 产生的：只有普通回答能发给 Responses，各家自己的条目（思考块、签名）不发
                if formats::foreign(value[ORIGIN].as_str().unwrap_or_default()) {
                    if value["type"] != "message" { return None; }
                    if let Some(o) = value.as_object_mut() { o.remove(ORIGIN); o.remove("id"); }
                    return Some(value);
                }
                let from_gpt = value[ORIGIN] == "chatgpt";
                if value["type"] == "reasoning" && from_gpt != gpt { return None; }
                if let Some(o) = value.as_object_mut() { o.remove(ORIGIN); if from_gpt != gpt { o.remove("id"); } }
                value
            }
        })
    }
    fn from_wire(v: Value) -> Self {
        if v["type"] == "function_call" {
            Self::Call { id: v["call_id"].as_str().unwrap_or_default().into(), name: v["name"].as_str().unwrap_or_default().into(), arguments: v["arguments"].as_str().unwrap_or("{}").into() }
        } else { Self::ProviderItem { value: v } }
    }
}
#[derive(Clone)]
pub struct Request {
    pub instructions: String, pub input: Vec<Item>, pub tools: Vec<Value>, pub model: String,
    pub effort: String, pub max_output_tokens: usize, pub cache_key: String,
}
#[derive(Debug)]
pub enum Event {
    Text(String), Reasoning(String), Retry(u32),
    Completed { items: Vec<Item>, usage: Value },
}
#[derive(Debug, thiserror::Error)]
pub enum ModelError {
    #[error("上下文过长")]
    ContextLength,
    #[error("请求已被打断")]
    Cancelled,
    #[error("{0}")]
    Failed(String),
    #[error("网络暂时不可用")]
    Transient,
}
fn api_error(value: &Value) -> ModelError {
    let text = value.to_string().to_lowercase();
    if ["context_length", "context window", "maximum context", "too many tokens", "prompt is too long", "exceeds the maximum number of tokens"].iter().any(|k| text.contains(k)) { ModelError::ContextLength }
    else {
        // 把服务给的原因带上（截短），不然出了问题看不出是哪里错
        let detail = value["error"]["message"].as_str().or_else(|| value["message"].as_str()).or_else(|| value["detail"].as_str()).map(str::to_string).unwrap_or_else(|| value.to_string());
        ModelError::Failed(format!("模型服务拒绝了请求（{}），请检查模型配置和账户状态", detail.chars().take(200).collect::<String>()))
    }
}
/// 由缓存键算出固定的 UUID 样式会话号（同一个键永远一样）
#[cfg(feature="chatgpt-web")]
fn session_id(key: &str) -> String {
    use sha2::Digest;
    let h: String = sha2::Sha256::digest(key.as_bytes()).iter().take(16).map(|b| format!("{b:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32])
}

#[derive(Clone, Copy, PartialEq)]
enum Route { Auto, Gpt, Api }

#[derive(Clone)]
pub struct Client {
    providers: Arc<Vec<Backend>>,
    web_role: Option<bool>,
    fallback: Option<(Backend, Model)>,
    /// base、key 这家的接口格式（Responses / Chat Completions / Anthropic / Gemini）
    kind: Kind,
    http: reqwest::Client, base: String, key: String, #[cfg(feature="chatgpt-web")] gpt: Option<Arc<chatgpt::ChatGpt>>, #[cfg(feature="chatgpt-web")] ws: Option<Arc<tokio::sync::Mutex<ws::Session>>> }
/// 模型回的事件，HTTP（SSE）和长连接共用一套处理
type Events<'a> = std::pin::Pin<Box<dyn Stream<Item = Result<Value, ModelError>> + Send + 'a>>;
impl Client {
    #[cfg(not(feature="chatgpt-web"))]
    pub fn with_long_connection(self) -> Self { self }
    pub fn new(base: &str, key: &str) -> Self {
        Self { providers: Arc::new(Config::default().backends()), web_role: None, fallback: None, kind: Kind::OpenaiCompatible,
            http: reqwest::Client::builder().connect_timeout(Duration::from_secs(20)).build().expect("HTTP 客户端可创建"), base: base.trim_end_matches('/').into(), key: key.into(), #[cfg(feature="chatgpt-web")] gpt: chatgpt::global(), #[cfg(feature="chatgpt-web")] ws: None }
    }
    pub fn configured(config: &Config, role: &Model) -> Self {
        let providers = config.backends();
        let selected = config.backend(role);
        let mut client = Self::new("", "");
        if let Some(provider) = &selected {
            client = client.for_api(provider);
        }
        client.web_role = Some(selected.as_ref().is_some_and(Backend::web));
        client.fallback = config.models.fallback.as_ref().and_then(|model| {
            let backend = config.backend(model)?;
            if selected.as_ref().is_some_and(|current| current.name == backend.name) && model.model == role.model {
                return None;
            }
            Some((backend, model.clone()))
        });
        #[cfg(feature="chatgpt-web")]
        if !config.modules.web() { client.gpt = None; }
        client.providers = Arc::new(providers);
        client
    }

    pub fn can_image(&self) -> bool { self.providers.iter().any(|p|p.image_model().is_some()) }
    pub fn can_search(&self) -> bool { self.providers.iter().any(|p|p.search_model().is_some()) }

    fn for_api(&self, p: &Backend) -> Self {
        let mut api = self.clone();
        api.base = p.base_url.trim_end_matches('/').into();
        api.key = p.key().into();
        api.kind = p.kind;
        api
    }
    /// 按这家的格式加鉴权头
    fn authed(&self, request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match self.kind {
            Kind::Anthropic => request.header("x-api-key", &self.key).header("anthropic-version", formats::ANTHROPIC_VERSION),
            Kind::Gemini => request.header("x-goog-api-key", &self.key),
            _ => request.bearer_auth(&self.key),
        }
    }
    /// 不是 Responses 格式的那三种
    fn translated(&self, gpt: bool) -> bool { !gpt && matches!(self.kind, Kind::ChatCompletions | Kind::Anthropic | Kind::Gemini) }

    /// 子 Agent 用：GPT 请求走一条一直开着的长连接，只发增量（见 ws.rs）。每个子任务各自一份，任务结束随 Client 一起关掉
    #[cfg(feature="chatgpt-web")]
    pub fn with_long_connection(mut self) -> Self { self.ws = Some(Default::default()); self }
    /// 长连接统计：（只发增量的步数，整段发的步数，是否已改用普通请求）；没开长连接是 None
    #[cfg(feature="chatgpt-web")]
    pub async fn long_connection_stats(&self) -> Option<(u32, u32, bool)> {
        let s = self.ws.as_ref()?.lock().await;
        Some((s.incremental, s.full, s.disabled))
    }
    pub async fn validate_key(&self) -> Result<(), ModelError> {
        let response = self.authed(self.http.get(format!("{}/models", self.base))).timeout(Duration::from_secs(30)).send().await.map_err(|_| ModelError::Transient)?;
        if response.status().is_success() { Ok(()) } else { Err(ModelError::Failed(format!("API Key 验证失败（HTTP {}）", response.status().as_u16()))) }
    }
    pub fn redact(&self, text: &str) -> String { std::iter::once(self.key.as_str()).chain(self.providers.iter().map(Backend::key))
        .filter(|k| !k.is_empty()).fold(text.to_owned(), |s,key| s.replace(key, "[密钥已隐藏]")) }
    pub fn sanitize<T: Serialize + for<'de> Deserialize<'de>>(&self, value: &T) -> T {
        serde_json::from_str(&self.redact(&serde_json::to_string(value).expect("输入可序列化"))).expect("隐藏密钥后仍为 JSON")
    }
    /// 使用角色配置中的提供方。可在请求失败时改用显式配置的备用模型。
    pub fn stream(&self, request: Request, cancel: CancellationToken) -> mpsc::Receiver<Result<Event, ModelError>> {
        self.stream_on(request, cancel, Route::Auto)
    }

    fn stream_on(&self, mut request: Request, cancel: CancellationToken, route: Route) -> mpsc::Receiver<Result<Event, ModelError>> {
        let (tx, rx) = mpsc::channel(256);
        let client = self.clone();
        tokio::spawn(async move {
            let web = route == Route::Gpt || (route == Route::Auto && client.web_role.unwrap_or(false));
            let mut emitted = false;
            let Err(error) = client.run_route(&request, web, &tx, &cancel, &mut emitted).await else { return };
            if route == Route::Auto
                && !matches!(error, ModelError::Cancelled | ModelError::ContextLength)
                && let Some((backend, role)) = &client.fallback
            {
                if emitted && tx.send(Ok(Event::Retry(1))).await.is_err() { return; }
                request.model = role.model.clone();
                request.effort = role.effort.clone();
                request.tools.retain(|t| t["type"] == "function" || t["type"].is_null());
                let mut emitted = false;
                if let Err(error) = client.for_api(backend).run_route(&request, backend.web(), &tx, &cancel, &mut emitted).await {
                    let _ = tx.send(Err(error)).await;
                }
            } else {
                let _ = tx.send(Err(error)).await;
            }
        });
        rx
    }

    async fn run_route(&self, request: &Request, web: bool, tx: &mpsc::Sender<Result<Event, ModelError>>, cancel: &CancellationToken, emitted: &mut bool) -> Result<(), ModelError> {
        if !web {
            if self.base.is_empty() || request.model.trim().is_empty() {
                return Err(ModelError::Failed("请配置 API 地址和模型，或运行 ling init".into()));
            }
            return self.run(request, false, tx, cancel, 5, emitted).await;
        }
        #[cfg(not(feature="chatgpt-web"))]
        return Err(ModelError::Failed("未编译网页通道".into()));
        #[cfg(feature="chatgpt-web")]
        {
            let Some(web) = &self.gpt else { return Err(ModelError::Failed("没有登录 ChatGPT".into())) };
            if web.is_down() { return Err(ModelError::Failed("ChatGPT 网页通道暂不可用".into())); }
            let result = self.run(request, true, tx, cancel, 2, emitted).await;
            if matches!(result, Err(ModelError::Transient)) { web.mark_down(5, "连续连不上"); }
            result
        }
    }
    /// 同一家重试：网络断、429、5xx 按指数退避，最多 retries 次
    async fn run(&self, request: &Request, gpt: bool, tx: &mpsc::Sender<Result<Event, ModelError>>, cancel: &CancellationToken, retries: u32, emitted: &mut bool) -> Result<(), ModelError> {
        for attempt in 0..=retries {
            let result = tokio::select! {
                _ = cancel.cancelled() => Err(ModelError::Cancelled),
                result = self.attempt(request, gpt, tx, emitted) => result,
            };
            match result {
                Err(ModelError::Transient) if attempt < retries => {
                    if *emitted || !gpt { if tx.send(Ok(Event::Retry(attempt + 1))).await.is_err() { return Err(ModelError::Cancelled); } }
                    *emitted = false;
                    tokio::select! { _ = cancel.cancelled() => return Err(ModelError::Cancelled), _ = tokio::time::sleep(Duration::from_secs(1 << attempt)) => {} }
                }
                other => return other,
            }
        }
        Err(ModelError::Transient)
    }
    /// 请求内容：除 input 以外的设置，和 input 条目分开给（长连接要比对设置、只发新增条目）
    fn body_parts(&self, request: &Request, gpt: bool) -> (Value, Vec<Value>) {
        let input: Vec<Value> = request.input.iter().filter_map(|item| item.wire_for(gpt)).collect();
        let mut body = json!({"model":request.model,"instructions":request.instructions,"tools":request.tools,"reasoning":{"effort":request.effort},"stream":true,"store":false,"parallel_tool_calls":true,"prompt_cache_key":request.cache_key,"include":["reasoning.encrypted_content"]});
        if !gpt { body["max_output_tokens"] = json!(request.max_output_tokens); }
        else {
            body["tool_choice"] = json!("auto");
            #[cfg(feature="chatgpt-web")]
            if self.gpt.as_ref().is_some_and(|g| g.fast.iter().any(|m| m == &request.model)) { body["service_tier"] = json!("priority"); }
        }
        (body, input)
    }
    async fn send(&self, request: &Request, gpt: bool) -> Result<reqwest::Response, ModelError> {
        if self.translated(gpt) {
            let (url, body) = formats::request(self.kind, &self.base, request);
            return self.authed(self.http.post(url)).json(&body).send().await.map_err(|_| ModelError::Transient);
        }
        let (mut body, input) = self.body_parts(request, gpt);
        body["input"] = json!(input);
        if !gpt { return self.http.post(format!("{}/responses", self.base)).bearer_auth(&self.key).json(&body).send().await.map_err(|_| ModelError::Transient); }
        #[cfg(not(feature="chatgpt-web"))]
        return Err(ModelError::Failed("未编译网页通道".into()));
        #[cfg(feature="chatgpt-web")]
        {
        let g = self.gpt.as_ref().ok_or_else(|| ModelError::Failed("没有开 ChatGPT".into()))?;
        let (token, account) = g.auth().await.map_err(|why| { g.mark_down(10, &why); ModelError::Failed(why) })?;
        // 照 Codex 带 session-id：同一个会话的请求落到同一处，前缀缓存才命中（不带时 13 万多 token 一点都没缓存上）
        g.http.post(format!("{}/responses", chatgpt::BASE)).bearer_auth(token).header("ChatGPT-Account-ID", account).header("originator", ling_store::names::ORIGINATOR)
            .header("session-id", session_id(&request.cache_key)).json(&body).send().await.map_err(|_| ModelError::Transient)
        }
    }
    async fn attempt(&self, request: &Request, gpt: bool, tx: &mpsc::Sender<Result<Event, ModelError>>, emitted: &mut bool) -> Result<(), ModelError> {
        #[cfg(feature="chatgpt-web")]
        if gpt && let Some(session) = &self.ws {
            match self.attempt_ws(session, request, tx, emitted).await {
                // 长连接没出任何东西就失败：这一步改走普通请求
                Err(ModelError::Transient) if !*emitted => {}
                other => return other,
            }
        }
        let response = self.send(request, gpt).await?;
        let status = response.status();
        #[cfg(feature="chatgpt-web")]
        if gpt && status.as_u16() == 401 { if let Some(g) = &self.gpt { g.expire().await; } return Err(ModelError::Transient); }
        #[cfg(feature="chatgpt-web")]
        if gpt && status.as_u16() == 429 {
            // 额度用完（usage_limit_reached）半小时内不再试，别的限流按普通重试
            let body: Value = response.json().await.unwrap_or(Value::Null);
            let text = body.to_string();
            if text.contains("usage_limit") || text.contains("quota") {
                if let Some(g) = &self.gpt { g.mark_down(30, "ChatGPT 额度用完了"); }
                return Err(ModelError::Failed("ChatGPT 额度用完了".into()));
            }
            return Err(ModelError::Transient);
        }
        if status.as_u16() == 429 || status.is_server_error() { return Err(ModelError::Transient); }
        if !status.is_success() {
            return Err(api_error(&response.json::<Value>().await.unwrap_or(Value::Null)));
        }
        if self.translated(gpt) {
            let mut events = formats::events(self.kind, response.bytes_stream().eventsource());
            return self.process(&mut events, request, gpt, tx, emitted).await.map(|_| ());
        }
        let mut events: Events = Box::pin(response.bytes_stream().eventsource().map(|event| {
            let event = event.map_err(|_| ModelError::Transient)?;
            if event.data == "[DONE]" { return Err(ModelError::Transient); }
            let mut v: Value = serde_json::from_str(&event.data).map_err(|_| ModelError::Transient)?;
            if v["type"].is_null() && let Some(o) = v.as_object_mut() { o.insert("type".into(), json!(event.event)); }
            Ok(v)
        }));
        self.process(&mut events, request, gpt, tx, emitted).await.map(|_| ())
    }
    /// 子 Agent 的长连接这一步：能接上次就只发新增条目，否则整段发；用过的连接还回去给下一步
    #[cfg(feature="chatgpt-web")]
    async fn attempt_ws(&self, session: &tokio::sync::Mutex<ws::Session>, request: &Request, tx: &mpsc::Sender<Result<Event, ModelError>>, emitted: &mut bool) -> Result<(), ModelError> {
        let mut s = session.lock().await;
        if s.disabled { return Err(ModelError::Transient); }
        let g = self.gpt.as_ref().ok_or_else(|| ModelError::Failed("没有开 ChatGPT".into()))?;
        let (props, input) = self.body_parts(request, true);
        let last = s.last.take();
        let mut held = s.conn.take();
        for retry in [false, true] {
            // 上一次的回答只记在那条连接上：新开的连接只能整段发
            let fresh = retry || held.is_none();
            if fresh {
                let (token, account) = g.auth().await.map_err(|why| { g.mark_down(10, &why); ModelError::Failed(why) })?;
                match ws::connect(&g.proxy, &token, &account, &session_id(&request.cache_key)).await {
                    Ok(conn) => held = Some(conn),
                    Err(why) => { s.disabled = true; g.log(&format!("子任务长连接连不上，这个任务改用普通请求：{why}")); return Err(ModelError::Transient); }
                }
            }
            let Some(mut conn) = held.take() else { break };
            let step = if fresh { None } else { ws::increment(last.as_ref(), &props, &input) };
            let mut message = props.clone();
            message["type"] = json!("response.create");
            match &step {
                Some((id, tail)) => { message["previous_response_id"] = json!(id); message["input"] = json!(tail); }
                None => message["input"] = json!(input),
            }
            let sent = conn.send(tokio_tungstenite::tungstenite::Message::text(message.to_string())).await;
            let result = match sent {
                Err(_) => Err(ModelError::Transient),
                Ok(()) => {
                    let mut events: Events = Box::pin((&mut conn).filter_map(|m| async move {
                        use tokio_tungstenite::tungstenite::Message;
                        match m {
                            Ok(Message::Text(text)) => Some(serde_json::from_str::<Value>(&text).map_err(|_| ModelError::Transient)),
                            Ok(Message::Close(_)) | Err(_) => Some(Err(ModelError::Transient)),
                            Ok(_) => None,
                        }
                    }));
                    let r = self.process(&mut events, request, true, tx, emitted).await;
                    drop(events);
                    r
                }
            };
            match result {
                Ok((added, response_id)) => {
                    if step.is_some() { s.incremental += 1; } else { s.full += 1; }
                    let (full, incremental) = (s.full, s.incremental);
                    if (full + incremental) % 20 == 1 { g.log(&format!("子任务长连接：已发 {} 步，其中只发增量 {incremental} 步", full + incremental)); }
                    let mut items = input;
                    items.extend(added);
                    s.last = Some(ws::Last { props, items, response_id });
                    s.conn = Some(conn);
                    return Ok(());
                }
                // 用的是上一步留下的连接、还什么都没收到：多半是空闲太久被关了，换新连接整段重发一次
                Err(ModelError::Transient) if !fresh && !*emitted => continue,
                Err(error) => return Err(error),
            }
        }
        Err(ModelError::Transient)
    }
    /// 读模型回的事件直到这一步结束；返回模型这一步新增的条目（按发出去的格式）和 response id
    async fn process(&self, events: &mut Events<'_>, request: &Request, gpt: bool, tx: &mpsc::Sender<Result<Event, ModelError>>, emitted: &mut bool) -> Result<(Vec<Value>, String), ModelError> {
        let mut items = Vec::new(); let mut pending = String::new();
        let item = |v: &Value| { let mut v = self.sanitize(v); if gpt && let Some(o) = v.as_object_mut() { o.insert(ORIGIN.into(), json!("chatgpt")); } Item::from_wire(v) };
        loop {
            let next = tokio::time::timeout(Duration::from_secs(120), events.next()).await.map_err(|_| ModelError::Transient)?;
            let Some(v) = next else { return Err(ModelError::Transient); };
            let v = v?;
            let kind = v["type"].as_str().unwrap_or_default();
            match kind {
                "response.output_text.delta" => {
                    pending.push_str(v["delta"].as_str().unwrap_or_default());
                    let keep = self.key.chars().count();
                    let count = pending.chars().count().saturating_sub(keep);
                    if count > 0 {
                        let end = pending.char_indices().nth(count).map_or(pending.len(), |(i,_)| i);
                        let safe = self.redact(&pending);
                        if safe != pending { pending = safe; }
                        else { let text: String = pending.drain(..end).collect(); *emitted = true; tx.send(Ok(Event::Text(text))).await.map_err(|_| ModelError::Cancelled)?; }
                    }
                }
                "response.reasoning_text.delta" | "response.reasoning_summary_text.delta" => {
                    // 推理内容随完整输出项持久化，动态只标记正在推理。
                    tx.send(Ok(Event::Reasoning("正在思考".into()))).await.map_err(|_| ModelError::Cancelled)?;
                }
                "response.output_item.done" => { if !v["item"].is_null() { items.push(item(&v["item"])); } }
                "response.completed" | "response.incomplete" => {
                    if kind == "response.incomplete" { return Err(ModelError::Failed("模型输出达到限制，请缩短任务后继续".into())); }
                    // ChatGPT 不存对话时 completed 里的 output 可能是空的，以逐条收到的为准
                    if let Some(output) = v["response"]["output"].as_array().filter(|o| !o.is_empty()) { items = output.iter().map(&item).collect(); }
                    if !pending.is_empty() { *emitted = true; tx.send(Ok(Event::Text(self.redact(&pending)))).await.map_err(|_| ModelError::Cancelled)?; }
                    let mut usage = v["response"]["usage"].clone();
                    if let Some(o) = usage.as_object_mut() { o.insert("ling_model".into(), json!(request.model)); }
                    let added: Vec<Value> = items.iter().filter_map(|i| i.wire_for(gpt)).collect();
                    let id = v["response"]["id"].as_str().unwrap_or_default().to_owned();
                    tx.send(Ok(Event::Completed { items, usage })).await.map_err(|_| ModelError::Cancelled)?; return Ok((added, id));
                }
                #[cfg(feature="chatgpt-web")]
                "error" if gpt => {
                    // 长连接把 HTTP 错误包成事件：{"type":"error","status":401,...}
                    let status = v["status"].as_u64().or_else(|| v["error"]["status"].as_u64()).unwrap_or(0);
                    let text = v.to_string();
                    if status == 401 { if let Some(g) = &self.gpt { g.expire().await; } return Err(ModelError::Transient); }
                    if text.contains("usage_limit") || (status == 429 && text.contains("quota")) {
                        if let Some(g) = &self.gpt { g.mark_down(30, "ChatGPT 额度用完了"); }
                        return Err(ModelError::Failed("ChatGPT 额度用完了".into()));
                    }
                    if status == 429 || status >= 500 { return Err(ModelError::Transient); }
                    return Err(api_error(&v));
                }
                "error" | "response.failed" => return Err(api_error(if v["response"]["error"].is_null() { &v } else { &v["response"] })),
                _ => {}
            }
        }
    }
    pub async fn search_web(&self, query: &str, cancel: CancellationToken) -> Result<String, ModelError> {
        let query = query.trim();
        if query.is_empty() { return Err(ModelError::Failed("搜索词不能为空".into())); }
        let instructions = "必须使用托管 web_search 查询。只返回查到的要点和对应来源的完整网址。没有可靠资料就说明。";
        #[cfg(feature="chatgpt-web")]
        if let Some(model) = self.providers.iter().filter(|p|p.web()).find_map(Backend::search_model)
            && self.gpt.as_ref().is_some_and(|g| !g.is_down()) {
            let request = Request { model: model.into(), effort: "low".into(), max_output_tokens: 4096, instructions: instructions.into(),
                input: vec![Item::message("user", self.redact(query))], tools: vec![json!({"type":"web_search"})], cache_key: "ling-search".into() };
            let searched = |items: &[Item]| items.iter().any(|i| matches!(i, Item::ProviderItem { value } if value["type"] == "web_search_call"));
            match self.collect(request, cancel.clone(), Route::Gpt).await {
                Ok((answer, items)) if searched(&items) && !answer.trim().is_empty() => return Ok(answer),
                Err(ModelError::Cancelled) => return Err(ModelError::Cancelled),
                Ok(_) => self.gpt_log("网页模型未执行搜索，尝试其他已配置的搜索提供方"),
                Err(error) => self.gpt_log(&format!("网页搜索失败（{error}），尝试其他已配置的搜索提供方")),
            }
        }
        let (api,model) = self.providers.iter().filter(|p|!p.web())
            .find_map(|p|p.search_model().map(|m|(p,m)))
            .ok_or_else(||ModelError::Failed("没有可用的搜索提供方".into()))?;
        let request = Request {
            model: model.into(), effort: "none".into(), max_output_tokens: 4096, instructions: instructions.into(),
            input: vec![Item::message("user", self.redact(query))],
            tools: vec![json!({"type":"web_search"})], cache_key: "ling-search".into(),
        };
        let mut stream = self.for_api(api).stream_on(request, cancel, Route::Api);
        let mut answer = String::new();
        while let Some(event) = stream.recv().await {
            match event? {
                Event::Text(delta) => answer.push_str(&delta),
                Event::Retry(_) => answer.clear(),
                Event::Completed { usage, .. } => {
                    if usage["server_tool_use"]["tool_search"].as_u64().unwrap_or(0) == 0 {
                        return Err(ModelError::Failed("托管搜索没有返回成功查询记录".into()));
                    }
                    if answer.trim().is_empty() { return Err(ModelError::Failed("搜索没有返回摘要".into())); }
                    return Ok(answer);
                }
                Event::Reasoning(_) => {}
            }
        }
        Err(ModelError::Transient)
    }
    /// 只走 GPT（不退回）发一句话：返回回答、第一个字用时、总用时，给 `ling chatgpt test` 量速度
    #[cfg(feature="chatgpt-web")]
    pub async fn probe_gpt(&self, model: &str, effort: &str) -> Result<(String, Duration, Duration), ModelError> {
        self.probe_gpt_with(model, effort, "", "ling-probe").await.map(|(t, a, b, _)| (t, a, b))
    }
    /// 同上，前面垫一段 padding 文字，返回值多一个命中缓存的 token 数（测缓存用）
    #[cfg(feature="chatgpt-web")]
    pub async fn probe_gpt_with(&self, model: &str, effort: &str, padding: &str, key: &str) -> Result<(String, Duration, Duration, u64), ModelError> {
        let request = Request { instructions: format!("你是测试助手，只用中文回一句话。{padding}"), input: vec![Item::message("user", "用一句话介绍你自己")], tools: vec![],
            model: model.into(), effort: effort.into(), max_output_tokens: 256, cache_key: key.into() };
        let start = std::time::Instant::now(); let mut first = None; let mut text = String::new();
        let mut stream = self.stream_on(request, CancellationToken::new(), Route::Gpt);
        while let Some(event) = stream.recv().await {
            match event? {
                Event::Text(delta) => { first.get_or_insert(start.elapsed()); text.push_str(&delta); }
                Event::Retry(_) => text.clear(),
                Event::Completed { usage, .. } => return Ok((text, first.unwrap_or_default(), start.elapsed(), usage["input_tokens_details"]["cached_tokens"].as_u64().unwrap_or(0))),
                Event::Reasoning(_) => {}
            }
        }
        Err(ModelError::Transient)
    }
    #[cfg(feature="chatgpt-web")]
    fn gpt_log(&self, text: &str) { if let Some(g) = &self.gpt { g.log(text); } }
    async fn collect(&self, request: Request, cancel: CancellationToken, route: Route) -> Result<(String, Vec<Item>), ModelError> {
        let mut stream = self.stream_on(request, cancel, route); let mut text = String::new();
        while let Some(event) = stream.recv().await {
            match event? { Event::Text(delta) => text.push_str(&delta), Event::Retry(_) => text.clear(), Event::Completed { items, .. } => return Ok((text, items)), _ => {} }
        }
        Err(ModelError::Transient)
    }
    pub async fn collect_text(&self, request: Request, cancel: CancellationToken) -> Result<String, ModelError> {
        Ok(self.collect(request, cancel, Route::Auto).await?.0)
    }
    /// 生图（只有 ChatGPT 能做）：images 给了（data URL）就是照着改图。返回 PNG 等图片字节
    pub async fn generate_image(&self, prompt: &str, images: &[String]) -> Result<Vec<Vec<u8>>, ModelError> {
        use base64::Engine;
        let (provider,model) = self.providers.iter()
            .find_map(|p|p.image_model().map(|m|(p,m)))
            .ok_or_else(||ModelError::Failed("没有可用的生图提供方".into()))?;
        let (path, body) = if images.is_empty() {
            ("generations", json!({"prompt":prompt,"model":model,"background":"auto","quality":"auto","size":"auto"}))
        } else {
            ("edits", json!({"prompt":prompt,"model":model,"background":"auto","quality":"auto","size":"auto","images":images.iter().map(|u| json!({"image_url":u})).collect::<Vec<_>>()}))
        };
        let request = if provider.web() {
            #[cfg(not(feature="chatgpt-web"))]
            return Err(ModelError::Failed("未编译网页通道".into()));
            #[cfg(feature="chatgpt-web")]
            {
                let g = self.gpt.as_ref().ok_or_else(|| ModelError::Failed("生图要用 ChatGPT，现在没开".into()))?;
                let (token, account) = g.auth().await.map_err(ModelError::Failed)?;
                g.http.post(format!("{}/images/{path}", chatgpt::BASE)).bearer_auth(token)
                    .header("ChatGPT-Account-ID", account).header("originator", ling_store::names::ORIGINATOR)
            }
        } else {
            self.http.post(format!("{}/images/{path}",provider.base_url.trim_end_matches('/'))).bearer_auth(provider.key())
        };
        let response = request
            .json(&body).timeout(Duration::from_secs(300)).send().await.map_err(|_| ModelError::Failed("生图时连不上 ChatGPT".into()))?;
        let status = response.status();
        let v: Value = response.json().await.unwrap_or(Value::Null);
        if !status.is_success() { return Err(match api_error(&v) { ModelError::Failed(m) => ModelError::Failed(format!("生图失败（HTTP {}）：{m}", status.as_u16())), e => e }); }
        let out: Vec<Vec<u8>> = v["data"].as_array().into_iter().flatten()
            .filter_map(|d| d["b64_json"].as_str()).filter_map(|b| base64::engine::general_purpose::STANDARD.decode(b).ok()).collect();
        if out.is_empty() { return Err(ModelError::Failed("生图没有返回图片".into())); }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn step2_system_notifications_start_provider_turns() {
        let item=Item::Notification{text:"[任务 t1 done] 完成".into()};
        assert_eq!(item.wire()["role"],"user");assert!(item.wire()["content"].as_str().unwrap().starts_with("[系统通知]"));
        assert_eq!(serde_json::to_value(&item).unwrap()["kind"],"notification");
    }

    #[test]
    fn calls_and_context_errors() {
        let item = Item::from_wire(json!({"type":"function_call","call_id":"c1","name":"shell","arguments":"{}"}));
        assert_eq!(item.wire()["call_id"], "c1");
        assert!(matches!(api_error(&json!({"code":"context_length_exceeded"})), ModelError::ContextLength));
    }
    #[test]
    fn object_tool_results_are_sent_as_text() {
        let wire=Item::ToolResult{id:"c1".into(),content:json!({"saved":true})}.wire();
        assert_eq!(wire["output"],"{\"saved\":true}");
        assert_eq!(Item::ToolResult{id:"c1".into(),content:json!("好")}.wire()["output"],"好");
    }
    #[tokio::test]
    async fn retries_incomplete_stream_and_keeps_tool_calls() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener=tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base=format!("http://{}",listener.local_addr().unwrap());
        let server=tokio::spawn(async move {
            for retry in [false,true] {
                let(mut socket,_)=listener.accept().await.unwrap();
                let mut bytes=vec![0;8192];let _=socket.read(&mut bytes).await.unwrap();
                let text=if retry {
                    concat!("data: {\"type\":\"response.output_text.delta\",\"delta\":\"你好 sk-secret 世界\"}\n\n",
                    "data: {\"type\":\"response.completed\",\"response\":{\"output\":[{\"type\":\"function_call\",\"call_id\":\"c1\",\"name\":\"shell\",\"arguments\":\"{}\"}],\"usage\":{\"input_tokens\":10}}}\n\n")
                } else { "data: {\"type\":\"response.output_text.delta\",\"delta\":\"未完成\"}\n\n" };
                let response=format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",text.len(),text);
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });
        let c=Client::new(&base,"sk-secret");
        let request=Request{instructions:"中文".into(),input:vec![Item::message("user","问候")],tools:vec![],model:"test".into(),effort:"low".into(),max_output_tokens:32,cache_key:"test".into()};
        let mut events=c.stream(request,CancellationToken::new());let mut text=String::new();let mut retried=false;let mut completed=false;
        while let Some(event)=events.recv().await {
            match event.unwrap() {
                Event::Text(delta)=>{assert!(!delta.contains("sk-secret"));text.push_str(&delta);},
                Event::Retry(_)=>{retried=true;text.clear();},
                Event::Completed{items,usage}=>{assert!(matches!(&items[0],Item::Call{id,..} if id=="c1"));assert_eq!(usage["input_tokens"],10);completed=true;},
                _=>{}
            }
        }
        assert!(retried && completed);assert_eq!(text,"你好 [密钥已隐藏] 世界");server.await.unwrap();
    }
    #[test]
    fn forwarded_image_is_a_user_content_part() {
        let url="data:image/png;base64,AA==";
        let item=Item::TaskImages {text:"看图".into(), images:vec![url.into()]};
        assert_eq!(item.wire(),json!({"role":"user","content":[{"type":"input_text","text":"看图"},{"type":"input_image","image_url":url}]}));
    }
    #[test]
    fn reasoning_only_goes_back_to_its_own_provider() {
        let gpt=Item::ProviderItem{value:json!({"type":"reasoning","id":"rs_1","encrypted_content":"x",ORIGIN:"chatgpt"})};
        let ds=Item::ProviderItem{value:json!({"type":"reasoning","id":"r1","content":"y"})};
        assert_eq!(gpt.wire_for(true).unwrap(),json!({"type":"reasoning","id":"rs_1","encrypted_content":"x"}));
        assert!(gpt.wire_for(false).is_none() && ds.wire_for(true).is_none());
        let msg=Item::ProviderItem{value:json!({"type":"message","id":"msg_1","role":"assistant","content":[]})};
        assert!(msg.wire_for(true).unwrap().get("id").is_none());
        assert_eq!(Item::message("system","时间").wire_for(true).unwrap()["role"],"developer");
    }
    #[test]
    fn secrets_are_removed() {
        let c = Client::new("https://api.deepseek.com", "sk-secret");
        assert_eq!(c.sanitize(&json!({"text":"sk-secret"}))["text"], "[密钥已隐藏]");
    }
}

#[cfg(test)]
mod provider_tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    #[tokio::test]
    async fn explicit_provider_routes_search_and_image() -> anyhow::Result<()> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let root = tempfile::tempdir()?;
        let input = format!(r#"
[modules]
chatgpt_web = false
computer_use = false

[[providers]]
name = "plain"
kind = "openai_compatible"
base_url = "http://127.0.0.1:1"
context_window = 123456
search = false
image = false

[[providers]]
name = "media"
kind = "openai_compatible"
base_url = "http://{}"
search = "search-test"
image = "image-test"

[models.front]
provider = "plain"
model = "gpt-explicit-api"
effort = "low"
[models.worker]
provider = "media"
model = "worker"
effort = "high"
[models.helper]
provider = "plain"
model = "helper"
effort = "low"
"#,listener.local_addr()?);
        let path = root.path().join("config.toml");
        std::fs::write(&path,&input)?;
        let cfg = Config::load(root.path())?;
        assert_eq!(std::fs::read_to_string(&path)?,input);
        assert!(!cfg.modules.computer() && !cfg.modules.web());
        assert_eq!(role_window(&cfg,&cfg.models.front),123456);
        assert_eq!(cfg.backend(&cfg.models.helper).unwrap().name,"plain");
        assert_eq!(cfg.backend(&cfg.models.worker).unwrap().name,"media");
        let client = Client::configured(&cfg,&cfg.models.front);
        assert_eq!(client.web_role,Some(false));

        let server = tokio::spawn(async move {
            for (path,model,content,body) in [
                ("/responses","search-test","text/event-stream",
                 "data: {\"type\":\"response.output_text.delta\",\"delta\":\"收到\"}\n\ndata: {\"type\":\"response.completed\",\"response\":{\"output\":[],\"usage\":{\"server_tool_use\":{\"tool_search\":1}}}}\n\n"),
                ("/images/generations","image-test","application/json",r#"{"data":[{"b64_json":"AQI="}]}"#)
            ] {
                let (socket,_) = listener.accept().await?;
                let mut stream = BufReader::new(socket);
                let mut line = String::new();
                stream.read_line(&mut line).await?;
                assert!(line.starts_with(&format!("POST {path} ")));
                let mut size = 0;
                loop {
                    line.clear();
                    if stream.read_line(&mut line).await? == 0 || line == "\r\n" {break;}
                    if let Some(n) = line.to_lowercase().strip_prefix("content-length:") { size = n.trim().parse()?; }
                }
                let mut bytes = vec![0;size];
                stream.read_exact(&mut bytes).await?;
                assert_eq!(serde_json::from_slice::<Value>(&bytes)?["model"],model);
                let response = format!("HTTP/1.1 200 OK\r\nContent-Type: {content}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len());
                stream.write_all(response.as_bytes()).await?;
            }
            Ok::<_,anyhow::Error>(())
        });
        assert_eq!(client.search_web("测试",CancellationToken::new()).await.unwrap(),"收到");
        assert_eq!(client.generate_image("测试",&[]).await.unwrap(),vec![vec![1,2]]);
        server.await??;
        Ok(())
    }

    /// 三种新格式走各自的地址和鉴权头，流式回答翻回统一事件
    #[tokio::test]
    async fn translated_formats_end_to_end() -> anyhow::Result<()> {
        for (kind, path, header, body) in [
            ("anthropic", "/messages", "x-api-key: k1", concat!(
                "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":3}}}\n\n",
                "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"你好\"}}\n\n",
                "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n\n",
                "data: {\"type\":\"message_stop\"}\n\n")),
            ("gemini", "/models/m:streamGenerateContent?alt=sse", "x-goog-api-key: k1",
                "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"你好\"}]},\"finishReason\":\"STOP\"}]}\n\n"),
            ("chat_completions", "/chat/completions", "authorization: bearer k1", concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"你好\"},\"finish_reason\":\"stop\"}]}\n\n", "data: [DONE]\n\n")),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let root = tempfile::tempdir()?;
            std::fs::write(root.path().join("config.toml"), format!("[[providers]]\nname = \"p\"\nkind = \"{kind}\"\nbase_url = \"http://{}\"\napi_key = \"k1\"\n\n[models.front]\nprovider = \"p\"\nmodel = \"m\"\neffort = \"low\"\n", listener.local_addr()?))?;
            let cfg = Config::load(root.path())?;
            let client = Client::configured(&cfg, &cfg.models.front);
            let server = tokio::spawn(async move {
                let (socket, _) = listener.accept().await?;
                let mut stream = BufReader::new(socket);
                let mut line = String::new();
                stream.read_line(&mut line).await?;
                assert!(line.starts_with(&format!("POST {path} ")), "{line}");
                let (mut size, mut authed) = (0, false);
                loop {
                    line.clear();
                    if stream.read_line(&mut line).await? == 0 || line == "\r\n" { break; }
                    let lower = line.to_lowercase();
                    if lower.trim() == header { authed = true; }
                    if let Some(n) = lower.strip_prefix("content-length:") { size = n.trim().parse()?; }
                }
                assert!(authed, "缺少鉴权头 {header}");
                let mut bytes = vec![0; size];
                stream.read_exact(&mut bytes).await?;
                let response = format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                stream.write_all(response.as_bytes()).await?;
                Ok::<_, anyhow::Error>(())
            });
            let request = Request { instructions: "中文".into(), input: vec![Item::message("user", "问候")], tools: vec![], model: "m".into(), effort: "low".into(), max_output_tokens: 32, cache_key: "t".into() };
            let (text, items) = client.collect(request, CancellationToken::new(), Route::Api).await.map_err(|e| anyhow::anyhow!("{kind}: {e}"))?;
            assert_eq!(text, "你好", "{kind}");
            assert!(matches!(&items[0], Item::ProviderItem { value } if value["type"] == "message"), "{kind}");
            server.await??;
        }
        Ok(())
    }

    #[test]
    fn new_kinds_fill_default_base_and_skip_unsupported_capabilities() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        std::fs::write(root.path().join("config.toml"), "[[providers]]\nname = \"claude\"\nkind = \"anthropic\"\nsearch = true\nimage = true\n\n[[providers]]\nname = \"gem\"\nkind = \"gemini\"\nsearch = \"gemini-search\"\n\n[[providers]]\nname = \"chat\"\nkind = \"chat_completions\"\nbase_url = \"http://x\"\nsearch = true\n")?;
        let cfg = Config::load(root.path())?;
        let list = cfg.backends();
        assert_eq!(list[0].base_url, "https://api.anthropic.com/v1");
        assert_eq!(list[0].search_model(), None, "Claude 搜索要写明模型名");
        assert_eq!(list[0].image_model(), None);
        assert_eq!(list[1].base_url, "https://generativelanguage.googleapis.com/v1beta");
        assert_eq!(list[1].search_model(), Some("gemini-search"));
        assert_eq!(list[2].search_model(), None);
        Ok(())
    }

}
