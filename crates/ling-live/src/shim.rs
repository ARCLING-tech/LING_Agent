//! 给 FreeFall 决策端用的本机模型地址（只听 127.0.0.1）：它按 OpenAI Chat Completions 的样子来问，
//! 这里换成配置中指定的模型请求，
//! 再按 Chat Completions 的流式格式一段段回给它。FreeFall 那边用 `openai-compatible:<模型>`，代码不用改。

use std::{convert::Infallible, sync::Arc};

use anyhow::Result;
use axum::{Json, Router, body::Body, extract::State, http::{HeaderMap, StatusCode, header}, response::{IntoResponse, Response}, routing::post};
use ling_model::{Client, Event, Item, Request};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

pub type Log = Arc<dyn Fn(&str) + Send + Sync>;
/// 决策端最后一句 `done "…"` 的话：FreeFall 不把它发给手，从模型输出里取出来，交回时当结果说明
pub type DoneNote = Arc<std::sync::Mutex<Option<String>>>;

/// 模型这一步的输出里有 `done "…"` 就取出引号里的话
pub(crate) fn done_text(said: &str) -> Option<String> {
    let line = said.lines().map(str::trim).find(|l| l.starts_with("done "))?;
    let rest = line["done ".len()..].trim();
    let text = rest.strip_prefix('"').map(|r| r.strip_suffix('"').unwrap_or(r)).unwrap_or(rest).trim();
    (!text.is_empty()).then(|| text.to_string())
}

#[derive(Clone)]
struct Shim { key: String, model: String, effort: String, client: Client, log: Log, done: DoneNote }

/// 开在 127.0.0.1 的随机端口上，返回端口；stop 取消时关掉
pub async fn serve(key: String, model: String, effort: String, client: Client, log: Log, done: DoneNote, stop: CancellationToken) -> Result<u16> {
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
    let port = listener.local_addr()?.port();
    let app = Router::new().route("/v1/chat/completions", post(complete)).with_state(Shim { key, model, effort, client, log, done });
    tokio::spawn(async move { let _ = axum::serve(listener, app).with_graceful_shutdown(stop.cancelled_owned()).await; });
    Ok(port)
}

/// Chat Completions 的 messages → LING 的请求：system 拼成说明，user 带图的写成「文字 + 图」
/// LING 的规矩，接在 FreeFall 自己的系统提示词后面：只写一次、整段过程都有效，跟着缓存走，不每句都附
const CAPSULE_NOTE: &str = "屏幕最上面那条深色圆角输入条（右边有五根竖线和一个白色圆按钮）和它下面的深色小条，是你自己显示给用户看的输入条和回话，不是要操作的东西：忽略它，别点它，也别往里打字。";
const LING_NOTE: &str = "用户坐在电脑前跟你说话，多半是中文语音识别转的字，常有同音错字（也可能是在屏幕顶部打的字）。这时用户说的几乎都是让你直接操作电脑，按「用户在操作电脑时最可能想说什么」来理解：比如「翻译」「多翻译」「翻译点」其实是「往下翻」「多往下翻点」，「调下一点」是「往下调一点」；字面意思和眼前的屏幕对不上时，别照字面去做（比如别去开翻译）。你 say 的话显示在屏幕顶部：只用中文，一句，越短越好，比如「好了」「已打开浏览器」。要用户扫码、输验证码、接管时，直接说清要用户做什么。用户问问题（「你在干什么」「做到哪了」「好了没」）时只用 say 简短回答，不要动电脑。用户说到哪就做到哪，不要自己瞎猜、做过头：可以琢磨用户这一句是什么意思（语音识别可能不准），但不要猜用户下一步想干什么，更不要自己随意去做另一步。只做用户这句话要的事，做完就 done（比如只让打开浏览器，就不要再点里面的任何东西）；指令含糊、屏幕上有几个都可能是（比如「点第一个」）时，先 say 问一句，不要猜着点。确认过一次就算数，不要反复验证同一件事。";
/// 卡住时换办法；退出程序走菜单（Mac 的 Chrome 短按 ⌘Q 只弹「请按住 ⌘Q」，而 FreeFall 的 hold 只能按住修饰键，按不住 Q）
const STUCK_NOTE: &str = "屏幕上出现提示（比如「请按住 ⌘Q」「再按一次退出」）时先照提示做。同一个办法试了两次屏幕还是没变、事还没成，就换别的办法，不要一直重复同一招。";
fn quit_note() -> &'static str {
    if cfg!(target_os = "macos") {
        "要退出程序时，点屏幕左上角菜单栏里的程序名，再点里面的「退出」（Quit）；不要用 ⌘Q，有的程序（比如 Chrome）短按 ⌘Q 只会弹「请按住 ⌘Q」而不退出。"
    } else if cfg!(target_os = "windows") {
        "要退出程序时，先点一下它的窗口，再按 alt+f4，或者点窗口右上角的 ×。"
    } else {
        "要退出程序时，点窗口右上角的关闭按钮（×），或者用程序自己菜单里的「退出」（Quit）。"
    }
}


