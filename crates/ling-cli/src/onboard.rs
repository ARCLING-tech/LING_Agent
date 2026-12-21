//! 第一次设置的全屏引导：和聊天页同一种全屏画面，内容居中；填字用居中的输入框，选择用上下键加回车。
use crate::init::{Setup, configured};
use anyhow::Result;
use crossterm::{cursor::{Hide, MoveTo, Show}, event::{self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEventKind, KeyModifiers}, execute, queue, style::{Attribute, Color, Print, ResetColor, SetAttribute, SetForegroundColor}, terminal::{self, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen}};
use ling_store::{Backend, Config, Kind, Model, SEARCH_SERVICES, SearchMode};
use std::{io::{self, Write}, path::Path, time::Duration};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// reasoning：这家认不认推理强度参数，不认的不设，免得接口报错
pub struct Provider { pub label: &'static str, pub note: &'static str, pub kind: Kind, pub base: &'static str, pub model: &'static str, pub reasoning: bool, pub key_hint: &'static str }
/// 选了列出的这几家：格式、地址、推荐模型都自动填好；最后一项「其他」才问地址
pub const PROVIDERS: [Provider; 10] = [
    Provider { label: "DeepSeek", note: "", kind: Kind::OpenaiCompatible, base: "https://api.deepseek.com", model: "deepseek-flash", reasoning: true, key_hint: "在 platform.deepseek.com 的「API Keys」里创建" },
    Provider { label: "OpenAI（ChatGPT）", note: "", kind: Kind::OpenaiCompatible, base: "https://api.openai.com/v1", model: "gpt-6.2-sol", reasoning: true, key_hint: "在 platform.openai.com 的「API keys」里创建" },
    Provider { label: "Claude", note: "", kind: Kind::Anthropic, base: "https://api.anthropic.com/v1", model: "claude-opus-5-5", reasoning: true, key_hint: "在 console.anthropic.com 的「API Keys」里创建" },
    Provider { label: "Gemini", note: "", kind: Kind::Gemini, base: "https://generativelanguage.googleapis.com/v1beta", model: "gemini-2.5-flash", reasoning: true, key_hint: "在 aistudio.google.com 的「Get API key」里创建" },
    Provider { label: "MiniMax", note: "", kind: Kind::Anthropic, base: "https://api.minimaxi.com/anthropic/v1", model: "MiniMax-M4", reasoning: false, key_hint: "在 platform.minimaxi.com 的「接口密钥」里创建" },
    Provider { label: "小米 MiMo", note: "", kind: Kind::ChatCompletions, base: "https://api.xiaomimimo.com/v1", model: "mimo-v2.6-flash", reasoning: false, key_hint: "在 platform.xiaomimimo.com 的「API Keys」里创建" },
    Provider { label: "通义千问", note: "", kind: Kind::ChatCompletions, base: "https://dashscope.aliyuncs.com/compatible-mode/v1", model: "qwen-plus", reasoning: false, key_hint: "在阿里云百炼控制台的「API-KEY」里创建" },
    Provider { label: "Kimi", note: "", kind: Kind::ChatCompletions, base: "https://api.moonshot.cn/v1", model: "kimi-k3.1-pro", reasoning: false, key_hint: "在 platform.moonshot.cn 的「API Key 管理」里创建" },
    Provider { label: "智谱 GLM", note: "", kind: Kind::ChatCompletions, base: "https://open.bigmodel.cn/api/paas/v4", model: "glm-5.4", reasoning: false, key_hint: "在 open.bigmodel.cn 的「API Keys」里创建" },
    Provider { label: "其他", note: "兼容 OpenAI 接口的模型", kind: Kind::ChatCompletions, base: "", model: "", reasoning: false, key_hint: "按那家服务的说明获取；本机模型可以留空" },
];
const STYLES: [(&str, &str); 3] = [("简洁", "先说结论，话不多"), ("沉稳", "语气平和，讲依据"), ("活泼", "轻快自然，多给选项")];
const KEY_WRONG: &str = "密钥不对：已经清空，重新粘贴一次";
const OTHER: usize = PROVIDERS.len() - 1;
/// 搜索这一步的三个选项
const SEARCH_MODEL: usize = 0;
const SEARCH_SERVICE: usize = 1;
const SEARCH_OFF: usize = 2;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Step { Overwrite, Call, Name, Style, Provider, Base, Model, Key, Worker, WorkerProvider, WorkerBase, WorkerModel, WorkerKey, Live, LiveProvider, LiveBase, LiveModel, LiveKey, Search, SearchService, SearchKey, Chat }

/// 一家模型的答案：主模型一份，子 Agent、Computer Live 另配时各一份
#[derive(Default)]
struct Slot { provider: usize, applied: Option<usize>, base: String, model: String, key: String }
impl Slot {
    /// effort：主模型、Computer Live 用 low，子 Agent 用 medium；「其他」不知道认不认，不设
    fn answer(&self, effort: &str) -> crate::init::Backend {
        let p = &PROVIDERS[self.provider];
        let effort = if p.reasoning { effort } else { "" };
        crate::init::Backend { kind: p.kind, base_url: self.base.trim().into(), model: self.model.trim().into(), effort: effort.into(), key: self.key.trim().into() }
    }
}

struct State {
    fresh: bool, step: Step, overwrite: usize, call: String, name: String, style: usize,
    main: Slot, worker: usize, sub: Slot, live: usize, other: Slot,
    /// 搜索：选项、选的服务、服务的密钥；chosen = 用户自己选过（没选过就按模型能不能搜给默认）
    search: usize, service: usize, search_key: String, search_chosen: bool,
    /// 最后一步：要不要马上接聊天软件（CHATS 的下标）
    chat: usize,
    /// 已有设置时预填（/settings、重新 ling init）；主模型密钥原来走环境变量的记下变量名
    prefilled: bool, key_env: Option<String>,
    message: String, error: bool, busy: bool, tested_failed: bool,
}
impl State {
    fn new(fresh: bool) -> Self {
        Self { fresh, step: if fresh { Step::Call } else { Step::Overwrite }, overwrite: 0, call: String::new(), name: "LING".into(), style: 0,
            // 子模型、Computer Live 选其他时先选中推荐的 OpenAI
            main: Slot::default(), worker: 0, sub: Slot { provider: 1, ..Slot::default() }, live: 0, other: Slot { provider: 1, ..Slot::default() },
            search: SEARCH_MODEL, service: 0, search_key: String::new(), search_chosen: false, chat: 0,
            prefilled: false, key_env: None,
            message: String::new(), error: false, busy: false, tested_failed: false }
    }
    /// 把现在的设置填进每一步：/settings 进来能看到并改引导页的所有项
    fn prefill(&mut self, home: &Path) {
        let Ok(config) = Config::load(home) else { return };
        let field = |file: &str, key: &str| std::fs::read_to_string(home.join("profile").join(file)).ok()
            .and_then(|t| t.lines().find_map(|l| l.strip_prefix(&format!("{key}: ")).map(|v| v.trim().to_owned())));
        if let Some(name) = field("identity.md", "name") { self.name = name; }
        if let Some(call) = field("owner.md", "call") { self.call = call; }
        if let Ok(text) = std::fs::read_to_string(home.join("profile/identity.md"))
            && let Some(i) = STYLES.iter().position(|(s, _)| crate::init::style_text(s).is_ok_and(|t| text.contains(t))) { self.style = i; }
        let backend = |m: &Model| -> Option<&Backend> { match &m.provider { Some(name) => config.providers.iter().find(|b| &b.name == name), None => config.providers.first() } };
        let slot = |m: &Model| -> Option<Slot> {
            let b = backend(m)?;
            if b.kind == Kind::ChatgptWeb { return None; }
            let base = b.base_url.trim().trim_end_matches('/');
            let i = PROVIDERS.iter().position(|p| p.kind == b.kind && p.base == base)
                .or_else(|| (b.kind != Kind::ChatCompletions).then(|| PROVIDERS.iter().position(|p| p.kind == b.kind)).flatten())
                .unwrap_or(OTHER);
            Some(Slot { provider: i, applied: Some(i), base: b.base_url.clone(), model: m.model.clone(), key: b.key().to_owned() })
        };
        let Some(main) = slot(&config.models.front) else { return };
        self.key_env = backend(&config.models.front).and_then(|b| b.key_env.clone());
        self.main = main;
        let (front, worker) = (&config.models.front, &config.models.worker);
        if !(worker.provider == front.provider && worker.model == front.model) && let Some(sub) = slot(worker) { self.worker = 1; self.sub = sub; }
        if let Some(live) = config.models.live.as_ref().and_then(|m| slot(m)) { self.live = 1; self.other = live; }
        self.search = match config.search.mode { SearchMode::Model => SEARCH_MODEL, SearchMode::Service => SEARCH_SERVICE, SearchMode::Off => SEARCH_OFF };
        self.search_chosen = true;
        if let Some(i) = SEARCH_SERVICES.iter().position(|(id, ..)| *id == config.search.service) { self.service = i; }
        self.search_key = config.search.key().to_owned();
        self.prefilled = true;
    }
    /// 这次要走的步骤（「其他」多一步填地址；Computer Live 另配才问那一家）
    fn steps(&self) -> Vec<Step> {
        let mut steps = vec![Step::Call, Step::Name, Step::Style];
        steps.push(Step::Provider);
        if self.main.provider == OTHER { steps.push(Step::Base); }
        steps.extend([Step::Model, Step::Key, Step::Worker]);
        if self.worker == 1 {
            steps.push(Step::WorkerProvider);
            if self.sub.provider == OTHER { steps.push(Step::WorkerBase); }
            steps.extend([Step::WorkerModel, Step::WorkerKey]);
        }
        steps.push(Step::Live);
        if self.live == 1 {
            steps.push(Step::LiveProvider);
            if self.other.provider == OTHER { steps.push(Step::LiveBase); }
            steps.extend([Step::LiveModel, Step::LiveKey]);
        }
        steps.push(Step::Search);
        if self.search == SEARCH_SERVICE { steps.extend([Step::SearchService, Step::SearchKey]); }
        steps.push(Step::Chat);
        steps
    }
    /// 搜索用哪家模型自带的：子模型另配时先看子模型那家，不支持再看主模型那家；都不支持是 None
    fn builtin(&self) -> Option<&'static str> {
        let worker = (self.worker == 1).then_some(&self.sub);
        worker.into_iter().chain([&self.main]).find_map(|slot| {
            let p = &PROVIDERS[slot.provider];
            let base = if slot.base.trim().is_empty() { p.base } else { slot.base.trim() };
            ling_model::builtin_search(p.kind, base)
        })
    }
    /// 进入搜索这一步时：没自己选过就按模型能不能搜给默认；模型换成不能搜的就改成不搜
    fn settle_search(&mut self) {
        let can = self.builtin().is_some();
        if !self.search_chosen { self.search = if can { SEARCH_MODEL } else { SEARCH_OFF }; }
        else if self.search == SEARCH_MODEL && !can { self.search = SEARCH_OFF; }
        // 选 DeepSeek 搜索接口又是 DeepSeek 的模型，密钥先填上同一个
        if self.search_key.is_empty() && SEARCH_SERVICES[self.service].0 == "deepseek" && self.main.provider == 0 { self.search_key = self.main.key.trim().into(); }
    }
    fn last(&self) -> bool { self.steps().last() == Some(&self.step) }
    /// 这一步填的是哪一家模型
    fn slot(&self) -> &Slot {
        match self.step { Step::LiveProvider | Step::LiveBase | Step::LiveModel | Step::LiveKey => &self.other, Step::WorkerProvider | Step::WorkerBase | Step::WorkerModel | Step::WorkerKey => &self.sub, _ => &self.main }
    }
    fn slot_mut(&mut self) -> &mut Slot {
        match self.step { Step::LiveProvider | Step::LiveBase | Step::LiveModel | Step::LiveKey => &mut self.other, Step::WorkerProvider | Step::WorkerBase | Step::WorkerModel | Step::WorkerKey => &mut self.sub, _ => &mut self.main }
    }
    /// 正在填的这家用多大推理强度
    fn effort(&self) -> &'static str { if matches!(self.step, Step::WorkerProvider | Step::WorkerBase | Step::WorkerModel | Step::WorkerKey) { "medium" } else { "low" } }
    fn text(&mut self) -> Option<&mut String> {
        match self.step {
            Step::Call => Some(&mut self.call), Step::Name => Some(&mut self.name),
            Step::Base | Step::WorkerBase | Step::LiveBase => Some(&mut self.slot_mut().base),
            Step::Model | Step::WorkerModel | Step::LiveModel => Some(&mut self.slot_mut().model),
            Step::Key | Step::WorkerKey | Step::LiveKey => Some(&mut self.slot_mut().key),
            Step::SearchKey => Some(&mut self.search_key),
            _ => None,
        }
    }
    fn options(&self) -> Option<(Vec<(String, String)>, usize)> {
        let list = |items: &[(&str, &str)]| items.iter().map(|(l, n)| (l.to_string(), n.to_string())).collect::<Vec<_>>();
        match self.step {
            Step::Overwrite => Some((list(&[("重新设置", "覆盖原来的设置"), ("取消", "保持原样退出")]), self.overwrite)),
            Step::Style => Some((list(&STYLES), self.style)),
            Step::Provider | Step::WorkerProvider | Step::LiveProvider => Some((PROVIDERS.iter().map(|p| (p.label.into(), p.note.into())).collect(), self.slot().provider)),
            Step::Worker => Some((list(&[("和主模型一样", ""), ("选择其他", "")]), self.worker)),
            Step::Live => Some((list(&[("和主模型一样", ""), ("选择其他", "推荐 GPT 6.2 Sol，综合速度最快")]), self.live)),
            Step::Search => {
                let builtin = match self.builtin() {
                    Some("小米 MiMo") => "小米 MiMo 自带，需先在 MiMo 控制台开通联网搜索插件".into(),
                    Some(name) => format!("{name} 自带的联网搜索"),
                    None => "所选模型没有自带搜索，不能选".into(),
                };
                Some((vec![("用模型自带的搜索".into(), builtin), ("另配搜索服务".into(), "博查、Tavily、Brave 或 DeepSeek 搜索接口".into()),
                    ("不联网搜索".into(), "只能查本机文件和你给的网址".into())], self.search))
            }
            Step::SearchService => Some((SEARCH_SERVICES.iter().map(|(_, l, n, _)| (l.to_string(), n.to_string())).collect(), self.service)),
            Step::Chat => Some((CHATS.iter().map(|(_, l, n)| (l.to_string(), n.to_string())).collect(), self.chat)),
            _ => None,
        }
    }
    fn select(&mut self, delta: isize) {
        // 模型不能搜时跳过「用模型自带的搜索」
        let skip = self.step == Step::Search && self.builtin().is_none();
        let (len, slot) = match self.step {
            Step::Overwrite => (2, &mut self.overwrite), Step::Style => (STYLES.len(), &mut self.style), Step::Worker => (2, &mut self.worker), Step::Live => (2, &mut self.live),
            Step::Provider | Step::WorkerProvider | Step::LiveProvider => (PROVIDERS.len(), &mut self.slot_mut().provider),
            Step::Search => { self.search_chosen = true; (3, &mut self.search) }
            Step::SearchService => (SEARCH_SERVICES.len(), &mut self.service),
            Step::Chat => (CHATS.len(), &mut self.chat),
            _ => return,
        };
        *slot = (*slot as isize + delta).rem_euclid(len as isize) as usize;
        if skip && *slot == SEARCH_MODEL { *slot = (*slot as isize + delta).rem_euclid(len as isize) as usize; }
    }
    fn go(&mut self, offset: isize) -> bool {
        let steps = self.steps();
        let Some(index) = steps.iter().position(|s| *s == self.step) else { return false };
        let next = index as isize + offset;
        if next < 0 || next as usize >= steps.len() { return false; }
        self.step = steps[next as usize];
        self.message.clear(); self.error = false; self.tested_failed = false;
        if self.step == Step::Search { self.settle_search(); }
        true
    }
    fn question(&self) -> (String, String) {
        let slot = self.slot();
        let p = &PROVIDERS[slot.provider];
        match self.step {
            Step::Overwrite => ("已经设置过了，要重新设置吗？".into(), String::new()),
            Step::Call => ("怎么称呼你？".into(), "回车可直接跳过，称呼你「老板」".into()),
            Step::Name => ("给助手起个名字".into(), String::new()),
            Step::Style => ("想要什么样的说话风格？".into(), String::new()),
            Step::Provider => ("请选择主模型".into(), "建议选择 DeepSeek，缓存持续时间较长".into()),
            Step::WorkerProvider => ("子模型用哪家？".into(), String::new()),
            Step::LiveProvider => ("Computer Live 用哪家的模型？".into(), String::new()),
            Step::Base | Step::WorkerBase | Step::LiveBase => ("接口地址".into(), "例如 https://dashscope.aliyuncs.com/compatible-mode/v1".into()),
            Step::Model | Step::WorkerModel | Step::LiveModel => ("用哪个模型？".into(), if self.slot().model.is_empty() { "填那家服务的模型名".into() } else { "已填好推荐的，可以改".into() }),
            Step::Key | Step::WorkerKey | Step::LiveKey => (format!("粘贴 {} 的 API 密钥", if slot.provider == OTHER { "这家服务" } else { p.label }),
                if self.prefilled && !slot.key.is_empty() { "已填好现在用的密钥，回车沿用；要换就删掉重新粘贴".into() } else { p.key_hint.into() }),
            Step::Worker => ("请选择子模型".into(), "子模型负责在后台做查资料、写东西".into()),
            Step::Live => ("Computer Live 用哪个模型？".into(), "Computer Live 看着屏幕替你操作电脑".into()),
            Step::Search => ("联网搜索怎么做？".into(), "查天气、新闻、最新资料时要用；以后可以在 /settings 里改".into()),
            Step::SearchService => ("用哪个搜索服务？".into(), String::new()),
            Step::Chat => ("要不要接上聊天软件？".into(), "接上后在手机上就能找 LING；可以先跳过，以后在聊天里说「帮我接飞书」就行".into()),
            Step::SearchKey => (format!("粘贴 {} 的 API 密钥", SEARCH_SERVICES[self.service].1),
                if self.prefilled && !self.search_key.is_empty() { "已填好现在用的密钥，回车沿用；要换就删掉重新粘贴".into() } else { SEARCH_SERVICES[self.service].3.into() }),
        }
    }
    fn setup(&self) -> Setup {
        Setup {
            name: self.name.trim().into(),
            call: if self.call.trim().is_empty() { "老板".into() } else { self.call.trim().into() },
            style: STYLES[self.style].0.into(), main: self.main.answer("low"),
            key_env: self.key_env.clone().filter(|var| std::env::var(var).is_ok_and(|k| k.trim() == self.main.key.trim())), channels: Vec::new(),
            worker: Some(if self.worker == 1 { self.sub.answer("medium") } else { self.main.answer("medium") }),
            live: (self.live == 1).then(|| self.other.answer("low")),
            search: Some(crate::init::SearchSetup {
                mode: match self.search { SEARCH_MODEL => SearchMode::Model, SEARCH_SERVICE => SearchMode::Service, _ => SearchMode::Off },
                service: if self.search == SEARCH_SERVICE { SEARCH_SERVICES[self.service].0.into() } else { String::new() },
                key: if self.search == SEARCH_SERVICE { self.search_key.trim().into() } else { String::new() },
            }),
            connect: CHATS[self.chat].0,
        }
    }
}

