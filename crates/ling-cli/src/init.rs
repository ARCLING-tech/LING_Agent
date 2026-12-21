use anyhow::{Context, Result, bail, ensure};
use ling_store::{Config, Kind, Model, private_write};
use std::{collections::BTreeMap, fs, io::{self, IsTerminal}, path::Path};

const USAGE: &str = "ling init [--name 名字 --style 沉稳|活泼|简洁 --call 称呼 --format responses|chat|anthropic|gemini|web --base-url 地址 --model 模型 --effort 强度 --channels 渠道列表 --key-env 环境变量名 --force]";

/// 一家模型：接口格式、地址、模型名、推理强度、密钥
pub struct Backend {
    pub kind: Kind,
    pub base_url: String,
    pub model: String,
    pub effort: String,
    pub key: String,
}

/// 一次设置的全部答案：终端里的全屏引导和命令行参数都先收成这个，再由 save 写盘
pub struct Setup {
    pub name: String,
    pub call: String,
    pub style: String,
    pub main: Backend,
    /// 主模型的密钥改从这个环境变量读（只有命令行能设）
    pub key_env: Option<String>,
    pub channels: Vec<String>,
    /// 子 Agent 的模型：和主模型一样时地址、模型、密钥都相同，只是推理强度不同；None = 跟主模型
    pub worker: Option<Backend>,
    /// Computer Live 另配的模型；None = 和主模型一样
    pub live: Option<Backend>,
    /// 联网搜索怎么做；None = 不改原来的设置（命令行设置不问这一项）
    pub search: Option<SearchSetup>,
    /// 引导最后选的、存盘后马上接的聊天软件（wechat、telegram）；None = 先不接
    pub connect: Option<&'static str>,
}

/// 联网搜索的答案：用模型自带的、另配搜索服务（带密钥）、或不搜
pub struct SearchSetup {
    pub mode: ling_store::SearchMode,
    pub service: String,
    pub key: String,
}

pub fn style_text(style: &str) -> Result<&'static str> {
    Ok(match style {
        "沉稳" => "语气平和，核对细节，给出明确的依据。",
        "活泼" => "语气轻快自然，说明结果和可选操作。",
        "简洁" => "优先说结论，用简短的中文说明结果。",
        _ => bail!("请选择沉稳、活泼或简洁"),
    })
}

const LIVE_KEY: &str = "secrets/live-api";
const WORKER_KEY: &str = "secrets/worker-api";
const SEARCH_KEY: &str = "secrets/search-api";

fn paths(home: &Path) -> [std::path::PathBuf; 4] {
    [home.join("profile/identity.md"), home.join("profile/owner.md"), home.join("config.toml"), home.join("secrets/model-api")]
}
/// 已有档案或配置（再跑一次设置会覆盖）
pub fn configured(home: &Path) -> bool { paths(home).iter().any(|p| fs::symlink_metadata(p).is_ok()) }

pub async fn run(home: &Path, args: &[String]) -> Result<()> {
    if args == ["--help"] {
        println!("{USAGE}");
        return Ok(());
    }
    if args.is_empty() {
        ensure!(io::stdin().is_terminal() && io::stdout().is_terminal(), "{USAGE}");
        let Some(setup) = crate::onboard::run(home, false).await? else { bail!("已取消设置，原有档案与配置未改动") };
        apply(home, &setup)?;
        return crate::onboard::connect(home, setup.connect).await;
    }
    let mut answers = BTreeMap::new();
    let mut force = false;
    let mut args = args.iter();
    while let Some(flag) = args.next() {
        if flag == "--force" {
            force = true;
            continue;
        }
        ensure!(matches!(flag.as_str(), "--name" | "--style" | "--call" | "--format" | "--base-url" | "--model" | "--effort" | "--channels" | "--key-env"), "未知参数 {flag}，请运行 ling init --help");
        let value = args.next().with_context(|| format!("{flag} 需要一个值"))?;
        ensure!(answers.insert(flag.as_str(), value.as_str()).is_none(), "重复参数 {flag}");
    }
    let get = |flag: &str, default: &str| answers.get(flag).copied().unwrap_or(default).to_owned();
    ensure!(force || !configured(home), "已有档案或配置，加 --force 覆盖");
    let formats = if cfg!(feature = "chatgpt-web") { "responses、chat、anthropic、gemini、web" } else { "responses、chat、anthropic、gemini" };
    let kind = match get("--format", "responses").as_str() {
        "responses" => Kind::OpenaiCompatible,
        "chat" => Kind::ChatCompletions,
        "anthropic" => Kind::Anthropic,
        "gemini" => Kind::Gemini,
        "web" if cfg!(feature = "chatgpt-web") => Kind::ChatgptWeb,
        _ => bail!("未知或未编译的模型接口，可选 {formats}"),
    };
    let web = kind == Kind::ChatgptWeb;
    let key_env = answers.get("--key-env").map(|var| -> Result<String> {
        ensure!(!web, "网页通道使用 ling chatgpt login");
        ensure!(!std::env::var(var).unwrap_or_default().trim().is_empty(), "请先设置环境变量 {var}");
        Ok((*var).into())
    }).transpose()?;
    let setup = Setup {
        name: get("--name", "LING"),
        call: get("--call", "老板"),
        style: get("--style", "简洁"),
        main: Backend { base_url: if web { String::new() } else { get("--base-url", kind.default_base()) }, kind, model: get("--model", ""), effort: get("--effort", ""), key: String::new() },
        channels: get("--channels", "").split(',').map(str::trim).filter(|s| !s.is_empty()).map(String::from).collect(),
        key_env,
        worker: None,
        live: None,
        search: None,
        connect: None,
    };
    save(home, &setup, force)?;
    println!("已保存档案和配置。直接运行 ling 开始聊天。");
    Ok(())
}

