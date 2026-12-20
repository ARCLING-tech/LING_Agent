//! 远程桌面：远程网页的「电脑」页。运行主机上 x11vnc 只听 127.0.0.1:5900，
//! 这里使用与消息页共用的设备登录（cookie）把 WebSocket 原样转发过去，网页里用 noVNC 显示。
//! 先点「接管电脑」才连画面；接管期间 LING 的网页、桌面工具停下等（ling_store::desk_hold）。
use super::{Json, Reply, S, remember, remembered, token, verify_password};
use axum::{
    extract::{
        Query, State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    http::{HeaderMap, StatusCode},
    response::{Html, IntoResponse, Response},
};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use ling_store::desk_hold;
use std::{collections::HashMap, time::Duration};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const VNC: &str = "127.0.0.1:5900";

pub(super) async fn page() -> impl IntoResponse {
    (
        [("cache-control", "no-store")],
        Html(include_str!("../../../integrations/remote/desk.html")),
    )
}

pub(super) async fn script() -> impl IntoResponse {
    (
        [
            ("content-type", "text/javascript; charset=utf-8"),
            ("cache-control", "no-cache"),
        ],
        include_str!("../../../integrations/remote/novnc.js"),
    )
}

/// 校验密码并记住设备。
pub(super) async fn login(State(d): S, Json(v): Json<Value>) -> Reply<(HeaderMap, Json<Value>)> {
    verify_password(&d, &v).await?;
    let _guard = d.login_lock.lock().await;
    Ok((remember(&d)?, Json(json!({"ok":true}))))
}

/// 接管电脑：要已登录的设备；拿到令牌，之后连画面、续约、交还都带着它
pub(super) async fn take(State(d): S, h: HeaderMap) -> Reply<Json<Value>> {
    if !remembered(&d, &h) {
        return Err((StatusCode::UNAUTHORIZED, "本设备登录已失效，请重新输入密码"));
    }
    let t = uuid::Uuid::new_v4().simple().to_string();
    desk_hold::take(&t);
    d.log("用户用手机接管了电脑，LING 的网页、桌面操作先停下等");
    Ok(Json(json!({"token":t})))
}

pub(super) async fn pulse(h: HeaderMap) -> Reply<StatusCode> {
    if desk_hold::pulse(token(&h)) { Ok(StatusCode::NO_CONTENT) } else { Err((StatusCode::UNAUTHORIZED, "接管已结束")) }
}

pub(super) async fn leave(State(d): S, h: HeaderMap) -> StatusCode {
    if desk_hold::leave(token(&h)) {
        d.log("用户交还了电脑");
    }
    StatusCode::NO_CONTENT
}

/// 画面和输入框两条连接：设备登录 + 接管令牌（WebSocket 没法带请求头，令牌放网址 ?t=）
fn admitted(d: &super::Desk, h: &HeaderMap, q: &HashMap<String, String>) -> bool {
    remembered(d, h) && q.get("t").is_some_and(|t| desk_hold::valid(t))
}

/// 接管结束（交还、过期、被新的一次顶掉）时返回，用来断开连接
async fn ended(t: String) {
    while desk_hold::valid(&t) {
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// 光标在不在输入框：连着时跑 desk_focus.py，把它每行 JSON 原样推给页面，页面再叫 App 弹出 / 收起键盘。
pub(super) async fn focus(State(d): S, h: HeaderMap, Query(q): Query<HashMap<String, String>>, ws: WebSocketUpgrade) -> Response {
    if !admitted(&d, &h, &q) {
        return (StatusCode::UNAUTHORIZED, "没有接管电脑").into_response();
    }
    let t = q["t"].clone();
    ws.max_message_size(1024).on_upgrade(move |s| watch_focus(s, t))
}

async fn watch_focus(mut socket: WebSocket, t: String) {
    use tokio::io::AsyncBufReadExt;
    let child = tokio::process::Command::new("python3")
        .arg("-c")
        .arg(include_str!("../../../integrations/remote/desk_focus.py"))
        .env("DISPLAY", std::env::var("DISPLAY").unwrap_or_else(|_| ":0".into()))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn();
    let Ok(mut child) = child else { return };
    let Some(out) = child.stdout.take() else { return };
    let mut lines = tokio::io::BufReader::new(out).lines();
    let over = ended(t);
    tokio::pin!(over);
    loop {
        tokio::select! {
            _ = &mut over => break,
            line = lines.next_line() => match line {
                Ok(Some(l)) => if socket.send(Message::Text(l.into())).await.is_err() { break },
                _ => break,
            },
            m = socket.recv() => match m {
                Some(Ok(Message::Text(t))) => typing(&t).await,
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                _ => {}
            },
        }
    }
}

/// 手机键盘打的字：放进运行主机剪贴板再按 Ctrl+V，绕开运行主机上的拼音输入法，中文也能进；
/// 退格、回车直接按键。都在 LING 后台这边按顺序做，不会和 VNC 那条路抢先后。
async fn typing(message: &str) {
    let Ok(v) = serde_json::from_str::<Value>(message) else { return };
    let run = |program: &str, args: &[&str]| {
        let mut c = tokio::process::Command::new(program);
        c.args(args)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        c
    };
    if let Some(text) = v["type"].as_str().filter(|t| !t.is_empty() && t.len() <= 4096) {
        let Ok(mut clip) = run("xclip", &["-selection", "clipboard"]).stdin(std::process::Stdio::piped()).spawn() else { return };
        if let Some(mut stdin) = clip.stdin.take() {
            let _ = stdin.write_all(text.as_bytes()).await;
        }
        // xclip 前台进程退出时已经占好剪贴板，不用再等（实测连贴 20 个字不丢不乱）
        let _ = clip.wait().await;
        let _ = run("xdotool", &["key", "--clearmodifiers", "ctrl+v"]).status().await;
    } else if let Some(key) = v["key"].as_str().filter(|k| matches!(*k, "BackSpace" | "Return")) {
        let _ = run("xdotool", &["key", "--clearmodifiers", key]).status().await;
    }
}

pub(super) async fn socket(State(d): S, h: HeaderMap, Query(q): Query<HashMap<String, String>>, ws: WebSocketUpgrade) -> Response {
    if !admitted(&d, &h, &q) {
        return (StatusCode::UNAUTHORIZED, "没有接管电脑").into_response();
    }
    let t = q["t"].clone();
    ws.protocols(["binary"])
        .max_message_size(1 << 20)
        .on_upgrade(move |s| pump(s, t))
}

async fn pump(socket: WebSocket, t: String) {
    let Ok(tcp) = tokio::net::TcpStream::connect(VNC).await else {
        return;
    };
    let _ = tcp.set_nodelay(true);
    let (mut from_vnc, mut to_vnc) = tcp.into_split();
    let (mut to_web, mut from_web) = socket.split();
    let up = async {
        while let Some(Ok(m)) = from_web.next().await {
            match m {
                Message::Binary(b) => {
                    if to_vnc.write_all(&b).await.is_err() {
                        break;
                    }
                }
                Message::Close(_) => break,
                _ => {}
            }
        }
    };
    let down = async {
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            match from_vnc.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if to_web.send(Message::Binary(buf[..n].to_vec().into())).await.is_err() {
                        break;
                    }
                }
            }
        }
        let _ = to_web.close().await;
    };
    tokio::select! { _ = up => {}, _ = down => {}, _ = ended(t) => {} }
}