/// 引导最后一步的聊天软件：渠道 id（None = 先不接）、名字、说明
const CHATS: [(Option<&str>, &str, &str); 4] = [
    (None, "先不接", "以后在聊天里说「帮我接微信」，LING 会带你接"),
    (Some("wechat"), "微信", "马上用本人微信扫码，最简单"),
    (Some("telegram"), "Telegram", "要先在 Telegram 里找 BotFather 建一个机器人"),
    (None, "飞书、钉钉、企业微信、QQ 等", "进聊天后跟 LING 说「帮我接飞书」，它会一步一步带你"),
];

/// 引导存盘后马上接选好的聊天软件：微信扫码；Telegram 先说怎么建机器人，再收 Token
pub async fn connect(home: &Path, id: Option<&str>) -> Result<()> {
    match id {
        Some("wechat") => {
            ling_daemon::connect::enable(home, "wechat")?;
            ling_daemon::wechat::login(home).await
        }
        Some("telegram") => {
            ling_daemon::connect::enable(home, "telegram")?;
            println!("在 Telegram 里搜索 @BotFather，发送 /newbot，按提示起显示名和以 bot 结尾的用户名。");
            println!("BotFather 回复里有一行形如 123456789:AAH... 的 Token，复制下来。");
            let token = rpassword::prompt_password("粘贴 Token（隐藏输入，回车跳过以后再接）：")?;
            if token.trim().is_empty() { println!("先跳过了，以后在聊天里说「帮我接 Telegram」就行。"); return Ok(()); }
            println!("{}", ling_daemon::telegram::setup(home, &token, "")?);
            Ok(())
        }
        _ => Ok(()),
    }
}

