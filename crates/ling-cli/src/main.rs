mod service;
mod init;
mod onboard;
mod ui;
mod tasks_view;
mod rich;
mod markdown;
mod session;
mod reconnect;
mod reset;
use anyhow::{Context, Result, bail};
use futures_util::{SinkExt, StreamExt};
use ling_protocol::{DaemonInfo, Method, Request};
use ling_store::{Config, Record};
use serde_json::Value;
use std::{io::{self, IsTerminal, Write}, path::Path, process::{Command, Stdio}, time::Duration};
use tokio::net::TcpStream;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};

type Socket=WebSocketStream<MaybeTlsStream<TcpStream>>;
fn main() {
    // Computer Live 的顶部胶囊（后台另起的进程）：界面要占主线程，不进 tokio
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("capsule")) {
        let state = std::env::args_os().nth(2).map(std::path::PathBuf::from).unwrap_or_else(|| std::env::temp_dir().join("ling-capsule.json"));
        if let Err(error) = ling_capsule::run(&state) { eprintln!("LING：{}",describe(&error)); std::process::exit(1); }
        return;
    }
    // 在创建运行时线程前，让工具和守护进程共用显式指定的数据目录。
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() == Some("daemon".as_ref()) && args.next().as_deref() == Some("--home".as_ref()) {
        if let Some(home) = args.next() { unsafe { std::env::set_var("LING_HOME", home); } }
    }
    #[cfg(target_os = "linux")]
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("daemon"))
        && std::env::var_os("WAYLAND_DISPLAY").is_some()
        && std::env::var_os("CUA_DRIVER_RS_ENABLE_WAYLAND").is_none()
    {
        // Set the SDK's native Wayland opt-in before creating any runtime threads.
        unsafe { std::env::set_var("CUA_DRIVER_RS_ENABLE_WAYLAND", "1"); }
    }
    start();
}