pub fn save(home: &Path, setup: &Setup, force: bool) -> Result<()> {
    let Setup { name, call, style, main, channels, key_env, worker, live, search, .. } = setup;
    let Backend { kind, base_url, model, effort, key } = main;
    for value in [name, call] {
        ensure!(!value.trim().is_empty() && !value.chars().any(char::is_control) && value != "---", "名字和称呼请使用非空的单行文字");
    }
    let style = style_text(style)?;
    let web = *kind == Kind::ChatgptWeb;
    for b in std::iter::once(main).chain(worker).chain(live) {
        ensure!(b.kind == Kind::ChatgptWeb || b.base_url.starts_with("https://") || b.base_url.starts_with("http://"), "请填写完整的 HTTP 或 HTTPS 接口地址");
        ensure!(!b.model.trim().is_empty(), "请填写模型名");
    }
    // 只改引导管的几项（档案、三个模型、渠道开关），配置里别的东西原样留着
    let mut config = Config::load_raw(home)?;
    config.providers.retain(|p| !matches!(p.name.as_str(), "default" | "worker" | "live"));
    for channel in channels {
        match channel.as_str() {
            "wechat" => config.modules.wechat = true,
            "telegram" => config.modules.telegram = true,
            "grok" => config.modules.grok = true,
            "dot" => config.modules.dot = true,
            "feishu" | "dingtalk" | "wecom" | "qq" | "whatsapp" => config.modules.channels = true,
            _ => bail!("未知渠道 {channel}"),
        }
    }
    config.modules.chatgpt_web = web;
    let mut backend = ling_store::Backend::new("default", *kind, base_url.trim().into());
    if let Some(var) = key_env {
        backend.key_env = Some(var.clone());
    } else if !key.trim().is_empty() {
        backend.key_file = Some("secrets/model-api".into());
    }
    config.providers.insert(0, backend);
    config.models.front = Model { provider: Some("default".into()), model: model.trim().into(), effort: effort.clone() };
    // 子 Agent 和主模型同一家同一个密钥就共用 default，否则单独一家
    let mut worker_key_text = None;
    config.models.worker = Model::default();
    config.models.live = None;
    if let Some(w) = worker {
        let same = w.kind == *kind && w.base_url.trim() == base_url.trim() && w.key.trim() == key.trim();
        let provider = if same { "default" } else {
            let mut backend = ling_store::Backend::new("worker", w.kind, w.base_url.trim().into());
            if !w.key.trim().is_empty() { backend.key_file = Some(WORKER_KEY.into()); worker_key_text = Some(w.key.trim()); }
            config.providers.push(backend);
            "worker"
        };
        config.models.worker = Model { provider: Some(provider.into()), model: w.model.trim().into(), effort: w.effort.clone() };
    }
    if let Some(b) = live {
        let mut backend = ling_store::Backend::new("live", b.kind, b.base_url.trim().into());
        if !b.key.trim().is_empty() { backend.key_file = Some(LIVE_KEY.into()); }
        config.providers.push(backend);
        config.models.live = Some(Model { provider: Some("live".into()), model: b.model.trim().into(), effort: b.effort.clone() });
    }
    // 另配搜索服务时密钥单独存一个文件；这次没问搜索就不动它
    let mut search_key_text: Option<Option<&str>> = None;
    if let Some(choice) = search {
        search_key_text = Some(None);
        let mut next = ling_store::Search::default();
        next.mode = choice.mode;
        if choice.mode == ling_store::SearchMode::Service {
            ensure!(ling_store::SEARCH_SERVICES.iter().any(|(id, ..)| *id == choice.service), "未知的搜索服务 {}", choice.service);
            ensure!(!choice.key.trim().is_empty(), "请填写搜索服务的密钥");
            next.service = choice.service.clone();
            next.key_file = Some(SEARCH_KEY.into());
            search_key_text = Some(Some(choice.key.trim()));
        }
        config.search = next;
    }
    fs::create_dir_all(home)?;
    let lock = home.join(".init-lock");
    let _opened = fs::OpenOptions::new().write(true).create_new(true).open(&lock).context("另一个初始化正在运行，或上次初始化未清理锁")?;
    struct Lock<'a>(&'a Path);
    impl Drop for Lock<'_> { fn drop(&mut self) { let _ = fs::remove_file(self.0); } }
    let _lock = Lock(&lock);
    ensure!(force || !configured(home), "已有档案或配置，请重新运行并确认覆盖");
    let [identity, owner, _, key_path] = paths(home);
    fs::create_dir_all(home.join("profile"))?;
    if key_env.is_none() && !key.trim().is_empty() {
        fs::create_dir_all(home.join("secrets"))?;
        private_write(&key_path, key.trim().as_bytes())?;
    } else if key_path.exists() {
        // 这次没填密钥：旧密钥不再被配置引用，删掉免得留在盘上
        fs::remove_file(&key_path)?;
    }
    let worker_key = home.join(WORKER_KEY);
    match worker_key_text {
        Some(k) => { fs::create_dir_all(home.join("secrets"))?; private_write(&worker_key, k.as_bytes())?; }
        None => if worker_key.exists() { fs::remove_file(&worker_key)?; },
    }
    let live_key = home.join(LIVE_KEY);
    match live.as_ref().map(|b| b.key.trim()).filter(|k| !k.is_empty()) {
        Some(k) => { fs::create_dir_all(home.join("secrets"))?; private_write(&live_key, k.as_bytes())?; }
        None => if live_key.exists() { fs::remove_file(&live_key)?; },
    }
    let search_key = home.join(SEARCH_KEY);
    match search_key_text {
        Some(Some(k)) => { fs::create_dir_all(home.join("secrets"))?; private_write(&search_key, k.as_bytes())?; }
        Some(None) => if search_key.exists() { fs::remove_file(&search_key)?; },
        None => {}
    }
    let address = "和用户说话时称呼「{{owner.call}}」。";
    private_write(&identity, format!("---\nname: {name}\n---\n你是 {{{{name}}}}，一位个人助理。{address}{style}\n").as_bytes())?;
    private_write(&owner, format!("---\ncall: {call}\n---\n").as_bytes())?;
    config.save(home)?;
    if web { println!("先运行 ling chatgpt login。"); }
    for channel in channels {
        if matches!(channel.as_str(), "grok" | "dot") {
            println!("{channel} 请按渠道说明配置连接器。");
        } else {
            println!("运行 ling {channel} login 完成渠道配对。");
        }
    }
    Ok(())
}

