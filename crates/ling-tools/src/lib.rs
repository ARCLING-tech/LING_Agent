#[cfg(feature="computer-use")]
pub mod desktop;
#[cfg(feature="computer-use")]
pub mod browser;

#[cfg(not(feature="computer-use"))]
pub mod desktop {
    pub struct Turn(pub String);
    pub fn in_use() -> bool { false }
    pub async fn capture_for_reply() -> anyhow::Result<String> { anyhow::bail!("未编译电脑操作模块") }
}
#[cfg(not(feature="computer-use"))]
pub mod browser {
    pub fn answered(_: &str) {}
}
pub mod secrets;
pub mod mcp;
mod jobs;
mod patch;
use anyhow::{Context, Result, bail};
use base64::Engine;
use futures_util::StreamExt;
use ling_protocol::Event;
use serde_json::{Value, json};
use std::{path::{Path, PathBuf}, sync::{Arc, Mutex}, time::Duration};
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;
pub use jobs::Jobs;

pub fn truncate(text: &str) -> String {
    let count = text.chars().count();
    if count <= 30_000 { return text.into(); }
    let head: String = text.chars().take(15_000).collect();
    let tail: String = text.chars().skip(count - 15_000).collect();
    format!("{head}\n[中间省略 {} 个字符]\n{tail}", count - 30_000)
}
/// 用户用手机接管电脑（远程网页「电脑」页）时，会动鼠标键盘、改页面的操作先等用户交还，免得两边抢。
/// 最多等 2 分钟；还没交还就报错，让模型先做别的或稍后再来。
#[cfg(feature="computer-use")]
async fn wait_for_owner() -> Result<()> {
    for _ in 0..240 {
        if !ling_store::desk_hold::held() { return Ok(()); }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    anyhow::bail!("{} 正在用手机操作这台电脑（远程网页「电脑」页接管中），等了 2 分钟还没交还。先别动鼠标键盘和网页：可以先做不用电脑的部分，过一会儿再试；不要连着反复重试，也不用为这个去问他。",ling_store::profile::call())
}

fn string<'a>(args: &'a Value, key: &str) -> Result<&'a str> { args[key].as_str().with_context(|| format!("缺少文字参数 {key}")) }
fn number(args: &Value, key: &str, default: u64) -> u64 { args[key].as_u64().unwrap_or(default) }
fn path(cwd: &Path, text: &str) -> PathBuf {
    if text == "~" { return dirs::home_dir().unwrap_or_else(|| cwd.into()); }
    if let Some(tail) = text.strip_prefix("~/").or_else(|| text.strip_prefix("~\\")) { return dirs::home_dir().unwrap_or_else(|| cwd.into()).join(tail); }
    cwd.join(text)
}

/// 长边超过 2048 或超过 1.5 MB 的图压成长边≤2048 的 JPEG；解不开就原样给（GIF 动图等）
fn shrink_image(data_url: String) -> String {
    use base64::Engine;
    let Some((_, b64)) = data_url.split_once(";base64,") else { return data_url };
    let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64) else { return data_url };
    let Ok(image) = image::load_from_memory(&bytes) else { return data_url };
    if image.width().max(image.height()) <= 2048 && bytes.len() <= 1_500_000 { return data_url; }
    let image = if image.width().max(image.height()) > 2048 { image.thumbnail(2048, 2048) } else { image };
    let mut jpeg = Vec::new();
    if image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 88).encode_image(&image.to_rgb8()).is_err() { return data_url; }
    format!("data:image/jpeg;base64,{}", base64::engine::general_purpose::STANDARD.encode(jpeg))
}

async fn attached_image(cwd: &Path, args: &Value) -> Result<Option<String>> {
    let Some(value) = args.get("image_path") else { return Ok(None) };
    let file = tokio::fs::File::open(path(cwd, value.as_str().context("image_path 必须是文件路径")?)).await?;
    use tokio::io::AsyncReadExt;
    let mut bytes = Vec::new();
    file.take(20_000_001).read_to_end(&mut bytes).await?;
    anyhow::ensure!(bytes.len() <= 20_000_000, "图片超过 20 MB");
    let mime = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") { "image/png" }
        else if bytes.starts_with(b"\xff\xd8\xff") { "image/jpeg" }
        else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") { "image/gif" }
        else if bytes.starts_with(b"RIFF") && bytes.get(8..12)==Some(b"WEBP") { "image/webp" }
        else { bail!("图片格式须为 PNG、JPEG、GIF 或 WebP"); };
    Ok(Some(format!("data:{mime};base64,{}", base64::engine::general_purpose::STANDARD.encode(bytes))))
}

pub struct ControlCall {
    pub image: Option<String>, pub task_id: Option<String>, pub name: String, pub args: Value,
    pub ignore_quiet_hours: bool, pub reply: oneshot::Sender<Result<Value,String>>,
}

#[derive(Clone)]
pub struct Tools {
    pub modules: ling_store::Modules,
    pub memory: Option<ling_memory::Memory>, pub chat: Option<ling_store::Store>, pub jobs: Jobs, pub ignore_quiet_hours: bool, front: bool, control: Option<mpsc::UnboundedSender<ControlCall>>, task_id: Option<String>, steer: Option<watch::Receiver<u64>>, cwd: PathBuf, events: broadcast::Sender<Event>,
    plan: Arc<Mutex<Value>>,
    http: reqwest::Client,
    /// 这个任务第一次操作界面（桌面或网页）的时间：超过时限就停
    ui_since: Arc<Mutex<Option<std::time::Instant>>>,
    /// 这个任务用过网页工具没有：没用过之前不让用桌面操作或命令去开浏览器
    web_tried: Arc<std::sync::atomic::AtomicBool>,
}

