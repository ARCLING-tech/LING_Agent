use serde::{Deserialize, Serialize};
use serde_json::Value;
pub const HISTORY_LIMIT:usize=100;
pub const SOURCE_TELEGRAM:&str="telegram";
pub fn is_social_source(source:&str)->bool { matches!(source,SOURCE_WECHAT | SOURCE_TELEGRAM | "feishu" | "dingtalk" | "wecom" | "qq" | "whatsapp") }
pub const SOURCE_WECHAT:&str="wechat";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(untagged)]
pub enum Id { Number(u64), Text(String) }

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all="lowercase")]
pub enum DotPhase { Progress, Final }

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "method", content = "params", rename_all = "snake_case")]
pub enum Method {
    Hello { token: String, client: String },
    /// from：哪个 ChatGPT 发的（dot / chat / work，空＝dot）
    DotMessage { message_id:String, text:String, task_id:Option<String>, phase:Option<DotPhase>, #[serde(default)] from:Option<String> },
    /// 普通 ChatGPT、Work 来信后取 LING 这一轮的回答（它们收不到主动推送）
    DotReply { message_id:String },
    SendMessage { text: String, #[serde(default,skip_serializing_if="Option::is_none")] client_id:Option<String>, #[serde(default,skip_serializing_if="String::is_empty")] source:String, #[serde(default,skip_serializing_if="String::is_empty")] note:String },
    Interrupt {},
    History { before: Option<u64>, limit: usize },
    Status {},
    ListTasks {},
    GetTask { id: String },
    CancelTask { id: String },
    /// 子任务页：这个子任务的信息 + 一步步做了什么
    TaskSteps { id: String },
    /// 子任务页里打的字：等它回答时是回答，否则是补充交代（同 steer_task）
    SteerTask { id: String, text: String },
    ListSchedules {},
    DeleteSchedule { id: String },
    ListMemory {},
    Shutdown {},
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Request {
    pub jsonrpc: String,
    pub id: Id,
    #[serde(flatten)]
    pub method: Method,
}
impl Request {
    pub fn new(id: u64, method: Method) -> Self {
        Self { jsonrpc: "2.0".into(), id: Id::Number(id), method }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "method", content = "params", rename_all = "snake_case")]
pub enum Event {
    MessageStarted { id: String, #[serde(default)] seq:u64, #[serde(default)] source:String },
    Route { source: String },
    UserMessage { text:String, seq:u64 },
    MessageDelta { text: String },
    MessageDone { text: String, #[serde(default)] seq:u64 },
    Activity { text: String },
    TaskUpdate { task: Value },
    Notice { kind: String, text: String },
}
impl Event {
    pub fn wire(&self) -> Value {
        let mut v = serde_json::to_value(self).expect("事件可序列化");
        v["jsonrpc"] = "2.0".into(); v
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonInfo { pub port: u16, pub token: String, pub pid: u32 }

pub fn response(id: Id, result: Value) -> Value {
    serde_json::json!({"jsonrpc":"2.0","id":id,"result":result})
}
pub fn error(id: Id, code: i32, message: &str) -> Value {
    serde_json::json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rpc_roundtrip() {
        let r = Request::new(3, Method::History { before: None, limit: 20 });
        let v = serde_json::to_value(r).unwrap();
        assert_eq!(v["method"], "history");
        assert!(serde_json::from_value::<Request>(v).is_ok());
        assert_eq!(Event::MessageDelta { text: "中文".into() }.wire()["jsonrpc"], "2.0");
    }
}