/// 全屏画面的开关：离开时一定恢复终端
struct Guard;
impl Guard {
    fn enter() -> Result<Self> {
        terminal::enable_raw_mode()?;
        execute!(io::stdout(), EnterAlternateScreen, EnableBracketedPaste, Hide, Clear(ClearType::All))?;
        Ok(Self)
    }
}
impl Drop for Guard {
    fn drop(&mut self) { let _ = execute!(io::stdout(), ResetColor, Show, DisableBracketedPaste, LeaveAlternateScreen); let _ = terminal::disable_raw_mode(); }
}

/// 走完返回答案；Esc 退到第一步之前、Ctrl-C、或选「取消」返回 None
/// settings = 聊天页 /settings 进来：不问要不要重新设置，直接从第一步开始
pub async fn run(home: &Path, settings: bool) -> Result<Option<Setup>> {
    let mut state = State::new(!configured(home));
    if !state.fresh { state.prefill(home); }
    if settings { state.step = Step::Call; }
    let _guard = Guard::enter()?;
    draw(&state)?;
    loop {
        if !event::poll(Duration::from_millis(200))? { continue; }
        match event::read()? {
            Event::Resize(..) => {}
            Event::Paste(text) => if let Some(field) = state.text() { field.extend(text.chars().filter(|c| !c.is_control())); },
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                if key.modifiers.contains(KeyModifiers::CONTROL) && matches!(key.code, KeyCode::Char('c' | 'd')) { return Ok(None); }
                match key.code {
                    KeyCode::Esc => if !state.go(-1) { return Ok(None); },
                    KeyCode::Up => state.select(-1),
                    KeyCode::Down => state.select(1),
                    KeyCode::Backspace => if let Some(field) = state.text() { let cut = field.grapheme_indices(true).last().map_or(0, |(i, _)| i); field.truncate(cut); },
                    KeyCode::Tab if matches!(state.step, Step::Key | Step::WorkerKey | Step::LiveKey | Step::SearchKey) && state.tested_failed => { if state.last() { return Ok(Some(state.setup())); } state.go(1); },
                    KeyCode::Enter => if let Some(done) = enter(&mut state).await? { return Ok(done); },
                    KeyCode::Char(c) if !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) => if let Some(field) = state.text() { field.push(c); },
                    _ => {}
                }
            }
            _ => continue,
        }
        draw(&state)?;
    }
}

