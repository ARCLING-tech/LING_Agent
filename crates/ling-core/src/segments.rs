use crate::{Agent, estimate};
use anyhow::{Context, Result, ensure};
use ling_memory::{Memory, Recalled};
use ling_model::Item;
use ling_store::{Record, Store};
use serde_json::json;
use std::{collections::HashSet, sync::{Arc,Mutex}, time::Duration};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

pub struct Lines { pub check:usize, pub hard:usize }
/// check 开始请管家判断、hard 直接换段：按模型窗口算，再压到配置的上限（默认 30 万 / 40 万）
pub fn lines(window:usize,reserve:usize,check_cap:usize,force_cap:usize)->Lines {
    let usable=window.saturating_sub(reserve).max(window/2);
    let hard=(usable.saturating_mul(95)/100).min(force_cap);
    Lines{check:(usable.saturating_mul(80)/100).min(hard).min(check_cap),hard}
}
pub fn tokens(s:&str)->usize {let ascii=s.bytes().filter(u8::is_ascii).count();(ascii+3)/4+s.chars().filter(|c|!c.is_ascii()).count()}
struct RecallState { seen:HashSet<String>, bytes:usize }
#[derive(Clone)]
pub struct Prefetch { memory:Memory, state:Arc<Mutex<RecallState>>, tx:mpsc::UnboundedSender<Vec<Recalled>> }
impl Prefetch {
    pub fn start(&self,text:&str,cancel:CancellationToken) {
        if text.chars().count()<4 || self.state.lock().unwrap().bytes>=60*1024{return;}
        let this=self.clone();let query=text.to_owned();
        tokio::spawn(async move {
            let excluded=this.state.lock().unwrap().seen.clone();
            if let Ok(selected)=this.memory.select(&query,&excluded,cancel).await {let _=this.tx.send(selected);}
        });
    }
}
pub struct FrontContext {
    memory:Memory, pub prefetch:Prefetch, rx:mpsc::UnboundedReceiver<Vec<Recalled>>, revision:u64,
    checkpoints:usize, next_check:usize,
}
impl FrontContext {
    pub fn new(memory:Memory,store:&Store)->Result<Self> {
        let records=store.records()?;let mut seen=HashSet::new();let mut bytes=0;let mut checkpoints=0;
        for record in records {
            if record.kind=="memory_recalled" {
                bytes+=record.data["bytes"].as_u64().unwrap_or(0) as usize;
                if let Some(files)=record.data["files"].as_array(){for f in files {if let Some(f)=f.as_str(){seen.insert(f.to_owned());}}}
            }
            if record.kind=="checkpoint" {checkpoints+=1;}
        }
        let (tx,rx)=mpsc::unbounded_channel();let revision=memory.revision();
        Ok(Self{prefetch:Prefetch{memory:memory.clone(),state:Arc::new(Mutex::new(RecallState{seen,bytes})),tx},memory,rx,revision,checkpoints,next_check:0})
    }
    pub fn instructions(&self,store:&Store,base:&str)->Result<String> {
        let records=store.records()?;
        let saved=records.iter().rev().find(|r|matches!(r.kind.as_str(),"context_prefix"|"segment_started")).and_then(|r|r.data["instructions"].as_str());
        if let Some(saved)=saved {
            let latest=self.memory.frozen_index()?;
            if !saved.starts_with(&format!("{base}\n[长期记忆目录]\n")) {
                let instructions=format!("{base}\n[长期记忆目录]\n{latest}");
                store.append("context_prefix",json!({"instructions":instructions,"reason":"prompt_updated"}))?;
                return Ok(instructions);
            }
            if !saved.ends_with(&format!("[长期记忆目录]\n{latest}")) {
                let item=Item::message("system",format!("[记忆目录自上次运行后有变化，当前目录]\n{latest}"));
                store.append("context",serde_json::to_value(item)?)?;
            }
            return Ok(saved.into());
        }
        let instructions=format!("{base}\n[长期记忆目录]\n{}",self.memory.frozen_index()?);
        store.append("context_prefix",json!({"instructions":instructions}))?;Ok(instructions)
    }
}
impl Agent {
    pub fn prefetcher(&self)->Option<Prefetch> {self.front.as_ref().map(|f|f.prefetch.clone())}
    pub(crate) fn inject_memories(&mut self)->Result<()> {
        let Some(front)=self.front.as_mut()else{return Ok(());};
        let mut additions=Vec::new();
        let (revision,changes)=front.memory.changes_since(front.revision);
        if !changes.is_empty(){additions.push(Item::message("system",format!("[长期记忆变化]\n{changes}")));}
        front.revision=revision;
        while let Ok(selected)=front.rx.try_recv() {
            let mut files=Vec::new();let mut text=String::new();let mut state=front.prefetch.state.lock().unwrap();
            for r in selected {
                let cost=r.text.len()+2;
                if state.seen.contains(&r.filename)||state.bytes+cost>60*1024{continue;}
                state.bytes+=cost;state.seen.insert(r.filename.clone());files.push(r.filename);text.push_str(&r.text);text.push_str("\n\n");
            }
            if !text.is_empty(){
                self.store.append("memory_recalled",json!({"files":files,"bytes":text.len()}))?;
                additions.push(Item::message("system",format!("[相关记忆，按需参考]\n{text}")));
            }
        }
        for item in additions {self.store.append("context",serde_json::to_value(&item)?)?;self.history.push(item);}
        Ok(())
    }
    fn context_size(&self)->usize {estimate(&self.history)+tokens(&self.instructions)+tokens(&serde_json::to_string(&self.request().tools).unwrap_or_default())}
    pub(crate) async fn manage_context(&mut self,mid_turn:bool,cancel:CancellationToken)->Result<()> {
        let Some(front)=self.front.as_ref()else{return Ok(());};
        let threshold=lines(self.context_window,self.max_output_tokens,self.handoff.0,self.handoff.1);let size=self.context_size();
        if size>=threshold.hard {
            // 到强制线不再压缩，直接写交接笔记换段
            self.switch_segment(true,cancel.clone()).await?;
            let next=self.context_size().saturating_add(threshold.check/4);
            if let Some(front)=self.front.as_mut(){front.next_check=next;}
            return Ok(());
        }
        if mid_turn||size<threshold.check.max(front.next_check){return Ok(());}
        let records=self.store.records()?;
        let recent=recent_messages(&records,6000,1500);
        let action=front.memory.helper(include_str!("../templates/steward.txt"),format!("当前：{}。本段压缩过{}次。\n最近消息（按时间顺序）：\n{recent}",if mid_turn{"回合中途，仍在工作"}else{"回合刚结束"},front.checkpoints),cancel.clone()).await.ok().and_then(|s|ling_memory::json_object(&s).ok()).and_then(|v|v["action"].as_str().map(str::to_owned));
        if action.as_deref()==Some("compact") {
            match self.front_checkpoint(cancel.clone()).await {
                Ok(()) if self.context_size()<threshold.check=>{},
                _ if !cancel.is_cancelled()=>self.switch_segment(true,cancel.clone()).await?,
                Err(e)=>return Err(e),
                _=>{},
            }
        }else{self.switch_segment(true,cancel).await?;}
        let next=self.context_size().saturating_add(threshold.check/4);
        if let Some(front)=self.front.as_mut(){front.next_check=next;}
        Ok(())
    }
    async fn summary(&self,cancel:CancellationToken)->Result<String> {
        let mut request=self.request();
        request.input.push(Item::message("user",crate::prompts::handoff()));
        let summary=tokio::time::timeout(Duration::from_secs(90),self.client.collect_text(request,cancel)).await??;
        ensure!(!summary.trim().is_empty(),"交接笔记为空");Ok(summary)
    }
    async fn front_checkpoint(&mut self,cancel:CancellationToken)->Result<()> {
        let summary=self.summary(cancel).await?;
        let records=self.store.records()?;let budget=(lines(self.context_window,self.max_output_tokens,self.handoff.0,self.handoff.1).check/8).min(4000);
        let mut kept=Vec::new();let mut used=0;
        for r in records.iter().rev().filter(|r|r.kind=="user") {
            let text=r.data["text"].as_str().unwrap_or_default();let cost=tokens(text);
            if used+cost>budget{break;}kept.push(format!("{} {text}",anchor(self.store.segment(),r)));used+=cost;
        }
        kept.reverse();let front=self.front.as_mut().context("前台状态丢失")?;front.checkpoints+=1;
        let item=Item::message("system",format!("[检查点 {}]\n{summary}\n最近用户原话：\n{}\n完整原文可用 search_chat 查找。",front.checkpoints,kept.join("\n")));
        self.store.append("checkpoint",serde_json::to_value(&item)?)?;self.history=vec![item];Ok(())
    }
    pub(crate) async fn switch_segment(&mut self,with_note:bool,cancel:CancellationToken)->Result<()> {
        let memory=self.front.as_ref().context("只有前台可以换段")?.memory.clone();
        let summary=if with_note {match self.summary(cancel.clone()).await {Ok(s)=>s,Err(e) if !cancel.is_cancelled()=>{self.store.log(&format!("交接总结失败，携带原文续聊：{e}"))?;String::new()},Err(e)=>return Err(e)}}else{String::new()};
        let old=self.store.segment();let records=self.store.records()?;
        self.store.append("handoff",json!({"text":summary}))?;
        let budget=(lines(self.context_window,self.max_output_tokens,self.handoff.0,self.handoff.1).check/4).min(6000);
        let mut recent=Vec::new();let mut used=0;let mut kept_seqs=HashSet::new();
        for r in records.iter().rev().filter(|r|matches!(r.kind.as_str(),"user"|"assistant"|"input")) {
            if r.kind=="input" && r.data["item"]["kind"]!="notification"{continue;}
            let text=if r.kind=="input" {r.data["item"]["text"].as_str()}else{r.data["text"].as_str()}.unwrap_or_default();
            if used+tokens(text)>budget {
                if recent.is_empty(){recent.push(format!("{} {}：{}\n[消息有省略，用 search_chat 的 around 查全文]",anchor(old,r),r.kind,text.chars().take(budget).collect::<String>()));kept_seqs.insert(r.seq);}
                break;
            }
            used+=tokens(text);kept_seqs.insert(r.seq);recent.push(format!("{} {}：{text}",anchor(old,r),r.kind));
        }
        recent.reverse();let mut earlier=Vec::new();let mut used=0;
        for r in records.iter().rev().filter(|r|r.kind=="user"&&!kept_seqs.contains(&r.seq)) {
            let line=format!("{} {}",anchor(old,r),r.data["text"].as_str().unwrap_or_default().chars().take(120).collect::<String>());
            if used+tokens(&line)>budget/2{break;}used+=tokens(&line);earlier.push(line);
        }
        earlier.reverse();
        let handoff=Item::message("system",format!("[接续笔记]\n{summary}\n最近消息原文：\n{}\n更早的用户消息索引（节选）：\n{}\n所有旧段原文仍在聊天日志中，search_chat 可搜索、用 around 查全文；segment={old} 可读旧段交接笔记。继续处理最近尚未完成的要求。",recent.join("\n"),earlier.join("\n")));
        let instructions=format!("{}\n[长期记忆目录]\n{}",self.base_instructions,memory.frozen_index()?);
        self.store.rotate(&instructions,&serde_json::to_value(&handoff)?)?;
        self.history=vec![handoff];self.instructions=instructions;
        let mut front=FrontContext::new(memory,&self.store)?;
        if let Some(previous)=self.front.take() {
            front.rx=previous.rx;front.prefetch=previous.prefetch;
            let mut state=front.prefetch.state.lock().unwrap();state.seen.clear();state.bytes=0;
        }
        self.front=Some(front);Ok(())
    }
}
fn anchor(segment:u64,r:&Record)->String {format!("[段 {segment} #{} · {}]",r.seq,r.time)}
fn recent_messages(records:&[Record],budget:usize,max_chars:usize)->String {
    let mut used=0;let mut recent=Vec::new();
    for r in records.iter().rev().filter(|r|matches!(r.kind.as_str(),"user"|"assistant")) {
        let text=r.data["text"].as_str().unwrap_or_default();let count=text.chars().count();
        let text=if count>max_chars {format!("{}\n[本视图省略中间内容]\n{}",text.chars().take(max_chars*2/3).collect::<String>(),text.chars().skip(count-max_chars/3).collect::<String>())}else{text.to_owned()};
        let line=format!("{}：{text}",r.kind);if used+tokens(&line)>budget{break;}used+=tokens(&line);recent.push(line);
    }
    recent.reverse();recent.join("\n\n")
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn updated_prompt_replaces_cached_prefix_without_losing_history() {
        let dir=tempfile::tempdir().unwrap();let store=Store::open(dir.path(),"").unwrap();
        let memory=Memory::open(store.clone(),&ling_store::Config::default()).unwrap();let front=FrontContext::new(memory,&store).unwrap();
        front.instructions(&store,"旧提示词").unwrap();
        store.append("input",json!({"seq":1,"item":Item::message("user","原来的聊天")})).unwrap();
        let new=front.instructions(&store,"新提示词：称呼用户").unwrap();assert!(new.starts_with("新提示词：称呼用户\n"));
        assert_eq!(front.instructions(&store,"新提示词：称呼用户").unwrap(),new);
        let records=store.records().unwrap();assert_eq!(records.iter().filter(|r|r.kind=="context_prefix").count(),2);
        let history=crate::restore(&records).unwrap();assert!(matches!(&history[0],Item::Message{text,..} if text=="原来的聊天"));
    }
    #[test]
    fn step3_context_lines() {
        let l=lines(1_048_576,32768,380_000,usize::MAX);assert_eq!(l.check,380_000);assert_eq!(l.hard,965017);
        let l=lines(20000,32768,usize::MAX,usize::MAX);assert_eq!(l.check,8000);assert_eq!(l.hard,9500);
        let l=lines(20000,2000,usize::MAX,usize::MAX);assert_eq!(l.check,14400);assert_eq!(l.hard,17100);
        let l=lines(475_000,32768,300_000,400_000);assert_eq!(l.check,300_000);assert_eq!(l.hard,400_000);
        let l=lines(1_048_576,32768,200_000,256_000);assert_eq!(l.check,200_000);assert_eq!(l.hard,256_000);
        let l=lines(258_400,32768,300_000,400_000);assert_eq!(l.hard,214_350);assert_eq!(l.check,180_505);
    }
}
