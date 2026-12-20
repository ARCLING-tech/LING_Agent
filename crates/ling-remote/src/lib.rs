//! 远程网页提供设备登录、聊天、桌面和局域网 HTTPS。
mod desk;
mod chat;
#[cfg(target_os = "linux")]
mod lan;

use axum::{
    Router,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, StatusCode},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use ring::pbkdf2;
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    num::NonZeroU32,
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

pub type Reply<T> = Result<T, (StatusCode, &'static str)>;

/// 设备登录（密码 + 记住本设备的 cookie），电脑、消息两页共用。
pub struct Desk {
    store: ling_store::Store,
    username: String,
    salt: Vec<u8>,
    verifier: Vec<u8>,
    remembered_file: std::path::PathBuf,
    login_lock: tokio::sync::Mutex<()>,
    attempts: Mutex<VecDeque<Instant>>,
}
impl Desk {
    pub fn new(store: ling_store::Store, salt: Vec<u8>, verifier: Vec<u8>, remembered_file: std::path::PathBuf) -> Self {
        Self {
            store,
            username: "owner".into(),
            salt,
            verifier,
            remembered_file,
            login_lock: Default::default(),
            attempts: Mutex::default(),
        }
    }
    /// 登录互斥锁：同一时间只处理一次登录
    pub fn login_lock(&self) -> &tokio::sync::Mutex<()> {
        &self.login_lock
    }
    fn log(&self, line: &str) {
        let _ = self.store.log(line);
    }
}

pub struct Json<T>(pub T);
impl<S: Send + Sync> axum::extract::FromRequest<S> for Json<Value> {
    type Rejection = StatusCode;
    async fn from_request(req: axum::extract::Request, state: &S) -> Result<Self, StatusCode> {
        if req
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.split(';').next())
            != Some("application/json")
        {
            return Err(StatusCode::UNSUPPORTED_MEDIA_TYPE);
        }
        let bytes = axum::body::Bytes::from_request(req, state)
            .await
            .map_err(|_| StatusCode::PAYLOAD_TOO_LARGE)?;
        serde_json::from_slice(&bytes)
            .map(Json)
            .map_err(|_| StatusCode::BAD_REQUEST)
    }
}
impl IntoResponse for Json<Value> {
    fn into_response(self) -> Response {
        (
            [
                ("content-type", "application/json"),
                ("cache-control", "no-store"),
            ],
            self.0.to_string(),
        )
            .into_response()
    }
}
type S = State<Arc<Desk>>;
pub fn token(h: &HeaderMap) -> &str {
    h.get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .unwrap_or("")
}
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
const DEVICE_COOKIE: &str = "__Secure-ling_device";
const REMEMBER_SECONDS: u64 = 180 * 86400;

fn device_digest(d: &Desk, value: &str) -> Vec<u8> {
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, &d.verifier);
    ring::hmac::sign(&key, value.as_bytes()).as_ref().to_vec()
}

pub fn remembered(d: &Desk, headers: &HeaderMap) -> bool {
    let Some(value) = headers
        .get("cookie")
        .and_then(|h| h.to_str().ok())
        .and_then(|h| {
            h.split(';')
                .filter_map(|c| c.trim().split_once('='))
                .find(|(name, _)| *name == DEVICE_COOKIE)
                .map(|(_, value)| value)
        })
    else {
        return false;
    };
    let valid_time = value
        .split_once('.')
        .and_then(|(expiry, _)| expiry.parse::<u64>().ok())
        .is_some_and(|expiry| expiry > now_ms() / 1000);
    valid_time
        && std::fs::read(&d.remembered_file).is_ok_and(|hash| hash == device_digest(d, value))
}

async fn session(State(d): S, h: HeaderMap) -> Json<Value> {
    Json(json!({"remembered": remembered(&d, &h)}))
}

