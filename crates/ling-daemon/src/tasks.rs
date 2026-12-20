use anyhow::{Context, Result, bail, ensure};
use chrono::Utc;
use ling_core::{Agent, Input};
use ling_protocol::Event;
use ling_store::{Clock, Config, Store, Task};
use ling_tools::{ControlCall, Tools};
use serde_json::{Value, json};
use std::{collections::{HashMap, VecDeque}, path::PathBuf, time::Duration};
use tokio::{sync::{broadcast,mpsc,oneshot,watch},task::JoinHandle};
use tokio_util::sync::CancellationToken;

pub enum WorkerEvent { Activity(String,String), Plan(String,Value), Finished(String,String,String) }
struct Live {
    input:mpsc::UnboundedSender<Input>, steer:watch::Sender<u64>, cancel:CancellationToken,
    handle:JoinHandle<()>, answer:Option<oneshot::Sender<Result<Value,String>>>, workspace:PathBuf,
}
pub struct TaskManager {
    pub memory:Option<ling_memory::Memory>, pub store:Store, config:Config, events:broadcast::Sender<Event>, front:mpsc::UnboundedSender<Input>,
    controls:mpsc::UnboundedSender<ControlCall>, workers:mpsc::UnboundedSender<WorkerEvent>,
    queued_images:HashMap<String,Vec<String>>, queue:VecDeque<String>, live:HashMap<String,Live>, clock:Clock,
}
fn text<'a>(args:&'a Value,key:&str)->Result<&'a str> {args[key].as_str().with_context(||format!("缺少文字参数 {key}"))}
fn workspace(cwd:&std::path::Path)->Result<PathBuf> {
    let cwd=std::fs::canonicalize(cwd)?;
    Ok(cwd.ancestors().find(|p|p.join(".git").exists()).unwrap_or(&cwd).to_path_buf())
}
fn overlaps(a:&std::path::Path,b:&std::path::Path)->bool {a.starts_with(b)||b.starts_with(a)}
pub fn system_input(store:&Store,front:&mpsc::UnboundedSender<Input>,text:&str,proactive:bool,ignore:bool)->Result<()> {
    let record=store.append("trigger",json!({"text":text,"proactive":proactive,"ignore_quiet_hours":ignore}))?;
    front.send(Input { note:String::new(),source:String::new(),images:Vec::new(),seq:record.seq,text:store.redact(text),system:true,proactive,ignore_quiet_hours:ignore}).map_err(|_|anyhow::anyhow!("前台连接已结束"))?;Ok(())
}
impl TaskManager {
    pub fn new(store:Store,config:Config,events:broadcast::Sender<Event>,front:mpsc::UnboundedSender<Input>,controls:mpsc::UnboundedSender<ControlCall>,workers:mpsc::UnboundedSender<WorkerEvent>)->Result<Self> {
        Ok(Self{memory:None,clock:Clock::new(&config.schedule)?,store,config,events,front,controls,workers,queued_images:HashMap::new(),queue:VecDeque::new(),live:HashMap::new()})
    }
    fn publish(&self,task:&Task)->Result<()> {self.store.update_task(task)?;let _=self.events.send(Event::TaskUpdate{task:serde_json::to_value(task)?});Ok(())}
    fn notify(&self,task:&Task)->Result<()> {
        let chars=task.result.chars().count();
        let result=if chars>8000 {format!("{}\n[结果省略{}字符；完整内容在 tasks/{}.jsonl]",task.result.chars().take(8000).collect::<String>(),chars-8000,task.id)}else{task.result.clone()};
        let _=self.events.send(Event::Activity{text:format!("收到任务消息 {}（{}）",task.id,task.state)});
        let origin=self.origin(&task.id).map(|o|format!("\n交代渠道：{o}（用户当时从这里交代的；要转给用户的优先发这里）")).unwrap_or_default();
        system_input(&self.store,&self.front,&format!("[任务 {} {}] {}\n结果：{}\n计划：{}\n最近动态：{}{origin}",task.id,task.state,task.title,result,task.plan,task.activity),true,task.ignore_quiet_hours)
    }
    /// 派活时记下的交代渠道
    fn origin(&self,id:&str)->Option<String> {
        let records=self.store.task_store(id).ok()?.records().ok()?;
        let source=records.iter().find(|r|r.kind=="origin")?.data["source"].as_str()?.to_owned();
        Some(match source.as_str() {"wechat"=>"微信".into(),"telegram"=>"Telegram".into(),"feishu"=>"飞书".into(),"dingtalk"=>"钉钉".into(),"wecom"=>"企业微信".into(),"qq"=>"QQ".into(),"whatsapp"=>"WhatsApp".into(),_=>source})
    }
    pub fn control(&mut self,call:ControlCall)->Result<()> {
        if call.name=="ask_user_expired" {
            if let Some(id)=call.task_id.as_deref() && let Some(live)=self.live.get_mut(id) && live.answer.take().is_some()
                && let Ok(mut task)=self.store.task(id) && task.state=="waiting_user" {
                task.state="running".into();task.activity="用户 10 分钟没回答，停下这一步".into();self.publish(&task)?;
            }
            return Ok(());
        }
        if call.name=="ask_user" {
            let question=text(&call.args,"question").map(str::to_owned);
            let result=(||->Result<()> {
                let id=call.task_id.as_deref().context("提问缺少任务编号")?;
                let mut task=self.store.task(id)?;ensure!(task.state=="running","任务已经停止");
                let live=self.live.get_mut(id).context("任务未运行")?;
                ensure!(live.answer.is_none(),"已有问题等待回答");
                let picture=call.args["image_path"].as_str().map(|p|format!("\n图片：{p}（转给用户时用 send_reply 的 image_path 附上这张图）")).unwrap_or_default();
                task.state="waiting_user".into();task.result=format!("{}{picture}",question?);task.activity="等待用户回答".into();self.publish(&task)?;self.notify(&task)?;Ok(())
            })();
            match result {Ok(())=>{self.live.get_mut(call.task_id.as_deref().unwrap()).unwrap().answer=Some(call.reply);},Err(e)=>{let _=call.reply.send(Err(self.store.redact(&e.to_string())));}}
            return Ok(());
        }
        let result=if call.task_id.is_some(){Err(anyhow::anyhow!("子 Agent 不能使用前台管理工具"))}else{self.execute_attached(&call.name,&call.args,call.ignore_quiet_hours,call.image)};
        let _=call.reply.send(result.map_err(|e|self.store.redact(&e.to_string())));Ok(())
    }
    pub fn execute(&mut self,name:&str,args:&Value,ignore:bool)->Result<Value> {
        self.execute_attached(name,args,ignore,None)
    }
    fn execute_attached(&mut self,name:&str,args:&Value,ignore:bool,image:Option<String>)->Result<Value> {
        match name {
            "dispatch_task"=>{
                let cwd=match args["cwd"].as_str() {Some("~")=>dirs_home()?,Some(s) if s.starts_with("~/")||s.starts_with("~\\")=>dirs_home()?.join(&s[2..]),Some(s)=>self.config.cwd()?.join(s),None=>self.config.cwd()?};
                ensure!(cwd.is_dir(),"工作目录不存在");let cwd=std::fs::canonicalize(cwd)?;
                let task=self.store.create_task(text(args,"title")?,text(args,"description")?,&cwd.to_string_lossy(),ignore)?;
                let log=self.store.task_store(&task.id)?;
                log.append("task_created",serde_json::to_value(&task)?)?;
                if let Some(origin)=args["origin"].as_str().filter(|o|!o.is_empty()) { log.append("origin",json!({"source":origin}))?; }
                if let Some(image)=image { self.queued_images.insert(task.id.clone(),vec![image]); }
                self.queue.push_back(task.id.clone());self.publish(&task)?;
                let _=self.events.send(Event::Activity{text:format!("已派活 {}：{}",task.id,task.title)});
                Ok(json!({"id":task.id,"state":"queued"}))
            }
            "check_task"=>Ok(serde_json::to_value(self.store.task(text(args,"id")?)?)?),
            "list_tasks"=>Ok(serde_json::to_value(self.store.tasks()?)?),
            "cancel_task"=>{
                let mut task=self.store.task(text(args,"id")?)?;
                ensure!(matches!(task.state.as_str(),"queued"|"running"|"waiting_user"),"任务已经结束");
                if let Some(live)=self.live.get_mut(&task.id){live.cancel.cancel();live.answer.take();}
                self.queued_images.remove(&task.id);
                task.state="cancelled".into();task.ended_at=Some(Utc::now().timestamp());task.activity="用户取消了任务".into();self.publish(&task)?;
                self.store.task_store(&task.id)?.append("task_cancelled",json!({"state":"cancelled"}))?;
                Ok(json!({"id":task.id,"state":task.state}))
            }
            "steer_task"=>{
                let mut task=self.store.task(text(args,"id")?)?;let message=self.store.redact(text(args,"text")?);ensure!(!message.trim().is_empty(),"补充要求不能为空");
                ensure!(matches!(task.state.as_str(),"queued"|"running"|"waiting_user"),"任务已经结束");
                let log=self.store.task_store(&task.id)?;
                let r=log.append("steer",json!({"text":message,"has_image":image.is_some()}))?;
                if let Some(live)=self.live.get_mut(&task.id) {
                    if image.is_some() {
                        live.input.send(Input { note:String::new(),source:String::new(),images:image.into_iter().collect(),seq:r.seq,text:message.clone(),system:false,proactive:false,ignore_quiet_hours:task.ignore_quiet_hours})?;
                        live.steer.send_modify(|n|*n+=1);
                        if let Some(reply)=live.answer.take(){ling_tools::browser::answered(&task.id);let _=reply.send(Ok(Value::String(message.clone())));task.state="running".into();}
                    } else if let Some(reply)=live.answer.take(){ling_tools::browser::answered(&task.id);let _=reply.send(Ok(Value::String(message.clone())));task.state="running".into();}
                    else {live.input.send(Input { note:String::new(),source:String::new(),images:Vec::new(),seq:r.seq,text:message.clone(),system:false,proactive:false,ignore_quiet_hours:task.ignore_quiet_hours})?;live.steer.send_modify(|n|*n+=1);}
                } else if let Some(image)=image { self.queued_images.entry(task.id.clone()).or_default().push(image); }
                let _=self.events.send(Event::Activity{text:format!("已补充交代 {}",task.id)});
                task.activity=format!("已收到补充要求：{message}");self.publish(&task)?;Ok(json!({"id":task.id,"accepted":true}))
            }
            "schedule_create"=>{
                let cron=text(args,"cron")?;let next=crate::scheduler::next_run(cron,&self.clock,Utc::now().timestamp())?;
                Ok(serde_json::to_value(self.store.create_schedule(cron,text(args,"prompt")?,args["recurring"].as_bool().unwrap_or(true),args["ignore_quiet_hours"].as_bool().unwrap_or(false),next)?)?)
            }
            "schedule_list"=>Ok(serde_json::to_value(self.store.schedules()?)?),
            "schedule_delete"=>{self.store.delete_schedule(text(args,"id")?)?;Ok(json!({"deleted":true}))}
            _=>bail!("没有这个管理工具：{name}"),
        }
    }
    pub fn start_queued(&mut self)->Result<()> {
        let mut remaining=self.queue.len();
        while remaining>0&&self.live.len()<self.config.tasks.max_concurrent.clamp(1,10) {
            remaining-=1;
            let Some(id)=self.queue.pop_front()else{break;};let mut task=self.store.task(&id)?;if task.state!="queued"{continue;}
            let workspace=match workspace(std::path::Path::new(&task.cwd)) {
                Ok(path)=>path,Err(error)=>{self.queued_images.remove(&id);task.state="failed".into();task.result=format!("工作目录无法访问：{error}");task.ended_at=Some(Utc::now().timestamp());self.publish(&task)?;self.notify(&task)?;continue;}
            };
            if self.live.values().any(|live|overlaps(&live.workspace,&workspace)) {
                if task.activity!="等待同一项目或重叠目录中的任务结束"{task.activity="等待同一项目或重叠目录中的任务结束".into();self.publish(&task)?;}
                self.queue.push_back(id);continue;
            }
            task.state="running".into();task.started_at=Some(Utc::now().timestamp());task.activity="开始处理".into();self.publish(&task)?;
            let (input,mut inbox)=mpsc::unbounded_channel();let (steer,steer_rx)=watch::channel(0);
            let (events,mut event_rx)=broadcast::channel(1024);let mut config=self.config.clone();config.workers.default_cwd=task.cwd.clone();
            let tools=Tools::new(PathBuf::from(&task.cwd),events.clone()).managed(false,Some(id.clone()),self.controls.clone(),Some(steer_rx));
            let tools=if let Some(memory)=&self.memory {tools.remember(memory.clone(),self.store.clone())}else{tools};
            let mut agent=Agent::worker(&config,self.store.task_store(&id)?,tools.clone(),events)?;
            let mut description=task.description.clone();
            let mut images=self.queued_images.remove(&id).unwrap_or_default();
            for record in agent.store.records()? {
                if record.kind=="steer" { description.push_str(&format!("\n[补充要求] {}",record.data["text"].as_str().unwrap_or_default())); }
                if matches!(record.kind.as_str(), "steer" | "front_image") && let Some(image)=record.data["image"].as_str() { images.push(image.to_owned()); }
            }
            let memory=self.memory.clone();
            let first=Input { note:String::new(),source:String::new(),images,seq:0,text:description,system:false,proactive:false,ignore_quiet_hours:task.ignore_quiet_hours};
            let cancel=CancellationToken::new();let token=cancel.clone();let workers=self.workers.clone();let worker_id=id.clone();
            let duration=Duration::from_secs(config.tasks.timeout_hours.clamp(1,5)*3600);
            let handle=tokio::spawn(async move {
                let mut first=first;
                if let Some(memory)=memory {
                    match memory.select(&first.text,&Default::default(),token.clone()).await {
                        Ok(memories)=>{for m in memories {first.text.push_str(&format!("\n{}",m.text));}},
                        Err(e)=>{let _=agent.store.log(&format!("派活记忆查询失败：{e}"));}
                    }
                }
                let work_token=token.clone();
                let turn=agent.turn(first,&mut inbox,work_token);tokio::pin!(turn);
                let deadline=tokio::time::sleep(duration);tokio::pin!(deadline);let mut timed_out=false;let began=std::time::Instant::now();
                let result=loop {
                    tokio::select! {
                        result=&mut turn=>break result,
                        _=&mut deadline,if !timed_out=>{timed_out=true;token.cancel();}
                        event=event_rx.recv()=>{if let Ok(event)=event {forward(&workers,&worker_id,event);}}
                    }
                };
                while let Ok(event)=event_rx.try_recv(){forward(&workers,&worker_id,event);}
                tools.jobs.kill_all();
                let (state,result)=if timed_out||began.elapsed()>=duration {("timeout".into(),"任务达到最长时间，已停止。".into())}else{match result{Ok(text)=>("done".into(),text),Err(e)=>("failed".into(),e.to_string())}};
                let _=workers.send(WorkerEvent::Finished(worker_id,state,result));
            });
            self.live.insert(id,Live{input,steer,cancel,handle,answer:None,workspace});
        }
        Ok(())
    }
    /// 子任务页：任务本身 + 从它自己的记录里整理出的每一步（用了什么、说了什么、补充了什么）
    pub fn steps(&self,id:&str)->Result<Value> {
        let task=self.store.task(id)?;
        let records=self.store.task_store(id)?.records()?;
        Ok(json!({"task":task,"steps":steps_of(&records,&task.result)}))
    }
    pub fn event(&mut self,event:WorkerEvent)->Result<()> {
        match event {
            WorkerEvent::Activity(id,text)=>{let mut t=self.store.task(&id)?;if matches!(t.state.as_str(),"running"|"waiting_user"){t.activity=text;self.publish(&t)?;}}
            WorkerEvent::Plan(id,plan)=>{let mut t=self.store.task(&id)?;t.plan=plan;self.publish(&t)?;}
            WorkerEvent::Finished(id,state,result)=>{
                self.live.remove(&id);let mut t=self.store.task(&id)?;
                if t.state!="cancelled" {t.state=state;t.activity.clear();t.result=self.store.redact(&result); // 做完了，「正在…」不再挂着
                    t.ended_at=Some(Utc::now().timestamp());self.publish(&t)?;
                    self.store.task_store(&id)?.append("task_finished",serde_json::to_value(&t)?)?;self.notify(&t)?;}
            }
        }Ok(())
    }
    pub async fn shutdown(&mut self) {
        for live in self.live.values_mut(){live.cancel.cancel();live.answer.take();}
        for (_,live) in self.live.drain(){let _=live.handle.await;}
    }
}
/// 子任务记录 → 页面上一行行的步骤（最多留最近 200 步）
fn steps_of(records:&[ling_store::Record],result:&str)->Vec<Value> {
    let mut steps:Vec<Value>=Vec::new();
    for r in records {
        // 记录里是世界时，页面上给本地时间
        let time=chrono::DateTime::parse_from_rfc3339(&r.time).map(|t|t.with_timezone(&chrono::Local).format("%H:%M").to_string()).unwrap_or_else(|_|r.time.get(11..16).unwrap_or_default().to_owned());
        let (kind,text)=match r.kind.as_str() {
            "tool_started"=>{
                let name=r.data["name"].as_str().unwrap_or_default();
                let args=serde_json::from_str::<Value>(r.data["arguments"].as_str().unwrap_or("{}")).unwrap_or(Value::Null);
                if name=="update_plan" {continue;}
                ("tool",ling_core::tool_brief(name,&args))
            }
            "assistant"=>{let t=r.data["text"].as_str().unwrap_or_default().trim();if t.is_empty()||t==result.trim(){continue;}("say",t.to_owned())}
            "steer"=>("you",r.data["text"].as_str().unwrap_or_default().to_owned()),
            _=>continue,
        };
        steps.push(json!({"time":time,"kind":kind,"text":text}));
    }
    let skip=steps.len().saturating_sub(200);steps.split_off(skip)
}
fn dirs_home()->Result<PathBuf>{dirs::home_dir().context("找不到用户目录")}
fn forward(tx:&mpsc::UnboundedSender<WorkerEvent>,id:&str,event:Event) {
    let event=match event {Event::Activity{text}=>Some(WorkerEvent::Activity(id.into(),text)),Event::TaskUpdate{task}=>Some(WorkerEvent::Plan(id.into(),task["plan"].clone())),_=>None};
    if let Some(event)=event{let _=tx.send(event);}
}
#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn overlapping_projects_queue_and_release_without_blocking_independent_work() {
        let d=tempfile::tempdir().unwrap();let project=d.path().join("project");let other=d.path().join("other");
        for path in [project.join(".git"),project.join("a"),project.join("b"),other.clone()]{std::fs::create_dir_all(path).unwrap();}
        let config=Config::default();
        let(mut m,_)=manager(Store::open(d.path(),"").unwrap(),config);
        for cwd in [project.join("a"),project.join("b"),other] {m.execute("dispatch_task",&json!({"title":"任务","description":"测试","cwd":cwd}),false).unwrap();}
        m.start_queued().unwrap();assert!(m.live.contains_key("t1"));assert!(!m.live.contains_key("t2"));assert!(m.live.contains_key("t3"));assert_eq!(m.queue.front().unwrap(),"t2");
        let live=m.live.remove("t1").unwrap();live.cancel.cancel();let _=live.handle.await;
        m.start_queued().unwrap();assert!(m.live.contains_key("t2"));m.shutdown().await;
    }
    fn manager(store:Store,config:Config)->(TaskManager,mpsc::UnboundedReceiver<Input>) {
        let(events,_)=broadcast::channel(64);let(front,rx)=mpsc::unbounded_channel();let(controls,_)=mpsc::unbounded_channel();let(workers,_)=mpsc::unbounded_channel();
        (TaskManager::new(store,config,events,front,controls,workers).unwrap(),rx)
    }
    #[tokio::test]
    async fn step2_fifo_concurrency_and_queued_cancel() {
        let d=tempfile::tempdir().unwrap();let store=Store::open(d.path(),"").unwrap();
        let config=Config::default();
        let(mut m,_)=manager(store,config);
        for n in 0..6 {let cwd=d.path().join(format!("project{n}"));std::fs::create_dir(&cwd).unwrap();m.execute("dispatch_task",&json!({"title":format!("任务{n}"),"description":"测试","cwd":cwd}),false).unwrap();}
        m.start_queued().unwrap();assert_eq!(m.live.len(),5);assert_eq!(m.queue.front().unwrap(),"t6");
        m.execute("cancel_task",&json!({"id":"t6"}),false).unwrap();assert_eq!(m.store.task("t6").unwrap().state,"cancelled");
        m.shutdown().await;
    }
    #[tokio::test]
    async fn step2_question_routes_through_front_and_steer_resumes() {
        let d=tempfile::tempdir().unwrap();let store=Store::open(d.path(),"").unwrap();let(mut m,mut front)=manager(store,Config::default());
        let mut t=m.store.create_task("测试","说明",".",false).unwrap();t.state="running".into();m.store.update_task(&t).unwrap();
        let(input,_)=mpsc::unbounded_channel();let(steer,_)=watch::channel(0);
        m.live.insert(t.id.clone(),Live{input,steer,cancel:CancellationToken::new(),handle:tokio::spawn(async{}),answer:None,workspace:d.path().into()});
        let(reply,rx)=oneshot::channel();m.control(ControlCall{image:None,task_id:Some(t.id.clone()),name:"ask_user".into(),args:json!({"question":"选哪个？"}),ignore_quiet_hours:false,reply}).unwrap();
        assert_eq!(m.store.task(&t.id).unwrap().state,"waiting_user");assert!(front.recv().await.unwrap().text.contains("选哪个"));
        m.execute("steer_task",&json!({"id":t.id,"text":"选第二个"}),false).unwrap();assert_eq!(rx.await.unwrap().unwrap(),"选第二个");assert_eq!(m.store.task(&t.id).unwrap().state,"running");m.shutdown().await;
    }
    #[tokio::test]
    async fn captcha_question_carries_picture_and_origin_and_expires() {
        let d=tempfile::tempdir().unwrap();let store=Store::open(d.path(),"").unwrap();let(mut m,mut front)=manager(store,Config::default());
        let id=m.execute("dispatch_task",&json!({"title":"下准考证","description":"说明","cwd":d.path(),"origin":"telegram"}),false).unwrap()["id"].as_str().unwrap().to_owned();
        let mut t=m.store.task(&id).unwrap();t.state="running".into();m.store.update_task(&t).unwrap();
        let(input,_)=mpsc::unbounded_channel();let(steer,_)=watch::channel(0);
        m.live.insert(id.clone(),Live{input,steer,cancel:CancellationToken::new(),handle:tokio::spawn(async{}),answer:None,workspace:d.path().into()});
        let(reply,_rx)=oneshot::channel();
        m.control(ControlCall{image:None,task_id:Some(id.clone()),name:"ask_user".into(),args:json!({"question":"图上的验证码是什么？","image_path":"/tmp/cap.png"}),ignore_quiet_hours:false,reply}).unwrap();
        let note=front.recv().await.unwrap().text;
        assert!(note.contains("图片：/tmp/cap.png") && note.contains("交代渠道：Telegram"),"{note}");
        let(reply,_)=oneshot::channel();
        m.control(ControlCall{image:None,task_id:Some(id.clone()),name:"ask_user_expired".into(),args:json!({}),ignore_quiet_hours:false,reply}).unwrap();
        assert_eq!(m.store.task(&id).unwrap().state,"running");assert!(m.live[&id].answer.is_none());
        m.shutdown().await;
    }
}