/// 回车：检查这一步，过了进下一步；最后一步试连，通了就结束
async fn enter(state: &mut State) -> Result<Option<Option<Setup>>> {
    let fail = |state: &mut State, text: &str| { state.message = text.into(); state.error = true; Ok(None) };
    match state.step {
        Step::Overwrite => {
            if state.overwrite == 1 { return Ok(Some(None)); }
            state.step = Step::Call;
            return Ok(None);
        }
        Step::Name if state.name.trim().is_empty() => return fail(state, "名字不能空着"),
        Step::Name | Step::Call if [&state.name, &state.call].iter().any(|v| v.trim() == "---") => return fail(state, "换一个名字"),
        Step::Provider | Step::WorkerProvider | Step::LiveProvider => {
            // 换了一家才重填地址和模型，退回来再进不会冲掉改过的
            // 子模型选 OpenAI 时不预填模型名，让用户自己填
            let worker = state.step == Step::WorkerProvider;
            let slot = state.slot_mut();
            if slot.applied != Some(slot.provider) {
                let p = &PROVIDERS[slot.provider];
                slot.base = p.base.into(); slot.model = if worker && slot.provider == 1 { String::new() } else { p.model.into() }; slot.applied = Some(slot.provider);
            }
        }
        Step::Base | Step::WorkerBase | Step::LiveBase if !(state.slot().base.trim().starts_with("https://") || state.slot().base.trim().starts_with("http://")) => return fail(state, "地址要以 https:// 或 http:// 开头"),
        Step::Model | Step::WorkerModel | Step::LiveModel if state.slot().model.trim().is_empty() => return fail(state, "模型名不能空着"),
        Step::Key | Step::WorkerKey | Step::LiveKey => {
            if state.slot().key.trim().is_empty() && state.slot().provider != OTHER { return fail(state, "还没粘贴密钥"); }
            state.busy = true; state.error = false; state.message = "正在试连……".into();
            draw(state)?;
            let result = test(&state.slot().answer(state.effort())).await;
            state.busy = false;
            // 试连时按的键不算数
            while event::poll(Duration::ZERO)? { let _ = event::read(); }
            match result {
                Ok(()) if state.last() => return Ok(Some(Some(state.setup()))),
                Ok(()) => {}
                Err(reason) => { if reason == KEY_WRONG { state.slot_mut().key.clear(); } else { state.tested_failed = true; } return fail(state, &reason); }
            }
        }
        Step::Search if state.search == SEARCH_MODEL && state.builtin().is_none() => return fail(state, "所选模型没有自带搜索：选另配搜索服务，或不联网搜索"),
        Step::SearchKey => {
            if state.search_key.trim().is_empty() { return fail(state, "还没粘贴密钥"); }
            state.busy = true; state.error = false; state.message = "正在试搜一次……".into();
            draw(state)?;
            let result = ling_model::try_search_service(SEARCH_SERVICES[state.service].0, &state.search_key).await;
            state.busy = false;
            while event::poll(Duration::ZERO)? { let _ = event::read(); }
            match result {
                Ok(()) if state.last() => return Ok(Some(Some(state.setup()))),
                Ok(()) => {}
                Err(reason) if reason.contains("密钥") => { state.search_key.clear(); return fail(state, "密钥不对或没有开通：已经清空，重新粘贴一次"); }
                Err(reason) => { state.tested_failed = true; return fail(state, &reason.chars().take(80).collect::<String>()); }
            }
        }
        _ if state.options().is_some() && state.last() => return Ok(Some(Some(state.setup()))),
        _ => {}
    }
    state.go(1);
    Ok(None)
}

