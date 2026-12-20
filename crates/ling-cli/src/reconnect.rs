use crate::{Socket,connect_or_start,request,ui::CHAT_LIMIT};
use anyhow::Result;
use ling_protocol::Method;
use ling_store::Record;
use serde_json::Value;
use std::{path::PathBuf,time::Duration};
use tokio::task::JoinHandle;

pub struct Connected {pub socket:Socket,pub history:Vec<Record>,pub tasks:Value,pub busy:bool,pub safe_retry:bool}
pub struct Reconnect(pub Option<JoinHandle<Connected>>);
impl Reconnect {
    pub fn start(&mut self,home:PathBuf,initial:Option<Socket>) {
        if let Some(handle)=self.0.take(){handle.abort();}
        self.0=Some(tokio::spawn(async move {
            let mut initial=initial;let mut delay=Duration::from_millis(250);
            loop {
                let result=tokio::time::timeout(Duration::from_secs(15),async {
                    let mut socket=match initial.take(){Some(ws)=>ws,None=>connect_or_start(&home).await?};
                    let mut history=request(&mut socket,2,Method::History{before:None,limit:CHAT_LIMIT}).await?;
                    let tasks=request(&mut socket,3,Method::ListTasks{}).await?;
                    let status=request(&mut socket,4,Method::Status{}).await?;
                    let busy=status["busy"]==true;
                    if !busy{history=request(&mut socket,5,Method::History{before:None,limit:CHAT_LIMIT}).await?;}
                    Ok::<_,anyhow::Error>(Connected{socket,history:serde_json::from_value(history)?,tasks,busy,safe_retry:status["message_dedup"]==true})
                }).await;
                if let Ok(Ok(connected))=result{return connected;}
                tokio::time::sleep(delay).await;delay=(delay*2).min(Duration::from_secs(4));
            }
        }));
    }
    pub async fn ready(&mut self)->Result<Connected> {
        match self.0.as_mut(){Some(handle)=>Ok(handle.await?),None=>std::future::pending().await}
    }
}
impl Drop for Reconnect {fn drop(&mut self){if let Some(handle)=self.0.take(){handle.abort();}}}
