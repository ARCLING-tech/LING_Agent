#[cfg(feature = "computer-live")]
mod computer_live;
#[cfg(feature = "computer-live")]
mod capsule;
mod memory;
mod scheduler;
pub mod wechat;
pub mod telegram;
pub mod channels;
mod dot;
pub mod grok;
mod direct_reply;
mod app_files;
mod social_outbox;
mod tasks;
mod progress;
pub mod connect;
use anyhow::{Context, Result, bail};
use futures_util::{SinkExt, StreamExt};
use ling_core::{Agent, Input};
use ling_protocol::{DaemonInfo, Event, Method, Request, error, response};
use ling_store::{Config, Store, private_write};
use ling_tools::Tools;
use serde_json::{Value, json};
use std::{collections::{HashMap,HashSet}, path::{Path, PathBuf}, time::{Duration, Instant}};
use tokio::{net::{TcpListener, TcpStream}, sync::{broadcast, mpsc, oneshot}, task::JoinHandle};
use tokio_tungstenite::{accept_async, tungstenite::Message};
use tokio_util::sync::CancellationToken;

struct Command { images: Vec<String>, method: Method, reply: oneshot::Sender<Result<Value,String>> }
#[derive(Clone)]
struct State { routes: direct_reply::Routes, token: String, commands: mpsc::Sender<Command>, events: broadcast::Sender<Event>, stop: CancellationToken }
struct TokenFile { path: PathBuf, token: String }
impl Drop for TokenFile {
    fn drop(&mut self) {
        if std::fs::read(&self.path).ok().and_then(|v|serde_json::from_slice::<DaemonInfo>(&v).ok()).is_some_and(|i|i.token==self.token) { let _=std::fs::remove_file(&self.path); }
    }
}
pub fn read_info(home:&Path)->Result<DaemonInfo> { serde_json::from_slice(&std::fs::read(home.join("daemon.json"))?).context("守护进程连接信息无效") }
pub async fn run(home:PathBuf,config:Config)->Result<()> {
    if config.needs_setup() { bail!("请配置模型提供方及 models.front，或运行 ling init"); }
    let listener=TcpListener::bind((std::net::Ipv4Addr::LOCALHOST,config.daemon.port)).await.context("本地端口无法监听，可能已有 LING 在运行")?;
    let info=DaemonInfo {port:listener.local_addr()?.port(),token:format!("{}{}",uuid::Uuid::new_v4().simple(),uuid::Uuid::new_v4().simple()),pid:std::process::id()};
    let store=Store::open(&home,"")?.with_provider_keys(&config);
    #[cfg(feature="chatgpt-web")]
    if config.modules.web() {
    let log_store=store.clone();
    ling_model::chatgpt::init(home.join("chatgpt_auth.json"),&config.chatgpt.proxy,config.chatgpt.fast.clone(),Some(Box::new(move|t:&str|{let _=log_store.log(t);})))?;
    if !home.join("chatgpt_auth.json").is_file() { store.log("还没登录 ChatGPT（ling chatgpt login）")?; }
    }
    let (events,_)=broadcast::channel(4096);
    let (control_tx,control_rx)=mpsc::unbounded_channel();
    let memory=ling_memory::Memory::open(store.clone(),&config)?;
    let tools=Tools::new(config.cwd()?,events.clone()).managed(true,None,control_tx.clone(),None).remember(memory,store.clone());
    let mut agent=Agent::new(&config,store.clone(),tools.clone(),events.clone())?;
    // 设置页改了名字或称呼：补一条系统说明进上下文，不开新的一轮；之前聊天里的旧名字不再带偏
    let settings_note=home.join("settings-note");
    if let Ok(text)=std::fs::read_to_string(&settings_note) {
        if !text.trim().is_empty(){agent.note(text.trim())?;}
        std::fs::remove_file(&settings_note)?;
    }
    let stop=CancellationToken::new(); let (commands,rx)=mpsc::channel(256);
    let remote=ling_remote::open(&home,store.clone());
    if let Some(remote)=remote { ling_remote::start(&home,remote); }
    let state=State {routes: Default::default(),token:info.token.clone(),commands,events:events.clone(),stop:stop.clone()};
    let mut channels = tokio::task::JoinSet::new();
    // 关掉的渠道模块不启动
    if config.modules.channels() {
        for channel in channels::NAMES {
            channels.spawn(channels::monitor(channel, home.clone(), store.clone(), state.clone()));
        }
    }
    let telegram = config.modules.telegram().then(|| tokio::spawn(telegram::monitor(home.clone(),store.clone(),state.clone())));
    let wechat = config.modules.wechat().then(|| tokio::spawn(wechat::monitor(home.clone(), store.clone(), state.clone())));
    // 聊天里新接上的渠道：当场开始收发，不用重启
    let (start_tx,mut start_rx)=mpsc::unbounded_channel::<&'static str>();
    {
        let mut started:HashSet<&'static str>=HashSet::new();
        if config.modules.channels() { started.extend(channels::NAMES); }
        if telegram.is_some() { started.insert("telegram"); }
        if wechat.is_some() { started.insert("wechat"); }
        let (home,store,state)=(home.clone(),store.clone(),state.clone());
        tokio::spawn(async move {
            while let Some(id)=start_rx.recv().await {
                if !started.insert(id) { continue; }
                match id {
                    "wechat" => { tokio::spawn(wechat::monitor(home.clone(),store.clone(),state.clone())); }
                    "telegram" => { tokio::spawn(telegram::monitor(home.clone(),store.clone(),state.clone())); }
                    // 飞书、钉钉等共用一个模块开关，一起启动
                    name => if channels::NAMES.contains(&name) {
                        started.extend(channels::NAMES);
                        for channel in channels::NAMES { tokio::spawn(channels::monitor(channel,home.clone(),store.clone(),state.clone())); }
                    }
                }
            }
        });
    }
    let app_cleaner = tokio::spawn(app_files::clean_daily(store.clone()));
    let mut coordinator=tokio::spawn(coordinate(agent,config,state.routes.clone(),rx,control_tx,control_rx,events,start_tx,stop.clone()));
    let token_file=TokenFile {path:home.join("daemon.json"),token:info.token.clone()};
    private_write(&token_file.path,&serde_json::to_vec(&info)?)?;
    store.log("LING 守护进程已启动")?;
    let mut clients=tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            _=stop.cancelled()=>break,
            _=tokio::signal::ctrl_c()=>{stop.cancel();break;},
            _=terminate_signal()=>{stop.cancel();break;},
            result=&mut coordinator=>{stop.cancel();result??;break;},
            incoming=listener.accept()=>{
                let (socket,_)=incoming?; let state=state.clone();
                clients.spawn(async move { let _=connection(socket,state).await; });
            }
            Some(_)=clients.join_next()=>{}
        }
    }
    stop.cancel();tools.jobs.kill_all();
    if !coordinator.is_finished() { let _=(&mut coordinator).await; }
    clients.abort_all();
    channels.shutdown().await;
    if let Some(telegram)=telegram { telegram.abort(); let _ = telegram.await; }
    if let Some(wechat)=&wechat { wechat.abort(); }
    app_cleaner.abort();
    if let Some(wechat)=wechat { let _ = wechat.await; }
    store.log("LING 守护进程已停止")?;
    drop(token_file);Ok(())
}
#[cfg(feature="computer-live")]
fn live_running(live:&computer_live::Live)->bool{live.running()}
#[cfg(not(feature="computer-live"))]
fn live_running()->bool{false}
#[cfg(unix)]
fn dot_client(socket: std::path::PathBuf) -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder().no_proxy().unix_socket(socket).timeout(Duration::from_secs(45)).build()?)
}
#[cfg(not(unix))]
fn dot_client(_socket: std::path::PathBuf) -> Result<reqwest::Client> { anyhow::bail!("Windows 上暂不支持 Dot 投递（Dot 走 Unix socket）") }
#[cfg(unix)]
async fn terminate_signal() {
    if let Ok(mut signal)=tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) { signal.recv().await; }
    else { std::future::pending::<()>().await; }
}