pub(crate) fn to_request(body: &Value, model: &str, effort: &str) -> Request {
    let mut instructions = Vec::new();
    let mut input = Vec::new();
    for m in body["messages"].as_array().into_iter().flatten() {
        let role = m["role"].as_str().unwrap_or("user");
        let (mut text, mut images) = (Vec::new(), Vec::new());
        match &m["content"] {
            Value::String(t) => text.push(t.clone()),
            Value::Array(parts) => for p in parts {
                match p["type"].as_str() {
                    Some("text") => text.push(p["text"].as_str().unwrap_or_default().to_string()),
                    Some("image_url") => if let Some(u) = p["image_url"]["url"].as_str().or(p["image_url"].as_str()) { images.push(u.to_string()) },
                    _ => {}
                }
            },
            _ => {}
        }
        let text = text.join("\n");
        match role {
            "system" | "developer" => instructions.push(text),
            "assistant" => input.push(Item::message("assistant", text)),
            _ if !images.is_empty() => input.push(Item::TaskImages { text, images }),
            _ => input.push(Item::message("user", text)),
        }
    }
    let max = body["max_tokens"].as_u64().or(body["max_completion_tokens"].as_u64()).unwrap_or(800) as usize;
    // DeepSeek 的思考也算在回答长度里，FreeFall 只给 600：不是 GPT 时多留 4000 给思考（实测 low 也会被截断）
    let max = if model.starts_with("gpt-") { max } else { max + 4000 };
    instructions.push(LING_NOTE.to_string());
    instructions.push(STUCK_NOTE.to_string());
    instructions.push(quit_note().to_string());
    // Linux（X11）截屏没法把胶囊排除掉，跟模型说一声（Mac、Windows 截屏里看不到它）
    if cfg!(target_os = "linux") { instructions.push(CAPSULE_NOTE.to_string()); }
    Request { instructions: instructions.join("\n\n"), input, tools: vec![], model: model.into(), effort: effort.into(), max_output_tokens: max.max(256), cache_key: "ling-live".into() }
}

fn chunk(v: Value) -> Result<axum::body::Bytes, Infallible> { Ok(format!("data: {v}\n\n").into()) }

async fn complete(State(s): State<Shim>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    let ok = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).is_some_and(|v| v == format!("Bearer {}", s.key));
    if !ok { return (StatusCode::UNAUTHORIZED, "bad key").into_response(); }
    let request = to_request(&body, &s.model, &s.effort);
    let cancel = CancellationToken::new();
    let mut events = s.client.stream(request, cancel.clone());
    let (model, log, done) = (s.model.clone(), s.log.clone(), s.done.clone());
    let started = std::time::Instant::now();
    let stream = async_stream(move |tx| async move {
        let _guard = cancel.drop_guard();
        let mut first: Option<f64> = None;
        let mut said = String::new();
        while let Some(event) = events.recv().await {
            match event {
                Ok(Event::Text(delta)) => {
                    first.get_or_insert(started.elapsed().as_secs_f64());
                    said.push_str(&delta);
                    if tx.send(chunk(json!({"object":"chat.completion.chunk","model":model,"choices":[{"index":0,"delta":{"content":delta}}]}))).await.is_err() { return; }
                }
                Ok(Event::Completed { usage, .. }) => {
                    // 每一步模型想了什么、做了什么都记下来（「听不懂」时要能看出是哪一步出的岔子）
                    let cached = usage["input_tokens_details"]["cached_tokens"].as_u64().unwrap_or(0);
                    log(&format!("Computer Live 模型：首字 {:.1} 秒、共 {:.1} 秒，输入 {}（缓存 {cached}）输出 {}：{}", first.unwrap_or(0.0), started.elapsed().as_secs_f64(),
                        usage["input_tokens"], usage["output_tokens"], said.trim().replace('\n', " ⏎ ").chars().take(400).collect::<String>()));
                    if let Some(text) = done_text(&said) && let Ok(mut slot) = done.lock() { *slot = Some(text); }
                    let usage = json!({"prompt_tokens":usage["input_tokens"],"completion_tokens":usage["output_tokens"]});
                    let _ = tx.send(chunk(json!({"object":"chat.completion.chunk","model":model,"choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":usage}))).await;
                    let _ = tx.send(Ok("data: [DONE]\n\n".into())).await;
                    return;
                }
                Ok(_) => {}
                Err(e) => {
                    log(&format!("Computer Live 模型出错：{e}"));
                    let _ = tx.send(chunk(json!({"error":{"message":e.to_string()}}))).await;
                    return;
                }
            }
        }
    });
    Response::builder().header(header::CONTENT_TYPE, "text/event-stream").header(header::CACHE_CONTROL, "no-cache").body(Body::from_stream(stream)).unwrap()
}

