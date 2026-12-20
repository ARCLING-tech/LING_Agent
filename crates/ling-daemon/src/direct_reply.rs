use crate::social_outbox::{Part, Transport};
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use ling_store::Store;
use serde_json::Value;
use std::{collections::HashMap, path::Path, sync::{Arc, Mutex}};
use tokio::sync::{mpsc, oneshot};

struct Request {
    args: Value,
    image: Option<String>,
    result: oneshot::Sender<Result<()>>,
}

#[derive(Clone, Default)]
pub(super) struct Routes(Arc<Mutex<HashMap<&'static str, mpsc::Sender<Request>>>>);

impl Routes {
    pub async fn send(&self, args: Value, image: Option<String>) -> Result<()> {
        let channel = args["channel"].as_str().context("缺少目标渠道")?;
        let sender = self.0.lock().unwrap().get(channel).cloned()
            .with_context(|| format!("{channel} 未绑定或暂时未连接"))?;
        let (result, rx) = oneshot::channel();
        sender.send(Request { args, image, result }).await.map_err(|_| anyhow::anyhow!("目标渠道未连接"))?;
        rx.await.context("渠道连接中断，投递结果未知")?
    }

    pub async fn serve<T: Transport>(&self, channel: &T, dir: &Path, store: &Store) {
        let (sender, mut requests) = mpsc::channel(1);
        self.0.lock().unwrap().insert(channel.source(), sender);
        while let Some(mut req) = requests.recv().await {
            let delivery = async {
                let context = channel.owner_context(dir, store)?;
                let id = format!("ling-{}", uuid::Uuid::new_v4().simple());
                let part = prepare(channel.source(), &req.args, req.image).await?;
                channel.send(&context, &id, part).await
            };
            tokio::select! {
                biased;
                _ = req.result.closed() => {},
                result = delivery => { let _ = req.result.send(result); }
            }
        }
    }
}

async fn prepare<'a>(channel: &str, args: &'a Value, image: Option<String>) -> Result<Part<'a>> {
    match args["kind"].as_str() {
        Some("text") => {
            let text = args["text"].as_str().filter(|s| !s.trim().is_empty()).context("缺少正文")?;
            ensure!(text.chars().count() <= 1000, "单条消息最多 1000 字，可分次发送");
            Ok(Part::Text(text))
        }
        Some("file") => {
            use tokio::io::AsyncReadExt;
            let path = Path::new(args["file_path"].as_str().context("缺少文件路径")?);
            ensure!(path.is_absolute(), "请给文件绝对路径");
            let name = path.file_name().and_then(|s| s.to_str()).context("文件名无效")?;
            if channel == "whatsapp" {
                let ext = path.extension().and_then(|s| s.to_str()).unwrap_or_default().to_ascii_lowercase();
                ensure!(matches!(ext.as_str(), "txt"|"pdf"|"doc"|"docx"|"xls"|"xlsx"|"ppt"|"pptx"), "WhatsApp 仅支持发送文本、PDF 和 Office 文档，图片可按图片发送");
            }
            let limit = match channel { "telegram" => 50_000_000, "qq"|"wecom"|"dingtalk" => 20<<20, "feishu" => 30<<20, _ => ling_store::WECHAT_FILE_LIMIT };
            let meta = tokio::fs::metadata(path).await?;
            ensure!(meta.is_file() && meta.len() <= limit, "需要符合渠道大小限制的普通文件");
            let mut bytes = Vec::new();
            tokio::fs::File::open(path).await?.take(limit+1).read_to_end(&mut bytes).await?;
            ensure!(bytes.len() as u64 <= limit, "文件超过渠道上限");
            Ok(Part::Document(name, bytes))
        }
        Some(kind @ ("screen"|"image")) => {
            let url = match kind {
                "screen" => ling_tools::desktop::capture_for_reply().await?,
                _ => image.context("缺少 image_path")?,
            };
            let (_, data) = url.split_once(";base64,").context("图片数据无效")?;
            Ok(Part::Photo(STANDARD.decode(data)?))
        }
        _ => anyhow::bail!("未知的发送类型"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct Mock(&'static str, Arc<Mutex<Vec<String>>>);

    impl Transport for Mock {
        fn source(&self) -> &'static str { self.0 }
        fn context(&self, _: &Path, id: &str) -> Result<Option<String>> {
            Ok((id == self.0).then(|| "本人".into()))
        }
        async fn send(&self, peer: &str, _: &str, part: Part<'_>) -> Result<()> {
            ensure!(peer == "本人", "未知收件人");
            let value = match part {
                Part::Text("失败") => anyhow::bail!("平台拒绝"),
                Part::Text(s) => s.to_owned(),
                Part::Photo(bytes) => format!("照片{}", bytes[0]),
                Part::Document(name, _) => name.into(),
            };
            self.1.lock().unwrap().push(format!("{} {value}", self.0));
            Ok(())
        }
    }

    #[tokio::test]
    async fn telegram_turn_sends_text_and_images_in_order() -> Result<()> {
        use ling_core::{Agent, Input};
        use ling_store::Config;
        use tokio::sync::broadcast;
        use tokio_util::sync::CancellationToken;

        let calls = [("telegram","text"), ("telegram","image"), ("telegram","image"), ("telegram","text")];
        let items: Vec<_> = calls.iter().enumerate().map(|(i,(channel,kind))| json!({
            "type":"function_call","call_id":format!("call-{i}"),"name":"send_reply",
            "arguments":json!({"channel":channel,"kind":kind,"text":"测试","finish":i==3}).to_string()
        })).collect();
        let payload = json!({"type":"response.completed","response":{"output":items,"usage":{}}});
        let server = axum::Router::new().route("/responses", axum::routing::post(move || async move {
            format!("data: {payload}\n\n")
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}",listener.local_addr()?);
        let server = tokio::spawn(async move { axum::serve(listener,server).await });
        let temp = tempfile::tempdir()?;
        let store = Store::open(temp.path(),"")?;
        let (events,_) = broadcast::channel(16);
        let (control, mut rx) = mpsc::unbounded_channel();
        let tools = ling_tools::Tools::new(temp.path().into(),events.clone()).managed(true,None,control,None);
        let mut config = Config::default();
        config.models.front.model = "fixture".into();
        let mut agent = Agent::new(&config,store.clone(),tools,events)?;
        agent.client = ling_model::Client::new(&base,"test");
        let (_tx,mut inbox) = mpsc::unbounded_channel();
        let input = Input { seq:1, source:"telegram".into(), text:"发文字、发两张图片、再发文字".into(), system:false,
            proactive:false,ignore_quiet_hours:false,images:vec![],note:String::new()};
        let controls = async {
            for (channel,kind) in calls {
                let call = rx.recv().await.context("模拟设备未收到调用")?;
                ensure!(call.name=="send_reply" && call.args["channel"]==channel && call.args["kind"]==kind,"顺序错误");
                call.reply.send(Ok(json!("测试回执"))).ok().context("前台提前结束")?;
            }
            Ok(())
        };
        let (answer,()) = tokio::time::timeout(std::time::Duration::from_secs(12), async {
            tokio::try_join!(agent.turn(input,&mut inbox,CancellationToken::new()), controls)
        }).await??;
        server.abort();
        assert!(answer.is_empty());
        let rows = store.records()?;
        assert_eq!(rows.last().unwrap().data["telegram_reply"], "");
        assert_eq!(rows.iter().filter(|r|r.kind=="tool_result" && r.data["content"]["delivered"]==true).count(),4);
        Ok(())
    }

    #[tokio::test]
    async fn sends_multiple_parts_across_bound_channels_and_reports_failure() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let store = Store::open(temp.path(), "")?;
        let routes = Routes::default();
        let log = Arc::new(Mutex::new(Vec::new()));
        let wx = Mock("wechat",log.clone());
        let tg = Mock("telegram",log.clone());
        for channel in ["wechat","telegram"] {
            store.append("user",json!({"source":channel,"client_id":channel}))?;
        }
        let sequence = async {
            for (channel, kind, text, img) in [
                ("wechat","text","开始",None),
                ("telegram","image","",Some("data:image/jpeg;base64,AQ==")),
                ("telegram","image","",Some("data:image/jpeg;base64,Ag==")),
                ("wechat","text","结束",None),
            ] {
                routes.send(json!({"channel":channel,"kind":kind,"text":text}), img.map(String::from)).await?;
            }
            for (channel, text) in [("qq","未绑定"), ("telegram","失败")] {
                assert!(routes.send(json!({"channel":channel,"kind":"text","text":text}),None).await.is_err());
            }
            assert_eq!(*log.lock().unwrap(), ["wechat 开始","telegram 照片1","telegram 照片2","wechat 结束"]);
            Ok(())
        };
        tokio::select! {
            biased;
            _ = routes.serve(&wx,temp.path(),&store) => unreachable!(),
            _ = routes.serve(&tg,temp.path(),&store) => unreachable!(),
            r = sequence => r,
        }
    }
}
