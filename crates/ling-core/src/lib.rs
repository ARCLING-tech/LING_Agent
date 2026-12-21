mod segments;
use segments::FrontContext;
use anyhow::{Context, Result, bail};
use chrono::Local;
use futures_util::{StreamExt, stream::FuturesOrdered};
use ling_model::{Client, Event as ModelEvent, Item, Request};
use ling_protocol::Event;
use ling_store::{Clock, Config, Record, Store};
use ling_tools::Tools;
use serde_json::{Value, json};
use std::{collections::HashSet, time::Duration};
use tokio::sync::{broadcast, mpsc};
use tokio_util::sync::CancellationToken;

mod prompts;
#[path = "../../ling-daemon/src/channels/source.rs"]
mod channels;
#[derive(Clone)]
pub struct Input { pub images: Vec<String>, pub seq: u64, pub text: String, pub system: bool, pub proactive: bool, pub ignore_quiet_hours: bool, pub source: String, pub note: String }
#[derive(Clone)]
pub struct Limits { pub timeout: Duration, pub compact: bool }
/// 同一回合并入下一条输入时，已准备的附件仍属于原渠道的原消息。
struct SocialAttachments {
    source: String,
    input_seq: u64,
    images: Vec<String>,
    files: Vec<ling_store::StagedFile>,
}
pub struct Agent {
    pub client: Client, pub tools: Tools, pub store: Store,
    pub model: String, pub effort: String, pub limits: Limits,
    pub instructions: String, pub history: Vec<Item>, pub context_window: usize, pub max_output_tokens: usize,
    /// 开始判断、强制换段的上限（config.models.handoff_check / handoff_force）
    pub handoff: (usize, usize),
    front: Option<FrontContext>, base_instructions: String,
    clock: Clock, proactive: bool, ignore_quiet_hours: bool,
    events: broadcast::Sender<Event>, last_reply_seq:u64,
    fallback_channel: String,
    route: String,
    route_input: u64,
    earlier_attachments: Vec<SocialAttachments>,
    reply_images: Vec<String>,
    reply_files: Vec<ling_store::StagedFile>,
    /// 这一轮有没有用 send_reply 成功发出去过（主动开口兜底发微信用）
    replied: std::sync::atomic::AtomicBool,
    /// 子任务操作界面到时限时已经提醒过收尾
    ui_warned: bool,
}
impl Agent {
    pub fn new(config: &Config, store: Store, tools: Tools, events: broadcast::Sender<Event>) -> Result<Self> {
        let mut tools = tools;
        tools.modules = config.modules.clone();
        let instructions = format!("{}\n工作目录：{}",prompts::render(include_str!("../templates/front.txt"),config),config.cwd()?.display());
        let front=if tools.is_front(){tools.memory.as_ref().map(|m|FrontContext::new(m.clone(),&store)).transpose()?}else{None};
        let base_instructions=instructions.clone();
        let instructions=if let Some(f)=&front {f.instructions(&store,&base_instructions)?}else{instructions};
        let history=restore(&store.records()?)?;
        Ok(Self { fallback_channel: config.fallback_channel.clone().unwrap_or_default(), front, base_instructions, client: Client::configured(config,&config.models.front), tools, store,
            model: config.models.front.model.clone(), effort: config.models.front.effort.clone(),
            limits: Limits { timeout: Duration::from_secs(5 * 3600), compact: false },
            instructions, history, context_window: ling_model::role_window(config,&config.models.front), max_output_tokens: config.models.max_output_tokens, handoff: (config.models.handoff_check, config.models.handoff_force), clock:Clock::new(&config.schedule)?, proactive:false, ignore_quiet_hours:false, events, last_reply_seq:0, route:String::new(), route_input:0, earlier_attachments:Vec::new(), reply_images:Vec::new(), reply_files:Vec::new(), replied:Default::default(), ui_warned:false })
    }
    pub fn worker(config:&Config,store:Store,tools:Tools,events:broadcast::Sender<Event>)->Result<Self> {
        let mut agent=Self::new(config,store,tools,events)?;
        agent.model=config.models.worker.model.clone();agent.effort=config.models.worker.effort.clone();agent.context_window=ling_model::role_window(config,&config.models.worker);
        agent.instructions=format!("{}\n工作目录：{}",prompts::render(include_str!("../templates/worker.txt"),config),config.cwd()?.display());
        agent.limits=Limits{timeout:Duration::from_secs(config.tasks.timeout_hours.clamp(1,5)*3600),compact:true};
        // 子任务照 Codex 用一条长连接，每步只发增量（ling-model ws.rs）
        agent.client=Client::configured(config,&config.models.worker).with_long_connection();Ok(agent)
    }
    fn deferred_until(&self)->Option<i64> {
        if !self.tools.is_front(){return None;}
        self.clock.deferred_until(Local::now().timestamp(),self.store.last_user(),self.proactive,self.ignore_quiet_hours)
    }
    fn emit(&self, event: Event) { if self.deferred_until().is_none(){let _ = self.events.send(event);} }
    fn assistant(&mut self,text:&str)->Result<()> {
        self.last_reply_seq=self.store.append("assistant",json!({"text":text,"deferred":self.deferred_until().is_some(),"release_at":self.deferred_until()}))?.seq;Ok(())
    }
    fn request(&self) -> Request {
        let mut tools = self.tools.definitions();
        tools.retain(|d| match d["name"].as_str() {
            Some("generate_image") => self.client.can_image(),
            Some("web_search") => self.client.can_search(),
            _ => true,
        });
        if !self.can_send_reply() { tools.retain(|d| d["name"] != "send_reply" && d["name"] != "dot_send" && d["name"] != "grok_send" && d["name"] != "grok_check"); }
        if !self.store.home().join("dot/send.sock").exists() { tools.retain(|d| d["name"] != "dot_send"); }
        if !self.store.home().join("grok-webhook.json").is_file() { tools.retain(|d| d["name"] != "grok_send" && d["name"] != "grok_check"); }
        if !self.can_attach_media() { tools.retain(|d| d["name"] != "reply_image" && d["name"] != "reply_file"); }
        let key = if self.tools.is_front() { format!("ling-front-{}", self.store.segment()) } else { "ling-worker".into() };
        let (instructions, input, cache_key) = (self.instructions.clone(), self.history.clone(), key);
        Request { instructions, input, tools, cache_key, model: self.model.clone(), effort: self.effort.clone(), max_output_tokens: self.max_output_tokens }
    }
    fn accept(&mut self, input: Input, first: bool) -> Result<()> {
        if first {
            let time = Local::now(); let weekdays = ["星期一","星期二","星期三","星期四","星期五","星期六","星期日"];
            use chrono::Datelike;
            let text = format!("当前本地时间：{} {} {}",time.format("%Y年%m月%d日"),weekdays[time.weekday().num_days_from_monday() as usize],time.format("%H:%M %:z"));
            let item = Item::message("system",text); self.store.append("context",serde_json::to_value(&item)?)?; self.history.push(item);
        }
        let routed = !input.system;
        if !first && routed && self.route_input != input.seq && self.can_attach_media()
            && (!self.reply_images.is_empty() || !self.reply_files.is_empty()) {
            self.earlier_attachments.push(SocialAttachments {
                source:self.route.clone(),
                input_seq: self.route_input,
                images: std::mem::take(&mut self.reply_images),
                files: std::mem::take(&mut self.reply_files),
            });
        }
        if first || routed { self.route_input = input.seq; }
        if first {self.route=if routed{input.source.clone()}else{String::new()};}
        else if routed && self.route!=input.source {self.route=input.source.clone();self.emit(Event::Route{source:self.route.clone()});}
        if let Some(tag) = channels::tag(&input.source, input.system) {
            let tag = ling_store::profile::render(&tag);
            let item=Item::message("system",tag); self.store.append("context",serde_json::to_value(&item)?)?; self.history.push(item);
        }
        if !input.system && !input.note.is_empty() {
            let item=Item::message("system",&input.note); self.store.append("context",serde_json::to_value(&item)?)?; self.history.push(item);
        }
        if first {self.proactive=input.proactive;self.ignore_quiet_hours=input.ignore_quiet_hours;}
        else {self.proactive &= input.proactive;self.ignore_quiet_hours |= input.ignore_quiet_hours;}
        self.tools.ignore_quiet_hours=self.ignore_quiet_hours;
        let text=self.client.redact(&input.text);
        let social_images = !input.images.is_empty(); // 微信、Telegram 和远程网页传来的图都暂存过，用完删
        let item=if !input.images.is_empty() { Item::TaskImages { text, images: input.images } } else if input.system {Item::Notification{text}}else{Item::message("user",text)};
        self.store.append("input",json!({"seq":input.seq,"item":without_pixels(&item)}))?; self.history.push(item);
        if social_images && self.store.release_pending_images(input.seq).is_err() { self.store.log("图片已接收，暂存文件未能释放")?; }
        Ok(())
    }
    /// 不开新的一轮，只往这段聊天里记一条系统说明（Computer Live 结束时的一句总结）；下一轮 LING 就看得到
    pub fn note(&mut self, text: &str) -> Result<()> {
        let item = Item::message("system", text); self.store.append("context", serde_json::to_value(&item)?)?; self.history.push(item); Ok(())
    }
    pub async fn turn(&mut self, first: Input, inbox: &mut mpsc::UnboundedReceiver<Input>, cancel: CancellationToken) -> Result<String> {
        let _desktop = (!self.tools.is_front()).then(|| ling_tools::desktop::Turn(self.tools.desktop_owner().to_owned()));
        let started=self.store.append("turn_started",json!({"seq":first.seq}))?;self.last_reply_seq=0;
        self.replied.store(false,std::sync::atomic::Ordering::SeqCst);
        self.accept(first,true)?;
        self.emit(Event::MessageStarted { id: uuid_id(),seq:started.seq,source:self.route.clone() });
        let run = tokio::time::timeout(self.limits.timeout, self.run(inbox,cancel.clone())).await;
        let result = match run { Ok(result) => result, Err(_) => { cancel.cancel(); Err(anyhow::anyhow!("本回合超过最长时间，已停止")) } };
        if result.is_err() || cancel.is_cancelled() { self.tools.jobs.kill_all(); self.close_open_calls()?; }
        for item in &mut self.history { discard_pixels(item); }
        match result {
            Ok(text) => {
                self.proactive_fallback(&text).await?;
                self.finish_turn(json!({"interrupted":false}), &text)?;
                if let Some(release)=self.deferred_until(){self.store.defer(&text,release)?;}
                self.emit(Event::MessageDone { text:text.clone(),seq:self.last_reply_seq });
                if self.front.is_some() && let Err(e)=self.manage_context(false,cancel.clone()).await {self.store.log(&format!("聊天整理失败：{e}"))?;}
                Ok(text)
            }
            Err(error) => {
                let text = if cancel.is_cancelled() { "已打断当前回答。".into() } else { self.client.redact(&error.to_string()) };
                self.assistant(&text)?;
                self.finish_turn(json!({"interrupted":cancel.is_cancelled(),"error":text}), &text)?;
                if let Some(release)=self.deferred_until(){self.store.defer(&text,release)?;}
                self.emit(Event::Notice { kind: "error".into(), text: text.clone() });
                self.emit(Event::MessageDone { text,seq:self.last_reply_seq }); Err(error)
            }
        }
    }
    /// 主动开口的一轮（没有人在跟 LING 说话）结束时一条都没发出去：按配置补发这轮的回复
    async fn proactive_fallback(&mut self, text: &str) -> Result<()> {
        if self.fallback_channel.is_empty() || !self.proactive || !self.route.is_empty() || text.trim().is_empty() || !self.can_send_reply()
            || self.replied.load(std::sync::atomic::Ordering::SeqCst) { return Ok(()); }
        let channel=if self.fallback_channel=="wechat" {"微信"} else {&self.fallback_channel};
        let args=json!({"channel":self.fallback_channel,"kind":"text","text":text});
        let note=match self.tools.execute("send_reply",args,CancellationToken::new()).await {
            Ok(_) => format!("这一轮没有用 send_reply 发出去，程序已把上面的回复自动发到{channel}。"),
            Err(e) => { self.store.log(&format!("主动消息兜底发{channel}失败：{e:#}"))?; format!("这一轮没有用 send_reply 发出去，程序兜底发{channel}也失败了：{}",self.client.redact(&e.to_string())) }
        };
        self.store.append("proactive_fallback",json!({"text":note}))?;
        let item=Item::message("system",&note); self.store.append("context",serde_json::to_value(&item)?)?; self.history.push(item);
        self.emit(Event::Notice { kind: "proactive_fallback".into(), text: note });
        Ok(())
    }
    fn finish_turn(&mut self, mut result: Value, text: &str) -> Result<()> {
        if self.tools.is_front() && ling_protocol::is_social_source(&self.route) {
            result[format!("{}_input",self.route)] = json!(self.route_input);
            result[format!("{}_reply",self.route)] = json!(text);
        }
        let completed = result["error"].is_null() && result["interrupted"] != true;
        for batch in std::mem::take(&mut self.earlier_attachments) {
            if completed {
                self.store.append_with_attachments(&format!("{}_attachments",batch.source),json!({(format!("{}_input",batch.source)):batch.input_seq}),&batch.images,batch.files)?;
            }
        }
        let images=std::mem::take(&mut self.reply_images);
        let attach=self.can_attach_media() && completed;
        let files=std::mem::take(&mut self.reply_files);
        self.store.append_with_attachments("turn_done",result,if attach { &images } else { &[] },if attach { files } else { Vec::new() })?;
        Ok(())
    }
    async fn run(&mut self, inbox: &mut mpsc::UnboundedReceiver<Input>, cancel: CancellationToken) -> Result<String> {
        let mut final_text = String::new();let mut overflows=0;
        let mut step = 0u64;
        loop {
            if cancel.is_cancelled() { bail!("已打断"); }
            self.tools.acknowledge_steer();
            while let Ok(input) = inbox.try_recv() { self.accept(input,false)?; }
            if !self.ui_warned && self.tools.ui_elapsed().is_some_and(|t| t >= ling_tools::UI_SOFT_LIMIT) {
                self.ui_warned = true;
                let note = format!("[时间提醒] 操作桌面和网页已经 {} 分钟了。别再试新办法：能在几步内做完就做完，做不完就 release 桌面和浏览器，汇报做到哪一步、卡在哪里、试过什么。{} 分钟后界面工具会停用。",
                    ling_tools::UI_SOFT_LIMIT.as_secs()/60, ling_tools::UI_HARD_LIMIT.as_secs()/60);
                let item = Item::message("system",note); self.store.append("context",serde_json::to_value(&item)?)?; self.history.push(item);
            }
            {
                self.inject_memories()?;
                if self.front.is_some() { self.manage_context(true, cancel.clone()).await?; }
                if self.limits.compact && estimate(&self.history) >= (self.context_window.saturating_mul(80)/100).min(self.handoff.1) {
                    self.compact(cancel.clone()).await?;
                }
            }
            step += 1;
            self.store.append("step_started",json!({"step":step}))?;
            let mut stream = self.client.stream(self.request(),cancel.clone());
            let mut overflow=false;
            let mut outputs = None; let mut step_text = String::new(); let mut thinking = false;
            while let Some(event) = stream.recv().await {
                let event=match event {Err(ling_model::ModelError::ContextLength) if self.front.is_some()=>{overflow=true;break;},other=>other?};
                match event {
                    ModelEvent::Text(text) => { step_text.push_str(&text); self.emit(Event::MessageDelta { text }); }
                    ModelEvent::Reasoning(_) if !thinking => { thinking=true; self.emit(Event::Activity { text: "正在思考".into() }); }
                    ModelEvent::Retry(attempt) => { step_text.clear(); self.emit(Event::Notice { kind: "retry".into(), text: format!("连接中断，正在重新请求（{attempt}/5）") }); }
                    ModelEvent::Completed { items, usage } => { self.store.append("usage",usage)?; outputs=Some(items); }
                    _ => {}
                }
            }
            if !overflow {
                // 不能每步都扔图：子 Agent 逐张看完 8 张图纸后一张都看不见了。
                // 子 Agent 照 Codex：看过的图整个任务一直带着（在缓存前缀里），上下文到线压缩换段时才跟着旧内容去掉；
                // 前台一条聊天聊到底，一个回合里留最近 KEEP_IMAGES 张，回合结束全部扔掉。
                if self.tools.is_front() { keep_recent_pixels(&mut self.history, KEEP_IMAGES); }
            }
            if overflow {overflows+=1;if overflows>2 {bail!("换段后请求仍然过长，请检查模型窗口配置");}self.switch_segment(false,cancel.clone()).await?;continue;}
            overflows=0;
            let mut outputs = outputs.context("模型连接已结束，但没有完整结果")?;
            if outputs.is_empty() && !step_text.is_empty() { outputs.push(Item::message("assistant",&step_text)); }
            self.store.append("model_items",serde_json::to_value(&outputs)?)?;
            self.history.extend(outputs.clone());
            if !step_text.is_empty() { self.assistant(&step_text)?; final_text = step_text; }
            let calls: Vec<_> = outputs.into_iter().filter_map(|item| if let Item::Call { id,name,arguments }=item { Some((id,name,arguments)) } else { None }).collect();
            if calls.is_empty() {
                match inbox.try_recv() { Ok(input) => { self.accept(input,false)?; continue; }, Err(_) => return Ok(final_text) }
            }
            let mut index = 0;
            while index < calls.len() {
                if Tools::parallel_safe(&calls[index].1) {
                    let start=index;
                    while index<calls.len() && Tools::parallel_safe(&calls[index].1) { index+=1; }
                    let mut pending=FuturesOrdered::new();
                    for call in &calls[start..index] { pending.push_back(self.call(call, cancel.clone())); }
                    let mut results=Vec::new();
                    while let Some(result)=pending.next().await { results.push(result?); }
                    drop(pending);
                    for item in results { self.save_tool(item)?; }
                } else {
                    let call=&calls[index];
                    let item=if call.1=="reply_file" { self.attach_file(call,&cancel).await? } else { self.call(call,cancel.clone()).await? };
                    let finished = index+1 == calls.len() && call.1 == "send_reply"
                        && matches!(&item, Item::ToolResult{content,..} if content["delivered"] == true)
                        && serde_json::from_str::<Value>(&call.2).ok().is_some_and(|v| v["finish"] == true);
                    self.save_tool(item)?; index+=1;
                    if finished {
                        match inbox.try_recv() {
                            Ok(input) => { self.accept(input,false)?; final_text.clear(); }
                            Err(_) => return Ok(String::new()),
                        }
                    }
                }
            }
            if cancel.is_cancelled() { bail!("已打断"); }
        }
    }
    fn can_send_reply(&self) -> bool {
        self.tools.is_front() && self.deferred_until().is_none()
    }
    fn can_attach_media(&self) -> bool {
        self.tools.is_front() && ling_protocol::is_social_source(&self.route)
    }
    async fn attach_file(&mut self, call:&(String,String,String), cancel:&CancellationToken)->Result<Item> {
        let (id,name,arguments)=call;
        self.store.append("tool_started",json!({"id":id,"name":name,"arguments":arguments}))?;
        self.emit(Event::Activity{text:"正在准备文件附件".into()});
        let result:Result<()> = async {
            anyhow::ensure!(self.can_attach_media(),"文件只能附在主 Agent 的本人社交私聊回复中");
            let args:Value=serde_json::from_str(arguments)?;
            if self.route=="whatsapp" {
                let ext=std::path::Path::new(args["file_path"].as_str().unwrap_or("")).extension().and_then(|x|x.to_str()).unwrap_or("").to_ascii_lowercase();
                anyhow::ensure!(matches!(ext.as_str(),"txt"|"pdf"|"doc"|"docx"|"xls"|"xlsx"|"ppt"|"pptx"),"WhatsApp 文档支持文本、PDF 和 Office 文件；图片请用 reply_image");
            }
            let limit=match self.route.as_str() {
                ling_protocol::SOURCE_TELEGRAM => 50_000_000,
                "qq" | "dingtalk" | "wecom" => 20*1024*1024,
                "feishu" => 30*1024*1024,
                _ => ling_store::WECHAT_FILE_LIMIT,
            };
            let file=tokio::select! {
                _=cancel.cancelled()=>bail!("附加文件已打断"),
                res=self.tools.prepare_reply_file(&args, limit)=>res?,
            };
            self.reply_files.push(file);
            Ok(())
        }.await;
        let text=match result {Ok(())=>"文件已附到本次回复。".to_owned(),Err(e)=>format!("附加文件失败：{e}")};
        Ok(Item::ToolResult{id:id.clone(),content:json!(text)})
    }
    async fn call(&self, call: &(String,String,String), cancel: CancellationToken) -> Result<Item> {
        let (id,name,arguments)=call;
        self.store.append("tool_started",json!({"id":id,"name":name,"arguments":arguments}))?;
        let args: Result<Value,_>=serde_json::from_str(arguments);
        self.emit(Event::Activity { text: format!("正在{}",tool_brief(name,args.as_ref().unwrap_or(&Value::Null))) });
        let result=match args {
            Ok(mut args) if matches!(name.as_str(),"grok_send"|"grok_check"|"dot_send") && self.can_send_reply() && args.is_object() => {
                args["source"] = json!(self.route);
                args["input"] = json!(self.route_input);
                self.tools.execute(name,args,cancel).await
            }
            Ok(_) if matches!(name.as_str(),"grok_send"|"grok_check") => Err(anyhow::anyhow!("本次输入不能向 Grok 联络员发消息")),
            Ok(_) if matches!(name.as_str(),"send_reply"|"dot_send") && !self.can_send_reply() => Err(anyhow::anyhow!("本次身份或安静时间不允许跨渠道投递")),
            Ok(args) if name=="reply_image" => {
                if self.can_attach_media() && args.is_object() {
                    self.tools.execute(name,args,cancel).await
                } else { Err(anyhow::anyhow!("只能向当前已绑定的本人社交私聊发图")) }
            }
            Ok(args) if name=="generate_image" && !self.tools.is_front() => self.generate_image(&args,cancel).await,
            Ok(args) if name=="web_search" => {
                match args["query"].as_str() {
                    Some(query) => self.client.search_web(query,cancel).await.map(Value::String).map_err(Into::into),
                    None => Err(anyhow::anyhow!("缺少搜索词 query")),
                }
            }
            // 记下这件事是从哪个渠道交代的：子任务回来要验证码、扫码时，优先发回这个渠道
            Ok(mut args) if matches!(name.as_str(),"dispatch_task"|"computer_live"|"channels") && self.tools.is_front() && args.is_object() => {
                if !self.route.is_empty() { args["origin"]=json!(self.route); }
                self.tools.execute(name,args,cancel).await
            }
            Ok(args) => self.tools.execute(name,args,cancel).await, Err(_) => Err(anyhow::anyhow!("工具参数不是有效的 JSON")) };
        let content=match result {
            // 工具返回的图片：文字和图片一起交给模型看
            Ok(value) if name=="send_reply" => { self.replied.store(true,std::sync::atomic::Ordering::SeqCst); json!({"delivered":true,"result":value}) }
            Ok(value) if value["image"].is_string() => json!([{"type":"input_text","text":self.client.redact(value["text"].as_str().unwrap_or_default())},{"type":"input_image","image_url":value["image"]}]),
            Ok(value) => Value::String(ling_tools::truncate(&self.client.redact(&if let Some(s)=value.as_str(){s.into()}else{value.to_string()}))), Err(error) => Value::String(self.client.redact(&format!("工具执行失败：{error}"))) };
        Ok(Item::ToolResult { id:id.clone(),content })
    }
    /// 生图：图存进 LingFiles/Output，返回路径和第一张图给模型看
    async fn generate_image(&self,args:&Value,cancel:CancellationToken)->Result<Value> {
        use base64::Engine;
        let prompt=args["prompt"].as_str().filter(|p|!p.trim().is_empty()).context("缺少 prompt")?;
        let mut sources=Vec::new();
        for path in args["image_paths"].as_array().into_iter().flatten().filter_map(Value::as_str).take(5) {
            let viewed=self.tools.execute("view_image",json!({"path":path}),cancel.clone()).await?;
            sources.push(viewed["image"].as_str().context("读不到参考图")?.to_owned());
        }
        let images=tokio::select!{_=cancel.cancelled()=>bail!("生图已被打断"),r=self.client.generate_image(prompt,&sources)=>r?};
        let dir=ling_store::files_root(&ling_store::home()?).join(ling_store::OUTPUT);std::fs::create_dir_all(&dir)?;
        let stamp=Local::now().format("%Y%m%d-%H%M%S");let mut paths=Vec::new();
        for (i,bytes) in images.iter().enumerate() {
            let ext=if bytes.starts_with(b"\xff\xd8\xff"){"jpg"}else if bytes.starts_with(b"RIFF"){"webp"}else{"png"};
            let path=dir.join(format!("生图-{stamp}-{}.{ext}",i+1));std::fs::write(&path,bytes)?;paths.push(path.display().to_string());
        }
        let mime=if paths[0].ends_with("jpg"){"image/jpeg"}else if paths[0].ends_with("webp"){"image/webp"}else{"image/png"};
        Ok(json!({"text":format!("已生成 {} 张：{}",paths.len(),paths.join("、")),"image":format!("data:{mime};base64,{}",base64::engine::general_purpose::STANDARD.encode(&images[0]))}))
    }
    fn save_tool(&mut self, mut item: Item) -> Result<()> {
        if self.can_attach_media() && let Item::ToolResult{id,content}= &mut item
            && self.history.iter().rev().any(|i|matches!(i,Item::Call{id:call,name,..} if call==id && name=="reply_image"))
            && let Some(image)=content.as_array().into_iter().flatten().find_map(|v|v["image_url"].as_str()) {
            self.reply_images.push(image.to_owned());
            *content=json!("图片已附到当前回复，回答完成后会自动发送。");
        }
        self.store.append("tool_result",serde_json::to_value(without_pixels(&item))?)?; self.history.push(item); Ok(())
    }
    fn close_open_calls(&mut self) -> Result<()> {
        let closed: HashSet<_>=self.history.iter().filter_map(|i| if let Item::ToolResult{id,..}=i{Some(id.clone())}else{None}).collect();
        let missing: Vec<_>=self.history.iter().filter_map(|i| if let Item::Call{id,..}=i{if !closed.contains(id){Some(id.clone())}else{None}}else{None}).collect();
        for id in missing { self.save_tool(Item::ToolResult{id,content:Value::String("执行被打断，结果未记录；继续前先核实实际状态。".into())})?; } Ok(())
    }
    pub async fn compact(&mut self, cancel: CancellationToken) -> Result<()> {
        let mut request=self.request(); request.tools.clear(); request.input.push(Item::message("user",include_str!("../templates/compact.txt")));
        let summary=self.client.collect_text(request,cancel).await?;
        let item=Item::message("system",format!("[任务接续笔记]\n{summary}"));
        self.store.append("checkpoint",serde_json::to_value(&item)?)?; self.history=vec![item]; Ok(())
    }
}
/// 前台一个回合里同时留在上下文的图片最多几张（子 Agent 不限）
const KEEP_IMAGES: usize = 10;
/// 估算上下文时一张图按多少 token 算（GPT 看 2048 像素的图约 1100～1500）
const IMAGE_TOKENS: usize = 1600;
fn image_count(item:&Item) -> usize {
    match item {
        Item::TaskImages {images,..} => images.len(),
        Item::ToolResult {content:Value::Array(parts),..} => parts.iter().filter(|p|p["type"]=="input_image").count(),
        _ => 0,
    }
}
/// 从最新往前数，超过 keep 张以后更早的图换成文字说明
fn keep_recent_pixels(items:&mut [Item], keep:usize) {
    let mut seen=0;
    for item in items.iter_mut().rev() {
        let n=image_count(item);
        if n==0 { continue; }
        if seen+n>keep { discard_pixels(item); } else { seen+=n; }
    }
}
fn without_pixels(item:&Item) -> std::borrow::Cow<'_, Item> {
    use std::borrow::Cow;
    const GONE:&str="[图片已移出上下文；要再看就重新 view_image 这个路径]";
    match item {
        Item::TaskImages {text,..} => Cow::Owned(Item::message("user",format!("{text}\n{GONE}"))),
        Item::ToolResult {id,content:Value::Array(parts)} if parts.iter().any(|p|p["type"]=="input_image") => {
            let text=parts.iter().filter_map(|p|p["text"].as_str()).chain([GONE]).collect::<Vec<_>>().join("\n");
            Cow::Owned(Item::ToolResult{id:id.clone(),content:Value::String(text)})
        }
        _ => Cow::Borrowed(item),
    }
}
fn discard_pixels(item:&mut Item) {
    if let std::borrow::Cow::Owned(clean)=without_pixels(item) { *item=clean; }
}
fn uuid_id() -> String { format!("m{}",Local::now().timestamp_nanos_opt().unwrap_or_default()) }
fn estimate(items:&[Item])->usize { items.iter().map(|item| match item { Item::TaskImages { text, images } => segments::tokens(text) + images.len()*4096, _ if image_count(item)>0 => image_count(item)*IMAGE_TOKENS + serde_json::to_string(&without_pixels(item)).map_or(0,|s|segments::tokens(&s)), _ => serde_json::to_string(item).map_or(0,|s|segments::tokens(&s)) }).sum() }
pub fn restore(records:&[Record])->Result<Vec<Item>> {
    let mut items=Vec::new();
    for record in records {
        match record.kind.as_str() {
            "segment_started" => items.push(serde_json::from_value(record.data["handoff"].clone())?),
            "grok_progress" if record.data.get("item").is_some() => items.push(serde_json::from_value(record.data["item"].clone())?),
            "input"|"grok_incoming"|"grok_push" => items.push(serde_json::from_value(record.data["item"].clone())?),
            "context"|"tool_result" => items.push(serde_json::from_value(record.data.clone())?),
            "model_items" => items.extend(serde_json::from_value::<Vec<Item>>(record.data.clone())?),
            "checkpoint" => { items.clear(); items.push(serde_json::from_value(record.data.clone())?); }
            _ => {}
        }
    }
    let closed:HashSet<_>=items.iter().filter_map(|i|if let Item::ToolResult{id,..}=i{Some(id.clone())}else{None}).collect();
    let missing:Vec<_>=items.iter().filter_map(|i|if let Item::Call{id,..}=i{if !closed.contains(id){Some(id.clone())}else{None}}else{None}).collect();
    for id in missing { items.push(Item::ToolResult{id,content:"命令结果没有记录，继续前先核实实际状态。".into()}); }
    for item in &mut items { discard_pixels(item); }
    Ok(items)
}
#[cfg(test)]
mod tests {
    #[test]
    fn keeps_latest_images_through_the_turn() {
        use super::*;
        let url="data:image/jpeg;base64,".to_owned()+&"A".repeat(400_000);
        let viewed=|i:usize| Item::ToolResult{id:format!("c{i}"),content:json!([{"type":"input_text","text":format!("图片：/p/{i}.jpg")},{"type":"input_image","image_url":url}])};
        let mut items:Vec<Item>=(0..12).map(viewed).collect();
        items.insert(5,Item::message("user","中间一句话"));
        keep_recent_pixels(&mut items,10);
        let kept:Vec<usize>=items.iter().map(image_count).collect();
        assert_eq!(kept.iter().sum::<usize>(),10,"最近 10 张还在");
        assert_eq!(&kept[..2],&[0,0],"最早两张换成文字");
        assert!(matches!(&items[0],Item::ToolResult{content:Value::String(t),..} if t.contains("/p/0.jpg") && t.contains("重新 view_image")));
        // 一张图按 1600 算，不按 base64 长度
        let size=estimate(&items);
        assert!(size>16_000 && size<20_000,"{size}");
    }
    use super::*;