#[tokio::main]
async fn start() {
    if let Err(error)=run().await { eprintln!("LING：{}",describe(&error)); std::process::exit(1); }
}
async fn run()->Result<()> {
    let args:Vec<String>=std::env::args().skip(1).collect(); let home=if args.first().is_some_and(|a|a=="daemon")&&args.get(1).is_some_and(|a|a=="--home"){std::path::PathBuf::from(args.get(2).context("--home 后需要目录")?)}else{ling_store::home()?};
    match args.first().map(String::as_str) {
        Some("remote") if args[1..] == ["setup"] => {
            anyhow::ensure!(io::stdin().is_terminal(), "请在交互终端设置远程登录密码");
            let config = Config::load(&home)?;
            if home.join("remote-login").exists() {
                print!("已有远程登录设置，输入「是」更新密码：");
                io::stdout().flush()?;
                let mut answer = String::new();
                io::stdin().read_line(&mut answer)?;
                anyhow::ensure!(answer.trim() == "是", "已保留现有设置");
            }
            let password = rpassword::prompt_password("网页登录密码（至少 12 个字符）：")?;
            anyhow::ensure!(password == rpassword::prompt_password("再输入一次密码：")?, "两次密码不一致");
            ling_remote::setup(&home, &password)?;
            println!("登录名为 {}。启动或重启守护进程后，打开 /remote/ 进入。", config.remote.username.as_deref().unwrap_or("owner"));
            Ok(())
        }
        Some("remote") => bail!("用法：ling remote setup"),
        Some("init") => init::run(&home, &args[1..]).await,
        Some("chatgpt") if !Config::load(&home)?.modules.web() => bail!("网页通道未开启"),
        Some("--help" | "-h") => {
            print_help(&home);
            Ok(())
        }
        Some("--cua-license")=>{print!("{}\n{}",include_str!("../licenses/Cua-MIT.txt"),include_str!("../licenses/Cua-Notices.md"));Ok(())}
        Some("--version"|"-V")=>{println!("ling {}",env!("CARGO_PKG_VERSION"));Ok(())}
        Some(channel) if ling_daemon::channels::NAMES.contains(&channel) => match &args[1..] {
            [action,flag] if channel=="feishu" && action=="login" && flag=="--qr" => ling_daemon::channels::feishu_qr(&home).await,
            [action] if action=="status" => ling_daemon::channels::status(&home,channel),
            [action] if action=="login" => {
                if !io::stdin().is_terminal() { bail!("请用交互终端配置，SSH 连接请用 -t"); }
                let mut fields=Vec::new();
                for prompt in ling_daemon::channels::prompts(channel) {
                    fields.push(rpassword::prompt_password(format!("{prompt}（隐藏输入）："))?);
                }
                println!("{}",ling_daemon::channels::setup(&home,channel,fields)?);
                Ok(())
            }
            _ => bail!("用法：ling {channel} login 或 status"),
        },
        Some("grok") if args[1..]==["login"] => {
            if !io::stdin().is_terminal() { bail!("请在交互终端配置 Grok Webhook"); }
            let url = rpassword::prompt_password("联络员例程的 POST 地址（隐藏输入）：")?;
            let key = rpassword::prompt_password("例程的 Webhook 密钥（隐藏输入）：")?;
            ling_daemon::grok::configure(&home,url,key)?;
            println!("已保存 Grok 联络员的发件配置。");
            Ok(())
        }
        Some("telegram") if args[1..]==["login"] => {
            if !io::stdin().is_terminal() {bail!("请在交互终端配置 Telegram，SSH 连接请用 -t");}
            let token=rpassword::prompt_password("BotFather Token（隐藏输入，已配置可回车保留）：")?;
            let proxy=rpassword::prompt_password("Telegram 专用代理地址（隐藏输入，回车保留或使用现有网络，输入 - 清除专用代理）：")?;
            println!("{}",ling_daemon::telegram::setup(&home,&token,&proxy)?);
            Ok(())
        }
        Some("telegram") if args[1..]==["status"] => ling_daemon::telegram::status(&home),
        Some("telegram") => bail!("用法：ling telegram login 或 ling telegram status"),
        #[cfg(feature="chatgpt-web")]
        Some("chatgpt") if args[1..] == ["login"] => {
            let proxy=Config::load(&home)?.chatgpt.proxy;let path=home.join("chatgpt_auth.json");
            ling_model::chatgpt::browser_login(&proxy,&path,|url|{
                // 在这台电脑的屏幕上打开
                let display=std::env::var("DISPLAY").unwrap_or_else(|_|":0".into());
                let opener=if cfg!(target_os="macos"){"open"}else{"xdg-open"};
                let opened=Command::new(opener).arg(url).env("DISPLAY",display).stdout(Stdio::null()).stderr(Stdio::null()).spawn().is_ok();
                println!("{}用用户自己的 ChatGPT 账号登录，15 分钟内有效：\n{url}",if opened{"已在屏幕上打开浏览器。"}else{"打不开浏览器，请手动打开："});
            }).await?;
            println!("登录好了。{}\nLING 下一次请求起就用 GPT，不用重启。",ling_model::chatgpt::describe(&path)?);Ok(())
        }
        #[cfg(feature="chatgpt-web")]
        Some("chatgpt") if args[1..] == ["status"] => {
            let path=home.join("chatgpt_auth.json");
            if path.is_file() {println!("{}",ling_model::chatgpt::describe(&path)?);} else {println!("还没登录 ChatGPT（ling chatgpt login）");}
            Ok(())
        }
        #[cfg(feature="chatgpt-web")]
        Some("chatgpt") if args.get(1).is_some_and(|a|a=="test") && args.get(2).is_some_and(|a|a=="ws") => chatgpt_ws_test(&home,args.get(3).map(String::as_str)).await,
        #[cfg(feature="chatgpt-web")]
        Some("chatgpt") if args.get(1).is_some_and(|a|a=="test") => chatgpt_test(&home,args.get(2).is_some_and(|a|a=="image")).await,
        #[cfg(feature="chatgpt-web")]
        Some("chatgpt") => bail!("用法：ling chatgpt login | status | test [image] | test ws [图片路径]"),
        Some("wechat") if args[1..] == ["login"] => ling_daemon::wechat::login(&home).await,
        Some("wechat") => bail!("用法：ling wechat login"),
        Some("channels")=>{let config=Config::load(&home)?;println!("{}\n\n想接哪个，在聊天里跟 LING 说「帮我接飞书」，它会一步一步带你；也可以运行 ling <渠道> login。",ling_daemon::connect::overview(&home,&config));Ok(())}
        Some("service")=>service::manage(args.get(1).map(String::as_str).unwrap_or("status"),&home),
        Some("tasks")=>{let mut ws=connect_or_start(&home).await?;let tasks=request(&mut ws,2,Method::ListTasks{}).await?;println!("{}",format_tasks(&tasks));Ok(())}
        Some("daemon")=>{let config=Config::load(&home)?;ling_daemon::run(home,config).await}
        Some(action @ ("clean"|"delete"))=>reset(&home,action=="delete",args[1..].iter().any(|a|a=="--yes"||a=="-y")).await,
        Some("status"|"stop")=>{
            let mut ws=connect(&home).await.map_err(|_|anyhow::anyhow!("LING 后台没有运行（直接打 ling 会自动启动）"))?;
            let status=request(&mut ws,2,if args[0]=="stop"{Method::Shutdown{}}else{Method::Status{}}).await?;
            if args[0]=="stop"{println!("已请求停止 LING。");}else{print_status(&status);}
            Ok(())
        }
        _=>{
            let mut config=Config::load(&home)?;
            // 第一次直接打 ling：在交互终端里自动进入设置，设置好接着聊天
            if config.needs_setup() && args.is_empty() && io::stdin().is_terminal() {
                init::run(&home,&[]).await?;
                config=Config::load(&home)?;
            }
            if config.needs_setup() { bail!("请配置模型提供方及 models.front，或运行 ling init"); }
            if args.is_empty(){interactive(&home).await}
            else{let mut ws=connect_or_start(&home).await?;one_shot(&mut ws,&args.join(" "),"").await}
        }
    }
}
/// ling clean / ling delete：列清单 → 打 yes 确认 → 卸开机服务 → 停后台 → 删数据（delete 再删程序）
async fn reset(home:&Path,delete:bool,yes:bool)->Result<()> {
    let user=dirs::home_dir().context("找不到用户目录")?;
    let files=ling_store::files_root(home);
    let exe=std::env::current_exe()?;
    let tool_home=ling_store::tool_home();
    let plan=reset::plan(home,&files,&user,&exe,&tool_home,delete);
    println!("{}",reset::describe(&plan,&files));
    if !yes {
        if !io::stdin().is_terminal(){bail!("要确认才能删：请在终端里运行，或者加 --yes");}
        println!("请先关掉其他正在用 LING 的终端窗口。");
        print!("确定的话输入 yes 回车，输入别的就取消：");io::stdout().flush()?;
        let mut answer=String::new();io::stdin().read_line(&mut answer)?;
        if answer.trim()!="yes"{println!("已取消，什么都没删。");return Ok(());}
    }
    if let Err(error)=service::remove_if_installed(home){eprintln!("开机自启服务没卸掉：{}",describe(&error));}
    stop_daemon(home).await;
    reset::wipe_data(&plan,&tool_home)?;
    match &plan.program {
        None=>println!("已回到出厂状态。下次打 ling 会从引导页重新开始。"),
        Some(program)=>{
            reset::wipe_program(program)?;
            if program.dir.is_some(){
                #[cfg(windows)] println!("LING 已删除。安装文件夹会在这个窗口退出后几秒内删掉。");
                #[cfg(not(windows))] println!("LING 已删除。");
            }else{println!("数据已删除。这个 ling 不在安装文件夹里（{}），程序本身请自己删掉。",exe.display());}
            #[cfg(target_os="macos")]
            println!("另外：之前给终端开的「辅助功能」「屏幕录制」「麦克风」权限是系统记在终端 App 名下的，LING 删不掉。不需要的话，去「系统设置 → 隐私与安全性」里自己关掉。");
            println!("已经打开的终端里 ling 命令可能还在缓存，开一个新终端就没有了。");
        }
    }
    Ok(())
}
/// 请后台停下，等它真的退出；超时就强制结束。只有连上过才动进程号，免得进程号被别的程序复用时误杀。
async fn stop_daemon(home:&Path){
    let Ok(mut ws)=connect(home).await else{return};
    let pid=ling_daemon::read_info(home).ok().map(|i|i.pid);
    let _=tokio::time::timeout(Duration::from_secs(3),request(&mut ws,2,Method::Shutdown{})).await;
    drop(ws);
    let Some(pid)=pid else{tokio::time::sleep(Duration::from_secs(2)).await;return};
    for _ in 0..40{if !process_alive(pid){return;}tokio::time::sleep(Duration::from_millis(250)).await;}
    #[cfg(unix)] unsafe{libc::kill(pid as i32,libc::SIGKILL);}
    #[cfg(windows)] {let _=Command::new("taskkill").args(["/PID",&pid.to_string(),"/T","/F"]).output();}
    tokio::time::sleep(Duration::from_millis(500)).await;
}
fn process_alive(pid:u32)->bool{
    #[cfg(unix)] {unsafe{libc::kill(pid as i32,0)==0}}
    #[cfg(windows)] {Command::new("tasklist").args(["/FI",&format!("PID eq {pid}"),"/NH","/FO","CSV"]).output().is_ok_and(|o|String::from_utf8_lossy(&o.stdout).contains(&format!("\"{pid}\"")))}
}
fn print_help(home: &Path) {
    #[cfg(feature = "chatgpt-web")]
    let web = "ling chatgpt login | status   登录 ChatGPT 或查看状态\nling chatgpt test [image]     测试模型、搜索或生图\n";
    #[cfg(not(feature = "chatgpt-web"))]
    let web = "";
    println!("LING 私人助理

ling                交互聊天
ling \"一句话\"       发消息后退出
ling init           初始化档案和模型
ling remote setup   设置网页登录密码
ling daemon         前台运行守护进程
ling wechat login   用本人微信扫码绑定 LING
ling channels       查看各聊天软件的接入状态

{web}ling feishu | dingtalk | wecom | qq | whatsapp  搭配 login 或 status 使用；飞书也支持 feishu login --qr
ling telegram login | status   配置 Telegram 机器人或查看本人配对状态
ling status         查看运行状态
ling stop           停止守护进程

ling tasks          查看后台任务
ling service install | uninstall | status
ling clean          回到出厂状态：清空设置、聊天、记忆和所有文件，程序留着
ling delete         彻底删除：清空所有数据，连程序一起删掉

聊天命令：/stop、/status、/tasks、/task <号>、/cancel <号>、/schedules、/memory、/settings、/exit
配置目录：{}", home.display());
}

async fn connect(home:&Path)->Result<Socket> {
    let DaemonInfo{port,token,..}=ling_daemon::read_info(home)?;
    let(mut ws,_)=tokio::time::timeout(Duration::from_secs(2),connect_async(format!("ws://127.0.0.1:{port}"))).await??;
    request(&mut ws,1,Method::Hello{token,client:"ling-cli".into()}).await?;Ok(ws)
}
async fn connect_or_start(home:&Path)->Result<Socket> {
    if let Ok(ws)=connect(home).await{return Ok(ws);}
    let mut command=Command::new(std::env::current_exe()?);
    command.arg("daemon").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    #[cfg(unix)] {
        use std::os::unix::process::CommandExt;
        unsafe {command.pre_exec(||{if libc::setsid()<0{Err(io::Error::last_os_error())}else{Ok(())}});}
    }
    #[cfg(windows)] {use std::os::windows::process::CommandExt;command.creation_flags(0x00000008|0x00000200);}
    let mut child=command.spawn().context("无法启动 LING 守护进程")?;
    for _ in 0..50 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        if let Ok(ws)=connect(home).await{return Ok(ws);}
        if let Some(status)=child.try_wait()? {
            // 并发启动的另一个客户端可能已取得监听端口。
            if let Ok(ws)=connect(home).await{return Ok(ws);}
            bail!("守护进程启动失败（{status}）；运行 ling daemon 查看原因");
        }
    }
    bail!("守护进程未在5秒内就绪；运行 ling daemon 查看原因")
}
async fn send(ws:&mut Socket,id:u64,method:Method)->Result<()> {ws.send(Message::Text(serde_json::to_string(&Request::new(id,method))?.into())).await?;Ok(())}
async fn next(ws:&mut Socket)->Result<Value> {
    loop {
        let message=ws.next().await.context("守护进程连接已关闭")??;
        if message.is_ping(){ws.send(Message::Pong(message.into_data())).await?;continue;}
        if message.is_close(){bail!("守护进程连接已关闭");}
        if message.is_text(){return Ok(serde_json::from_str(message.to_text()?)?);}
    }
}
async fn request(ws:&mut Socket,id:u64,method:Method)->Result<Value> {
    send(ws,id,method).await?;
    loop {
        let value=next(ws).await?;
        if value["id"]==id {
            if !value["error"].is_null(){bail!("{}",value["error"]["message"].as_str().unwrap_or("请求失败"));}
            return Ok(value["result"].clone());
        }
    }
}
fn print_status(status:&Value) {
    println!("LING 正在运行，进程 {}，{}，模型 {}，已运行 {} 秒。",status["pid"],if status["busy"]==true{"正在处理消息"}else{"空闲"},status["model"].as_str().unwrap_or_default(),status["uptime_seconds"]);
}
async fn one_shot(ws:&mut Socket,text:&str,source:&str)->Result<()> {
    request(ws,2,Method::SendMessage{text:text.into(),client_id:None,source:source.into(),note:String::new()}).await?;
    let mut output=false;let mut failed=false;
    loop {
        tokio::select! {
            value=next(ws)=>{
                let value=value?;let params=&value["params"];
                match value["method"].as_str(){
                    Some("message_delta")=>{print!("{}",params["text"].as_str().unwrap_or_default());io::stdout().flush()?;output=true;}
                    Some("activity")=>eprintln!("· {}",params["text"].as_str().unwrap_or_default()),
                    Some("notice")=>{
                        let kind=params["kind"].as_str().unwrap_or_default();let text=params["text"].as_str().unwrap_or_default();
                        if kind=="question" {
                            eprintln!("LING：{text}");
                            if !io::stdin().is_terminal(){bail!("任务需要补充信息，请运行 ling 交互回答；守护进程会继续等候");}
                            let answer=tokio::task::spawn_blocking(||{let mut s=String::new();io::stdin().read_line(&mut s).map(|_|s)}).await??;
                            send(ws,3,Method::SendMessage{text:answer.trim().into(),client_id:None,source:source.into(),note:String::new()}).await?;
                        } else if kind=="error"{failed=true;eprintln!("{text}");}
                        else if kind=="retry"{eprintln!("\n{text}");output=false;}
                    }
                    Some("message_done")=>{if output{println!();}else if !failed{println!("{}",params["text"].as_str().unwrap_or_default());}if failed{bail!("本次请求未完成");}return Ok(());}
                    _=>{}
                }
            }
            _=tokio::signal::ctrl_c()=>{send(ws,99,Method::Interrupt{}).await?;}
        }
    }
}
fn disconnected(ws:&mut Option<Socket>,retry:&mut reconnect::Reconnect,screen:&mut ui::Screen,home:&Path) {
    *ws=None;ling_capsule::terminal::restore();retry.start(home.to_path_buf(),None);screen.status("● 连接中 · 草稿和待发送消息已保存");
}
/// 聊天页；打 /settings 时退出聊天页进设置页，设置完回来接着聊
async fn interactive(home:&Path)->Result<()> {
    let mut notice=None;
    while chat(home,notice.take()).await? {
        if let Some(setup)=onboard::run(home,true).await? {
            init::apply(home,&setup)?;
            if let Err(e)=onboard::connect(home,setup.connect).await { println!("聊天软件没接好：{e}。以后在聊天里说「帮我接微信」也行。"); }
            restart(home).await;
            notice=Some("设置已保存，LING 已按新设置重新启动。".to_owned());
        }
    }
    Ok(())
}
/// 保存设置后重启后台：后台只在启动时读一次配置。请它停下，等端口放开；聊天页重连时会自己再启动
async fn restart(home:&Path) {
    let Ok(mut ws)=connect(home).await else{return;};
    let _=request(&mut ws,2,Method::Shutdown{}).await;drop(ws);
    for _ in 0..100 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        if connect(home).await.is_err(){tokio::time::sleep(Duration::from_millis(300)).await;return;}
    }
}
/// 进设置前看后台有没有在忙：保存设置要重启，会打断正在回复的话和后台任务
async fn busy_reason(home:&Path)->Option<String> {
    let mut ws=connect(home).await.ok()?;
    let tasks=request(&mut ws,2,Method::ListTasks{}).await.ok()?;
    let active=tasks.as_array().map_or(0,|t|t.iter().filter(|t|matches!(t["state"].as_str(),Some("queued"|"running"|"waiting_user"))).count());
    if active>0 {return Some(format!("有 {active} 个后台任务还在进行"));}
    let status=request(&mut ws,3,Method::Status{}).await.ok()?;
    (status["busy"]==true).then(||"LING 正在回复".to_owned())
}
/// 返回 true = 要进设置页
async fn chat(home:&Path,notice:Option<String>)->Result<bool> {
    let mut saved=session::Session::open(home)?;
    let mut screen=ui::Screen::enter()?;screen.restore_draft(saved.text());
    if let Some(notice)=notice{screen.add("提示",&notice);}
    let mut ws:Option<Socket>=None;let mut retry=reconnect::Reconnect(None);retry.start(home.to_path_buf(),None);
    screen.status("● 正在连接 · 草稿已保护");
    let (_reader,mut input)=ui::InputReader::start();
    let mut refresh=tokio::time::interval(Duration::from_millis(33));refresh.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut id=10;let mut task_states=std::collections::HashMap::new();let mut loaded_seq=0;let mut ignore_stream=false;
    let mut in_flight:Option<(u64,tokio::time::Instant)>=None;
    let mut probe:Option<(u64,tokio::time::Instant)>=None;let mut history_request:Option<(u64,tokio::time::Instant)>=None;
    let mut need_sync=false;let mut last_probe=tokio::time::Instant::now();
    // 子任务页（/tasks）用的请求：列表、某个子任务的过程、补充/取消；need_steps = 它有变化，稍后重取过程
    let mut list_request:Option<u64>=None;let mut steps_request:Option<(u64,String)>=None;let mut page_request:Option<u64>=None;
    let mut need_steps=false;let mut last_steps=tokio::time::Instant::now();
    screen.draw()?;
    loop {
        tokio::select! {
            _=refresh.tick()=>{
                let expired=in_flight.is_some_and(|(_,when)|when.elapsed()>Duration::from_secs(8))||probe.is_some_and(|(_,when)|when.elapsed()>Duration::from_secs(8))||history_request.is_some_and(|(_,when)|when.elapsed()>Duration::from_secs(8));
                if ws.is_some()&&expired {disconnected(&mut ws,&mut retry,&mut screen,home);in_flight=None;probe=None;history_request=None;}
                if let Some(socket)=ws.as_mut() {
                    if in_flight.is_none()&&let Some(pending)=saved.pending().cloned() {
                        id+=1;
                        let result=tokio::time::timeout(Duration::from_secs(3),send(socket,id,Method::SendMessage{text:pending.text,client_id:Some(pending.id),source:String::new(),note:String::new()})).await;
                        if matches!(result,Ok(Ok(()))){in_flight=Some((id,tokio::time::Instant::now()));}
                        else{disconnected(&mut ws,&mut retry,&mut screen,home);}
                    }
                }
                if need_sync&&probe.is_none()&&history_request.is_none()&&last_probe.elapsed()>Duration::from_secs(1)&&let Some(socket)=ws.as_mut() {
                    id+=1;last_probe=tokio::time::Instant::now();
                    if matches!(tokio::time::timeout(Duration::from_secs(3),send(socket,id,Method::Status{})).await,Ok(Ok(()))){probe=Some((id,last_probe));}
                    else{disconnected(&mut ws,&mut retry,&mut screen,home);in_flight=None;}
                }
                if screen.tasks.is_some() {
                    screen.dirty=true; // 用时每秒在变
                    if need_steps&&steps_request.is_none()&&last_steps.elapsed()>Duration::from_millis(500)
                        &&let Some(page_id)=screen.tasks.as_ref().and_then(|v|v.page.as_ref()).map(|p|p.id.clone())&&let Some(socket)=ws.as_mut() {
                        id+=1;need_steps=false;last_steps=tokio::time::Instant::now();
                        if matches!(tokio::time::timeout(Duration::from_secs(3),send(socket,id,Method::TaskSteps{id:page_id.clone()})).await,Ok(Ok(()))){steps_request=Some((id,page_id));}
                    }
                }
                screen.draw()?;
            }
            connected=retry.ready()=>{
                let connected=connected?;retry.0=None;
                loaded_seq=connected.history.last().map_or(0,|r|r.seq);ignore_stream=false;
                if connected.safe_retry {
                    while saved.pending().is_some_and(|p|connected.history.iter().any(|r|r.data["client_id"].as_str()==Some(p.id.as_str()))) {saved.acknowledge()?;}
                }else if saved.pending().is_some(){saved.restore_pending()?;screen.restore_draft(saved.text());screen.add("提示","后台版本不支持发送重试，未确认的消息已放回输入框，请核对聊天后再发送。");}
                screen.load_history(connected.history);task_states.clear();
                if let Some(tasks)=connected.tasks.as_array() {
                    let active:Vec<_>=tasks.iter().filter(|t|matches!(t["state"].as_str(),Some("queued"|"running"|"waiting_user"))).cloned().collect();
                    for task in tasks{if let(Some(id),Some(state))=(task["id"].as_str(),task["state"].as_str()){task_states.insert(id.to_owned(),state.to_owned());}}
                    if !active.is_empty(){screen.add("后台任务",&format_tasks(&Value::Array(active)));}
                }
                need_sync=connected.busy;last_probe=tokio::time::Instant::now();in_flight=None;probe=None;history_request=None;
                screen.status(if connected.busy{"● 已连接 · 正在恢复当前回复"}else{"● 已连接 · 空闲"});ws=Some(connected.socket);
            }
            event=input.recv()=>{
                let Some(event)=event else{break;};
                if screen.tasks.is_some() {
                    use tasks_view::Action;
                    let Some(action)=screen.tasks_input(event?) else{continue;};
                    let method=match action {
                        Action::Back=>{screen.close_tasks();continue;}
                        Action::Open(task)=>{id+=1;steps_request=Some((id,task.clone()));Method::TaskSteps{id:task}}
                        Action::Steer(task,text)=>{id+=1;page_request=Some(id);need_steps=true;Method::SteerTask{id:task,text}}
                        Action::Cancel(task)=>{id+=1;page_request=Some(id);need_steps=true;Method::CancelTask{id:task}}
                    };
                    let sent=match ws.as_mut(){Some(socket)=>matches!(tokio::time::timeout(Duration::from_secs(3),send(socket,id,method)).await,Ok(Ok(()))),None=>false};
                    if !sent {if let Some(v)=screen.tasks.as_mut(){v.notice("没连上后台，刚才那下没发出去");}}
                    continue;
                }
                let submitted=screen.input(event?);
                if let Some(text)=submitted {
                    let method=match text.trim() {
                        "/exit"=>{saved.set_text(screen.draft_text())?;break;},
                        "/help"=>{screen.add("全部命令",HELP);saved.set_text(screen.draft_text())?;continue;}
                        "/tasks"=>{list_request=Some(id+1);Some(Method::ListTasks{})} // 下面发送时 id+1
                        "/settings"|"/settings now"=>{
                            match busy_reason(home).await {
                                Some(reason) if text.trim()=="/settings"=>{screen.add("提示",&format!("{reason}。保存设置要重启 LING，会打断它。等做完再打 /settings；确实要现在改，打 /settings now。"));saved.set_text(screen.draft_text())?;continue;}
                                _=>{saved.set_text(screen.draft_text())?;return Ok(true);}
                            }
                        },
                        "/stop"=>Some(Method::Interrupt{}),"/status"=>Some(Method::Status{}),
                        "/schedules"=>Some(Method::ListSchedules{}),"/memory"=>Some(Method::ListMemory{}),
                        command if command.starts_with("/task ")=>Some(Method::GetTask{id:command[6..].trim().into()}),
                        command if command.starts_with("/cancel ")=>Some(Method::CancelTask{id:command[8..].trim().into()}),
                        _=>None,
                    };
                    if let Some(method)=method {
                        if let Some(socket)=ws.as_mut(){
                            id+=1;saved.set_text(screen.draft_text())?;
                            if !matches!(tokio::time::timeout(Duration::from_secs(3),send(socket,id,method)).await,Ok(Ok(()))){disconnected(&mut ws,&mut retry,&mut screen,home);in_flight=None;screen.add("提示","连接中断，刚才的管理命令没有确认成功，请重连后核实。");}
                        }else{screen.restore_draft(&text);saved.set_text(screen.draft_text())?;screen.status("● 连接中 · 草稿已保存，管理命令需重连后执行");}
                    }else{
                        saved.enqueue(text,screen.draft_text())?;
                        if ws.is_none(){screen.status("● 连接中 · 消息已保存，连接恢复后发送");}
                    }
                }else{saved.set_text(screen.draft_text())?;}
            }
            value=async{match ws.as_mut(){Some(socket)=>next(socket).await,None=>std::future::pending().await}}=>{
                let value=match value {Ok(value)=>value,Err(_)=>{disconnected(&mut ws,&mut retry,&mut screen,home);in_flight=None;probe=None;history_request=None;continue;}};
                let response_id=value["id"].as_u64();
                if response_id.is_some()&&response_id==in_flight.map(|(id,_)|id) {
                    in_flight=None;
                    if value["result"]["accepted"]==true{saved.acknowledge()?;}
                    else{saved.restore_pending()?;screen.restore_draft(saved.text());screen.add("错误",value["error"]["message"].as_str().unwrap_or("消息未确认，已放回输入框。"));}
                    continue;
                }
                if response_id.is_some()&&response_id==probe.map(|(id,_)|id) {
                    probe=None;
                    if value["result"]["busy"]==false {
                        id+=1;history_request=Some((id,tokio::time::Instant::now()));
                        if let Some(socket)=ws.as_mut()&& !matches!(tokio::time::timeout(Duration::from_secs(3),send(socket,id,Method::History{before:None,limit:ui::CHAT_LIMIT})).await,Ok(Ok(()))){disconnected(&mut ws,&mut retry,&mut screen,home);in_flight=None;history_request=None;}
                    }
                    continue;
                }
                if response_id.is_some()&&response_id==history_request.map(|(id,_)|id) {
                    history_request=None;need_sync=false;
                    if let Ok(records)=serde_json::from_value::<Vec<Record>>(value["result"].clone()){loaded_seq=records.last().map_or(loaded_seq,|r|r.seq);screen.load_history(records);screen.status("● 已连接 · 空闲");}
                    continue;
                }
                // 子任务页的回应
                if response_id.is_some()&&response_id==list_request {
                    list_request=None;
                    match value["result"].as_array() {
                        Some(all)=>{screen.tasks=Some(tasks_view::TasksView::new(all));screen.dirty=true;}
                        None=>screen.add("错误",value["error"]["message"].as_str().unwrap_or("取不到子任务列表")),
                    }
                    continue;
                }
                if let Some((request,task))=steps_request.clone()&&response_id==Some(request) {
                    steps_request=None;
                    if let Some(view)=screen.tasks.as_mut() {
                        if value["result"]["task"].is_object(){
                            // 只在列表那层点进来，或者正开着同一个子任务时才换页
                            if view.page.as_ref().is_none_or(|p|p.id==task){view.open(&task,&value["result"]);}
                        }else{view.notice(value["error"]["message"].as_str().unwrap_or("取不到这个子任务"));}
                    }
                    screen.dirty=true;continue;
                }
                if response_id.is_some()&&response_id==page_request {
                    page_request=None;
                    if let Some(view)=screen.tasks.as_mut() {
                        let result=&value["result"];
                        let note=if let Some(e)=value["error"]["message"].as_str(){format!("没成：{e}")}
                            else if result["state"]=="cancelled"{format!("已取消 {}",result["id"].as_str().unwrap_or_default())}
                            else{format!("已发给 {}",result["id"].as_str().unwrap_or_default())};
                        view.notice(&note);
                    }
                    screen.dirty=true;continue;
                }
                let params=&value["params"];let seq=params["seq"].as_u64().unwrap_or(0);
                match value["method"].as_str() {
                    Some("message_started")=>{ignore_stream=seq>0&&seq<=loaded_seq;if !ignore_stream{screen.start_reply();}},
                    Some("message_delta")=>if !ignore_stream{screen.delta(params["text"].as_str().unwrap_or_default());},
                    Some("message_done")=>{if seq==0||seq>loaded_seq{screen.finish_reply(params["text"].as_str().unwrap_or_default());}ignore_stream=false;},
                    Some("user_message")=>{if seq>loaded_seq{screen.add("你",params["text"].as_str().unwrap_or_default());}},
                    Some("activity")=>screen.status(&format!("● 已连接 · {}",params["text"].as_str().unwrap_or_default())),
                    Some("task_update")=>{
                        let task=&params["task"];
                        if let Some(view)=screen.tasks.as_mut() {
                            if view.page.as_ref().is_some_and(|p|p.task["id"]==task["id"]){need_steps=true;}
                            view.update(task);screen.dirty=true;
                        }
                        if let(Some(id),Some(state))=(task["id"].as_str(),task["state"].as_str()) {
                            if task_states.get(id).is_none_or(|s|s!=state){screen.add("后台任务",&ui::task(task));}
                            task_states.insert(id.to_owned(),state.to_owned());
                        }
                    }
                    Some("notice")=>{
                        let text=params["text"].as_str().unwrap_or_default();
                        match params["kind"].as_str() {
                            Some("user")=>screen.add("你",text),Some("retry")=>if !ignore_stream{screen.retry(text);},
                            Some("error")=>screen.fail_reply(text),Some("deferred_released")=>screen.add("LING",text),
                            Some("live_user")=>screen.add("你（Computer Live）",text),Some("live")=>screen.add("Computer Live",text),
                            // 从终端进 Computer Live：终端收起来只留顶部胶囊，结束再叫回来（§5.53）
                            Some("live_start")=>{screen.add("Computer Live",text);ling_capsule::terminal::hide();},
                            Some("live_end")=>{screen.add("Computer Live",text);ling_capsule::terminal::restore();},
                            Some("reconnect")=>{disconnected(&mut ws,&mut retry,&mut screen,home);in_flight=None;},
                            _=>screen.add("提示",text),
                        }
                    }
                    _=>{
                        let result=&value["result"];
                        if let Some(memory)=result["memory"].as_str(){screen.add("长期记忆",if memory.is_empty(){"还没有长期记忆。"}else{memory});}
                        else if result.is_array(){screen.add(if result.as_array().is_some_and(|a|a.first().is_some_and(|r|r["state"].is_string())){"后台任务"}else{"列表"},&format_rows(result));}
                        else if result["plan"].is_array(){screen.add("任务详情",&format_task(result));}
                        else if result["state"]=="cancelled"{screen.add("提示",&format!("已取消 {}",result["id"]));}
                        else if !value["error"].is_null(){screen.add("错误",value["error"]["message"].as_str().unwrap_or("请求失败"));}
                        else if result["busy"].is_boolean(){screen.add("状态",&format!("{} · 模型 {}",if result["busy"]==true{"正在处理消息"}else{"空闲"},result["model"].as_str().unwrap_or_default()));}
                        else if result["interrupted"]==true{screen.status("● 已连接 · 已请求打断");}
                    }
                }
            }
        }
    }
    Ok(false)
}