const WEB_FIRST: &str = "网页的事先用 browser 工具：action=navigate，params.url 填网址，它读网页结构、按编号点和填，比操作浏览器窗口快得多。browser 打不开这个网页时，才用桌面操作浏览器。";

/// 浏览器程序的窗口或命令（Chrome、Chromium、Firefox）
fn names_browser(text: &str) -> bool {
    let t = text.to_lowercase();
    ["google-chrome", "google/chrome", "chromium", "firefox", "microsoft-edge"].iter().any(|k| t.contains(k)) || t.contains("\"app_name\":\"google chrome") || t.contains("name\":\"google chrome")
}

/// 操作界面（桌面、网页）到这个时间提醒收尾；到 UI_HARD_LIMIT 不再执行界面动作
pub const UI_SOFT_LIMIT: Duration = Duration::from_secs(30 * 60);
pub const UI_HARD_LIMIT: Duration = Duration::from_secs(45 * 60);
/// 子 Agent 提问后最多等本人这么久
pub const ASK_USER_WAIT: Duration = Duration::from_secs(10 * 60);
impl Tools {
    pub fn new(cwd: PathBuf, events: broadcast::Sender<Event>) -> Self {
        Self { modules: Default::default(), memory: None, chat: None, jobs: Jobs::default(), ignore_quiet_hours: false, front: false, control: None, task_id: None, steer: None, cwd, events, plan: Arc::new(Mutex::new(json!([]))), http: reqwest::Client::builder().timeout(Duration::from_secs(30)).build().expect("HTTP 客户端可创建"), ui_since: Arc::default(), web_tried: Arc::default() }
    }
    pub fn managed(mut self, front:bool, task_id:Option<String>, control:mpsc::UnboundedSender<ControlCall>, steer:Option<watch::Receiver<u64>>)->Self {
        self.front=front;self.task_id=task_id;self.control=Some(control);self.steer=steer;self
    }
    pub fn remember(mut self, memory:ling_memory::Memory, chat:ling_store::Store)->Self {self.memory=Some(memory);self.chat=Some(chat);self}
    pub fn desktop_owner(&self) -> &str { self.task_id.as_deref().unwrap_or("前台") }
    pub fn is_front(&self)->bool {self.front}
    /// 这个任务已经操作界面多久了（没操作过返回 None）
    pub fn ui_elapsed(&self) -> Option<Duration> { self.ui_since.lock().unwrap().map(|t| t.elapsed()) }
    pub fn acknowledge_steer(&mut self) {if let Some(rx)=self.steer.as_mut(){rx.borrow_and_update();}}
    pub fn definitions(&self)->Vec<Value> {let mut tools=if self.front {front_definitions()} else {definitions()};if self.memory.is_some(){tools.extend(ling_memory::definitions(self.front));tools.push(ling_memory::search_definition());}tools.extend(mcp::definition());tools.retain(|d|self.modules.tool(d["name"].as_str().unwrap_or_default()));
        // 关掉的渠道模块不出现在 send_reply 的可选渠道里（全开时原样不动）
        for d in tools.iter_mut().filter(|d|d["name"]=="send_reply") {
            if let Some(list)=d["parameters"]["properties"]["channel"]["enum"].as_array_mut() { list.retain(|c|self.modules.channel(c.as_str().unwrap_or_default())); }
        }
        tools}
    pub async fn prepare_reply_file(&self,args:&Value,limit:u64)->Result<ling_store::StagedFile> {
        anyhow::ensure!(self.front,"只有主 Agent 可以附加文件");
        let store=self.chat.clone().context("聊天存储未连接")?;
        let path=path(&self.cwd,string(args,"file_path")?);
        tokio::task::spawn_blocking(move || store.stage_reply_file(&path,limit)).await?
    }
    pub fn plan(&self) -> Value { self.plan.lock().unwrap().clone() }
    pub fn parallel_safe(name: &str) -> bool { matches!(name, "read_file" | "glob" | "grep" | "web_fetch" | "sleep" | "memory_recall" | "search_chat") }
    pub async fn execute(&self, name: &str, args: Value, cancel: CancellationToken) -> Result<Value> {
        tokio::select! { _ = cancel.cancelled() => bail!("工具已被打断"), result = self.run(name, args, cancel.clone()) =>
            // 结果和报错里出现的真实密码换回 {{secret:名字}}
            result.map(secrets::redact).map_err(|e| anyhow::anyhow!(secrets::redact_text(&format!("{e:#}")))) }
    }
    async fn run(&self, name: &str, args: Value, cancel: CancellationToken) -> Result<Value> {
        anyhow::ensure!(self.modules.tool(name),"该工具所属模块未开启");
        if !self.front && social_definitions().iter().any(|d| d["name"] == name) {
            bail!("社交平台工具只对主 Agent 开放。请把结果交回 LING。");
        }
        #[cfg(feature="computer-use")]
        if matches!(name, "computer_use" | "browser") && !self.front {
            let releasing = args["action"] == "release";
            if !releasing {
                let since = *self.ui_since.lock().unwrap().get_or_insert_with(std::time::Instant::now);
                if since.elapsed() >= UI_HARD_LIMIT { bail!("界面操作已超过 {} 分钟上限：不要再操作，release 桌面和浏览器，汇报做到哪一步、卡在哪里", UI_HARD_LIMIT.as_secs() / 60); }
            }
            let args = secrets::fill(&args)?;
            let owner = self.desktop_owner().to_owned();
            let web_tried = self.web_tried.load(std::sync::atomic::Ordering::SeqCst);
            // 看过人机验证画面、还没拿到本人回答时，桌面上也不能填字、按键、拖动
            if name == "computer_use" && browser::captcha_locked(&owner) && matches!(args["action"].as_str(), Some("type_text" | "set_value" | "press_key" | "hotkey" | "drag")) { bail!("{}", browser::captcha_ask()); }
            if name == "browser" {
                if !matches!(args["action"].as_str(), Some("release" | "describe")) { self.web_tried.store(true, std::sync::atomic::Ordering::SeqCst); }
                let reply = browser::execute(&owner, &args).await?;
                return Ok(match reply.image {
                    Some(image) => { let (image, _, w, h) = desktop::shrink(&image)?; json!({"text":format!("{}\n（网页截图 {w}×{h}，只用来看；操作仍按快照编号）",reply.text),"image":image}) }
                    None => Value::String(reply.text),
                });
            }
            if !web_tried && args["action"] == "launch_app" && names_browser(&args["params"].to_string()) { bail!("{WEB_FIRST}"); }
            let observation = desktop::execute(&owner, &args).await?;
            // 看到操作的是浏览器窗口（列应用、列窗口除外）
            if !web_tried && !matches!(args["action"].as_str(), Some("list_apps" | "list_windows" | "release")) && names_browser(&observation.text.chars().take(300).collect::<String>()) { bail!("{WEB_FIRST}"); }
            let mut text = observation.text;
            if let Some(focus) = observation.focus { text.push_str(&format!("\n取帧时确认的窗口：{focus}")); }
            let Some(image) = observation.image else { return Ok(Value::String(text)); };
            browser::saw_screen(&owner);
            let (image, scale, w, h) = desktop::shrink(&image)?;
            desktop::set_scale(&owner, scale);
            if scale > 1.0 {
                text.push_str(&format!("\n截图已缩小为 {w}×{h}（实际 1 像素 = 图上 1/{scale:.2} 像素）。click / drag / scroll 的 x、y 直接按这张图上的位置给，程序自动换算；上面文字里的 bounds、screenshot_width 是实际像素，不要当 x、y 用，点控件优先用 element_token。"));
            }
            return Ok(json!({"text":text,"image":image}));
        }
        if name.starts_with("secret_") {
            if !self.front && name != "secret_list" { bail!("子 Agent 只能用 secret_list 查看密码库里有哪些名字"); }
            return match name {
                "secret_save" => secrets::save(string(&args, "name")?, string(&args, "value")?, args["note"].as_str().unwrap_or("")),
                "secret_delete" => secrets::delete(string(&args, "name")?),
                "secret_list" => Ok(secrets::list()),
                _ => bail!("未知密码库工具：{name}"),
            };
        }
        // 外接 MCP 服务（资料服务等）：主 Agent 和子 Agent 都能用，在本进程里直接调
        if name=="mcp" {return mcp::execute(&args).await;}
        if name=="search_chat" {return self.chat.as_ref().context("聊天索引未连接")?.search_chat(&args);}
        if name.starts_with("memory_") {
            if !self.front && name!="memory_recall" {bail!("子 Agent 只能读取记忆");}
            return self.memory.as_ref().context("记忆未连接")?.execute(name,&args,cancel).await;
        }
        if self.front || name=="ask_user" {
            let allowed=if self.front {front_definitions().iter().any(|d|d["name"]==name)} else {name=="ask_user"};
            if !allowed {bail!("当前角色不能使用工具：{name}");}
            let mut args=args;
            if name=="ask_user" && let Some(file)=args["image_path"].as_str().filter(|f|!f.trim().is_empty()) {
                let file=path(&self.cwd,file);
                anyhow::ensure!(file.is_file(),"图片文件不存在：{}",file.display());
                args["image_path"]=json!(file.to_string_lossy());
            }
            let image = if self.front && matches!(name, "dispatch_task" | "steer_task" | "reply_image" | "send_reply") {
                attached_image(&self.cwd, &args).await?
            } else { None };
            let (reply,rx)=oneshot::channel();
            self.control.as_ref().context("工具没有连接守护进程")?.send(ControlCall {image,task_id:self.task_id.clone(),name:name.into(),args,ignore_quiet_hours:self.ignore_quiet_hours,reply}).map_err(|_|anyhow::anyhow!("任务管理连接已关闭"))?;
            if name=="ask_user" {
                // 本人 10 分钟没回答：告诉任务管理不用再等，子 Agent 按停下处理
                return match tokio::time::timeout(ASK_USER_WAIT,rx).await {
                    Ok(answer)=>answer.context("任务管理连接已结束")?.map_err(anyhow::Error::msg),
                    Err(_)=>{
                        let (reply,_)=oneshot::channel();
                        let _=self.control.as_ref().context("工具没有连接守护进程")?.send(ControlCall{image:None,task_id:self.task_id.clone(),name:"ask_user_expired".into(),args:json!({}),ignore_quiet_hours:self.ignore_quiet_hours,reply});
                        bail!("{} {} 分钟没有回答。停下这一步，release 浏览器和桌面，在报告里写清卡在哪、等的是什么",ling_store::profile::call(),ASK_USER_WAIT.as_secs()/60)
                    }
                };
            }
            return rx.await.context("任务管理连接已结束")?.map_err(anyhow::Error::msg);
        }
        match name {
            "shell" => {
                #[cfg(feature="computer-use")]
                if !self.front && browser::captcha_locked(self.desktop_owner()) {
                    let command = args["command"].as_str().unwrap_or_default();
                    if names_browser(command) || ["xdotool", "ydotool", "xclip", "tesseract", "ocr"].iter().any(|k| command.contains(k)) { bail!("{}", browser::captcha_ask()); }
                }
                if !self.front && !self.web_tried.load(std::sync::atomic::Ordering::SeqCst) {
                    let command = args["command"].as_str().unwrap_or_default();
                    let installing = ["apt install", "apt-get", "dpkg ", "snap install"].iter().any(|k| command.contains(k));
                    if names_browser(command) && !command.contains("kill") && !installing { bail!("{WEB_FIRST}"); }
                }
                let args = secrets::fill(&args)?;
                let cwd = args["cwd"].as_str().map(|p| path(&self.cwd, p)).unwrap_or_else(|| self.cwd.clone());
                let id = self.jobs.start(string(&args, "command")?, &cwd, number(&args, "timeout_seconds", 600))?;
                if args["background"] == true { Ok(json!({"job_id":id,"background":true})) }
                else { self.jobs.wait_steer(&id, cancel, self.steer.clone()).await }
            }
            "shell_output" => self.jobs.output(string(&args, "job_id")?),
            "shell_input" => self.jobs.input(string(&args, "job_id")?, string(&args, "text")?),
            "shell_kill" => self.jobs.kill(string(&args, "job_id")?),
            "view_image" => {
                let file = string(&args, "path")?;
                let image = attached_image(&self.cwd, &json!({"image_path":file})).await?.context("缺少图片路径")?;
                // 一个任务里最近的图每一步都会重发，大图先压到长边 2048 的 JPEG（模型本来也只看这么大）
                let image = tokio::task::spawn_blocking(move || shrink_image(image)).await?;
                Ok(json!({"text":format!("图片：{file}"),"image":image}))
            }
            "read_file" => {
                let p = path(&self.cwd, string(&args, "path")?);
                let text = if p.extension().is_some_and(|e| e.eq_ignore_ascii_case("pdf")) {
                    tokio::task::spawn_blocking(move || pdf_extract::extract_text(&p)).await?.map_err(|_| anyhow::anyhow!("无法提取 PDF 文字"))?
                } else { tokio::fs::read_to_string(p).await? };
                let start = number(&args, "start_line", 1).max(1) as usize;
                let limit = number(&args, "line_count", 200) as usize;
                let text = text.lines().enumerate().skip(start-1).take(limit).map(|(n,l)| format!("{}: {}",n+1,l)).collect::<Vec<_>>().join("\n");
                Ok(truncate(&text).into())
            }
            "write_file" => {
                let p = path(&self.cwd, string(&args, "path")?);
                if let Some(parent) = p.parent() { tokio::fs::create_dir_all(parent).await?; }
                tokio::fs::write(&p, string(&args, "content")?).await?;
                Ok(format!("已写入 {}", p.display()).into())
            }
            "edit_file" => {
                let p = path(&self.cwd, string(&args, "path")?);
                let text = tokio::fs::read_to_string(&p).await?;
                let old = string(&args, "old")?; let new = string(&args, "new")?;
                if old.is_empty() { bail!("待替换文字不能为空"); }
                let count = text.matches(old).count();
                if count == 0 { bail!("没找到待替换文字"); }
                if count > 1 && args["replace_all"] != true { bail!("找到多处匹配，请给出更完整的文字或设 replace_all=true"); }
                tokio::fs::write(p, if args["replace_all"] == true { text.replace(old, new) } else { text.replacen(old, new, 1) }).await?;
                Ok(json!({"replaced":if args["replace_all"] == true { count } else { 1 }}))
            }
            "apply_patch" => Ok(patch::apply(&self.cwd, string(&args, "patch")?)?.into()),
            "glob" => {
                let root = args["path"].as_str().map(|p| path(&self.cwd, p)).unwrap_or_else(|| self.cwd.clone());
                let pattern = globset::Glob::new(string(&args, "pattern")?)?.compile_matcher();
                let limit = number(&args, "limit", 200) as usize;
                tokio::task::spawn_blocking(move || -> Result<Value> {
                    let mut found = Vec::new();
                    for entry in ignore::WalkBuilder::new(&root).hidden(false).build() {
                        let e = entry?;
                        if pattern.is_match(e.path().strip_prefix(&root).unwrap_or(e.path())) {
                            let modified = e.metadata().ok().and_then(|m| m.modified().ok()); found.push((modified, e.path().to_path_buf()));
                        }
                    }
                    found.sort_by(|a,b| b.0.cmp(&a.0));
                    Ok(json!({"total":found.len(),"paths":found.into_iter().take(limit).map(|(_,p)|p.to_string_lossy().into_owned()).collect::<Vec<_>>()}))
                }).await?
            }
            "grep" => {
                let root = args["path"].as_str().map(|p| path(&self.cwd,p)).unwrap_or_else(|| self.cwd.clone());
                let pattern = string(&args,"pattern")?.to_string(); let limit = number(&args,"limit",200) as usize;
                tokio::task::spawn_blocking(move || -> Result<Value> {
                    let matcher = grep::regex::RegexMatcher::new(&pattern)?;
                    let mut lines = Vec::new();
                    for entry in ignore::WalkBuilder::new(root).hidden(false).build() {
                        let e = entry?; if !e.file_type().is_some_and(|t|t.is_file()) { continue; }
                        let file = e.path().to_string_lossy().into_owned();
                        grep::searcher::SearcherBuilder::new().line_number(true).binary_detection(grep::searcher::BinaryDetection::quit(b'\0')).build().search_path(&matcher,e.path(),grep::searcher::sinks::UTF8(|line,text| {
                            if lines.len() >= limit { return Ok(false); }
                            lines.push(format!("{file}:{line}:{}",text.trim_end())); Ok(true)
                        }))?;
                        if lines.len() >= limit { break; }
                    }
                    Ok(truncate(&lines.join("\n")).into())
                }).await?
            }
            "web_fetch" => {
                let response = self.http.get(string(&args,"url")?).send().await?.error_for_status()?;
                let content_type = response.headers().get(reqwest::header::CONTENT_TYPE).and_then(|v|v.to_str().ok()).unwrap_or_default().to_string();
                let mut stream = response.bytes_stream(); let mut bytes = Vec::new();
                while let Some(chunk) = stream.next().await { bytes.extend_from_slice(&chunk?); if bytes.len() > 4_000_000 { bytes.truncate(4_000_000); break; } }
                let text = if content_type.contains("html") { html2text::from_read(bytes.as_slice(),100).context("网页文字转换失败")? } else { String::from_utf8_lossy(&bytes).into_owned() };
                Ok(truncate(&text).into())
            }
            "update_plan" => {
                let steps = args["steps"].as_array().context("steps 必须是数组")?;
                if steps.iter().filter(|s|s["status"]=="in_progress").count()>1 { bail!("同时只能有一个正在进行的步骤"); }
                for s in steps { if s["step"].as_str().is_none() || !matches!(s["status"].as_str(),Some("pending"|"in_progress"|"completed")) { bail!("每步需要 step 和 status（pending/in_progress/completed）"); } }
                *self.plan.lock().unwrap() = args["steps"].clone();
                let _=self.events.send(Event::TaskUpdate{task:json!({"plan":args["steps"]})});
                let _ = self.events.send(Event::Activity { text: format!("计划：{}",steps.iter().map(|s|format!("{} {}",s["status"].as_str().unwrap_or_default(),s["step"].as_str().unwrap_or_default())).collect::<Vec<_>>().join("；")) });
                Ok("计划已更新".into())
            }
            "sleep" => { tokio::time::sleep(Duration::from_secs_f64(args["seconds"].as_f64().context("缺少 seconds")?.clamp(0.0,18000.0))).await; Ok("等待结束".into()) }
            _ => bail!("没有这个工具：{name}"),
        }
    }
}
fn spec(name: &str, description: &str, properties: Value, required: &[&str]) -> Value {
    let mut properties = properties;
    ling_store::profile::fill(&mut properties);
    let description = ling_store::profile::render(description);
    json!({"type":"function","name":name,"description":description,"parameters":{"type":"object","properties":properties,"required":required,"additionalProperties":false}})
}
pub fn definitions() -> Vec<Value> {
    let s = json!({"type":"string"}); let n = json!({"type":"integer"}); let b = json!({"type":"boolean"});
    vec![
        spec("shell","执行命令。默认超时600秒，最多18000秒。交互命令使用 background=true，再用 shell_input 输入。",json!({"command":s,"cwd":s,"timeout_seconds":n,"background":b}),&["command"]),
        spec("shell_output","读取作业新增输出和结束状态",json!({"job_id":s}),&["job_id"]),
        spec("shell_input","向 PTY 作业输入文字，回车用换行",json!({"job_id":s,"text":s}),&["job_id","text"]),
        spec("shell_kill","结束命令和其子进程",json!({"job_id":s}),&["job_id"]),
        spec("read_file","读文本文件或提取PDF文字，行号从1开始",json!({"path":s,"start_line":n,"line_count":n}),&["path"]),
        spec("write_file","写完整文件，自动创建父目录",json!({"path":s,"content":s}),&["path","content"]),
        spec("edit_file","精确替换文字，匹配不唯一时报错",json!({"path":s,"old":s,"new":s,"replace_all":b}),&["path","old","new"]),
        spec("apply_patch","Codex补丁格式：*** Begin Patch，*** Add File: 路径（内容行以+开头），*** Update File: 路径（@@ 后用空格/-/+ 表示上下文/删除/新增），*** Move to: 新路径，*** Delete File: 路径，*** End Patch。",json!({"patch":s}),&["patch"]),
        spec("glob","通配符查文件，最新修改在前，遵守忽略文件",json!({"pattern":s,"path":s,"limit":n}),&["pattern"]),
        spec("grep","正则查文件内容，返回路径和行号，遵守忽略文件",json!({"pattern":s,"path":s,"limit":n}),&["pattern"]),
        #[cfg(feature="computer-use")]
        desktop::definition(),
        #[cfg(feature="computer-use")]
        browser::definition(),
        spec("secret_list","查看密码库里存了哪些密码（只给名字和备注，不给值）。填写时写 {{secret:名字}}，browser、computer_use、shell 执行时自动换成真实值",json!({}),&[]),
        web_search_definition(),
        spec("web_fetch","抓取网页并转成纯文本，保留链接",json!({"url":s}),&["url"]),
        view_image_definition(),
        spec("generate_image","用 GPT 生成一张图片（要等一两分钟）。给 image_paths 就是照着这些图改。生成的图存进 LingFiles/Output，返回路径并让你看到。",json!({"prompt":{"type":"string","description":"画什么：主体、风格、构图、颜色、要写的字，写具体"},"image_paths":{"type":"array","items":{"type":"string"},"description":"可选，要照着改的图片绝对路径，最多 5 张"}}),&["prompt"]),
        spec("update_plan","列出工作步骤并更新进度（3～6 步，不要太细）。每做完一步就把它标成 completed：这会让 {{name}} 向 {{owner.call}} 汇报进度",json!({"steps":{"type":"array","items":{"type":"object","properties":{"step":s,"status":{"type":"string","enum":["pending","in_progress","completed"]}},"required":["step","status"],"additionalProperties":false}}}),&["steps"]),
        spec("ask_user","向 {{owner.call}} 提问（经 LING 转达）并等待回答。用于：缺少必要信息；要短信或邮箱验证码；要 {{owner.call}} 扫二维码；要 {{owner.call}} 认图形验证码；要 {{owner.call}} 手动接管电脑过滑块等验证。问题要短。",json!({"question":s,"image_path":{"type":"string","description":"要一起给 {{owner.call}} 看的图片文件绝对路径（验证码、二维码截图）"}}),&["question"]),
        spec("sleep","等待若干秒",json!({"seconds":{"type":"number"}}),&["seconds"]),
    ]
}
fn web_search_definition() -> Value {
    spec("web_search","联网搜索：按关键词搜互联网，返回要点和来源网址。问天气、新闻、价格、最新消息这类要查的，自己搜一下再答",json!({"query":{"type":"string"}}),&["query"])
}
fn view_image_definition() -> Value {
    spec("view_image","打开本机一张图片自己看（PNG、JPEG、GIF、WebP，最大 20 MB）。",json!({"path":{"type":"string","description":"图片的绝对路径"}}),&["path"])
}
/// 微信及后续社交平台工具集中在这里，只交给主 Agent。
fn social_definitions() -> &'static [Value] {
    static SOCIAL: std::sync::OnceLock<Vec<Value>> = std::sync::OnceLock::new();
    SOCIAL.get_or_init(|| vec![
        spec("dot_send","给已配对的个人 ChatGPT Dot 主动发送一条文字消息。回执只说明投递情况。",json!({"text":{"type":"string"}}),&["text"]),
        spec("grok_check","{{owner.call}} 要看进展时读取这项任务已经收到的回信，结束后取最终结果；省略编号查最近一次。",json!({"id":{"type":"string"}}),&[]),
        spec("grok_send","通过专用例程给 Grok 联络员发一条文字。收到接收回执后可继续对话，等实际回复再报告结果。",json!({"text":{"type":"string"}}),&["text"]),
        spec("send_reply","立即向已绑定的本人私聊发送一次回复。按顺序可重复调用；最后一步可设 finish=true，成功后结束本轮。微信是腾讯的限制：{{owner.call}} 每在微信发来一条，之后 24 小时内最多能发 10 条，用完或过时就报「微信业务错误 -2」，要等 {{owner.call}} 再在微信发一条才恢复。遇到 -2 不要重试微信，同一件事立刻改用 telegram 发，并同时说明微信需要 {{owner.call}} 回一条消息才能继续发送。app 是 {{owner.call}} 远程网页的「消息」页：文字、image、screen、file 都能发（text 可当说明一起带上），没有推送，打开 App 后可查看。", json!({
            "channel":{"type":"string","enum":["app","wechat","telegram","feishu","dingtalk","wecom","qq","whatsapp"]},
            "kind":{"type":"string","enum":["text","screen","image","file"]},
            "text":{"type":"string","description":"说出或发送的文字"},
            "image_path":{"type":"string","description":"已有图片路径，仅 image 使用"},
            "file_path":{"type":"string","description":"已有文件的绝对路径，仅 file 使用"},
            "finish":{"type":"boolean","description":"这次投递已完成所有要求时填 true；后面还有步骤时填 false"}
        }), &["channel","kind"]),
        spec("reply_file","向当前已绑定的社交私聊回复原文件。{{owner.call}} 要 PDF、文档、压缩包、STEP 或以文件形式发送图片时使用。每次附一个文件，多个文件可多次调用。",json!({"file_path":{"type":"string","description":"本机上要发送的文件路径"}}),&["file_path"]),
        spec("reply_image","当 {{owner.call}} 要求收图时给本次回复附上一张图片，通道会在回答完成后自动投递。当前桌面截图用 screen，已有图片用 file 并填写 image_path。",json!({"source":{"type":"string","enum":["screen","file"]},"image_path":json!({"type":"string","description":"source 为 file 时填写 LING 所在电脑上的图片路径"})}),&["source"]),
    ])
}