async fn test(setup: &crate::init::Backend) -> Result<(), String> {
    let mut backend = Backend::new("default", setup.kind, setup.base_url.clone());
    backend.api_key = setup.key.clone();
    let mut config = Config::default();
    config.providers = vec![backend];
    let role = Model { provider: Some("default".into()), model: setup.model.clone(), effort: setup.effort.clone() };
    config.models.front = role.clone();
    let client = ling_model::Client::configured(&config, &role);
    let request = ling_model::Request { instructions: "只回一个字。".into(), input: vec![ling_model::Item::message("user", "回复：好")], tools: Vec::new(),
        model: role.model.clone(), effort: role.effort.clone(), max_output_tokens: 256, cache_key: String::new() };
    match tokio::time::timeout(Duration::from_secs(40), client.collect_text(request, tokio_util::sync::CancellationToken::new())).await {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(ling_model::ModelError::Transient)) => Err("连不上这家服务：检查网络、代理和接口地址".into()),
        Ok(Err(error)) => {
            let text = client.redact(&error.to_string());
            // 回到输出上限也说明密钥和模型都对，只是推理把额度用完了
            if text.contains("输出达到限制") { return Ok(()); }
            let lower = text.to_lowercase();
            if ["api key", "api_key", "apikey", "authentication", "unauthorized", "401", "x-api-key", "permission"].iter().any(|k| lower.contains(k)) {
                Err(KEY_WRONG.into())
            } else if ["model", "not exist", "not found", "404"].iter().any(|k| lower.contains(k)) {
                Err("模型名不对：按 Esc 回上一步改模型名".into())
            } else if ["balance", "quota", "insufficient", "402", "billing"].iter().any(|k| lower.contains(k)) {
                Err("账户余额或额度不够：充值后再试".into())
            } else {
                Err(text.chars().take(80).collect())
            }
        }
        Err(_) => Err("40 秒没有回应：检查网络和代理".into()),
    }
}

