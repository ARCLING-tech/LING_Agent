use super::*;
use axum::{
    Router,
    body::Bytes,
    http::Uri,
    response::{IntoResponse, Response},
};
use std::net::SocketAddr;
use tokio::net::TcpListener;

tokio::task_local! {static MOCK:SocketAddr;}
// 保留正式请求的方法、路径、查询、认证和请求体，只把网络目的地替换成本机。
pub(super) fn redirect(r: RequestBuilder) -> Result<RequestBuilder> {
    let Ok(addr) = MOCK.try_with(|a| *a) else {
        return Ok(r);
    };
    let (http, request) = r.build_split();
    let mut request = request?;
    let url = request.url_mut();
    url.set_scheme("http").unwrap();
    url.set_host(Some("127.0.0.1"))?;
    url.set_port(Some(addr.port())).unwrap();
    Ok(RequestBuilder::from_parts(http, request))
}
fn channel(
    name: &'static str,
    dir: &Path,
) -> (
    Channel,
    mpsc::Receiver<Command>,
    mpsc::Receiver<sockets::Rpc>,
) {
    let (commands, rx) = mpsc::channel(8);
    let (rpc, requests) = mpsc::channel(8);
    let (events, _) = tokio::sync::broadcast::channel(16);
    let extra = if name == "whatsapp" {
        vec!["signature".into(), "verify".into()]
    } else {
        vec!["sandbox".into()]
    };
    (
        Channel {
            name,
            a: Account {
                id: "101".into(),
                secret: "mock".into(),
                extra,
                generation: "one".into(),
                pairing: "pair".into(),
            },
            dir: dir.into(),
            http: Client::builder().no_proxy().build().unwrap(),
            input: Mutex::new(()),
            token_cache: Mutex::new(None),
            state: State {
                token: String::new(),
                commands,
                events,
                routes: Default::default(),
                stop: Default::default(),
            },
            rpc,
        },
        rx,
        requests,
    )
}
fn event(name: &str, sender: &str, text: &str) -> Value {
    match name {
        "feishu" => {
            json!({"header":{"event_type":"im.message.receive_v1"},"event":{"sender":{"sender_type":"user","sender_id":{"open_id":sender}},"message":{"chat_type":"p2p","message_type":"text","message_id":"mid","content":json!({"text":text}).to_string()}}})
        }
        "dingtalk" => {
            json!({"conversationType":"1","senderStaffId":sender,"msgId":"mid","msgtype":"text","text":{"content":text}})
        }
        "wecom" => {
            json!({"chattype":"single","from":{"userid":sender},"msgid":"mid","msgtype":"text","text":{"content":text}})
        }
        "qq" => {
            json!({"t":"C2C_MESSAGE_CREATE","d":{"author":{"user_openid":sender},"id":"mid","content":text}})
        }
        _ => json!({"type":"text","from":sender,"id":"mid","text":{"body":text}}),
    }
}
fn png() -> Vec<u8> {
    let mut out = std::io::Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(2, 2)
        .write_to(&mut out, image::ImageFormat::Png)
        .unwrap();
    out.into_inner()
}
async fn mock(uri: Uri, body: Bytes) -> Response {
    let p = uri.path();
    let v = match p {
        "/open-apis/auth/v3/tenant_access_token/internal" => json!({"tenant_access_token":"ok"}),
        "/v1.0/oauth2/accessToken" => json!({"accessToken":"ok"}),
        "/app/getAppAccessToken" => json!({"access_token":"ok"}),
        "/open-apis/im/v1/messages" => {
            let v: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(v["receive_id"], "me");
            json!({"code":0})
        }
        "/v1.0/robot/oToMessages/batchSend" => {
            let v: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(v["userIds"], json!(["me"]));
            json!({"processQueryKey":"ok"})
        }
        "/v2/users/me/messages" => {
            let v: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(v["msg_id"], "mid");
            json!({"id":"sent"})
        }
        "/v23.0/101/messages" => {
            let v: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(v["to"], "me");
            json!({"messages":[{"id":"sent"}]})
        }
        "/open-apis/im/v1/images"
        | "/open-apis/im/v1/files"
        | "/media/upload"
        | "/v23.0/101/media" => {
            assert!(body.windows(4).any(|b| b == b"data") || body.windows(3).any(|b| b == b"PNG"));
            json!({"code":0,"data":{"image_key":"img","file_key":"file"},"media_id":"media","id":"media"})
        }
        "/v2/users/me/files" => {
            let v: Value = serde_json::from_slice(&body).unwrap();
            assert!(!field(&v, "file_data").unwrap().is_empty());
            assert!(matches!(v["file_type"].as_i64(), Some(1 | 4)));
            json!({"file_info":"media"})
        }
        "/v1.0/robot/messageFiles/download" => {
            let v: Value = serde_json::from_slice(&body).unwrap();
            let path = if v["downloadCode"] == "img" {
                "img"
            } else {
                "download"
            };
            json!({"downloadUrl":format!("https://api.dingtalk.com/{path}")})
        }
        "/v23.0/img" => json!({"url":"https://lookaside.fbsbx.com/img"}),
        "/img" | "/open-apis/im/v1/messages/mid/resources/img" => return png().into_response(),
        "/v23.0/file" => json!({"url":"https://lookaside.fbsbx.com/download"}),
        "/download" | "/open-apis/im/v1/messages/mid/resources/file" => {
            return b"data".as_slice().into_response();
        }
        _ => panic!("未预期的模拟接口 {p}"),
    };
    v.to_string().into_response()
}
#[tokio::test]
async fn private_pairing_delivery_and_media_for_five_platforms() -> Result<()> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let addr = listener.local_addr()?;
    let server = tokio::spawn(async move {
        axum::serve(listener, Router::new().fallback(mock))
            .await
            .unwrap()
    });
    MOCK.scope(addr, async {
        for name in NAMES {
            let temp = tempfile::tempdir()?;
            let (ch, mut commands, mut requests) = channel(name, temp.path());
            let rpc = tokio::spawn(async move {
                while let Some(sockets::Rpc(cmd, body, reply)) = requests.recv().await {
                    let v = match cmd {
                        "aibot_upload_media_init" => json!({"upload_id":"upload"}),
                        "aibot_upload_media_chunk" => {
                            assert_eq!(body["upload_id"], "upload");
                            Value::Null
                        }
                        "aibot_upload_media_finish" => json!({"media_id":"media"}),
                        "aibot_send_msg" => {
                            assert_eq!(body["chatid"], "me");
                            Value::Null
                        }
                        _ => panic!("非预期企微命令"),
                    };
                    reply.send(Ok(v)).unwrap();
                }
            });
            let parsed = |sender, text| {
                events::parse(name, &event(name, sender, text))
                    .unwrap()
                    .unwrap()
            };
            ch.ingest(parsed("guest", "普通消息")).await?;
            assert!(!temp.path().join("owner").exists());
            ch.ingest(parsed("me", "/start pair")).await?;
            assert_eq!(fs::read_to_string(temp.path().join("owner"))?, "me");
            ch.ingest(parsed("guest", "/start pair")).await?;
            assert!(commands.try_recv().is_err());
            let mut m = parsed("me", "普通文件");
            m.attachments.push(Attachment {
                key: if matches!(name, "wecom" | "qq") {
                    "https://cdn.qq.com/download".into()
                } else {
                    "file".into()
                },
                image: false,
                name: "样本.pdf".into(),
                aes: String::new(),
            });
            m.attachments.push(Attachment {
                key: if matches!(name, "wecom" | "qq") {
                    "https://cdn.qq.com/img".into()
                } else {
                    "img".into()
                },
                image: true,
                name: String::new(),
                aes: String::new(),
            });
            let receive = async {
                let c = commands.recv().await.unwrap();
                assert!(
                    c.images
                        .first()
                        .unwrap()
                        .starts_with("data:image/jpeg;base64,")
                );
                let Method::SendMessage {
                    text,
                    source,
                    client_id,
                    ..
                } = c.method
                else {
                    panic!()
                };
                assert_eq!(source, name);
                let (_, encoded) = text.split_once("收到文件，本机路径 ").unwrap();
                let path: PathBuf = serde_json::from_str(encoded.lines().next().unwrap()).unwrap();
                assert_eq!(fs::read(path).unwrap(), b"data");
                if !c.images.is_empty() {
                    let (_, encoded) = text.split_once("收到图片，本机路径 ").unwrap();
                    let path: PathBuf =
                        serde_json::from_str(encoded.lines().next().unwrap()).unwrap();
                    assert!(image::load_from_memory(&fs::read(path).unwrap()).is_ok());
                }
                let ctx = ch
                    .context(temp.path(), &client_id.unwrap())
                    .unwrap()
                    .unwrap();
                assert_eq!(serde_json::from_str::<Route>(&ctx).unwrap().peer, "me");
                c.reply.send(Ok(Value::Null)).unwrap();
            };
            let (accepted, _) = tokio::join!(ch.ingest(m), receive);
            accepted?;
            let route = Route {
                peer: "me".into(),
                mid: "mid".into(),
            };
            ch.send_part(&route, "file", Part::Document("样本.pdf", b"data".to_vec()))
                .await?;
            ch.send_part(&route, "photo", Part::Photo(png())).await?;
            drop(ch);
            rpc.await?;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await?;
    server.abort();
    Ok(())
}
#[test]
fn groups_are_ignored_and_private_file_events_decode() -> Result<()> {
    let mut fs = event("feishu", "me", "a");
    fs["event"]["message"]["chat_type"] = json!("group");
    let mut dd = event("dingtalk", "me", "a");
    dd["conversationType"] = json!("2");
    let mut wc = event("wecom", "me", "a");
    wc["chattype"] = json!("group");
    let mut qq = event("qq", "me", "a");
    qq["t"] = json!("GROUP_AT_MESSAGE_CREATE");
    for (name, v) in [("feishu", fs), ("dingtalk", dd), ("wecom", wc), ("qq", qq)] {
        assert!(events::parse(name, &v)?.is_none());
    }
    let mut fs = event("feishu", "me", "");
    fs["event"]["message"]["message_type"] = json!("file");
    fs["event"]["message"]["content"] =
        json!(json!({"file_key":"f","file_name":"a.pdf"}).to_string());
    let mut dd = event("dingtalk", "me", "");
    dd["msgtype"] = json!("file");
    dd["content"] = json!({"downloadCode":"f","fileName":"a.pdf"});
    let mut wc = event("wecom", "me", "");
    wc["msgtype"] = json!("file");
    wc["file"] = json!({"url":"f","aeskey":"key"});
    let mut qq = event("qq", "me", "");
    qq["d"]["attachments"] =
        json!([{"content_type":"application/pdf","filename":"a.pdf","url":"f"}]);
    let wa =
        json!({"from":"me","id":"mid","type":"document","document":{"id":"f","filename":"a.pdf"}});
    for (name, v) in NAMES.into_iter().zip([fs, dd, wc, qq, wa]) {
        let m = events::parse(name, &v)?.unwrap();
        assert_eq!(m.attachments.len(), 1);
        assert_eq!(m.attachments[0].key, "f");
    }
    Ok(())
}