    #[tokio::test]
    async fn only_requested_wechat_attachments_are_queued() -> Result<()> {
        let temp=tempfile::tempdir()?;
        let store=Store::open(temp.path(),"")?;
        let (events,_)=broadcast::channel(8);
        let (tx,_)=mpsc::unbounded_channel();
        let tools=Tools::new(temp.path().into(),events.clone()).managed(true,None,tx,None);
        let mut agent=Agent::new(&Config::default(),store.clone(),tools,events)?;
        assert!(!agent.can_attach_media());
        agent.route=ling_protocol::SOURCE_WECHAT.into();agent.route_input=42;
        let image="data:image/png;base64,dGVzdA==";
        for tool in ["reply_image"] {
            agent.history.push(Item::Call{id:tool.into(),name:tool.into(),arguments:"{}".into()});
            agent.save_tool(Item::ToolResult{id:tool.into(),content:json!([{"type":"input_image","image_url":image}])})?;
        }
        agent.finish_turn(json!({"interrupted":false}),"附上了")?;
        let record=store.records()?.pop().unwrap();
        assert_eq!(record.data["wechat_input"],42);
        assert_eq!(store.pending_images(&record)?,vec![image]);
        assert!(!record.data.to_string().contains(image));
        Ok(())
    }
    #[tokio::test]
    async fn followup_does_not_discard_or_redirect_prepared_files() -> Result<()> {
        let temp=tempfile::tempdir()?;
        let store=Store::open(temp.path(),"")?;
        let (events,_)=broadcast::channel(8);
        let (tx,_)=mpsc::unbounded_channel();
        let tools=Tools::new(temp.path().into(),events.clone()).managed(true,None,tx,None);
        let mut agent=Agent::new(&Config::default(),store.clone(),tools,events)?;
        let wx=ling_protocol::SOURCE_WECHAT;
        let input=|seq, source:&str| Input { seq,source:source.into(),text:"消息".into(),system:false,proactive:false,
            ignore_quiet_hours:false,images:vec![],note:String::new()};
        for (source,cancelled) in [(wx,false),("",false),(wx,true)] {
            agent.accept(input(101,wx),true)?;
            for name in ["甲.txt","乙.txt"] {
                let path=temp.path().join(name);
                std::fs::write(&path,name)?;
                agent.reply_files.push(store.stage_reply_file(&path,ling_store::WECHAT_FILE_LIMIT)?);
            }
            agent.accept(input(102,source),false)?;
            let before=store.records()?.len();
            agent.finish_turn(json!({"interrupted":cancelled}),"回复")?;
            let rows=store.records()?;
            let batches:Vec<_>=rows[before..].iter().filter(|r|r.kind=="wechat_attachments").collect();
            if cancelled { assert!(batches.is_empty()); continue; }
            assert_eq!(batches.len(),1);
            let batch=batches[0];
            assert_eq!(batch.data["wechat_input"],101);
            assert_eq!(batch.data["file_names"],json!(["甲.txt","乙.txt"]));
            assert_eq!(std::fs::read_to_string(store.pending_file_path(batch.seq,1))?,"乙.txt");
            assert!(rows.last().unwrap().data["file_names"].is_null());
        }
        Ok(())
    }
    #[tokio::test]
    async fn telegram_and_wechat_share_history_but_keep_separate_recipients() -> Result<()> {
        let temp=tempfile::tempdir()?;
        let store=Store::open(temp.path(),"")?;
        let (events,_)=broadcast::channel(8);
        let (control,_)=mpsc::unbounded_channel();
        let tools=Tools::new(temp.path().into(),events.clone()).managed(true,None,control,None);
        let mut agent=Agent::new(&Config::default(),store.clone(),tools,events)?;
        for (seq,source) in [(21,ling_protocol::SOURCE_TELEGRAM),(22,ling_protocol::SOURCE_WECHAT)] {
            agent.accept(Input { seq,source:source.into(),text:"消息".into(),system:false,proactive:false,
                ignore_quiet_hours:false,images:vec![],note:String::new()},seq==21)?;
            assert!(agent.can_attach_media());
            agent.reply_images.push("测试附件".into());
        }
        agent.finish_turn(json!({"interrupted":false}),"回到微信")?;
        let rows=store.records()?;
        assert!(rows.iter().any(|r|r.kind=="telegram_attachments" && r.data["telegram_input"]==21 && r.data["wechat_input"].is_null()));
        let last=rows.last().unwrap();
        assert_eq!(last.data["wechat_input"],22);
        assert!(last.data["telegram_input"].is_null());
        Ok(())
    }
    #[tokio::test]
    async fn proactive_turn_falls_back_only_when_configured() -> Result<()> {
        let temp=tempfile::tempdir()?;
        let store=Store::open(temp.path(),"")?;
        let (events,_)=broadcast::channel(8);
        let (control,mut calls)=mpsc::unbounded_channel::<ling_tools::ControlCall>();
        let sent=std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let log=sent.clone();
        tokio::spawn(async move { while let Some(call)=calls.recv().await { log.lock().unwrap().push((call.name.clone(),call.args.clone())); let _=call.reply.send(Ok(json!("ok"))); } });
        let tools=Tools::new(temp.path().into(),events.clone()).managed(true,None,control,None);
        let mut agent=Agent::new(&Config::default(),store.clone(),tools,events)?;
        let input=|seq,source:&str,system:bool| Input { seq,source:source.into(),text:"提醒用户喝水".into(),system,proactive:system,
            ignore_quiet_hours:true,images:vec![],note:String::new()};
        agent.accept(input(1,"",true),true)?;
        agent.proactive_fallback("先仅记入聊天").await?;
        assert!(sent.lock().unwrap().is_empty());
        agent.fallback_channel = "wechat".into();
        // 显式设置兜底渠道以后才补发。
        agent.accept(input(1,"",true),true)?;
        agent.proactive_fallback("该喝水了").await?;
        assert_eq!(sent.lock().unwrap().clone(),vec![("send_reply".to_string(),json!({"channel":"wechat","kind":"text","text":"该喝水了"}))]);
        assert!(store.records()?.iter().any(|r|r.kind=="proactive_fallback"));
        // 主 Agent 自己发过了：不重复
        agent.accept(input(2,"",true),true)?;
        agent.replied.store(true,std::sync::atomic::Ordering::SeqCst);
        agent.proactive_fallback("该喝水了").await?;
        // 用户在微信里说话的一轮：照常回原渠道，不兜底
        agent.replied.store(false,std::sync::atomic::Ordering::SeqCst);
        agent.accept(input(3,ling_protocol::SOURCE_WECHAT,false),true)?;
        agent.proactive_fallback("好的").await?;
        assert_eq!(sent.lock().unwrap().len(),1);
        agent.fallback_channel = "telegram".into();
        agent.accept(input(4,"",true),true)?;
        agent.proactive_fallback("改用其他渠道").await?;
        assert_eq!(sent.lock().unwrap()[1].1["channel"],"telegram");
        Ok(())
    }
    #[test]
    fn restores_calls_with_missing_results() {
        let record=Record {seq:1,time:String::new(),kind:"model_items".into(),data:serde_json::to_value(vec![Item::Call{id:"c1".into(),name:"shell".into(),arguments:"{}".into()}]).unwrap()};
        let history=restore(&[record]).unwrap();
        assert!(matches!(&history[1],Item::ToolResult{id,..} if id=="c1"));
    }
}

#[cfg(test)]
#[path = "../tests/snapshots/mod.rs"]
mod snapshots;

/// 一次工具调用的一句话说明，给子任务页和状态栏看：「用 shell：cargo test」
pub fn tool_brief(name:&str,args:&Value)->String {
    let detail=["command","cmd","query","q","url","path","file","file_path","title","text","prompt","question"].iter()
        .find_map(|k|args[*k].as_str().filter(|s|!s.trim().is_empty()))
        .map(|s|{let s=s.split_whitespace().collect::<Vec<_>>().join(" ");if s.chars().count()>60{format!("{}…",s.chars().take(60).collect::<String>())}else{s}});
    match detail {Some(d)=>format!("用 {name}：{d}"),None=>format!("用 {name}")}
}

#[cfg(test)]
mod brief_tests {
    #[test]
    fn brief_picks_the_useful_argument() {
        use serde_json::json;
        assert_eq!(super::tool_brief("shell",&json!({"command":"cargo   test\n-p ling"})),"用 shell：cargo test -p ling");
        assert_eq!(super::tool_brief("web_search",&json!({"query":"上海天气"})),"用 web_search：上海天气");
        assert_eq!(super::tool_brief("screenshot",&json!({})),"用 screenshot");
    }
}