#[derive(Clone, Copy)]
enum Tone { Plain, Dim, Bold, Pick, Error }
fn draw(state: &State) -> Result<()> {
    let (w, h) = terminal::size()?;
    let (w, h) = (usize::from(w), usize::from(h));
    let mut lines: Vec<(String, Tone)> = Vec::new();
    let mut box_row = None;
    if w >= 36 && h >= 22 { for line in crate::ui::logo() { lines.push((line, Tone::Bold)); } lines.push((String::new(), Tone::Plain)); }
    let steps = state.steps();
    let progress = match steps.iter().position(|s| *s == state.step) {
        Some(i) => format!("{} · {}/{}", if state.fresh { "开始前请先完成必要设置" } else { "设置" }, i + 1, steps.len()),
        None => "重新设置".into(),
    };
    lines.extend([(progress, Tone::Dim), (String::new(), Tone::Plain), (String::new(), Tone::Plain)]);
    let (question, hint) = state.question();
    lines.push((question, Tone::Bold));
    if !hint.is_empty() { lines.push((hint, Tone::Dim)); }
    lines.push((String::new(), Tone::Plain));
    let inner = w.saturating_sub(8).clamp(10, 46);
    if let Some((options, chosen)) = state.options() {
        let label_width = options.iter().map(|(l, _)| l.width()).max().unwrap_or(0);
        let width = options.iter().map(|(_, n)| label_width + 6 + n.width()).max().unwrap_or(0);
        for (i, (label, note)) in options.iter().enumerate() {
            let mut line = format!("{} {}{}   {}", if i == chosen { "▸" } else { " " }, label, " ".repeat(label_width - label.width()), note);
            line.push_str(&" ".repeat(width.saturating_sub(line.width())));
            lines.push((line, if i == chosen { Tone::Pick } else { Tone::Plain }));
        }
    } else {
        let mut field = match state.step { Step::Call => state.call.clone(), Step::Name => state.name.clone(), Step::Base | Step::WorkerBase | Step::LiveBase => state.slot().base.clone(), Step::Model | Step::WorkerModel | Step::LiveModel => state.slot().model.clone(),
            Step::SearchKey => "•".repeat(state.search_key.chars().count().min(inner - 2)), _ => "•".repeat(state.slot().key.chars().count().min(inner - 2)) };
        while field.width() > inner - 2 { field = field.graphemes(true).skip(1).collect(); }
        box_row = Some((lines.len() + 1, field.width()));
        lines.push((format!("┌{}┐", "─".repeat(inner + 2)), Tone::Plain));
        lines.push((format!("│ {}{} │", field, " ".repeat(inner - field.width())), Tone::Plain));
        lines.push((format!("└{}┘", "─".repeat(inner + 2)), Tone::Plain));
    }
    lines.push((String::new(), Tone::Plain));
    lines.push((state.message.clone(), if state.error { Tone::Error } else { Tone::Dim }));
    lines.push((String::new(), Tone::Plain));
    let key_step = matches!(state.step, Step::Key | Step::WorkerKey | Step::LiveKey | Step::SearchKey);
    let keys = if state.busy { "" }
        else if state.options().is_some() && state.last() { "↑↓ 选择 · 回车完成 · Esc 返回" }
        else if state.options().is_some() { "↑↓ 选择 · 回车确定 · Esc 返回" }
        else if key_step && state.tested_failed { "回车再试一次 · Tab 跳过试连 · Esc 返回" }
        else if key_step && state.last() { "回车试连并完成 · Esc 返回" }
        else if key_step { "回车试连 · Esc 返回" }
        else { "回车下一步 · Esc 返回" };
    lines.push((keys.into(), Tone::Dim));

    let top = h.saturating_sub(lines.len()) / 2;
    let mut out = io::stdout();
    queue!(out, Hide, Clear(ClearType::All))?;
    for (i, (text, tone)) in lines.iter().enumerate() {
        let row = top + i;
        if row >= h { break; }
        let mut text = text.clone();
        while text.width() > w.saturating_sub(1) { text.pop(); }
        let col = (w.saturating_sub(text.width())) / 2;
        queue!(out, MoveTo(col as u16, row as u16))?;
        match tone {
            Tone::Plain => {}
            Tone::Dim => queue!(out, SetAttribute(Attribute::Dim))?,
            Tone::Bold => queue!(out, SetAttribute(Attribute::Bold))?,
            Tone::Pick => queue!(out, SetAttribute(Attribute::Bold), SetForegroundColor(Color::Cyan))?,
            Tone::Error => queue!(out, SetForegroundColor(Color::Red))?,
        }
        queue!(out, Print(&text), SetAttribute(Attribute::Reset), ResetColor)?;
    }
    if let (Some((row, used)), false) = (box_row, state.busy) {
        let col = w.saturating_sub(inner + 4) / 2 + 2 + used;
        queue!(out, MoveTo(col as u16, (top + row) as u16), Show)?;
    }
    out.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn steps_follow_provider_and_back_keeps_edits() {
        let mut s = State::new(true);
        assert_eq!(s.steps().len(), 10);
        s.main.provider = OTHER;
        assert_eq!(s.steps().len(), 11);
        s.step = Step::Provider;
        s.main.provider = 0;
        assert!(s.go(1));
        assert_eq!(s.step, Step::Model);
        s.step = Step::Call;
        assert!(!s.go(-1));
        s.call = "  ".into();
        assert_eq!(s.setup().call, "老板");
        s.step = Step::Style;
        s.select(-1);
        assert_eq!(s.style, STYLES.len() - 1);
    }
    #[test]
    fn live_model_only_asked_when_separate() {
        let mut s = State::new(true);
        s.step = Step::Live;
        assert!(!s.last());
        assert!(s.setup().live.is_none());
        s.select(1);
        assert_eq!(s.steps().len(), 13);
        assert!(!s.last());
        assert!(s.go(1));
        assert_eq!(s.step, Step::LiveProvider);
        // 另配时默认选中推荐的那家，和主模型分开记
        assert_eq!(s.slot().provider, 1);
        s.select(1);
        assert_eq!((s.main.provider, s.other.provider), (0, 2));
        assert!(s.setup().live.is_some());
    }
    #[test]
    fn search_choice_follows_model_support() {
        let mut s = State::new(true);
        // DeepSeek 自带搜索：默认用模型自带的
        s.main = Slot { provider: 0, applied: Some(0), base: PROVIDERS[0].base.into(), model: "deepseek-flash".into(), key: "k".into() };
        s.step = Step::Live;
        assert!(s.go(1));
        assert_eq!((s.step, s.search), (Step::Search, SEARCH_MODEL));
        // 后面还有「接聊天软件」这一步，它是最后一步
        assert!(!s.last());
        assert!(s.go(1));
        assert!(s.last() && s.step == Step::Chat && s.setup().connect.is_none());
        assert!(s.go(-1));
        assert_eq!(s.setup().search.unwrap().mode, SearchMode::Model);
        // 换成 Kimi（不自带搜索）：默认不搜，上下选会跳过第一项
        let kimi = PROVIDERS.iter().position(|p| p.label == "Kimi").unwrap();
        s.main = Slot { provider: kimi, applied: Some(kimi), base: PROVIDERS[kimi].base.into(), model: "m".into(), key: "k".into() };
        s.search_chosen = false;
        s.step = Step::Live;
        assert!(s.go(1));
        assert_eq!(s.search, SEARCH_OFF);
        s.select(1);
        assert_eq!(s.search, SEARCH_SERVICE);
        s.select(-1);
        assert_eq!(s.search, SEARCH_OFF);
        // 另配服务：多两步，选 DeepSeek 搜索接口
        s.select(-1);
        assert_eq!(s.search, SEARCH_SERVICE);
        assert_eq!(s.steps().len(), 12);
        assert!(s.go(1));
        s.select(-1);
        assert_eq!(SEARCH_SERVICES[s.service].0, "deepseek");
        assert!(s.go(1));
        assert_eq!(s.step, Step::SearchKey);
        s.search_key = " sk ".into();
        let search = s.setup().search.unwrap();
        assert_eq!((search.mode, search.service.as_str(), search.key.as_str()), (SearchMode::Service, "deepseek", "sk"));
        // 新加的几家不设推理强度
        assert!(s.setup().main.effort.is_empty());
    }
    #[test]
    fn worker_defaults_to_main_with_medium_effort() {
        let mut s = State::new(true);
        s.main.provider = 0; s.main.model = "m".into(); s.main.key = "k".into();
        let setup = s.setup();
        let worker = setup.worker.unwrap();
        assert_eq!((setup.main.effort.as_str(), worker.effort.as_str(), worker.model.as_str()), ("low", "medium", "m"));
        s.step = Step::Worker;
        s.select(1);
        assert!(s.go(1));
        assert_eq!(s.step, Step::WorkerProvider);
        assert_eq!(s.effort(), "medium");
        // 「其他」不设推理强度
        s.sub.provider = OTHER;
        assert!(s.setup().worker.unwrap().effort.is_empty());
    }
    #[test]
    fn settings_prefill_round_trip_keeps_other_config() {
        let home = std::env::temp_dir().join(format!("ling-settings-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let mut s = State::new(true);
        s.name = "阿灵".into(); s.call = "老板".into(); s.style = 1;
        s.main = Slot { provider: 0, applied: Some(0), base: PROVIDERS[0].base.into(), model: "deepseek-flash".into(), key: "k1".into() };
        s.worker = 1; s.sub = Slot { provider: 1, applied: Some(1), base: PROVIDERS[1].base.into(), model: "gpt-6.2-sol".into(), key: "k2".into() };
        crate::init::save(&home, &s.setup(), true).unwrap();
        // 引导以外的设置：渠道开关、自己加的一家模型
        let mut config = Config::load_raw(&home).unwrap();
        config.modules.wechat = true;
        let mut extra = Backend::new("extra", Kind::ChatCompletions, "https://x.example".into()); extra.api_key = "k3".into();
        config.providers.push(extra);
        config.save(&home).unwrap();
        let mut p = State::new(false);
        p.prefill(&home);
        assert!(p.prefilled);
        assert_eq!((p.search, p.search_chosen), (SEARCH_MODEL, true));
        assert_eq!((p.name.as_str(), p.call.as_str(), p.style), ("阿灵", "老板", 1));
        assert_eq!((p.main.provider, p.main.model.as_str(), p.main.key.as_str()), (0, "deepseek-flash", "k1"));
        assert_eq!((p.worker, p.sub.provider, p.sub.model.as_str(), p.sub.key.as_str(), p.live), (1, 1, "gpt-6.2-sol", "k2", 0));
        // 改名字：存回去，别的设置还在，留一条说明给后台
        p.name = "小灵".into();
        assert!(crate::init::apply(&home, &p.setup()).unwrap());
        let note = std::fs::read_to_string(home.join(crate::init::SETTINGS_NOTE)).unwrap();
        assert!(note.contains("「阿灵」改成了「小灵」") && !note.contains("称呼从"));
        let config = Config::load_raw(&home).unwrap();
        assert!(config.modules.wechat && config.providers.iter().any(|b| b.name == "extra"));
        assert_eq!(config.providers[0].name, "default");
        // 没改名字和称呼就不留说明
        std::fs::remove_file(home.join(crate::init::SETTINGS_NOTE)).unwrap();
        assert!(!crate::init::apply(&home, &p.setup()).unwrap());
        let _ = std::fs::remove_dir_all(&home);
    }
}