/// 用一个后台任务往通道里写，读的那头当成流交给 HTTP 回复
fn async_stream<F, Fut>(f: F) -> impl futures_util::Stream<Item = Result<axum::body::Bytes, Infallible>>
where F: FnOnce(tokio::sync::mpsc::Sender<Result<axum::body::Bytes, Infallible>>) -> Fut, Fut: std::future::Future<Output = ()> + Send + 'static {
    let (tx, rx) = tokio::sync::mpsc::channel(64);
    tokio::spawn(f(tx));
    futures_util::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|item| (item, rx)) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chat_messages_become_a_ling_request() {
        let body = json!({"max_tokens":300,"messages":[
            {"role":"system","content":"你是手"},
            {"role":"user","content":[{"type":"image_url","image_url":{"url":"data:image/jpeg;base64,AA"}},{"type":"text","text":"点允许"}]},
            {"role":"assistant","content":"click 1 2"},
            {"role":"user","content":"好了吗"}]});
        let r = to_request(&body, "gpt-6.2-sol", "low");
        assert!(r.instructions.starts_with("你是手\n\n用户坐在电脑前"));
        assert_eq!((r.instructions.split("\n\n").next().unwrap(), r.model.as_str(), r.effort.as_str(), r.max_output_tokens), ("你是手", "gpt-6.2-sol", "low", 300));
        assert_eq!(r.input.len(), 3);
        assert!(matches!(&r.input[0], Item::TaskImages { text, images } if text == "点允许" && images[0].starts_with("data:image/jpeg")));
        assert!(matches!(&r.input[1], Item::Message { role, text } if role == "assistant" && text == "click 1 2"));
        assert!(matches!(&r.input[2], Item::Message { role, text } if role == "user" && text == "好了吗"));
    }
}

#[cfg(test)]
#[tokio::test]
async fn shim_routes_to_the_explicit_live_model() -> anyhow::Result<()> {
    use ling_store::{Backend, Config, Kind, Model};
    let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", upstream.local_addr()?);
    let receiver = Router::new().route("/chat/completions", post(|Json(body): Json<Value>| async move {
        assert_eq!(body["model"], "live-mock");
        "data: {\"choices\":[{\"delta\":{\"content\":\"完成\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"
    }));
    let server = tokio::spawn(async move { axum::serve(upstream, receiver).await });
    let mut config = Config::default();
    config.providers.push(Backend::new("live", Kind::ChatCompletions, url));
    let role = Model { provider: Some("live".into()), model: "live-mock".into(), effort: String::new() };
    let cancel = CancellationToken::new();
    let port = serve("fake-local".into(), role.model.clone(), role.effort.clone(), Client::configured(&config, &role), Arc::new(|_| {}), Default::default(), cancel.clone()).await?;
    let client = reqwest::Client::new();
    let result = client.post(format!("http://127.0.0.1:{port}/v1/chat/completions"))
        .bearer_auth("fake-local")
        .json(&json!({"model":"ignored","messages":[{"role":"user","content":"写一句结果"}],"stream":true}))
        .send().await?.error_for_status()?.text().await?;
    assert!(result.contains("完成"));
    cancel.cancel();
    server.abort();
    Ok(())
}

#[cfg(test)]
mod done_tests {
    use super::done_text;
    #[test]
    fn picks_the_done_line() {
        assert_eq!(done_text("wait 3000\ndone \"已打开并播放\""), Some("已打开并播放".into()));
        assert_eq!(done_text("click 1 2"), None);
        assert_eq!(done_text("done \"\""), None);
    }
}
