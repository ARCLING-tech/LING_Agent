use anyhow::{Result, ensure, Context};
use ling_core::Input;
use ling_protocol::DotPhase;
use ling_store::Store;
use serde_json::json;
use uuid::Uuid;

pub(super) struct Receipt {
    pub seq: u64,
    pub input: Option<Input>,
    pub final_result: bool,
}

/// 来信的是哪个：ChatGPT Dot（能收事件推送）、ChatGPT 普通聊天、Work，Claude 普通聊天、Cowork、Duet（除 Dot 外都收不到推送，回答靠 dot_reply 取）
pub(super) fn agent(from: Option<&str>) -> Result<&'static str> {
    Ok(match from.unwrap_or("dot") {
        "dot" => "ChatGPT Dot助手",
        "chat" => "ChatGPT 聊天助手",
        "work" => "ChatGPT Work助手",
        "claude_chat" => "Claude 聊天助手",
        "claude_cowork" => "Claude Cowork助手",
        "claude_duet" => "Claude Duet助手",
        other => anyhow::bail!("未知的助手来源：{other}"),
    })
}

pub(super) fn receive(store: &Store, id: String, text: String, task: Option<String>, phase: Option<DotPhase>, from: Option<String>) -> Result<Receipt> {
    ensure!(Uuid::parse_str(&id).is_ok() && !text.trim().is_empty() && text.chars().count() <= 4000, "消息编号或正文无效");
    ensure!(task.is_some() == phase.is_some(), "任务编号与状态必须同时提供");
    let who = agent(from.as_deref())?;
    ensure!(task.is_none() || who == agent(None)?, "只有 Dot 能回任务");
    let client_id = format!("dot:{id}");
    let text = store.redact(text.trim());
    let records = store.all_records()?;
    if let Some(row) = records.iter().find(|r| r.kind == "user" && r.data["client_id"] == client_id) {
        ensure!(row.data["text"] == text && row.data["task"] == json!(task) && row.data["phase"] == json!(phase) && row.data["agent_label"].as_str().is_some_and(|l| l.starts_with(&format!("【{who}｜"))), "同一消息编号的内容或归属不同");
        return Ok(Receipt { seq: row.seq, input: None, final_result: false });
    }
    let kind = match phase {
        None => "{{owner.call}}本人",
        Some(DotPhase::Progress) => "任务进度",
        Some(DotPhase::Final) => "任务结果",
    };
    let label = ling_store::profile::render(&format!("【{who}｜{kind}】"));
    let mut note = label.clone();
    let mut data = json!({"client_id":client_id,"text":text,"source":"dot","agent_label":label,"task":task,"phase":phase});
    let final_result = phase == Some(DotPhase::Final);
    if let Some(task) = &task {
        let origin = records.iter().find(|r| r.kind == "dot_outgoing" && r.data["id"] == *task).context("未知 Dot 任务编号")?;
        ensure!(!records.iter().any(|r| r.kind == "user" && r.data["source"] == "dot" && r.data["task"] == *task && r.data["phase"] == "final"), "Dot 任务已结束");
        note = format!("{label}\n任务编号：{task}");
        if final_result {
            let source = origin.data["source"].as_str().unwrap_or_default();
            if ling_protocol::is_social_source(source) {
                data[format!("{source}_input")] = origin.data["input"].clone();
                data[format!("{source}_reply")] = json!(format!("{label}\n{text}"));
            } else if source == "app" {
                data["app_reply"] = json!(format!("{label}\n{text}"));
            }
        }
    }
    data["note"] = json!(note);
    store.set_last_user(chrono::Utc::now().timestamp())?;
    let seq = store.append("user", data)?.seq;
    let input = Input { seq, source:"dot".into(), text, note, system:false, proactive:false, ignore_quiet_hours:false, images:Vec::new() };
    Ok(Receipt { seq, input:Some(input), final_result })
}