pub fn front_definitions()->Vec<Value> {
    let s=|d:&str|json!({"type":"string","description":d});let b=|d:&str|json!({"type":"boolean","description":d});
    let id=json!({"type":"string","description":"任务号，如 t7"});
    let mut tools = vec![
        spec("computer_live","开 Computer Live（你手下当场操作电脑的帮手）：把这台电脑的屏幕键鼠交给它，当场在电脑上做（开软件、点、输入、看网页），屏幕顶部有胶囊显示它在做什么。两种开法：\n- direct 直接做：一句话说得清的电脑活（例如「打开 B 站搜凡人修仙传，播放最新一集」「把桌面上的报告用 WPS 打开」），开场不听麦克风，马上做，做完自动把电脑还给 {{owner.call}}，结果会交回给你，由你告诉 {{owner.call}}。从微信、Telegram 等私聊说「在我电脑上……」的也用它，做完你在原渠道回复并附上截图。\n- talk 对话：{{owner.call}} 在电脑前要边看边说、一件接一件交代，或者只说「帮我操作一下电脑」还没说具体做什么。它听 {{owner.call}} 一句一句说（也可以在屏幕顶部打字），{{owner.call}} 说结束才收工。\n没人看着、不用占屏幕、要做很久的电脑活（批量整理文件、长时间下载）用 dispatch_task 派给子 Agent。{{owner.call}} 明说用哪种就照说的。调了马上返回，不用等它。direct 回一句短话就行（如「好，这就做」）；talk 在聊天页回「好，直接说吧」，从私聊调的回「好，到电脑前直接跟我说就行」",json!({"task":s("要在电脑上做的事，{{owner.call}} 的原话即可；direct 必填，talk 没有具体的事可以不填"),"mode":{"type":"string","enum":["direct","talk"],"description":"direct 直接做（做完自动交还），talk 对话（听用户一句一句说）"}}),&["mode"]),
        spec("dispatch_task","派一个后台任务给子 Agent，立即返回任务号，不等它做完；做完系统会自动通知你。子 Agent 看不到聊天，也没有记忆，说明要写全。",json!({"title":s("几个字说清是什么活"),"description":s("完整说明：目标（带上 {{owner.call}} 的原话）、背景（路径、做过什么、{{owner.call}} 的偏好和限制）、要求、完成标准"),"cwd":s("工作目录，跟某个项目有关就填那个项目的绝对路径；不填用默认目录"),"image_path":s("要交给子 Agent 看的一张图片绝对路径；多张图时把所有图片的本机路径写进 description，子 Agent 会用 view_image 逐张看"),
            "report":{"type":"string","enum":["follow","background"],"description":"中途怎么汇报。follow 跟进：{{owner.call}} 在等结果（下载、查找、搜东西），每做完一步告诉一声；background 后台：长活（写代码、长文档），只在做完、卡住或需要 {{owner.call}} 时才说"}}),&["title","description","report"]),
        spec("check_task","查看一个任务的状态、计划、最近动态和结果。{{owner.call}} 问进度时用；不要用来反复等结果",json!({"id":id}),&["id"]),
        spec("steer_task","给正在做的任务补充或修改要求，或把 {{owner.call}} 的回答交回在等回答的任务；它在下一步之前收到。也能改汇报方式（只改方式时 text 可以不填）",json!({"id":id,"text":s("补充的要求或 {{owner.call}} 的回答"),"image_path":s("要一起交过去的图片绝对路径"),
            "report":{"type":"string","enum":["follow","background"],"description":"改汇报方式：follow 跟进（每做完一步说一声）、background 后台（只在做完或卡住时说）"}}),&["id"]),
        spec("cancel_task","取消排队中或正在做的任务",json!({"id":id}),&["id"]),
        spec("channels","接聊天软件（微信、Telegram、飞书、钉钉、企业微信、QQ、WhatsApp），让 {{owner.call}} 能在手机上找你。status 看各渠道接没接好；guide 读某个平台的接入说明，教 {{owner.call}} 之前先读，按里面的步骤一步一步带，一次只说当前这一步；connect 写入 {{owner.call}} 给的凭据（Token、App ID 等），自动打开渠道并开始配对，微信则生成绑定二维码；code 交微信绑定时手机上显示的验证码。配对好了系统会通知你，再用 send_reply 发一句测试消息。网络、代理等不主动提，{{owner.call}} 问了再答",json!({"action":{"type":"string","enum":["status","guide","connect","code"]},"channel":{"type":"string","enum":["wechat","telegram","feishu","dingtalk","wecom","qq","whatsapp"]},"fields":{"type":"object","description":"connect 和 code 用：Telegram 填 token（用户自己要求时才填 proxy）；飞书、钉钉、企业微信、QQ、WhatsApp 把各项按说明里的顺序放进 values 数组；微信 connect 不用填；code 填 code"}}),&["action"]),
        spec("secret_save","把 {{owner.call}} 给的网站或软件密码存进密码库（本机文件，只有本人可读）。之后填写时写 {{secret:名字}}，记忆、派活说明里默认写名字。支付密码和加密货币助记词不存",json!({"name":s("小写英文加连字符，如 cet-password"),"value":s("密码原文"),"note":s("哪个网站或软件、账号是什么")}),&["name","value"]),
        spec("secret_list","查看密码库里有哪些密码（只给名字和备注）",json!({}),&[]),
        spec("secret_delete","从密码库删掉一个密码",json!({"name":s("名字")}),&["name"]),
        spec("list_tasks","列出进行中和最近完成的任务",json!({}),&[]),
        view_image_definition(),
        web_search_definition(),
        spec("schedule_create","创建定时任务（存盘，重启后还在）。到点时 prompt 会作为一条系统消息交给你处理。",json!({"cron":s("五段 cron：分 时 日 月 星期，本地时区，星期日是 0；一次性提醒要填具体的日和月，如 30 15 8 12 *"),"prompt":s("到点时你要做的事，如「提醒 {{owner.call}} 15:00 开会」"),"recurring":b("true 每次都跑；false 只跑一次，跑完自动删除"),"ignore_quiet_hours":b("{{owner.call}} 明确要在安静时间（23:30～07:30）提醒时设 true")}),&["cron","prompt"]),
        spec("schedule_list","列出所有定时任务",json!({}),&[]),
        spec("schedule_delete","删除一个定时任务",json!({"id":s("定时任务编号，如 s3")}),&["id"]),
    ];
    tools.extend_from_slice(social_definitions());
    tools
}
#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn computer_tools_wait_while_owner_holds_desk() {
        assert!(super::wait_for_owner().await.is_ok());
        ling_store::desk_hold::take("用户");
        tokio::spawn(async { tokio::time::sleep(std::time::Duration::from_millis(700)).await; ling_store::desk_hold::leave("用户"); });
        let start = std::time::Instant::now();
        assert!(super::wait_for_owner().await.is_ok());
        assert!(start.elapsed() >= std::time::Duration::from_millis(600), "交还前不该放行");
    }
    #[tokio::test]
    async fn step2_front_rejects_worker_tools() {
        let(events,_)=broadcast::channel(8);let(control,_)=mpsc::unbounded_channel();
        let tools=Tools::new(std::env::temp_dir(),events).managed(true,None,control,None);
        assert!(!tools.definitions().iter().any(|d|d["name"]=="shell") && tools.definitions().iter().any(|d|d["name"]=="view_image"));
        assert!(tools.execute("shell",json!({"command":"exit 0"}),CancellationToken::new()).await.is_err());
        assert!(!definitions().iter().any(|d|d["name"]=="dispatch_task"));
    }

    #[tokio::test]
    async fn social_tools_belong_to_front_only() {
        let (events,_)=broadcast::channel(8);
        let (control,mut calls)=mpsc::unbounded_channel();
        let mut worker=Tools::new(std::env::temp_dir(),events).managed(false,Some("t1".into()),control,None);
        worker.modules.dot = true;
        worker.modules.grok = true;
        let worker_tools=worker.definitions();
        let front_tools=front_definitions();
        for tool in social_definitions() {
            let name=tool["name"].as_str().unwrap();
            assert!(front_tools.contains(tool));
            assert!(!worker_tools.iter().any(|d| d["name"]==name));
            let error=worker.execute(name,json!({}),CancellationToken::new()).await.unwrap_err();
            assert!(error.to_string().contains("只对主 Agent 开放"));
        }
        assert!(matches!(calls.try_recv(),Err(mpsc::error::TryRecvError::Empty)));
    }

    #[tokio::test]
    async fn forwarded_image_only_via_front_control() {
        let cwd=std::env::temp_dir();
        let file=cwd.join(format!("ling-image-{}.gif",uuid::Uuid::new_v4()));
        std::fs::write(&file,b"GIF89a").unwrap();
        let (events,_)=broadcast::channel(8);
        let (tx,mut rx)=mpsc::unbounded_channel();
        let worker=Tools::new(cwd.clone(),events);
        let front=worker.clone().managed(true,None,tx,None);
        let args=json!({"image_path":file});
        assert!(worker.execute("dispatch_task",args.clone(),CancellationToken::new()).await.is_err());
        assert!(worker.execute("view_image",json!({"path":file}),CancellationToken::new()).await.unwrap()["image"].as_str().unwrap().starts_with("data:image/gif"));
        let handle=tokio::spawn(async move { front.execute("dispatch_task",args,CancellationToken::new()).await });
        let call=rx.recv().await.unwrap();
        assert_eq!(call.image.as_deref(),Some("data:image/gif;base64,R0lGODlh"));
        call.reply.send(Ok(json!({"id":"t1"}))).unwrap();
        handle.await.unwrap().unwrap();
        std::fs::remove_file(file).unwrap();
    }

    #[test]
    fn search_is_available_to_front_and_worker() {
        let tools=definitions();
        let search=tools.iter().find(|tool|tool["name"]=="web_search").unwrap();
        assert_eq!(search["type"],"function");
        assert_eq!(search["parameters"]["required"],json!(["query"]));
        assert!(front_definitions().iter().any(|tool|tool["name"]=="web_search"));
    }

    #[tokio::test]
    async fn computer_use_is_worker_only() {
        let (events,_) = broadcast::channel(8);
        let (control,_) = mpsc::unbounded_channel();
        let mut worker = Tools::new(std::env::temp_dir(),events);
        worker.modules.computer_use = true;
        let front = worker.clone().managed(true,None,control,None);
        assert!(worker.definitions().iter().any(|d| d["name"]=="computer_use"));
        assert!(!front.definitions().iter().any(|d| d["name"]=="computer_use"));
        let action = json!({"action":"release"});
        let error = front.execute("computer_use",action.clone(),CancellationToken::new()).await.unwrap_err();
        assert!(error.to_string().contains("当前角色不能使用工具"));
        assert!(worker.execute("computer_use",action,CancellationToken::new()).await.is_ok());
    }

    #[test]
    fn truncation_preserves_unicode_and_ends() {
        let text = format!("头{}尾","中".repeat(30010)); let short = truncate(&text);
        assert!(short.starts_with('头') && short.ends_with('尾')); assert!(short.contains("省略 12 个字符"));
    }
    #[tokio::test]
    async fn edit_requires_unique_match() {
        let dir = std::env::temp_dir().join(format!("ling-edit-{}",uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap(); std::fs::write(dir.join("a.txt"),"one one").unwrap();
        let (events,_) = broadcast::channel(8); let tools = Tools::new(dir.clone(),events);
        assert!(tools.execute("edit_file",json!({"path":"a.txt","old":"one","new":"two"}),CancellationToken::new()).await.is_err());
        tools.execute("edit_file",json!({"path":"a.txt","old":"one","new":"two","replace_all":true}),CancellationToken::new()).await.unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(),"two two"); std::fs::remove_dir_all(dir).unwrap();
    }
}

#[cfg(test)]
mod web_first_tests {
    #[test]
    fn recognizes_browser_windows_and_commands() {
        assert!(super::names_browser(r#"{"app_name":"Google-chrome","bounds":{}}"#));
        assert!(super::names_browser(r#"{"app_name":"firefox_firefox"}"#));
        assert!(super::names_browser("nohup google-chrome-stable http://x &"));
        assert!(super::names_browser("/opt/google/chrome/chrome --new-window about:blank"));
        assert!(super::names_browser(r#"{"name":"Google Chrome"}"#));
        assert!(!super::names_browser(r#"{"app_name":"gnome-calculator"}"#));
    }
}