/// 记住本设备 180 天：发新 cookie，只保存它的摘要（同一时间只认一台设备）。
pub fn remember(d: &Desk) -> Reply<HeaderMap> {
    let value = format!(
        "{}.{}",
        now_ms() / 1000 + REMEMBER_SECONDS,
        uuid::Uuid::new_v4().simple()
    );
    if ling_store::private_write(&d.remembered_file, &device_digest(d, &value)).is_err() {
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            "保存设备登录失败，请重试",
        ));
    }
    let mut headers = HeaderMap::new();
    headers.insert("set-cookie", format!("{DEVICE_COOKIE}={value}; Path=/remote/; Max-Age={REMEMBER_SECONDS}; Secure; HttpOnly; SameSite=Strict").parse().unwrap());
    Ok(headers)
}

pub async fn verify_password(d: &Desk, v: &Value) -> Reply<()> {
    {
        let mut a = d.attempts.lock().unwrap();
        let now = Instant::now();
        a.retain(|t| now.duration_since(*t) < Duration::from_secs(60));
        if a.len() >= 8 {
            return Err((
                StatusCode::TOO_MANY_REQUESTS,
                "尝试次数过多，请一分钟后再试",
            ));
        }
        a.push_back(now);
    }
    let password = v["password"].as_str().unwrap_or("").to_owned();
    let (salt, hash) = (d.salt.clone(), d.verifier.clone());
    let good = tokio::task::spawn_blocking(move || {
        pbkdf2::verify(
            pbkdf2::PBKDF2_HMAC_SHA256,
            NonZeroU32::new(210000).unwrap(),
            &salt,
            password.as_bytes(),
            &hash,
        )
        .is_ok()
    })
    .await
    .unwrap_or(false);
    if !good || v["username"] != d.username {
        return Err((StatusCode::UNAUTHORIZED, "账号或密码不正确"));
    }
    Ok(())
}

/// 生成网页登录所需的随机盐和密码摘要。
pub fn setup(home: &Path, password: &str) -> anyhow::Result<()> {
    use ring::rand::{SecureRandom, SystemRandom};
    anyhow::ensure!(password.chars().count() >= 12, "密码至少需要 12 个字符");
    let mut salt = [0; 16];
    SystemRandom::new().fill(&mut salt).map_err(|_| anyhow::anyhow!("无法生成随机盐"))?;
    let mut hash = [0; 32];
    pbkdf2::derive(pbkdf2::PBKDF2_HMAC_SHA256, NonZeroU32::new(210000).unwrap(), &salt, password.as_bytes(), &mut hash);
    std::fs::create_dir_all(home)?;
    ling_store::private_write(&home.join("remote-login"), format!("{}:{}", hex::encode(salt), hex::encode(hash)).as_bytes())
}

/// 读数据目录里的 remote-login（盐:摘要）。没有或格式不对就不开远程网页。
pub fn open(home: &Path, store: ling_store::Store) -> Option<Arc<Desk>> {
    chat::set_home(home);
    let Ok(record) = std::fs::read_to_string(home.join("remote-login")) else {
        return None;
    };
    let Some((salt, hash)) = record.trim().split_once(':') else {
        return None;
    };
    let (Ok(salt), Ok(verifier)) = (hex::decode(salt), hex::decode(hash)) else {
        return None;
    };
    if salt.len() != 16 || verifier.len() != 32 {
        return None;
    }
    let mut desk = Desk::new(store, salt, verifier, home.join("remote-device"));
    if let Some(username) = ling_store::Config::load(home).ok()?.remote.username {
        desk.username = username;
    }
    Some(Arc::new(desk))
}

/// 本模块自己的路由：入口页、设备登录状态、远程桌面、远程网页「消息」
fn routes() -> Router<Arc<Desk>> {
    let page = || async { Html(include_str!("../../../integrations/remote/index.html")) };
    Router::new()
        .route("/", get(page))
        .route("/session", get(session))
        .route("/desk", get(desk::page))
        .route("/desk/novnc.js", get(desk::script))
        .route("/desk/login", post(desk::login))
        .route("/chat", get(chat::page))
        .route("/chat/history", get(chat::history))
        .route("/chat/send", post(chat::send))
        .route("/chat/upload", post(chat::upload).layer(DefaultBodyLimit::max(100 << 20)))
        .route("/chat/file/{*rel}", get(chat::file))
        .route("/desk/take", post(desk::take))
        .route("/desk/pulse", post(desk::pulse))
        .route("/desk/leave", post(desk::leave))
        .route("/desk/ws", get(desk::socket))
        .route("/desk/focus", get(desk::focus))
}