/// 交互设置（引导页、/settings）存盘；名字或称呼变了，留一条说明给后台下次启动时补进聊天上下文，
/// 免得之前聊天里的旧名字、旧称呼把 LING 带偏。返回是否写了说明
pub fn apply(home: &Path, setup: &Setup) -> Result<bool> {
    let field = |file: &str, key: &str| fs::read_to_string(home.join("profile").join(file)).ok()
        .and_then(|t| t.lines().find_map(|l| l.strip_prefix(&format!("{key}: ")).map(|v| v.trim().to_owned())));
    let (old_name, old_call) = (field("identity.md", "name"), field("owner.md", "call"));
    save(home, setup, true)?;
    let mut changes = Vec::new();
    if let Some(old) = old_name.filter(|o| o != setup.name.trim()) { changes.push(format!("你的名字从「{old}」改成了「{}」", setup.name.trim())); }
    if let Some(old) = old_call.filter(|o| o != setup.call.trim()) { changes.push(format!("对用户的称呼从「{old}」改成了「{}」", setup.call.trim())); }
    if changes.is_empty() { return Ok(false); }
    let note = format!("[设置已更改]用户刚在设置里把{}。从现在起你叫「{}」，称呼用户「{}」；之前聊天记录里出现的旧名字、旧称呼都不再使用。", changes.join("，"), setup.name.trim(), setup.call.trim());
    private_write(&home.join(SETTINGS_NOTE), note.as_bytes())?;
    Ok(true)
}
/// 后台启动时读到就补进上下文并删掉
pub const SETTINGS_NOTE: &str = "settings-note";
