use super::*;
fn value(v: &Value, key: &str) -> String {
    v[key].as_str().unwrap_or_default().to_owned()
}
fn attachment(v: &Value, key: &str, name: &str, image: bool) -> Option<Attachment> {
    Some(Attachment {
        image,
        name: value(v, name),
        key: v[key].as_str()?.to_owned(),
        aes: value(v, "aeskey"),
    })
}
pub(super) fn parse(name: &str, v: &Value) -> Result<Option<Incoming>> {
    let mut files = Vec::new();
    let (peer, mid, text) = match name {
        "feishu" => {
            let e = &v["event"];
            let m = &e["message"];
            if v["header"]["event_type"] != "im.message.receive_v1"
                || m["chat_type"] != "p2p"
                || e["sender"]["sender_type"] != "user"
            {
                return Ok(None);
            }
            let content: Value = serde_json::from_str(field(m, "content")?)?;
            let kind = field(m, "message_type")?;
            if matches!(kind, "image" | "file") {
                files.extend(attachment(
                    &content,
                    if kind == "image" {
                        "image_key"
                    } else {
                        "file_key"
                    },
                    "file_name",
                    kind == "image",
                ));
            }
            (
                field(&e["sender"]["sender_id"], "open_id")?,
                field(m, "message_id")?,
                value(&content, "text"),
            )
        }
        "dingtalk" => {
            if v["conversationType"] != "1" {
                return Ok(None);
            }
            let kind = field(v, "msgtype")?;
            if matches!(kind, "picture" | "file") {
                files.extend(attachment(
                    &v["content"],
                    "downloadCode",
                    "fileName",
                    kind == "picture",
                ));
            }
            (
                field(v, "senderStaffId")?,
                field(v, "msgId")?,
                value(&v["text"], "content"),
            )
        }
        "wecom" => {
            if v["chattype"] != "single" {
                return Ok(None);
            }
            let mut text = String::new();
            let items = if v["msgtype"] == "mixed" {
                v["mixed"]["msg_item"]
                    .as_array()
                    .map(Vec::as_slice)
                    .unwrap_or_default()
            } else {
                std::slice::from_ref(v)
            };
            for item in items {
                let kind = field(item, "msgtype")?;
                if matches!(kind, "image" | "file") {
                    files.extend(attachment(&item[kind], "url", "filename", kind == "image"));
                } else if kind == "text" {
                    text.push_str(&value(&item["text"], "content"));
                }
            }
            (field(&v["from"], "userid")?, field(v, "msgid")?, text)
        }
        "qq" => {
            if v["t"] != "C2C_MESSAGE_CREATE" {
                return Ok(None);
            }
            let m = &v["d"];
            for f in m["attachments"].as_array().into_iter().flatten() {
                files.extend(attachment(
                    f,
                    "url",
                    "filename",
                    value(f, "content_type").starts_with("image/"),
                ));
            }
            (
                field(&m["author"], "user_openid")?,
                field(m, "id")?,
                value(m, "content"),
            )
        }
        "whatsapp" => {
            if !v["group_id"].is_null() || !v["group"].is_null() {
                return Ok(None);
            }
            let kind = field(v, "type")?;
            if matches!(kind, "image" | "document") {
                files.extend(attachment(&v[kind], "id", "filename", kind == "image"));
            }
            let text = if kind == "text" {
                value(&v[kind], "body")
            } else {
                value(&v[kind], "caption")
            };
            (field(v, "from")?, field(v, "id")?, text)
        }
        _ => bail!("未知渠道"),
    };
    Ok(Some(Incoming {
        route: Route {
            peer: peer.into(),
            mid: mid.into(),
        },
        text,
        attachments: files,
    }))
}