/// 报错给用户看：系统自带的英文原因（文件不存在、没权限、连不上……）换成中文
fn describe(error:&anyhow::Error)->String {
    error.chain().map(|cause|{
        if let Some(e)=cause.downcast_ref::<std::io::Error>() {
            use std::io::ErrorKind::*;
            let text=match e.kind() {NotFound=>"找不到文件或目录",PermissionDenied=>"没有权限",ConnectionRefused=>"连不上",ConnectionReset|ConnectionAborted=>"连接断了",AddrInUse=>"端口已被占用",TimedOut=>"超时了",AlreadyExists=>"已经存在",_=>""};
            if !text.is_empty() {return text.to_owned();}
        }
        if cause.downcast_ref::<std::env::VarError>().is_some() {return "没有设置这个环境变量".to_owned();}
        cause.to_string()
    }).collect::<Vec<_>>().join("：")
}
const HELP:&str="常用\n/tasks  子任务：列出在跑的和今天的，回车进去看它在干什么、回答它、补充交代\n/stop  打断 LING 当前的回答（也可以按 Esc 或 Ctrl+C）\n/settings  设置（模型、语音等；会重启 LING）\n/exit  退出聊天（也可以在空输入框按 Ctrl+D）\n\n其他\n/status  LING 现在忙不忙、用的什么模型\n/memory  看长期记忆\n/schedules  看提醒和定时任务\n/task <号>  直接看某个子任务的详情，比如 /task t3\n/cancel <号>  取消某个子任务，比如 /cancel t3\n/help  这份说明\n\n按键：Enter 发送 · Shift+Enter 或 Ctrl+J 换行 · ↑↓ 翻之前打过的话 · 滚轮 / PageUp 看聊天记录\n改字：鼠标点哪光标到哪 · ←→ 挪一个字 · Option+←→ 跳一个词 · Option+退格 或 Ctrl+W 删一个词 · Ctrl+A / Ctrl+E 行首行尾 · Ctrl+U / Ctrl+K 删到行首 / 行尾";
fn state_name(value:&Value)->&str {
    match value.as_str().unwrap_or_default(){"queued"=>"排队", "running"=>"运行中", "waiting_user"=>"等待回答", "done"=>"完成", "failed"=>"失败", "cancelled"=>"已取消", "timeout"=>"超时", "interrupted"=>"被打断",_=>"未知"}
}
fn format_tasks(value:&Value)->String {
    let Some(rows)=value.as_array()else{return "任务列表格式无效".into();};
    if rows.is_empty(){return "没有后台任务。".into();}
    format!("  后台任务 · {} 项\n\n{}",rows.len(),rows.iter().map(ui::task).collect::<Vec<_>>().join("\n\n"))
}
fn format_task(t:&Value)->String {
    let mut text=format!("{} [{}] {}\n{}",t["id"].as_str().unwrap_or_default(),state_name(&t["state"]),t["title"].as_str().unwrap_or_default(),t["description"].as_str().unwrap_or_default());
    if let Some(steps)=t["plan"].as_array(){for step in steps{text.push_str(&format!("\n[{}] {}",match step["status"].as_str(){Some("completed")=>"完成",Some("in_progress")=>"进行中",_=>"待做"},step["step"].as_str().unwrap_or_default()));}}
    text.push_str(&format!("\n最近动态：{}\n结果：{}",t["activity"].as_str().unwrap_or_default(),t["result"].as_str().unwrap_or_default()));text
}
fn format_rows(value:&Value)->String {
    let Some(rows)=value.as_array()else{return String::new();};
    if rows.is_empty(){return "列表为空。".into();}
    if rows[0]["state"].is_string(){return format_tasks(value);}
    rows.iter().map(|s|format!("{} {} [{}] {}",s["id"].as_str().unwrap_or_default(),s["cron"].as_str().unwrap_or_default(),if s["recurring"]==true{"重复"}else{"一次"},s["prompt"].as_str().unwrap_or_default())).collect::<Vec<_>>().join("\n")
}

