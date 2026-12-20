//! 另外三种模型接口格式：OpenAI Chat Completions、Anthropic Messages、Google Gemini。
//!
//! 历史条目一律照 Responses 的样子存（LING 本来的格式），换提供方也能接着聊：
//! 发请求时把条目翻译成这家的格式；收到的流式事件再翻译回 Responses 事件，交给 `Client::process` 统一处理。
//! 各家自己的东西（Claude 的思考块、Ge运行主机的思考签名、Chat Completions 的 reasoning_content）带上 `ling_origin`
//! 存进历史，只还给同一种格式；别家看到的只有普通文字和工具调用。
use super::{Item, ModelError, ORIGIN, Request, api_error};
use futures_util::{Stream, StreamExt};
use ling_store::Kind;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, VecDeque};

pub(crate) const CHAT: &str = "chat_completions";
pub(crate) const ANTHROPIC: &str = "anthropic";
pub(crate) const GEMINI: &str = "gemini";
pub(crate) const ANTHROPIC_VERSION: &str = "2026-10-21";
/// 本地生成的 Gemini 调用编号前缀：这种编号不回传给 Gemini（它只认自己发的）
const GEMINI_LOCAL_ID: &str = "gemini_";

/// 这条历史条目是不是这三种格式之一产生的
pub(crate) fn foreign(origin: &str) -> bool { matches!(origin, CHAT | ANTHROPIC | GEMINI) }

fn random_id(prefix: &str) -> String {
    let mut b = [0u8; 12];
    if getrandom::fill(&mut b).is_err() {
        let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        b[..12].copy_from_slice(&n.to_le_bytes()[..12]);
    }
    format!("{prefix}{}", b.iter().map(|x| format!("{x:02x}")).collect::<String>())
}

/// effort 为空或 none：不发思考设置，用模型默认
fn effort(request: &Request) -> Option<&str> {
    let e = request.effort.trim();
    (!e.is_empty() && e != "none").then_some(e)
}

// ---------- 历史条目的通用读法 ----------

/// 一条历史条目翻成「谁说的、说了什么」，三种格式共用
enum Turn<'a> {
    /// 用户这边的文字（system/developer 消息加前缀写成用户文字，三家对中途 system 的支持不一）
    UserText(String),
    UserImages(&'a str, &'a [String]),
    AssistantText(String),
    Call(&'a str, &'a str, &'a str),
    Result(&'a str, &'a Value),
    /// 这种格式自己的条目（思考块等）
    Own(&'a Value),
    Skip,
}

fn message_text(value: &Value) -> String {
    match &value["content"] {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts.iter().filter_map(|p| p["text"].as_str()).collect::<Vec<_>>().join(""),
        _ => String::new(),
    }
}

fn turn<'a>(item: &'a Item, own: &str) -> Turn<'a> {
    match item {
        Item::Message { role, text } => match role.as_str() {
            "assistant" => Turn::AssistantText(text.clone()),
            "user" => Turn::UserText(text.clone()),
            _ => Turn::UserText(format!("[系统]\n{text}")),
        },
        Item::TaskImages { text, images } => Turn::UserImages(text, images),
        Item::Notification { text } => Turn::UserText(format!("[系统通知]\n{text}")),
        Item::Call { id, name, arguments } => Turn::Call(id, name, arguments),
        Item::ToolResult { id, content } => Turn::Result(id, content),
        Item::ProviderItem { value } => {
            let from = value[ORIGIN].as_str().unwrap_or_default();
            if value["type"] == "message" {
                if value["role"] == "assistant" || value["role"].is_null() { Turn::AssistantText(message_text(value)) } else { Turn::UserText(message_text(value)) }
            } else if from == own { Turn::Own(value) } else { Turn::Skip }
        }
    }
}

/// 工具结果拆成文字和图片（图片是 data URL 或网址）
fn result_parts(content: &Value) -> (String, Vec<String>) {
    match content {
        Value::String(s) => (s.clone(), vec![]),
        Value::Array(parts) => {
            let text = parts.iter().filter(|p| p["type"] != "input_image").map(|p| p["text"].as_str().map_or_else(|| p.to_string(), str::to_string)).collect::<Vec<_>>().join("\n");
            let images = parts.iter().filter(|p| p["type"] == "input_image").filter_map(|p| p["image_url"].as_str().map(str::to_string)).collect();
            (text, images)
        }
        other => (other.to_string(), vec![]),
    }
}

/// data:image/png;base64,XXX → (image/png, XXX)
fn data_url(url: &str) -> Option<(&str, &str)> {
    let rest = url.strip_prefix("data:")?;
    let (meta, data) = rest.split_once(',')?;
    Some((meta.strip_suffix(";base64")?, data))
}

fn functions(request: &Request) -> impl Iterator<Item = &Value> {
    request.tools.iter().filter(|t| t["type"] == "function" || t["type"].is_null())
}
fn wants_search(request: &Request) -> bool { request.tools.iter().any(|t| t["type"] == "web_search") }

