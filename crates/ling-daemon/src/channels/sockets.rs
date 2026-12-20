use super::*;
use futures_util::{SinkExt, StreamExt};
use prost::Message as Proto;
use std::collections::HashMap;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};
type Socket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;
pub(super) struct Rpc(
    pub &'static str,
    pub Value,
    pub oneshot::Sender<Result<Value>>,
);
async fn send(ws: &mut Socket, v: Value) -> Result<()> {
    ws.send(Message::text(v.to_string()))
        .await
        .map_err(|_| anyhow::anyhow!("长连接发送失败"))
}
async fn next(ws: &mut Socket) -> Result<Message> {
    loop {
        let m = ws
            .next()
            .await
            .context("平台关闭长连接")?
            .map_err(|_| anyhow::anyhow!("长连接中断"))?;
        match m {
            Message::Text(_) | Message::Binary(_) => return Ok(m),
            Message::Close(_) => bail!("平台关闭长连接"),
            Message::Ping(p) => ws.send(Message::Pong(p)).await?,
            _ => (),
        }
    }
}
async fn open(url: &str) -> Result<Socket> {
    ensure!(url.starts_with("wss://"), "平台长连接地址无效");
    Ok(
        tokio::time::timeout(Duration::from_secs(20), connect_async(url))
            .await?
            .map_err(|_| anyhow::anyhow!("平台长连接握手失败"))?
            .0,
    )
}
async fn ingest(ch: &Channel, v: &Value) -> Result<()> {
    if let Some(m) = super::events::parse(ch.name, v)? {
        ch.ingest(m).await?;
    }
    Ok(())
}
pub(super) async fn listen(ch: &Channel, rx: mpsc::Receiver<Rpc>) -> Result<()> {
    match ch.name {
        "feishu" => feishu(ch).await,
        "wecom" => wecom(ch, rx).await,
        "qq" => qq(ch).await,
        "dingtalk" => dingtalk(ch).await,
        _ => bail!("未知长连接"),
    }
}
async fn dingtalk(ch: &Channel) -> Result<()> {
    const TOPIC: &str = "/v1.0/im/bot/messages/get";
    let bootstrap=json_response(ch.http.post("https://api.dingtalk.com/v1.0/gateway/connections/open").json(&json!({"clientId":ch.a.id,"clientSecret":ch.a.secret,"subscriptions":[{"type":"CALLBACK","topic":TOPIC}],"ua":"LING"}))).await?;
    let mut url = reqwest::Url::parse(field(&bootstrap, "endpoint")?)?;
    url.query_pairs_mut()
        .append_pair("ticket", field(&bootstrap, "ticket")?);
    let mut ws = open(url.as_str()).await?;
    loop {
        let v: Value = serde_json::from_slice(&next(&mut ws).await?.into_data())?;
        let topic = field(&v["headers"], "topic")?;
        if v["type"] == "CALLBACK" && topic == TOPIC {
            let m = serde_json::from_str(field(&v, "data")?)?;
            ingest(ch, &m).await?;
        }
        let ping = topic == "ping";
        send(&mut ws,json!({"code":200,"headers":{"messageId":v["headers"]["messageId"],"contentType":"application/json"},"message":"ok","data":if ping{v["data"].as_str().unwrap_or("")}else{""}})).await?;
        if topic == "disconnect" {
            return Ok(());
        }
    }
}
async fn qq(ch: &Channel) -> Result<()> {
    let auth = format!("QQBot {}", ch.token().await?);
    let v = json_response(
        ch.http
            .get(format!("{}/gateway", ch.qq_base()))
            .header("Authorization", &auth),
    )
    .await?;
    let mut ws = open(field(&v, "url")?).await?;
    let hello: Value = serde_json::from_slice(&next(&mut ws).await?.into_data())?;
    ensure!(hello["op"] == 10, "QQ 握手无效");
    let interval = Duration::from_millis(
        hello["d"]["heartbeat_interval"]
            .as_u64()
            .filter(|n| *n >= 1000)
            .context("QQ 心跳间隔无效")?,
    );
    let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + interval, interval);
    let session_path = ch.dir.join("gateway.json");
    let old: Value = fs::read(&session_path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    let mut seq = old["seq"].clone();
    let mut session = old["session"].clone();
    if session.is_string() && seq.is_number() {
        send(
            &mut ws,
            json!({"op":6,"d":{"token":auth,"session_id":session,"seq":seq}}),
        )
        .await?;
    } else {
        send(
            &mut ws,
            json!({"op":2,"d":{"token":auth,"intents":1<<25,"shard":[0,1]}}),
        )
        .await?;
    }
    let mut ack = true;
    loop {
        tokio::select! {
            _ = tick.tick() => {
                ensure!(ack, "QQ 心跳超时");
                send(&mut ws, json!({"op":1,"d":seq})).await?;
                ack = false;
            }
            frame=next(&mut ws)=>{
                let v:Value=serde_json::from_slice(&frame?.into_data())?;
                match v["op"].as_i64(){
                    Some(0) => {
                        ingest(ch, &v).await?;
                        if v["t"] == "READY" { session = v["d"]["session_id"].clone(); }
                        if v["s"].is_number() {
                            seq = v["s"].clone();
                            private_write(&session_path, &serde_json::to_vec(&json!({"session":session,"seq":seq}))?)?;
                        }
                    }
                    Some(7) => return Ok(()),
                    Some(9) => {
                        private_write(&session_path, b"{}")?;
                        return Ok(());
                    }
                    Some(11) => ack = true,
                    Some(1) => send(&mut ws, json!({"op":1,"d":seq})).await?,
                    _ => ()
                }
            }
        }
    }
}
async fn wecom(ch: &Channel, mut requests: mpsc::Receiver<Rpc>) -> Result<()> {
    let mut ws = open("wss://openws.work.weixin.qq.com").await?;
    let subscribe = uuid::Uuid::new_v4().to_string();
    send(&mut ws,json!({"cmd":"aibot_subscribe","headers":{"req_id":subscribe},"body":{"bot_id":ch.a.id,"secret":ch.a.secret}})).await?;
    let auth: Value = serde_json::from_slice(
        &tokio::time::timeout(Duration::from_secs(15), next(&mut ws))
            .await??
            .into_data(),
    )?;
    ensure!(
        auth["headers"]["req_id"] == subscribe && auth["errcode"] == 0,
        "企业微信认证失败"
    );
    let (tx, mut inputs) = mpsc::channel::<Value>(64);
    let reader = async {
        let mut waiters = HashMap::<String, oneshot::Sender<Result<Value>>>::new();
        let mut tick = tokio::time::interval(Duration::from_secs(25));
        let mut heartbeat = None::<String>;
        loop {
            tokio::select! {
                _ = tick.tick() => {
                    ensure!(heartbeat.is_none(), "企微心跳超时");
                    let id = uuid::Uuid::new_v4().to_string();
                    send(&mut ws, json!({"cmd":"ping","headers":{"req_id":id}})).await?;
                    heartbeat = Some(id);
                }
                r=requests.recv()=>{let Rpc(cmd,body,reply)=r.context("企微发送通道已关闭")?;
                    waiters.retain(|_,r|!r.is_closed());let id=uuid::Uuid::new_v4().to_string();
                    send(&mut ws,json!({"cmd":cmd,"headers":{"req_id":id},"body":body})).await?;waiters.insert(id,reply);
                }
                frame=next(&mut ws)=>{
                    let v:Value=serde_json::from_slice(&frame?.into_data())?;
                    let id=field(&v["headers"],"req_id")?;
                    if v["cmd"]=="aibot_msg_callback"{tx.try_send(v["body"].clone()).context("企微收件队列已满")?;}
                    else if heartbeat.as_deref()==Some(id){heartbeat=None;}
                    else if let Some(reply)=waiters.remove(id){let result=if v["errcode"]==0{Ok(v["body"].clone())}else{Err(anyhow::anyhow!("企微错误码 {}",v["errcode"].as_i64().unwrap_or(-1)))};let _=reply.send(result);}
                }
            }
        }
    };
    let consumer = async {
        while let Some(m) = inputs.recv().await {
            ingest(ch, &m).await?;
        }
        Ok(())
    };
    tokio::select! {r=reader=>r,r=consumer=>r}
}
#[derive(Clone, PartialEq, Proto)]
struct Header {
    #[prost(string, required, tag = "1")]
    key: String,
    #[prost(string, required, tag = "2")]
    value: String,
}
#[derive(Clone, PartialEq, Proto)]
struct Frame {
    #[prost(uint64, required, tag = "1")]
    seq: u64,
    #[prost(uint64, required, tag = "2")]
    log: u64,
    #[prost(int32, required, tag = "3")]
    service: i32,
    #[prost(int32, required, tag = "4")]
    method: i32,
    #[prost(message, repeated, tag = "5")]
    headers: Vec<Header>,
    #[prost(bytes, tag = "8")]
    payload: Vec<u8>,
    #[prost(string, optional, tag = "9")]
    log_new: Option<String>,
}
impl Frame {
    fn get(&self, k: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|h| h.key == k)
            .map(|h| h.value.as_str())
    }
}
async fn feishu(ch: &Channel) -> Result<()> {
    let v = json_response(
        ch.http
            .post("https://open.feishu.cn/callback/ws/endpoint")
            .json(&json!({"AppID":ch.a.id,"AppSecret":ch.a.secret})),
    )
    .await?;
    let url = reqwest::Url::parse(field(&v["data"], "URL")?)?;
    let service = url
        .query_pairs()
        .find(|(k, _)| k == "service_id")
        .context("飞书连接缺少 service_id")?
        .1
        .parse()?;
    let mut ws = open(url.as_str()).await?;
    let mut tick = tokio::time::interval(Duration::from_secs(
        v["data"]["ClientConfig"]["PingInterval"]
            .as_u64()
            .unwrap_or(90)
            .clamp(1, 300),
    ));
    let mut fragments = HashMap::<String, Vec<Option<Vec<u8>>>>::new();
    loop {
        tokio::select! {
            _ = tick.tick() => {
                let header = Header { key: "type".into(), value: "ping".into() };
                let ping = Frame { service, headers: vec![header], ..Default::default() };
                ws.send(Message::binary(ping.encode_to_vec())).await?;
            }
            frame=next(&mut ws)=>{
                let mut f=Frame::decode(next_bytes(frame?)?)?;
                if f.method!=1||f.get("type")!=Some("event"){continue;}
                let sum=f.get("sum").unwrap_or("1").parse::<usize>()?;
                if sum>1{
                    let id=f.get("message_id").context("飞书分片缺少编号")?.to_owned();
                    ensure!(sum<=128 && fragments.len()<128,"飞书分片超过上限");
                    let seq=f.get("seq").context("飞书分片缺少序号")?.parse::<usize>()?;
                    let parts=fragments.entry(id.clone()).or_insert_with(||vec![None;sum]);ensure!(parts.len()==sum && seq<sum,"飞书分片无效");
                    parts[seq]=Some(std::mem::take(&mut f.payload));if parts.iter().any(Option::is_none){continue;}
                    f.payload=fragments.remove(&id).unwrap().into_iter().flatten().flatten().collect();
                }
                let result=ingest(ch,&serde_json::from_slice(&f.payload)?).await;
                f.payload=serde_json::to_vec(&json!({"code":if result.is_ok(){200}else{500}}))?;
                ws.send(Message::binary(f.encode_to_vec())).await?;result?;
            }
        }
    }
}
fn next_bytes(m: Message) -> Result<prost::bytes::Bytes> {
    match m {
        Message::Binary(b) => Ok(b),
        _ => bail!("飞书帧格式无效"),
    }
}