/// 这条来信所在那一轮 LING 写的回答。done：这一轮结束了；没结束时 text 是到目前为止写的
pub(super) fn reply(store: &Store, id: &str) -> Result<serde_json::Value> {
    ensure!(Uuid::parse_str(id).is_ok(), "消息编号无效");
    let records = store.all_records()?;
    let client_id = format!("dot:{}", id.to_lowercase());
    let seq = records.iter().find(|r| r.kind == "user" && r.data["client_id"] == client_id).context("没有这条来信")?.seq;
    // 来信被前台接收时记一条 input（seq 指向来信）；从它往后到本轮结束（turn_done）之间 LING 写的字就是回答
    let Some(start) = records.iter().position(|r| r.kind == "input" && r.data["seq"] == seq) else {
        return Ok(json!({"state":"排队中","done":false,"text":""}));
    };
    let mut text = Vec::new();
    for r in &records[start + 1..] {
        match r.kind.as_str() {
            "assistant" => if let Some(t) = r.data["text"].as_str() { text.push(t.to_owned()); },
            "turn_done" | "turn_failed" | "turn_started" => return Ok(json!({"state":"已回答","done":true,"text":text.join("\n\n")})),
            _ => {}
        }
    }
    Ok(json!({"state":"LING 还在处理","done":false,"text":text.join("\n\n")}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    #[test]
    fn independent_and_task_messages_can_interleave() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path(), "")?;
        let task = Uuid::new_v4().to_string();
        store.append("dot_outgoing", json!({"id":task,"source":"telegram","input":18}))?;
        let deliver = |text: &str, task: Option<String>, phase| receive(&store, Uuid::new_v4().to_string(), text.into(), task, phase, None);
        let progress = deliver("正在计算", Some(task.clone()), Some(DotPhase::Progress))?;
        assert!(progress.input.unwrap().note.starts_with("【ChatGPT Dot助手｜任务进度】"));
        assert_eq!(deliver("独立问候", None, None)?.input.unwrap().note, format!("【ChatGPT Dot助手｜{}本人】", ling_store::profile::call()));
        assert!(deliver("无编号", None, Some(DotPhase::Final)).is_err());
        assert!(deliver("未知任务", Some(Uuid::new_v4().to_string()), Some(DotPhase::Final)).is_err());
        let id = Uuid::new_v4().to_string();
        let final_reply = || receive(&store, id.clone(), "算好了".into(), Some(task.clone()), Some(DotPhase::Final), None);
        let receipt = final_reply()?;
        assert_eq!(receipt.input.unwrap().note, format!("【ChatGPT Dot助手｜任务结果】\n任务编号：{task}"));
        let retry = final_reply()?;
        assert_eq!(retry.seq,receipt.seq);
        assert!(retry.input.is_none());
        assert!(receive(&store,id,"算好了".into(),None,None,None).is_err());
        assert!(deliver("迟到的进度",Some(task),Some(DotPhase::Progress)).is_err());
        let rows = store.all_records()?;
        let data = &rows.last().unwrap().data;
        assert_eq!(data["telegram_input"],18);
        assert_ne!(data["telegram_reply"],Value::Null);

        let task = Uuid::new_v4().to_string();
        store.append("dot_outgoing", json!({"id":task,"source":"app","input":19}))?;
        let progress = deliver("正在算", Some(task.clone()), Some(DotPhase::Progress))?;
        let final_result = deliver("算完", Some(task), Some(DotPhase::Final))?;
        let rows = store.history(None, 20)?;
        assert!(rows.iter().find(|r| r.seq == progress.seq).unwrap().data["app_reply"].is_null());
        assert_eq!(rows.iter().find(|r| r.seq == final_result.seq).unwrap().data["app_reply"], "【ChatGPT Dot助手｜任务结果】\n算完");
        Ok(())
    }

    #[test]
    fn chat_and_work_get_their_own_label_and_can_fetch_the_reply() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path(), "")?;
        let id = Uuid::new_v4().to_string();
        let r = receive(&store, id.clone(), "帮我查天气".into(), None, None, Some("chat".into()))?;
        assert_eq!(r.input.unwrap().note, format!("【ChatGPT 聊天助手｜{}本人】", ling_store::profile::call()));
        assert_eq!(receive(&store, Uuid::new_v4().to_string(), "嗨".into(), None, None, Some("work".into()))?.input.unwrap().note, format!("【ChatGPT Work助手｜{}本人】", ling_store::profile::call()));
        assert_eq!(receive(&store, Uuid::new_v4().to_string(), "嗨".into(), None, None, Some("claude_cowork".into()))?.input.unwrap().note, format!("【Claude Cowork助手｜{}本人】", ling_store::profile::call()));
        assert!(receive(&store, Uuid::new_v4().to_string(), "x".into(), None, None, Some("gpt".into())).is_err());
        assert!(receive(&store, id.clone(), "帮我查天气".into(), None, None, None).is_err());
        assert_eq!(reply(&store, &id)?["done"], false);
        store.append("input", json!({"seq":r.seq}))?;
        store.append("assistant", json!({"text":"今天晴"}))?;
        assert_eq!(reply(&store, &id)?["text"], "今天晴");
        assert_eq!(reply(&store, &id)?["done"], false);
        store.append("turn_done", json!({}))?;
        let done = reply(&store, &id)?;
        assert_eq!((done["done"].clone(), done["text"].clone()), (json!(true), json!("今天晴")));
        Ok(())
    }
}