/// 实测 GPT：三个角色的模型各发一句（只走 GPT，不退回），量第一个字和总用时；再试 GPT 搜索，image 时再生一张图
/// 子任务长连接实测：同一条长连接连问三步（第一步可带一张图），看后两步是不是只发增量、还接得上前文
#[cfg(feature="chatgpt-web")]
async fn chatgpt_ws_test(home:&std::path::Path,image:Option<&str>)->Result<()> {
    use ling_model::{Event,Item,Request};
    let config=Config::load(home)?;
    ling_model::chatgpt::init(home.join("chatgpt_auth.json"),&config.chatgpt.proxy,config.chatgpt.fast.clone(),Some(Box::new(|t:&str|eprintln!("· {t}"))))?;
    let client=ling_model::Client::configured(&config,&config.models.worker).with_long_connection();
    let first=match image {
        Some(path)=>{
            use base64::Engine;let bytes=std::fs::read(path).with_context(||format!("读不到 {path}"))?;
            Item::TaskImages{text:"看这张图，记住内容，只回「看到了」三个字。".into(),images:vec![format!("data:image/jpeg;base64,{}",base64::engine::general_purpose::STANDARD.encode(bytes))]}
        }
        None=>Item::message("user","记住暗号：青石小桥。只回「记住了」三个字。"),
    };
    let asks=[if image.is_some(){"图里画的是什么？一句话。"}else{"暗号是什么？"},"把你上一句回答原样再说一遍。"];
    let mut input=vec![first];
    for step in 0..3 {
        if step>0 { input.push(Item::message("user",asks[step-1])); }
        let request=Request{instructions:"你是测试助手，用中文简短回答。".into(),input:input.clone(),tools:vec![],model:config.models.worker.model.clone(),
            effort:"low".into(),max_output_tokens:1024,cache_key:format!("ling-ws-test-{}",std::process::id())};
        let start=std::time::Instant::now();let mut first_at=None;let mut text=String::new();
        let mut stream=client.stream(request,tokio_util::sync::CancellationToken::new());
        while let Some(event)=stream.recv().await {
            match event? {
                Event::Text(t)=>{first_at.get_or_insert(start.elapsed());text.push_str(&t);}
                Event::Retry(_)=>text.clear(),
                Event::Completed{items,usage}=>{
                    let (inc,full,off)=client.long_connection_stats().await.unwrap_or_default();
                    println!("第 {} 步：第一个字 {:.1} 秒，共 {:.1} 秒，输入 {} token（缓存 {}），长连接累计 增量 {inc} 步 / 整段 {full} 步{}｜{}",step+1,
                        first_at.unwrap_or_default().as_secs_f32(),start.elapsed().as_secs_f32(),usage["input_tokens"],usage["input_tokens_details"]["cached_tokens"],
                        if off{"（已改用普通请求）"}else{""},text.trim());
                    input.extend(items);break;
                }
                Event::Reasoning(_)=>{}
            }
        }
    }
    Ok(())
}