/// 开远程网页：回环 47838（Funnel 转进来），Linux 上另开局域网 HTTPS 47839。必须在 tokio 运行时里调用。
pub fn start(home: &Path, d: Arc<Desk>) {
    #[cfg(target_os = "linux")]
    let public_host = ling_store::Config::load(home).unwrap_or_default().remote.host().to_owned();
    #[cfg(not(target_os = "linux"))]
    let _ = home;
    tokio::spawn(async move {
        let Ok(listener) = tokio::net::TcpListener::bind("127.0.0.1:47838").await else {
            d.log("远程网页端口打开失败");
            return;
        };
        let page = || async { Html(include_str!("../../../integrations/remote/index.html")) };
        let app = mount(routes().with_state(d.clone()), get(page))
            .layer(DefaultBodyLimit::max(16 * 1024));
        #[cfg(target_os = "linux")]
        if !public_host.is_empty() { tokio::spawn(lan::serve(app.clone(), public_host)); }
        let _ = axum::serve(listener, app).await;
    });
}

/// 公网 Funnel 先去掉 `/remote` 再转发，局域网入口 47839 原样转发整条路径。
/// axum 0.8 的 `nest("/remote", ..)` 只认 `/remote` 不认 `/remote/`，App 打开的正是后者，所以单独登记。
pub fn mount<S: Clone + Send + Sync + 'static>(
    api: Router<S>,
    page: axum::routing::MethodRouter<S>,
) -> Router<S> {
    Router::new()
        .merge(api.clone())
        .nest("/remote", api)
        .route("/remote/", page)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn page_answers_with_and_without_remote_prefix() {
        let page = || async { "page" };
        let api = Router::new()
            .route("/", get(page))
            .route("/session", get(|| async { "session" }));
        let app = mount(api, get(page));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        for (path, want) in [("/", "page"), ("/remote", "page"), ("/remote/", "page"),
                             ("/session", "session"), ("/remote/session", "session")] {
            let r = client.get(format!("http://{addr}{path}")).send().await.unwrap();
            assert_eq!(r.status(), 200, "{path}");
            assert_eq!(r.text().await.unwrap(), want, "{path}");
        }
        let r = client.get(format!("http://{addr}/remote/nothing")).send().await.unwrap();
        assert_eq!(r.status(), 404);
    }
    #[tokio::test]
    async fn desk_login_and_take_and_sockets_need_take() {
        let dir = tempfile::tempdir().unwrap();
        let salt = vec![5; 16];
        let mut verifier = vec![0; 32];
        pbkdf2::derive(pbkdf2::PBKDF2_HMAC_SHA256, NonZeroU32::new(210000).unwrap(), &salt, b"test-pass", &mut verifier);
        let d = Arc::new(Desk::new(ling_store::Store::open(dir.path(), "").unwrap(), salt, verifier, dir.path().join("remote-device")));
        let wrong = desk::login(State(d.clone()), Json(json!({"username":"owner","password":"nope"}))).await;
        assert!(matches!(wrong, Err((StatusCode::UNAUTHORIZED, _))));
        let Ok((headers, _)) = desk::login(State(d.clone()), Json(json!({"username":"owner","password":"test-pass"}))).await else { panic!("登录失败") };
        let cookie = headers["set-cookie"].to_str().unwrap().split(';').next().unwrap().to_owned();
        let mut device = HeaderMap::new();
        device.insert("cookie", cookie.parse().unwrap());
        assert!(remembered(&d, &device));
        // 没登录的设备连桌面转发被拒
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = mount(Router::new().route("/desk/ws", get(desk::socket)).route("/desk/focus", get(desk::focus)).route("/desk", get(desk::page)), get(desk::page)).with_state(d.clone());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let err = tokio_tungstenite::connect_async(format!("ws://{addr}/remote/desk/ws")).await.unwrap_err();
        assert!(err.to_string().contains("401"), "{err}");
        let err = tokio_tungstenite::connect_async(format!("ws://{addr}/remote/desk/focus")).await.unwrap_err();
        assert!(err.to_string().contains("401"), "{err}");
        let page = reqwest::get(format!("http://{addr}/remote/desk")).await.unwrap().text().await.unwrap();
        assert!(page.contains("/remote/desk/novnc.js"));
        // 接管电脑：没登录的设备不行；登录的设备拿到令牌，LING 那边看到被占用
        assert!(matches!(desk::take(State(d.clone()), HeaderMap::new()).await, Err((StatusCode::UNAUTHORIZED, _))));
        assert!(!ling_store::desk_hold::held());
        let Ok(Json(v)) = desk::take(State(d.clone()), device.clone()).await else { panic!("接管失败") };
        let t = v["token"].as_str().unwrap().to_owned();
        assert!(ling_store::desk_hold::held());
        // 登录了但令牌不对，画面连接也被拒
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        let mut req = format!("ws://{addr}/remote/desk/ws?t=bad").into_client_request().unwrap();
        req.headers_mut().insert("cookie", cookie.parse().unwrap());
        let err = tokio_tungstenite::connect_async(req).await.unwrap_err();
        assert!(err.to_string().contains("401"), "{err}");
        assert_eq!(desk::pulse(bearer(&t)).await, Ok(StatusCode::NO_CONTENT));
        assert!(desk::pulse(bearer("bad")).await.is_err());
        // 交还后 LING 可以用了，旧令牌续约被拒
        desk::leave(State(d.clone()), bearer("bad")).await;
        assert!(ling_store::desk_hold::held());
        desk::leave(State(d.clone()), bearer(&t)).await;
        assert!(!ling_store::desk_hold::held());
        assert!(desk::pulse(bearer(&t)).await.is_err());
        // 「消息」传文件：全局 16 KiB 限制不挡上传，取回来要登录
        chat::set_home(dir.path());
        let app = mount(Router::new()
            .route("/chat/upload", post(chat::upload).layer(DefaultBodyLimit::max(100 << 20)))
            .route("/chat/file/{*rel}", get(chat::file)), get(desk::page))
            .layer(DefaultBodyLimit::max(16 * 1024)).with_state(d.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = reqwest::Client::new();
        let big = vec![7u8; 300_000];
        let r = client.post(format!("http://{addr}/remote/chat/upload?name=%E6%8A%A5%E5%91%8A%23%3F%25.pdf")).header("cookie", &cookie).body(big.clone()).send().await.unwrap();
        assert_eq!(r.status(), 200);
        let v: Value = r.json().await.unwrap();
        let rel = v["file"].as_str().unwrap().to_owned();
        // 测试共用的目录里可能已有同名文件，那就是 App-报告#?%-01.pdf 这样
        assert!(rel.starts_with("in/App-报告#?%") && rel.ends_with(".pdf") && rel.matches('/').count() == 1, "{rel}");
        let link = chat::attachment(&rel);
        assert_eq!(link["name"].as_str().unwrap(), rel.strip_prefix("in/").unwrap());
        let url = format!("http://{addr}{}", link["url"].as_str().unwrap());
        assert_eq!(client.get(&url).send().await.unwrap().status(), 401);
        let got = client.get(&url).header("cookie", &cookie).send().await.unwrap();
        assert!(got.headers()["content-disposition"].to_str().unwrap().starts_with("attachment"));
        assert_eq!(got.bytes().await.unwrap().len(), big.len());
        let r = client.get(format!("http://{addr}/remote/chat/file/in/../../remote-device")).header("cookie", &cookie).send().await.unwrap();
        assert_ne!(r.status(), 200);
        let r = client.post(format!("http://{addr}/remote/chat/upload?name=x")).body("x").send().await.unwrap();
        assert_eq!(r.status(), 401);
    }
    fn bearer(token: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert("authorization", format!("Bearer {token}").parse().unwrap());
        h
    }
}