/// 把同一方连续的几段合成一段（Anthropic、Gemini 要求双方轮流）
fn push_turn(turns: &mut Vec<(&'static str, Vec<Value>)>, role: &'static str, part: Value) {
    match turns.last_mut() {
        Some((r, parts)) if *r == role => parts.push(part),
        _ => turns.push((role, vec![part])),
    }
}

/// 请求地址和内容；鉴权头在 lib.rs 按格式加
pub(crate) fn request(kind: Kind, base: &str, request: &Request) -> (String, Value) {
    match kind {
        Kind::Anthropic => (format!("{base}/messages"), anthropic_body(request)),
        Kind::Gemini => (format!("{base}/models/{}:streamGenerateContent?alt=sse", request.model), gemini_body(request)),
        _ => (format!("{base}/chat/completions"), chat_body(request)),
    }
}

// ---------- Chat Completions ----------

fn chat_body(request: &Request) -> Value {
    let mut messages = vec![];
    if !request.instructions.is_empty() { messages.push(json!({"role":"system","content":request.instructions})); }
    let mut text = String::new(); let mut reasoning: Option<String> = None; let mut calls: Vec<Value> = vec![];
    let mut images: Vec<String> = vec![];
    let flush = |messages: &mut Vec<Value>, text: &mut String, reasoning: &mut Option<String>, calls: &mut Vec<Value>| {
        if text.is_empty() && calls.is_empty() { reasoning.take(); return; }
        let mut m = json!({"role":"assistant","content":if text.is_empty() { Value::Null } else { json!(text) }});
        if !calls.is_empty() { m["tool_calls"] = json!(std::mem::take(calls)); }
        if let Some(r) = reasoning.take() { m["reasoning_content"] = json!(r); }
        text.clear(); messages.push(m);
    };
    let flush_images = |messages: &mut Vec<Value>, images: &mut Vec<String>| {
        if images.is_empty() { return; }
        let mut content = vec![json!({"type":"text","text":"[工具返回的图片]"})];
        content.extend(images.drain(..).map(|u| json!({"type":"image_url","image_url":{"url":u}})));
        messages.push(json!({"role":"user","content":content}));
    };
    for item in &request.input {
        let t = turn(item, CHAT);
        if !matches!(t, Turn::Result(..) | Turn::Skip) { flush_images(&mut messages, &mut images); }
        match t {
            Turn::AssistantText(s) => text.push_str(&s),
            Turn::Own(v) => if let Some(r) = v["reasoning_content"].as_str() { reasoning = Some(r.into()); },
            Turn::Call(id, name, args) => calls.push(json!({"id":id,"type":"function","function":{"name":name,"arguments":args}})),
            Turn::UserText(s) => { flush(&mut messages, &mut text, &mut reasoning, &mut calls); messages.push(json!({"role":"user","content":s})); }
            Turn::UserImages(s, urls) => {
                flush(&mut messages, &mut text, &mut reasoning, &mut calls);
                let mut content = vec![json!({"type":"text","text":s})];
                content.extend(urls.iter().map(|u| json!({"type":"image_url","image_url":{"url":u}})));
                messages.push(json!({"role":"user","content":content}));
            }
            Turn::Result(id, content) => {
                flush(&mut messages, &mut text, &mut reasoning, &mut calls);
                let (s, imgs) = result_parts(content);
                messages.push(json!({"role":"tool","tool_call_id":id,"content":s}));
                images.extend(imgs);
            }
            Turn::Skip => {}
        }
    }
    flush(&mut messages, &mut text, &mut reasoning, &mut calls);
    flush_images(&mut messages, &mut images);
    let mut body = json!({"model":request.model,"messages":messages,"stream":true,"stream_options":{"include_usage":true},"max_tokens":request.max_output_tokens});
    let tools: Vec<Value> = functions(request).map(|t| json!({"type":"function","function":{"name":t["name"],"description":t["description"],"parameters":t["parameters"]}})).collect();
    if !tools.is_empty() { body["tools"] = json!(tools); }
    if let Some(e) = effort(request) { body["reasoning_effort"] = json!(e); }
    body
}

#[derive(Default)]
struct ChatStream { text: String, reasoning: String, calls: BTreeMap<u64, (String, String, String)>, finish: Option<String>, usage: Value, done: bool }
impl ChatStream {
    fn feed(&mut self, data: &str) -> Result<Vec<Value>, ModelError> {
        if data.trim() == "[DONE]" { return self.finish(); }
        let v: Value = serde_json::from_str(data).map_err(|_| ModelError::Transient)?;
        if !v["error"].is_null() { return Err(stream_error(&v)); }
        let mut out = vec![];
        if v["usage"].is_object() { self.usage = v["usage"].clone(); }
        let Some(choice) = v["choices"].get(0) else { return Ok(out) };
        let delta = &choice["delta"];
        if let Some(t) = delta["content"].as_str().filter(|t| !t.is_empty()) { self.text.push_str(t); out.push(json!({"type":"response.output_text.delta","delta":t})); }
        if let Some(r) = delta["reasoning_content"].as_str().or_else(|| delta["reasoning"].as_str()).filter(|r| !r.is_empty()) {
            self.reasoning.push_str(r); out.push(json!({"type":"response.reasoning_text.delta"}));
        }
        for (n, call) in delta["tool_calls"].as_array().into_iter().flatten().enumerate() {
            let index = call["index"].as_u64().unwrap_or(n as u64);
            let slot = self.calls.entry(index).or_default();
            if let Some(id) = call["id"].as_str().filter(|s| !s.is_empty()) { slot.0 = id.into(); }
            if let Some(name) = call["function"]["name"].as_str().filter(|s| !s.is_empty()) { if slot.1.is_empty() { slot.1 = name.into(); } }
            if let Some(args) = call["function"]["arguments"].as_str() { slot.2.push_str(args); }
        }
        if let Some(f) = choice["finish_reason"].as_str() { self.finish = Some(f.into()); }
        Ok(out)
    }
    fn finish(&mut self) -> Result<Vec<Value>, ModelError> {
        if self.done { return Ok(vec![]); }
        self.done = true;
        let Some(finish) = self.finish.clone() else { return Err(ModelError::Transient) };
        if finish == "length" { return Ok(vec![json!({"type":"response.incomplete"})]); }
        if finish == "content_filter" && self.text.is_empty() && self.calls.is_empty() { return Ok(vec![failed("模型服务按内容策略拒绝了这次回答")]); }
        let mut out = vec![];
        if !self.reasoning.is_empty() { out.push(done(json!({"type":"reasoning",ORIGIN:CHAT,"reasoning_content":self.reasoning}))); }
        if !self.text.is_empty() { out.push(done(assistant_message(&self.text))); }
        for (id, name, args) in std::mem::take(&mut self.calls).into_values() {
            let id = if id.is_empty() { random_id("call_") } else { id };
            out.push(done(json!({"type":"function_call","call_id":id,"name":name,"arguments":if args.trim().is_empty() { "{}".into() } else { args }})));
        }
        let u = &self.usage;
        let cached = u["prompt_tokens_details"]["cached_tokens"].as_u64().or_else(|| u["prompt_cache_hit_tokens"].as_u64()).unwrap_or(0);
        out.push(completed(json!({"input_tokens":u["prompt_tokens"],"output_tokens":u["completion_tokens"],"input_tokens_details":{"cached_tokens":cached}})));
        Ok(out)
    }
}

// ---------- Anthropic Messages ----------

fn anthropic_image(url: &str) -> Value {
    match data_url(url) {
        Some((media, data)) => json!({"type":"image","source":{"type":"base64","media_type":media,"data":data}}),
        None => json!({"type":"image","source":{"type":"url","url":url}}),
    }
}

fn anthropic_body(request: &Request) -> Value {
    let mut turns: Vec<(&'static str, Vec<Value>)> = vec![];
    for item in &request.input {
        match turn(item, ANTHROPIC) {
            Turn::UserText(s) => if !s.is_empty() { push_turn(&mut turns, "user", json!({"type":"text","text":s})) },
            Turn::UserImages(s, urls) => {
                if !s.is_empty() { push_turn(&mut turns, "user", json!({"type":"text","text":s})); }
                for u in urls { push_turn(&mut turns, "user", anthropic_image(u)); }
            }
            Turn::AssistantText(s) => if !s.is_empty() { push_turn(&mut turns, "assistant", json!({"type":"text","text":s})) },
            Turn::Own(v) => if v["type"] == "anthropic_block" && v["block"].is_object() { push_turn(&mut turns, "assistant", v["block"].clone()) },
            Turn::Call(id, name, args) => {
                let input: Value = serde_json::from_str(args).ok().filter(Value::is_object).unwrap_or_else(|| json!({}));
                push_turn(&mut turns, "assistant", json!({"type":"tool_use","id":id,"name":name,"input":input}));
            }
            Turn::Result(id, content) => {
                let (text, images) = result_parts(content);
                let content = if images.is_empty() { json!(text) } else {
                    let mut blocks = vec![];
                    if !text.is_empty() { blocks.push(json!({"type":"text","text":text})); }
                    blocks.extend(images.iter().map(|u| anthropic_image(u)));
                    json!(blocks)
                };
                push_turn(&mut turns, "user", json!({"type":"tool_result","tool_use_id":id,"content":content}));
            }
            Turn::Skip => {}
        }
    }
    // 工具结果必须排在用户这一段最前面
    for (role, parts) in &mut turns { if *role == "user" { parts.sort_by_key(|p| p["type"] != "tool_result"); } }
    if turns.first().is_some_and(|(r, _)| *r == "assistant") { turns.insert(0, ("user", vec![json!({"type":"text","text":"（接上文）"})])); }
    // 最后一段是助手会被当成预填，新模型直接拒绝
    if turns.last().is_some_and(|(r, _)| *r == "assistant") { turns.push(("user", vec![json!({"type":"text","text":"继续"})])); }
    let messages: Vec<Value> = turns.into_iter().map(|(role, content)| json!({"role":role,"content":content})).collect();
    // 顶层 cache_control：自动缓存到最后一个可缓存的块，长对话每一步都能命中前缀
    let mut body = json!({"model":request.model,"max_tokens":request.max_output_tokens,"stream":true,"messages":messages,"cache_control":{"type":"ephemeral"}});
    if !request.instructions.is_empty() { body["system"] = json!(request.instructions); }
    let mut tools: Vec<Value> = functions(request).map(|t| json!({"name":t["name"],"description":t["description"],"input_schema":t["parameters"]})).collect();
    if wants_search(request) { tools.push(json!({"type":"web_search_20260318","name":"web_search","max_uses":5})); }
    if !tools.is_empty() { body["tools"] = json!(tools); }
    if let Some(e) = effort(request) {
        body["thinking"] = json!({"type":"adaptive"});
        body["output_config"] = json!({"effort":if e == "minimal" { "low" } else { e }});
    }
    body
}

#[derive(Default)]
struct AnthropicStream { blocks: BTreeMap<u64, (Value, String)>, usage: Value, stop: Option<String>, done: bool }
impl AnthropicStream {
    fn feed(&mut self, data: &str) -> Result<Vec<Value>, ModelError> {
        let v: Value = serde_json::from_str(data).map_err(|_| ModelError::Transient)?;
        let mut out = vec![];
        let index = v["index"].as_u64().unwrap_or(0);
        match v["type"].as_str().unwrap_or_default() {
            "message_start" => self.usage = v["message"]["usage"].clone(),
            "content_block_start" => { self.blocks.insert(index, (v["content_block"].clone(), String::new())); }
            "content_block_delta" => {
                let Some((block, json_buf)) = self.blocks.get_mut(&index) else { return Ok(out) };
                let d = &v["delta"];
                match d["type"].as_str().unwrap_or_default() {
                    "text_delta" => {
                        let t = d["text"].as_str().unwrap_or_default();
                        block["text"] = json!(format!("{}{t}", block["text"].as_str().unwrap_or_default()));
                        if !t.is_empty() { out.push(json!({"type":"response.output_text.delta","delta":t})); }
                    }
                    "thinking_delta" => {
                        block["thinking"] = json!(format!("{}{}", block["thinking"].as_str().unwrap_or_default(), d["thinking"].as_str().unwrap_or_default()));
                        out.push(json!({"type":"response.reasoning_text.delta"}));
                    }
                    "signature_delta" => block["signature"] = d["signature"].clone(),
                    "input_json_delta" => json_buf.push_str(d["partial_json"].as_str().unwrap_or_default()),
                    _ => {}
                }
            }
            "content_block_stop" => if let Some((mut block, json_buf)) = self.blocks.remove(&index) {
                if !json_buf.trim().is_empty() && let Ok(input) = serde_json::from_str::<Value>(&json_buf) { block["input"] = input; }
                match block["type"].as_str().unwrap_or_default() {
                    "text" => if let Some(t) = block["text"].as_str().filter(|t| !t.is_empty()) { out.push(done(assistant_message(t))) },
                    "tool_use" => {
                        let args = if json_buf.trim().is_empty() { block["input"].to_string() } else { json_buf };
                        out.push(done(json!({"type":"function_call","call_id":block["id"],"name":block["name"],"arguments":if args == "null" { "{}".into() } else { args }})));
                    }
                    // 思考块、搜索调用和结果：原样存，只还给 Claude
                    _ => out.push(done(json!({"type":"anthropic_block",ORIGIN:ANTHROPIC,"block":block}))),
                }
            },
            "message_delta" => {
                if let Some(s) = v["delta"]["stop_reason"].as_str() { self.stop = Some(s.into()); }
                if let (Some(u), Some(new)) = (self.usage.as_object_mut(), v["usage"].as_object()) {
                    for (k, val) in new { if !val.is_null() { u.insert(k.clone(), val.clone()); } }
                } else if v["usage"].is_object() { self.usage = v["usage"].clone(); }
            }
            "message_stop" => return self.finish(),
            "error" => return Err(stream_error(&v)),
            _ => {}
        }
        Ok(out)
    }
    fn finish(&mut self) -> Result<Vec<Value>, ModelError> {
        if self.done { return Ok(vec![]); }
        self.done = true;
        match self.stop.as_deref() {
            None => Err(ModelError::Transient),
            Some("max_tokens") => Ok(vec![json!({"type":"response.incomplete"})]),
            Some("refusal") => Ok(vec![failed("Claude 按安全策略拒绝了这次回答")]),
            Some(_) => {
                let u = &self.usage;
                let n = |k: &str| u[k].as_u64().unwrap_or(0);
                let cached = n("cache_read_input_tokens");
                Ok(vec![completed(json!({"input_tokens":n("input_tokens") + cached + n("cache_creation_input_tokens"),"output_tokens":n("output_tokens"),
                    "input_tokens_details":{"cached_tokens":cached},"server_tool_use":{"tool_search":u["server_tool_use"]["web_search_requests"].as_u64().unwrap_or(0)}}))])
            }
        }
    }
}

// ---------- Gemini ----------

fn gemini_image(url: &str) -> Value {
    match data_url(url) {
        Some((media, data)) => json!({"inlineData":{"mimeType":media,"data":data}}),
        None => json!({"text":format!("[图片] {url}")}),
    }
}

fn gemini_body(request: &Request) -> Value {
    let names: HashMap<&str, &str> = request.input.iter().filter_map(|i| match i { Item::Call { id, name, .. } => Some((id.as_str(), name.as_str())), _ => None }).collect();
    let mut turns: Vec<(&'static str, Vec<Value>)> = vec![];
    // 思考签名条目紧挨在它所属的那一块前面：记下，贴到下一块上
    let mut signature: Option<Value> = None;
    let model_part = |turns: &mut Vec<(&'static str, Vec<Value>)>, mut part: Value, signature: &mut Option<Value>| {
        if let Some(sig) = signature.take() { part["thoughtSignature"] = sig; }
        push_turn(turns, "model", part);
    };
    for item in &request.input {
        match turn(item, GEMINI) {
            Turn::UserText(s) => if !s.is_empty() { push_turn(&mut turns, "user", json!({"text":s})) },
            Turn::UserImages(s, urls) => {
                if !s.is_empty() { push_turn(&mut turns, "user", json!({"text":s})); }
                for u in urls { push_turn(&mut turns, "user", gemini_image(u)); }
            }
            Turn::AssistantText(s) => if !s.is_empty() || signature.is_some() { model_part(&mut turns, json!({"text":s}), &mut signature) },
            Turn::Own(v) => if v["thought_signature"].is_string() { signature = Some(v["thought_signature"].clone()); },
            Turn::Call(id, name, args) => {
                let input: Value = serde_json::from_str(args).ok().filter(Value::is_object).unwrap_or_else(|| json!({}));
                let mut call = json!({"name":name,"args":input});
                if !id.starts_with(GEMINI_LOCAL_ID) { call["id"] = json!(id); }
                model_part(&mut turns, json!({"functionCall":call}), &mut signature);
            }
            Turn::Result(id, content) => {
                let (text, images) = result_parts(content);
                let mut response = json!({"name":names.get(id).copied().unwrap_or("unknown"),"response":{"result":text}});
                if !id.starts_with(GEMINI_LOCAL_ID) && names.contains_key(id) { response["id"] = json!(id); }
                push_turn(&mut turns, "user", json!({"functionResponse":response}));
                for u in &images { push_turn(&mut turns, "user", gemini_image(u)); }
            }
            Turn::Skip => {}
        }
    }
    // 函数结果排在用户这一段最前面，紧接模型的调用
    for (role, parts) in &mut turns { if *role == "user" { parts.sort_by_key(|p| p["functionResponse"].is_null()); } }
    if turns.first().is_some_and(|(r, _)| *r == "model") { turns.insert(0, ("user", vec![json!({"text":"（接上文）"})])); }
    let contents: Vec<Value> = turns.into_iter().map(|(role, parts)| json!({"role":role,"parts":parts})).collect();
    let mut config = json!({"maxOutputTokens":request.max_output_tokens});
    if let Some(e) = effort(request) { config["thinkingConfig"] = json!({"thinkingLevel":if matches!(e, "minimal" | "low") { "low" } else { "high" }}); }
    let mut body = json!({"contents":contents,"generationConfig":config});
    if !request.instructions.is_empty() { body["systemInstruction"] = json!({"parts":[{"text":request.instructions}]}); }
    let declarations: Vec<Value> = functions(request).map(|t| json!({"name":t["name"],"description":t["description"],"parametersJsonSchema":t["parameters"]})).collect();
    let mut tools = vec![];
    if !declarations.is_empty() { tools.push(json!({"functionDeclarations":declarations})); }
    if wants_search(request) { tools.push(json!({"googleSearch":{}})); }
    if !tools.is_empty() { body["tools"] = json!(tools); }
    body
}

#[derive(Default)]
struct GeminiStream { text: String, text_signature: Option<Value>, calls: Vec<Value>, finish: Option<String>, usage: Value, searches: u64, done: bool }
impl GeminiStream {
    fn feed(&mut self, data: &str) -> Result<Vec<Value>, ModelError> {
        let v: Value = serde_json::from_str(data).map_err(|_| ModelError::Transient)?;
        if !v["error"].is_null() { return Err(stream_error(&v)); }
        if let Some(reason) = v["promptFeedback"]["blockReason"].as_str() { self.done = true; return Ok(vec![failed(&format!("Gemini 拒绝了这次请求（{reason}）"))]); }
        if v["usageMetadata"].is_object() { self.usage = v["usageMetadata"].clone(); }
        let mut out = vec![];
        let Some(candidate) = v["candidates"].get(0) else { return Ok(out) };
        for part in candidate["content"]["parts"].as_array().into_iter().flatten() {
            let signature = part.get("thoughtSignature").cloned();
            if part["thought"] == true {
                out.push(json!({"type":"response.reasoning_text.delta"}));
                if signature.is_some() { self.text_signature = signature; }
            } else if part["functionCall"].is_object() {
                let call = &part["functionCall"];
                let id = call["id"].as_str().filter(|s| !s.is_empty()).map_or_else(|| random_id(GEMINI_LOCAL_ID), str::to_string);
                if let Some(sig) = signature { self.calls.push(json!({"type":"reasoning",ORIGIN:GEMINI,"thought_signature":sig})); }
                self.calls.push(json!({"type":"function_call","call_id":id,"name":call["name"],"arguments":call["args"].as_object().map_or_else(|| "{}".into(), |a| Value::Object(a.clone()).to_string())}));
            } else if let Some(t) = part["text"].as_str() {
                if signature.is_some() { self.text_signature = signature; }
                if !t.is_empty() { self.text.push_str(t); out.push(json!({"type":"response.output_text.delta","delta":t})); }
            }
        }
        self.searches = self.searches.max(candidate["groundingMetadata"]["webSearchQueries"].as_array().map_or(0, |q| q.len() as u64));
        if let Some(f) = candidate["finishReason"].as_str() { self.finish = Some(f.into()); }
        Ok(out)
    }
    fn finish(&mut self) -> Result<Vec<Value>, ModelError> {
        if self.done { return Ok(vec![]); }
        self.done = true;
        let Some(finish) = self.finish.clone() else { return Err(ModelError::Transient) };
        if finish == "MAX_TOKENS" { return Ok(vec![json!({"type":"response.incomplete"})]); }
        if finish != "STOP" && self.text.is_empty() && self.calls.is_empty() { return Ok(vec![failed(&format!("Gemini 没有给出回答（{finish}）"))]); }
        let mut out = vec![];
        if let Some(sig) = self.text_signature.take() { out.push(done(json!({"type":"reasoning",ORIGIN:GEMINI,"thought_signature":sig}))); }
        if !self.text.is_empty() { out.push(done(assistant_message(&self.text))); }
        out.extend(self.calls.drain(..).map(done));
        let u = &self.usage;
        let n = |k: &str| u[k].as_u64().unwrap_or(0);
        out.push(completed(json!({"input_tokens":n("promptTokenCount"),"output_tokens":n("candidatesTokenCount") + n("thoughtsTokenCount"),
            "input_tokens_details":{"cached_tokens":n("cachedContentTokenCount")},"server_tool_use":{"tool_search":self.searches}})));
        Ok(out)
    }
}

// ---------- 统一成 Responses 事件 ----------

fn assistant_message(text: &str) -> Value { json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":text}]}) }
fn done(item: Value) -> Value { json!({"type":"response.output_item.done","item":item}) }
fn completed(usage: Value) -> Value { json!({"type":"response.completed","response":{"output":[],"usage":usage}}) }
fn failed(message: &str) -> Value { json!({"type":"response.failed","response":{"error":{"message":message}}}) }

/// 流里的错误事件：限流、过载、服务端错误按网络问题重试，其余照常报错
fn stream_error(v: &Value) -> ModelError {
    let e = &v["error"];
    let code = e["code"].as_u64().unwrap_or(0);
    let kind = format!("{} {}", e["type"].as_str().unwrap_or_default(), e["status"].as_str().unwrap_or_default()).to_lowercase();
    if code == 429 || code >= 500 || ["overloaded", "rate_limit", "api_error", "unavailable", "resource_exhausted", "internal"].iter().any(|k| kind.contains(k)) { ModelError::Transient } else { api_error(v) }
}

enum Adapter { Chat(ChatStream), Anthropic(AnthropicStream), Gemini(GeminiStream) }
impl Adapter {
    fn feed(&mut self, data: &str) -> Result<Vec<Value>, ModelError> {
        match self { Self::Chat(s) => s.feed(data), Self::Anthropic(s) => s.feed(data), Self::Gemini(s) => s.feed(data) }
    }
    fn finish(&mut self) -> Result<Vec<Value>, ModelError> {
        match self { Self::Chat(s) => s.finish(), Self::Anthropic(s) => s.finish(), Self::Gemini(s) => s.finish() }
    }
}

/// 把这家的 SSE 流翻成 Responses 事件流
pub(crate) fn events<'a, S, E>(kind: Kind, inner: S) -> super::Events<'a>
where S: Stream<Item = Result<eventsource_stream::Event, E>> + Send + 'a, E: Send + 'a {
    let adapter = match kind { Kind::Anthropic => Adapter::Anthropic(Default::default()), Kind::Gemini => Adapter::Gemini(Default::default()), _ => Adapter::Chat(Default::default()) };
    let state = (Box::pin(inner), adapter, VecDeque::<Result<Value, ModelError>>::new(), false);
    Box::pin(futures_util::stream::unfold(state, |(mut inner, mut adapter, mut queue, mut ended)| async move {
        loop {
            if let Some(v) = queue.pop_front() { return Some((v, (inner, adapter, queue, ended))); }
            if ended { return None; }
            let result = match inner.next().await {
                Some(Ok(event)) if event.data.trim().is_empty() => continue,
                Some(Ok(event)) => adapter.feed(&event.data),
                Some(Err(_)) => Err(ModelError::Transient),
                None => { ended = true; adapter.finish() }
            };
            match result {
                Ok(values) => queue.extend(values.into_iter().map(Ok)),
                Err(error) => { queue.push_back(Err(error)); ended = true; }
            }
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(input: Vec<Item>, tools: Vec<Value>) -> Request {
        Request { instructions: "说明".into(), input, tools, model: "m".into(), effort: "high".into(), max_output_tokens: 100, cache_key: "k".into() }
    }
    fn history() -> Vec<Item> {
        vec![
            Item::message("user", "你好"),
            Item::ProviderItem { value: json!({"type":"reasoning","id":"rs","encrypted_content":"gpt",ORIGIN:"chatgpt"}) },
            Item::ProviderItem { value: assistant_message("我看看") },
            Item::Call { id: "c1".into(), name: "shell".into(), arguments: "{\"cmd\":\"ls\"}".into() },
            Item::ToolResult { id: "c1".into(), content: json!([{"type":"input_text","text":"a.txt"},{"type":"input_image","image_url":"data:image/png;base64,AA=="}]) },
            Item::Notification { text: "任务完成".into() },
        ]
    }
    fn tools() -> Vec<Value> { vec![json!({"type":"function","name":"shell","description":"跑命令","parameters":{"type":"object"}}), json!({"type":"web_search"})] }

    async fn run(kind: Kind, chunks: &[&str]) -> Vec<Result<Value, ModelError>> {
        let list: Vec<Result<eventsource_stream::Event, ()>> = chunks.iter().map(|d| Ok(eventsource_stream::Event { data: d.to_string(), ..Default::default() })).collect();
        events(kind, futures_util::stream::iter(list)).collect().await
    }
    fn items(out: &[Result<Value, ModelError>]) -> Vec<Value> {
        out.iter().filter_map(|r| r.as_ref().ok()).filter(|v| v["type"] == "response.output_item.done").map(|v| v["item"].clone()).collect()
    }

    #[tokio::test]
    async fn chat_request_and_stream() {
        let body = chat_body(&req(history(), tools()));
        let m = body["messages"].as_array().unwrap();
        assert_eq!(m[0]["role"], "system");
        assert_eq!(m[2]["role"], "assistant"); assert_eq!(m[2]["content"], "我看看");
        assert_eq!(m[2]["tool_calls"][0]["function"]["name"], "shell");
        assert!(m[2].get("reasoning_content").is_none(), "别家的推理不回传");
        assert_eq!(m[3], json!({"role":"tool","tool_call_id":"c1","content":"a.txt"}));
        assert_eq!(m[4]["content"][1]["image_url"]["url"], "data:image/png;base64,AA==");
        assert!(m[5]["content"].as_str().unwrap().starts_with("[系统通知]"));
        assert_eq!(body["tools"].as_array().unwrap().len(), 1, "托管搜索不发给 Chat Completions");
        assert_eq!(body["reasoning_effort"], "high");

        let out = run(Kind::ChatCompletions, &[
            r#"{"choices":[{"delta":{"reasoning_content":"想"}}]}"#,
            r#"{"choices":[{"delta":{"content":"好的"}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"x1","function":{"name":"shell","arguments":"{\"cmd\""}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":":\"ls\"}"}}]},"finish_reason":"tool_calls"}]}"#,
            r#"{"choices":[],"usage":{"prompt_tokens":50,"completion_tokens":5,"prompt_cache_hit_tokens":40}}"#,
            "[DONE]",
        ]).await;
        let it = items(&out);
        assert_eq!(it[0]["reasoning_content"], "想"); assert_eq!(it[0][ORIGIN], CHAT);
        assert_eq!(it[1]["content"][0]["text"], "好的");
        assert_eq!(it[2], json!({"type":"function_call","call_id":"x1","name":"shell","arguments":"{\"cmd\":\"ls\"}"}));
        let last = out.last().unwrap().as_ref().unwrap();
        assert_eq!(last["response"]["usage"]["input_tokens_details"]["cached_tokens"], 40);
        // 回传给同一种格式时带上 reasoning_content
        let mut again = vec![Item::message("user", "嗨")];
        again.extend(it.iter().map(|v| Item::from_wire(v.clone())));
        let body = chat_body(&req(again, vec![]));
        assert_eq!(body["messages"][2]["reasoning_content"], "想");
        // 没结束就断了：重试
        assert!(matches!(run(Kind::ChatCompletions, &[r#"{"choices":[{"delta":{"content":"半"}}]}"#]).await.last().unwrap(), Err(ModelError::Transient)));
    }

    #[tokio::test]
    async fn anthropic_request_and_stream() {
        let body = anthropic_body(&req(history(), tools()));
        let m = body["messages"].as_array().unwrap();
        assert_eq!(m.len(), 3, "同一方连续的条目合成一段");
        assert_eq!(m[1]["content"][0], json!({"type":"text","text":"我看看"}));
        assert_eq!(m[1]["content"][1]["input"]["cmd"], "ls");
        assert_eq!(m[2]["content"][0]["type"], "tool_result");
        assert_eq!(m[2]["content"][0]["content"][1]["source"]["media_type"], "image/png");
        assert_eq!(m[2]["content"][1]["type"], "text");
        assert_eq!(body["system"], "说明"); assert_eq!(body["thinking"]["type"], "adaptive"); assert_eq!(body["output_config"]["effort"], "high");
        assert_eq!(body["tools"][1]["type"], "web_search_20260318");

        let out = run(Kind::Anthropic, &[
            r#"{"type":"message_start","message":{"usage":{"input_tokens":10,"cache_read_input_tokens":90,"cache_creation_input_tokens":0}}}"#,
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"SIG"}}"#,
            r#"{"type":"content_block_stop","index":0}"#,
            r#"{"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}"#,
            r#"{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"好"}}"#,
            r#"{"type":"content_block_stop","index":1}"#,
            r#"{"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"toolu_1","name":"shell","input":{}}}"#,
            r#"{"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{\"cmd\":\"ls\"}"}}"#,
            r#"{"type":"content_block_stop","index":2}"#,
            r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":7}}"#,
            r#"{"type":"message_stop"}"#,
        ]).await;
        let it = items(&out);
        assert_eq!(it[0]["block"]["signature"], "SIG");
        assert_eq!(it[2]["arguments"], "{\"cmd\":\"ls\"}");
        let usage = &out.last().unwrap().as_ref().unwrap()["response"]["usage"];
        assert_eq!(usage["input_tokens"], 100); assert_eq!(usage["input_tokens_details"]["cached_tokens"], 90); assert_eq!(usage["output_tokens"], 7);
        // 思考块原样还给 Claude，排在文字和调用前面；发给 Responses 时去掉
        let back: Vec<Item> = std::iter::once(Item::message("user", "嗨")).chain(it.iter().map(|v| Item::from_wire(v.clone())))
            .chain([Item::ToolResult { id: "toolu_1".into(), content: json!("ok") }]).collect();
        let body = anthropic_body(&req(back.clone(), vec![]));
        assert_eq!(body["messages"][1]["content"][0]["type"], "thinking");
        assert_eq!(body["messages"][1]["content"][2]["type"], "tool_use");
        assert!(back[1].wire_for(false).is_none() && back[2].wire_for(false).is_some());
        assert!(matches!(run(Kind::Anthropic, &[r#"{"type":"error","error":{"type":"overloaded_error","message":"忙"}}"#]).await.last().unwrap(), Err(ModelError::Transient)));
    }

    #[tokio::test]
    async fn gemini_request_and_stream() {
        let body = gemini_body(&req(history(), tools()));
        let c = body["contents"].as_array().unwrap();
        assert_eq!(c[1]["role"], "model");
        assert_eq!(c[1]["parts"][1]["functionCall"], json!({"name":"shell","args":{"cmd":"ls"},"id":"c1"}));
        assert_eq!(c[2]["parts"][0]["functionResponse"]["name"], "shell");
        assert_eq!(c[2]["parts"][1]["inlineData"]["mimeType"], "image/png");
        assert_eq!(body["tools"][1], json!({"googleSearch":{}}));
        assert_eq!(body["generationConfig"]["thinkingConfig"]["thinkingLevel"], "high");

        let out = run(Kind::Gemini, &[
            r#"{"candidates":[{"content":{"role":"model","parts":[{"text":"好"}]}}]}"#,
            r#"{"candidates":[{"content":{"role":"model","parts":[{"functionCall":{"name":"shell","args":{"cmd":"ls"}},"thoughtSignature":"SIG"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":20,"candidatesTokenCount":3,"thoughtsTokenCount":2}}"#,
        ]).await;
        let it = items(&out);
        assert_eq!(it[0]["content"][0]["text"], "好");
        assert_eq!(it[1]["thought_signature"], "SIG");
        assert!(it[2]["call_id"].as_str().unwrap().starts_with(GEMINI_LOCAL_ID));
        assert_eq!(out.last().unwrap().as_ref().unwrap()["response"]["usage"]["output_tokens"], 5);
        // 签名贴回到它那次调用上，本地编号不回传
        let back: Vec<Item> = std::iter::once(Item::message("user", "嗨")).chain(it.iter().map(|v| Item::from_wire(v.clone()))).collect();
        let body = gemini_body(&req(back, vec![]));
        let part = &body["contents"][1]["parts"][1];
        assert_eq!(part["thoughtSignature"], "SIG"); assert!(part["functionCall"].get("id").is_none());
    }
}