#[cfg(feature="chatgpt-web")]
async fn chatgpt_test(home:&std::path::Path,image:bool)->Result<()> {
    let config=Config::load(home)?;
    ling_model::chatgpt::init(home.join("chatgpt_auth.json"),&config.chatgpt.proxy,config.chatgpt.fast.clone(),Some(Box::new(|t:&str|eprintln!("· {t}"))))?;
    let client=ling_model::Client::configured(&config,&config.models.worker);
    for (role,m) in [("前台",&config.models.front),("子 Agent",&config.models.worker),("杂活",&config.models.helper)] {
        match client.probe_gpt(&m.model,&m.effort).await {
            Ok((text,first,total))=>println!("{role} {} {}：第一个字 {:.1} 秒，共 {:.1} 秒｜{}",m.model,m.effort,first.as_secs_f32(),total.as_secs_f32(),text.trim()),
            Err(e)=>println!("{role} {} {}：失败 {e}",m.model,m.effort),
        }
    }
    // 缓存：约 14 万 token 的长前缀（和前台平时差不多）连发两次，第二次应该大部分命中
    let padding="LING 缓存测试。".repeat(20000);let key=format!("ling-cache-test-{}",std::process::id());
    for round in 1..=2 {
        match client.probe_gpt_with(&config.models.front.model,&config.models.front.effort,&padding,&key).await {
            Ok((_,first,_,cached))=>println!("缓存第 {round} 次：第一个字 {:.1} 秒，命中缓存 {cached} token",first.as_secs_f32()),
            Err(e)=>println!("缓存第 {round} 次：失败 {e}"),
        }
    }
    let start=std::time::Instant::now();
    match client.search_web("今天是几月几号？再给一条今天的科技新闻",tokio_util::sync::CancellationToken::new()).await {
        Ok(text)=>println!("搜索（{:.1} 秒）：\n{}",start.elapsed().as_secs_f32(),text.trim()),
        Err(e)=>println!("搜索失败：{e}"),
    }
    if image {
        let start=std::time::Instant::now();
        let images=client.generate_image("一只坐在书桌台灯下的小机器人，暖色调，扁平插画",&[]).await?;
        let dir=ling_store::files_root(home).join(ling_store::OUTPUT);std::fs::create_dir_all(&dir)?;
        let path=dir.join(format!("生图测试-{}.png",std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_secs()));std::fs::write(&path,&images[0])?;
        println!("生图（{:.1} 秒）：{}",start.elapsed().as_secs_f32(),path.display());
    }
    Ok(())
}