#[cfg(not(unix))]
async fn terminate_signal() { std::future::pending::<()>().await; }

type Running=JoinHandle<(Agent,mpsc::UnboundedReceiver<Input>,bool)>;
async fn coordinate(agent:Agent,config:Config,routes:direct_reply::Routes,mut commands:mpsc::Receiver<Command>,control_tx:mpsc::UnboundedSender<ling_tools::ControlCall>,mut controls:mpsc::UnboundedReceiver<ling_tools::ControlCall>,events:broadcast::Sender<Event>,start_tx:mpsc::UnboundedSender<&'static str>,stop:CancellationToken)->Result<()> {
    let started=Instant::now();let store=agent.store.clone();let model=agent.model.clone();
    let clock=ling_store::Clock::new(&config.schedule)?;
    let (input_tx,input_rx)=mpsc::unbounded_channel();let mut input_rx=Some(input_rx);
    let records=store.all_records()?;
    let mut accepted:HashMap<String,(u64,String)>=records.iter().filter(|r|r.kind=="user").filter_map(|r|Some((r.data["client_id"].as_str()?.to_owned(),(r.seq,r.data["text"].as_str()?.to_owned())))).collect();
    let consumed:HashSet<_>=records.iter().filter(|r|r.kind=="input").filter_map(|r|r.data["seq"].as_u64()).collect();
    for r in records.iter().filter(|r| matches!(r.kind.as_str(), "user" | "trigger")) {
        if consumed.contains(&r.seq) { continue; }
        let mut note = r.data["note"].as_str().unwrap_or_default().to_owned();
        let images = store.pending_images(r).unwrap_or_else(|_| {
            note.push_str(" 重启后未能恢复微信图片，请告诉用户需要重发。");
            Vec::new()
        });
        input_tx.send(Input { note,source:r.data["source"].as_str().unwrap_or_default().into(),images,seq:r.seq,text:r.data["text"].as_str().unwrap_or_default().into(),system:r.kind=="trigger",proactive:r.data["proactive"].as_bool().unwrap_or(false),ignore_quiet_hours:r.data["ignore_quiet_hours"].as_bool().unwrap_or(false)})?;
    }
    let interrupted=store.recover_tasks()?;
    let unfinished=records.iter().rev().find(|r|matches!(r.kind.as_str(),"turn_started"|"turn_done")).is_some_and(|r|r.kind=="turn_started");
    if !interrupted.is_empty()||unfinished {
        if unfinished {store.append("turn_done",json!({"interrupted":true,"recovered":true}))?;}
        tasks::system_input(&store,&input_tx,&format!("守护进程重启了。被打断的任务：{}。{}请决定重新派活还是告诉用户。",if interrupted.is_empty(){"无".into()}else{interrupted.join("、")},if unfinished{"上次回答被打断，没有说完。"}else{""}),true,false)?;
    }
    let (workers,mut worker_rx)=mpsc::unbounded_channel();
    let memory=agent.tools.memory.clone().context("记忆未连接")?;
    let prefetch=agent.prefetcher().context("记忆预取未连接")?;
    let memory_jobs=memory::start(memory.clone(),store.clone(),clock.clone(),stop.clone());
    // Grok 主动收件口：关了 grok 模块就不开（收件通道一开始就是关的）
    let mut push_rx = if config.modules.grok() { grok::push::start(store.home(), stop.clone()).await? } else { mpsc::channel(1).1 };
    let dot_on=config.modules.dot();
    #[cfg(feature = "computer-live")]
    let live = std::sync::Arc::new(computer_live::Live::new(&config,store.home()));
    // Computer Live 收工时的总结：等主 Agent 闲下来记进上下文（不开新的一轮）
    let (notes_tx,mut notes_rx)=mpsc::unbounded_channel::<String>();let mut notes:Vec<String>=Vec::new();
    let mut manager=tasks::TaskManager::new(store.clone(),config,events.clone(),input_tx.clone(),control_tx,workers)?;
    manager.memory=Some(memory.clone());
    scheduler::tick(&store,&clock,chrono::Utc::now().timestamp(),true)?;
    let mut idle=Some(agent);let mut running:Option<Running>=None;let mut cancel=CancellationToken::new();
    loop {
        for (id,text,ignore) in store.pending_triggers()? {
            let duplicate=store.all_records()?.iter().any(|r|r.kind=="trigger"&&r.data["scheduled_inbox_id"]==id);
            if !duplicate {
                let r=store.append("trigger",json!({"text":text,"proactive":true,"ignore_quiet_hours":ignore,"scheduled_inbox_id":id}))?;
                input_tx.send(Input { note:String::new(),source:String::new(),images:Vec::new(),seq:r.seq,text,system:true,proactive:true,ignore_quiet_hours:ignore})?;
            }
            store.acknowledge_trigger(id)?;
        }
        manager.start_queued()?;
        if running.is_none() && let Some(agent)=idle.as_mut() { for text in notes.drain(..) { agent.note(&text)?; } }
        if running.is_none() && let Some(rx) = input_rx.as_mut() {
            if let Ok(first) = rx.try_recv() {
                let mut agent = idle.take().context("聊天引擎状态丢失")?;
                let mut rx = input_rx.take().unwrap();
                cancel = CancellationToken::new();
                let token = cancel.clone();
                running = Some(tokio::spawn(async move {
                    let normal = agent.turn(first, &mut rx, token).await.is_ok();
                    (agent, rx, normal)
                }));
            }
        }
        let now=chrono::Utc::now().timestamp_millis();let until_minute=(60000-now.rem_euclid(60000)) as u64;
        tokio::select! {
            _=stop.cancelled()=>{cancel.cancel();if let Some(handle)=running.take(){let _=handle.await;}manager.shutdown().await;break;}
            done=async{match running.as_mut(){Some(handle)=>handle.await,None=>std::future::pending().await}}=>{
                let (agent,rx,normal)=done?;idle=Some(agent);input_rx=Some(rx);running=None;
                if normal {let _=memory_jobs.send(memory::Job::Extract);}
            }
            Some(msg) = push_rx.recv() => {
                let result = grok::inbox::receive(&store, &msg).and_then(|delivery| {
                    if let Some(input) = delivery.input {
                        let label = input.note.lines().next().unwrap_or_default();
                        let display = format!("{label}\n{}",input.text);
                        prefetch.start(&input.text,stop.clone());
                        input_tx.send(input).map_err(|_| "消息已保存，等待 LING 恢复")?;
                        let _ = events.send(Event::Notice { kind: delivery.kind.into(), text: display.clone() });
                    }
                    Ok(delivery.seq)
                });
                let _ = msg.receipt.send(result);
            }
            Some(text)=notes_rx.recv()=>notes.push(text),
            Some(call)=controls.recv()=>{
                if call.name == "dot_send" {
                    let socket = store.home().join("dot/send.sock");
                    let store = store.clone();
                    tokio::spawn(async move {
                        let result: Result<Value> = async {
                            let client = dot_client(socket)?;
                            let task = uuid::Uuid::new_v4().to_string();
                            store.append("dot_outgoing",json!({"id":task,"source":call.args["source"],"input":call.args["input"]}))?;
                            let response = client.post("http://localhost/send").json(&json!({"task_id":task,"text":call.args["text"]})).send().await?;
                            let status = response.status();
                            let receipt: Value = response.json().await?;
                            anyhow::ensure!(status.is_success(),"Dot 投递未确认：{}",receipt["error"].as_str().unwrap_or("服务暂时不可用"));
                            Ok(receipt)
                        }.await;
                        let _ = call.reply.send(result.map_err(|e|e.to_string()));
                    });
                } else if call.name == "grok_send" || call.name == "grok_check" {
                    let store=store.clone();
                    tokio::spawn(async move {
                        let result=if call.name=="grok_check" {
                            grok::inbox::check(store,call.args)
                        } else {
                            grok::send(store,call.args).await
                        };
                        let _=call.reply.send(result.map_err(|e|e.to_string()));
                    });
                } else if call.name == "channels" {
                    let connect=std::sync::Arc::new(connect::Connect{home:store.home().to_path_buf(),store:store.clone(),front:input_tx.clone(),start:start_tx.clone()});
                    tokio::spawn(async move {
                        let result=connect.handle(&call.args).await;
                        let _=call.reply.send(result.map_err(|e|e.to_string()));
                    });
                } else if call.name == "computer_live" {
                    #[cfg(feature = "computer-live")]
                    live.handle(call, store.clone(), events.clone(), notes_tx.clone(), stop.clone());
                    #[cfg(not(feature = "computer-live"))]
                    let _ = call.reply.send(Err("未编译 Computer Live 组件".into()));
                } else if call.name=="send_reply" {
                    let store = store.clone();
                    let routes = routes.clone();
                    tokio::spawn(async move {
                        let mut reply = call.reply;
                        let action = async {
                            if call.args["channel"] == "app" {
                                // 远程网页「消息」标签没有推送：记一条，页面刷新时显示
                                return app_files::deliver(&store, &call.args, call.image).await;
                            } else {
                                routes.send(call.args, call.image).await?;
                                Ok(json!("平台已接受这条消息"))
                            }
                        };
                        tokio::select! {
                            biased;
                            _ = reply.closed() => {},
                            r = action => { let _ = reply.send(r.map_err(|e:anyhow::Error|e.to_string())); }
                        }
                    });
                } else if call.name=="reply_image" {
                    tokio::spawn(async move {
                        let result:Result<Value>=async {
                            match (call.args["source"].as_str(), call.image) {
                                (Some("screen"),None) => {
                                    let shot = ling_tools::desktop::capture_for_reply().await?;
                                    Ok(json!({"image":shot,"text":"已截取当前桌面"}))
                                }
                                (Some("file"),Some(image)) => Ok(json!({"image":image,"text":"图片已附到本次回复"})),
                                _ => bail!("当前桌面用 screen，已有图片用 file 并提供 image_path"),
                            }
                        }.await;
                        let _=call.reply.send(result.map_err(|e|e.to_string()));
                    });
                } else {
                    manager.control(call)?;
                }
            }
            Some(event)=worker_rx.recv()=>manager.event(event)?,
            _=tokio::time::sleep(Duration::from_millis(until_minute))=>{
                let _=memory_jobs.send(memory::Job::Tick);
                let now=chrono::Utc::now().timestamp();scheduler::tick(&store,&clock,now,false)?;
                for text in store.release_deliveries(now)? {
                    store.append("delivery_released",json!({"text":text}))?;
                    let _=events.send(Event::Notice{kind:"deferred_released".into(),text});
                }
            }
            command=commands.recv()=>{
                let Some(command)=command else{break;};
                let result:Result<Value>=match command.method {
                    // 关了 Dot 模块，Dot 桥接进来的消息直接拒收
                    Method::DotReply{..}|Method::DotMessage{..} if !dot_on => Err(anyhow::anyhow!("Dot 模块未开启")),
                    Method::DotReply{message_id} => dot::reply(&store,&message_id),
                    Method::DotMessage{message_id,text,task_id,phase,from} => dot::receive(&store,message_id,text,task_id,phase,from).and_then(|receipt| {
                        if let Some(input) = receipt.input {
                            let display = format!("{}\n{}",input.note,input.text);
                            prefetch.start(&input.text,stop.clone());
                            input_tx.send(input).map_err(|_|anyhow::anyhow!("消息已保存，等待 LING 恢复"))?;
                            let kind = if receipt.final_result { "dot_final" } else { "dot_message" };
                            let _=events.send(Event::Notice{kind:kind.into(),text:display.clone()});
                        }
                        Ok(json!({"accepted":true,"seq":receipt.seq}))
                    }),
                    Method::SendMessage{text,client_id,source,note}=>{
                        let text=store.redact(&text);
                        if text.trim().is_empty(){Err(anyhow::anyhow!("消息不能为空"))}
                        // Computer Live 开着：本机聊天页的话不转给它，请用户在屏幕顶部说或打字
                        else if source.is_empty()&&live_running(#[cfg(feature="computer-live")] &live){Err(anyhow::anyhow!("Computer Live 开着：请在屏幕顶部说话或打字；双击 Esc 退出"))}
                        else if client_id.as_ref().is_some_and(|id|id.is_empty()||id.len()>128){Err(anyhow::anyhow!("消息编号无效"))}
                        else if source.len()>32||!source.chars().all(|c|c.is_ascii_lowercase()||c=='_'){Err(anyhow::anyhow!("消息来源无效"))}
                        else if let Some((seq,original))=client_id.as_ref().and_then(|id|accepted.get(id)) {
                            if original!=&text{Err(anyhow::anyhow!("消息编号已经用于其他内容"))}else{Ok(json!({"accepted":true,"seq":seq}))}
                        }else{
                            store.set_last_user(chrono::Utc::now().timestamp())?;
                            let mut data=json!({"text":text,"client_id":client_id,"source":source,"note":note});
                            if source=="dot" { data["agent_label"]=json!(ling_store::profile::render("【ChatGPT Dot助手｜{{owner.call}}本人】")); }
                            let r=store.append_with_images("user",data,&command.images)?;
                            if let Some(id)=client_id{accepted.insert(id,(r.seq,text.clone()));}
                            let _=events.send(Event::UserMessage{seq:r.seq,text:text.clone()});
                            prefetch.start(&text,stop.clone());
                            input_tx.send(Input { note,source,images:command.images,seq:r.seq,text,system:false,proactive:false,ignore_quiet_hours:false})?;
                            Ok(json!({"accepted":true,"seq":r.seq}))
                        }
                    }
                    Method::Interrupt{}=>{cancel.cancel();Ok(json!({"interrupted":true}))}
                    Method::History{before,limit}=>Ok(serde_json::to_value(store.history(before,limit.min(ling_protocol::HISTORY_LIMIT))?)?),
                    Method::Status{}=>Ok(json!({"pid":std::process::id(),"busy":running.is_some(),"model":model,"uptime_seconds":started.elapsed().as_secs(),"message_dedup":true})),
                    Method::ListTasks{}=>manager.execute("list_tasks",&json!({}),false),
                    Method::GetTask{id}=>manager.execute("check_task",&json!({"id":id}),false),
                    Method::CancelTask{id}=>manager.execute("cancel_task",&json!({"id":id}),false),
                    Method::TaskSteps{id}=>manager.steps(&id),
                    Method::SteerTask{id,text}=>manager.execute("steer_task",&json!({"id":id,"text":text}),false),
                    Method::ListSchedules{}=>manager.execute("schedule_list",&json!({}),false),
                    Method::DeleteSchedule{id}=>manager.execute("schedule_delete",&json!({"id":id}),false),
                    Method::Shutdown{}=>{stop.cancel();Ok(json!({"stopping":true}))}
                    Method::ListMemory{}=>Ok(json!({"memory":memory.index()?})),
                    Method::Hello{..}=>Err(anyhow::anyhow!("连接已经验证")),
                };
                let _=command.reply.send(result.map_err(|e|store.redact(&e.to_string())));
            }
        }
    }Ok(())
}
async fn connection(socket:TcpStream,state:State)->Result<()> {
    let mut ws=tokio::time::timeout(Duration::from_secs(10),accept_async(socket)).await??;
    let first=tokio::time::timeout(Duration::from_secs(10),ws.next()).await?.context("连接已关闭")??;
    let request:Request=serde_json::from_str(first.to_text()?).context("首条消息必须是 hello")?;
    if request.jsonrpc!="2.0" { bail!("协议版本无效"); }
    let authenticated=matches!(&request.method,Method::Hello{token,..} if constant_equal(token,&state.token));
    if !authenticated {
        ws.send(Message::Text(error(request.id,-32001,"令牌无效").to_string().into())).await?;ws.close(None).await?;return Ok(());
    }
    let mut notifications=state.events.subscribe();
    ws.send(Message::Text(response(request.id,json!({"name":"LING","version":env!("CARGO_PKG_VERSION")})).to_string().into())).await?;
    loop {
        tokio::select! {
            _=state.stop.cancelled()=>break,
            next=ws.next()=>{
                let Some(message)=next else{break;};
                let message=message?;
                if message.is_close(){break;}
                if message.is_ping(){ws.send(Message::Pong(message.into_data())).await?;continue;}
                if !message.is_text(){continue;}
                // 远程网页「消息」页传上来的图片：send_message 的 params.images（data:image/…，最多 9 张）
                let images:Vec<String>=serde_json::from_str::<Value>(message.to_text()?).ok()
                    .filter(|v|v["method"]=="send_message")
                    .and_then(|v|v["params"]["images"].as_array().cloned())
                    .map(|a|a.iter().filter_map(|i|i.as_str()).filter(|i|i.starts_with("data:image/")).take(9).map(str::to_owned).collect())
                    .unwrap_or_default();
                let request=match serde_json::from_str::<Request>(message.to_text()?) {
                    Ok(r)=>r,Err(_)=>{ws.send(Message::Text(json!({"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"请求格式无效"}}).to_string().into())).await?;continue;}
                };
                let value=if request.jsonrpc!="2.0"{error(request.id,-32600,"协议版本无效")}
                else if matches!(request.method,Method::Hello{..}) {error(request.id,-32600,"连接已经验证")}
                else {
                    let(tx,rx)=oneshot::channel();
                    state.commands.send(Command{ images,method:request.method,reply:tx}).await?;
                    match rx.await? {Ok(result)=>response(request.id,result),Err(message)=>error(request.id,-32601,&message)}
                };
                ws.send(Message::Text(value.to_string().into())).await?;
            }
            next=notifications.recv()=>{
                match next {
                    Ok(event)=>ws.send(Message::Text(event.wire().to_string().into())).await?,
                    Err(broadcast::error::RecvError::Lagged(_))=>{
                        ws.send(Message::Text(Event::Notice{kind:"reconnect".into(),text:"连接跟不上输出，请重新连接以加载完整聊天记录".into()}.wire().to_string().into())).await?;
                        break;
                    }
                    Err(_)=>break,
                }
            }
        }
    }
    Ok(())
}
fn constant_equal(a:&str,b:&str)->bool {
    if a.len()!=b.len(){return false;}
    a.bytes().zip(b.bytes()).fold(0u8,|value,(a,b)|value|(a^b))==0
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn requires_exact_token(){assert!(constant_equal("abc","abc"));assert!(!constant_equal("abc","abd"));assert!(!constant_equal("abc",""));}
}
