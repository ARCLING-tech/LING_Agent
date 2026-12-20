//! 任务回传和普通通知共用鉴权入口。落盘后回执，重复投递复用同一回执。
use super::push::{Delivery, Phase};
use anyhow::{Context, Result};
use ling_core::Input;
use ling_store::{Record, Store};
use serde_json::{Value, json};

pub(crate) struct Receipt {
    pub seq: u64,
    pub kind: &'static str,
    pub input: Option<Input>,
}

fn kind(r: &Record) -> &str {
    if r.kind == "user" && r.data["source"] == "grok" {
        return r.data["grok_kind"].as_str().unwrap_or("user");
    }
    &r.kind
}

fn closed(r: &Record, task: &str) -> bool {
    matches!(kind(r), "grok_incoming" | "grok_checked") && r.data["task"] == task
}

pub(crate) fn receive(store: &Store, msg: &Delivery) -> Result<Receipt, &'static str> {
    let rows = store.all_records().map_err(|_| "读取本地收件失败，请重试")?;
    let (task, phase) = msg.task.as_ref().map(|(t,p)| (Some(t.as_str()), Some(*p))).unwrap_or_default();
    if let Some(r) = rows.iter().find(|r| matches!(kind(r),"grok_push"|"grok_progress"|"grok_incoming") && r.data["id"] == msg.id) {
        if r.data["text"] != store.redact(&msg.text) || r.data["task"] != json!(task) || r.data["phase"] != json!(phase) {
            return Err("同一消息编号的内容或归属不同");
        }
        return Ok(Receipt { seq:r.seq, kind:"", input:None });
    }
    let text = store.redact(&msg.text);
    let mut data = json!({"id":msg.id,"text":text,"task":task,"phase":phase});
    let (kind, label) = if let Some((task, phase)) = &msg.task {
        let origin = rows.iter().find(|r| r.kind == "grok_outgoing" && r.data["id"] == *task && r.data["wait_for_reply"] == true)
            .ok_or("未知任务编号")?;
        if rows.iter().any(|r| closed(r,task)) { return Err("任务已结束"); }
        match phase {
            Phase::Progress => ("grok_progress", "任务进度"),
            Phase::Final => {
                data["status"] = json!("answered");
                data["original_source"] = origin.data["source"].clone();
                if let Some(source) = data["original_source"].as_str() {
                    if ling_protocol::is_social_source(source) {
                        let input_key = format!("{source}_input");
                        let reply_key = format!("{source}_reply");
                        data[input_key] = origin.data["input"].clone();
                        data[reply_key] = json!(format!("【Grok Bot助手｜任务结果】\n{text}"));
                    } else if source == "app" {
                        data["app_reply"] = json!(format!("【Grok Bot助手｜任务结果】\n{text}"));
                    }
                }
                ("grok_incoming", "任务结果")
            }
        }
    } else { ("grok_push", "{{owner.call}}本人") };
    let label = ling_store::profile::render(&format!("【Grok Bot助手｜{label}】"));
    let note = match task {
        Some(id) => format!("{label}\n任务编号：{id}"),
        None => label.clone(),
    };
    data["agent_label"] = json!(label);
    data["note"] = json!(note);
    data["grok_kind"] = json!(kind);
    data["source"] = json!("grok");
    store.set_last_user(chrono::Utc::now().timestamp()).map_err(|_| "LING 状态暂不可写")?;
    let r = store.append("user",data).map_err(|_| "LING 保存失败，请使用原编号重试")?;
    let input = Input { seq:r.seq, source:"grok".into(), text, note,
        system:false, proactive:false, ignore_quiet_hours:false, images:Vec::new() };
    Ok(Receipt { seq:r.seq,kind,input:Some(input) })
}

pub(crate) fn check(store: Store, args: Value) -> Result<Value> {
    let rows = store.all_records()?;
    let origin = rows.iter().rev().find(|r| r.kind == "grok_outgoing" && r.data["answer_to"].is_null()
        && args["id"].as_str().is_none_or(|id| r.data["id"] == id)).context("找不到 LING 发出的这项任务")?;
    let id = origin.data["id"].as_str().context("任务缺少编号")?;
    let mut progress = Vec::new();
    let mut state = "尚未确认例程接收";
    for r in &rows {
        if r.kind == "grok_dispatch" && r.data["id"] == id && r.data["http_status"] == 200 { state = "正在等待最终结果"; }
        if closed(r,id) {
            if r.data["status"] == "answered" { return Ok(json!({"id":id,"answer":r.data["text"]})); }
            state = "任务已结束";
        }
        if kind(r) == "grok_incoming" && let Some(body) = r.data["text"].as_str().and_then(|s|s.trim().strip_prefix("LING_REPLY "))
            && let Some((old,answer)) = body.split_once(char::is_whitespace) && old == id {
            return Ok(json!({"id":id,"answer":answer.trim()}));
        }
        if kind(r) == "grok_progress" && r.data["task"] == id {
            if let Some(parts) = r.data["parts"].as_array() { progress.extend(parts.iter().filter_map(|p|p["text"].as_str())); }
            else if let Some(text) = r.data["text"].as_str() { progress.push(text); }
        }
    }
    Ok(json!({"id":id,"state":state,"progress":progress}))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn update(id: &str, phase: Phase, text: &str) -> Delivery {
        Delivery { id:id.into(), text:text.into(), task:Some(("job".into(),phase)), receipt:tokio::sync::oneshot::channel().0 }
    }

    #[test]
    fn independent_message_has_owner_label_and_normal_user_role() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let store = Store::open(temp.path(),"")?;
        let msg = Delivery { task:None, id:"independent".into(), text:"请核对尺寸".into(),
            receipt:tokio::sync::oneshot::channel().0 };
        let input = receive(&store,&msg).unwrap().input.unwrap();
        assert_eq!(input.note,format!("【Grok Bot助手｜{}本人】", ling_store::profile::call()));
        assert_eq!(input.text,msg.text);
        assert!(!input.system);
        assert_eq!(store.history(None,1)?[0].data["source"],"grok");
        assert!(receive(&store,&msg).unwrap().input.is_none());
        Ok(())
    }

    #[test]
    fn pushes_follow_original_input_and_retries_do_not_redeliver() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let db = Store::open(temp.path(),"")?;
        let progress = update("one",Phase::Progress,"正在核对");
        assert!(receive(&db,&progress).is_err());
        db.append("grok_outgoing",json!({"id":"job","wait_for_reply":true,"source":"telegram","input":38}))?;
        let first = receive(&db,&progress).unwrap();
        let input = first.input.unwrap();
        assert!(!input.system);
        assert_eq!(input.source,"grok");
        assert_eq!(input.note,"【Grok Bot助手｜任务进度】\n任务编号：job");
        assert_eq!(check(db.clone(),json!({}))?["progress"],json!(["正在核对"]));
        let final_msg = update("two",Phase::Final,"结果是七");
        let result = receive(&db,&final_msg).unwrap();
        let retry = receive(&db,&final_msg).unwrap();
        assert_eq!(retry.seq,result.seq);
        assert!(retry.input.is_none());
        assert!(receive(&db,&update("three",Phase::Progress,"迟到")).is_err());
        let last = db.all_records()?.pop().unwrap();
        assert_eq!(last.data["telegram_input"],38);
        assert_eq!(last.data["telegram_reply"],"【Grok Bot助手｜任务结果】\n结果是七");
        assert_eq!(check(db.clone(),json!({}))?["answer"],"结果是七");
        db.append("grok_outgoing",json!({"id":"app-job","wait_for_reply":true,"source":"app","input":39}))?;
        let mut app_result = update("four",Phase::Final,"App 结果");
        app_result.task.as_mut().unwrap().0 = "app-job".into();
        let first = receive(&db,&app_result).unwrap();
        assert_eq!(receive(&db,&app_result).unwrap().seq, first.seq);
        let last = db.history(None,1)?.pop().unwrap();
        assert_eq!(last.data["app_reply"], "【Grok Bot助手｜任务结果】\nApp 结果");
        Ok(())
    }
}
