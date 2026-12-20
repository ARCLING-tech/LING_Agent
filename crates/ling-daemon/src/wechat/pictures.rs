//! iLink 图片和普通文件的传输。下载地址和媒体密钥只在内存里使用。
use aes::{
    Aes128,
    cipher::{BlockCipherDecrypt, KeyInit},
};
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
#[cfg(test)]
use crate::social_outbox::model_image;
#[cfg(test)] use image::DynamicImage;
use reqwest::{Client, Url};
use serde_json::Value;
#[cfg(test)] use std::io::Cursor;

const TRANSFER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15 * 60);
pub(super) const CDN_DOWNLOAD: &str = "https://novac2c.cdn.weixin.qq.com/c2c/download";

fn cdn_url(full: &str) -> Result<Url> {
    let url = Url::parse(full)?;
    let host = url.host_str().unwrap_or("");
    ensure!(
        url.scheme() == "https"
            && url.port().is_none()
            && url.username().is_empty()
            && url.password().is_none()
            && [".qq.com", ".wechat.com", ".qpic.cn", ".weixin.qq.com.cn"]
                .iter()
                .any(|suffix| host.ends_with(suffix)),
        "图片服务地址不受支持"
    );
    Ok(url)
}

fn download_url(media: &Value, fallback: &str) -> Result<Url> {
    if let Some(full) = media["full_url"].as_str().filter(|s| !s.is_empty()) {
        return cdn_url(full);
    }
    let param = super::required(media, "encrypt_query_param")?;
    let mut url = Url::parse(fallback)?;
    url.query_pairs_mut()
        .append_pair("encrypted_query_param", param);
    Ok(url)
}

fn decrypt(image: &Value, bytes: &mut Vec<u8>) -> Result<()> {
    let key = if let Some(hex_key) = image["aeskey"].as_str().filter(|k| !k.is_empty()) {
        hex::decode(hex_key)?
    } else if let Some(encoded) = image["media"]["aes_key"].as_str().filter(|k| !k.is_empty()) {
        let key = STANDARD.decode(encoded)?;
        if key.len() == 32 {
            hex::decode(key)?
        } else {
            key
        }
    } else {
        return Ok(());
    };
    let cipher = Aes128::new_from_slice(&key).map_err(|_| anyhow::anyhow!("图片密钥格式不正确"))?;
    ensure!(
        !bytes.is_empty() && bytes.len().is_multiple_of(16),
        "图片数据不完整"
    );
    for block in bytes.chunks_exact_mut(16) {
        cipher.decrypt_block(<&mut [u8; 16]>::try_from(block)?.into());
    }
    let padding = *bytes.last().unwrap() as usize;
    ensure!(
        (1..=16).contains(&padding)
            && bytes[bytes.len() - padding..]
                .iter()
                .all(|&v| v as usize == padding),
        "图片校验失败"
    );
    bytes.truncate(bytes.len() - padding);
    Ok(())
}

/// 下载微信图片，给模型看的同时落盘到 path（见 received_image）
pub(super) async fn load(
    http: &Client,
    image: &Value,
    path: std::path::PathBuf,
) -> Result<(String, Option<std::path::PathBuf>)> {
    let bytes = download(http, image, CDN_DOWNLOAD).await?;
    tokio::task::spawn_blocking(move || crate::social_outbox::received_image(bytes, &path))
        .await
        .context("图片处理线程退出")?
}

pub(super) async fn download(http: &Client, item: &Value, fallback: &str) -> Result<Vec<u8>> {
    let url = download_url(&item["media"], fallback)?;
    let mut response = http
        .get(url)
        .timeout(TRANSFER_TIMEOUT)
        .send()
        .await?
        .error_for_status()?;
    let limit = ling_store::WECHAT_FILE_LIMIT as usize;
    ensure!(
        response.content_length().unwrap_or(0) <= (limit + 16) as u64,
        "附件超过 100 MiB"
    );
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(bytes.len() + chunk.len() <= limit + 16, "附件超过 100 MiB");
        bytes.extend_from_slice(&chunk);
    }
    let item = item.clone();
    tokio::task::spawn_blocking(move || {
        decrypt(&item, &mut bytes)?;
        ensure!(bytes.len() <= limit, "附件超过 100 MiB");
        Ok(bytes)
    })
    .await
    .context("附件处理线程退出")?
}

/// 上传附件，返回相应的微信消息项。媒体密钥使用系统随机数。
pub(super) async fn upload(
    http: &Client,
    account: &super::Account,
    mut bytes: Vec<u8>,
    fallback: &str,
    filename: Option<&str>,
) -> Result<Value> {
    use aes::cipher::BlockCipherEncrypt;
    use md5::{Digest, Md5};
    use serde_json::json;

    let rawsize = bytes.len();
    let checksum = hex::encode(Md5::digest(&bytes));
    let mut random = [0u8; 32];
    getrandom::fill(&mut random).map_err(|_| anyhow::anyhow!("无法生成图片上传密钥"))?;
    let (key, filekey) = random.split_at(16);
    let filekey = hex::encode(filekey);
    let key_hex = hex::encode(key);
    let pad = 16 - rawsize % 16;
    bytes.resize(rawsize + pad, pad as u8);
    let size = bytes.len();
    let cipher = Aes128::new_from_slice(key).unwrap();
    for block in bytes.chunks_exact_mut(16) {
        cipher.encrypt_block(<&mut [u8; 16]>::try_from(block)?.into());
    }
    let ticket = account
        .api(
            http,
            "getuploadurl",
            json!({
                "filekey":filekey,"media_type":if filename.is_some(){3}else{1},"to_user_id":account.owner,"rawsize":rawsize,
                "rawfilemd5":checksum,"filesize":size,"no_need_thumb":true,"aeskey":key_hex
            }),
        )
        .await?;
    let url = if let Some(full) = ticket["upload_full_url"].as_str().filter(|s| !s.is_empty()) {
        cdn_url(full)?
    } else {
        let mut url = Url::parse(fallback)?;
        url.query_pairs_mut()
            .append_pair(
                "encrypted_query_param",
                super::required(&ticket, "upload_param")?,
            )
            .append_pair("filekey", &filekey);
        url
    };
    let result = http
        .post(url)
        .timeout(TRANSFER_TIMEOUT)
        .header("Content-Type", "application/octet-stream")
        .body(bytes)
        .send()
        .await
        .map_err(reqwest::Error::without_url)?;
    ensure!(
        result.status().is_success(),
        "微信附件上传失败（HTTP {}）",
        result.status().as_u16()
    );
    let param = result
        .headers()
        .get("x-encrypted-param")
        .and_then(|v| v.to_str().ok())
        .filter(|s| !s.is_empty())
        .context("微信未返回已上传附件的引用")?;
    let media =
        json!({"encrypt_query_param":param,"aes_key":STANDARD.encode(key_hex),"encrypt_type":1});
    Ok(match filename {
        Some(name) => {
            json!({"type":4,"file_item":{"media":media,"file_name":name,"len":rawsize.to_string()}})
        }
        None => json!({"type":2,"image_item":{"media":media,"mid_size":size}}),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use aes::cipher::BlockCipherEncrypt;
    use serde_json::json;

    #[test]
    fn encrypted_wechat_png_reaches_model_and_survives_pending_queue() -> Result<()> {
        let mut png = Cursor::new(Vec::new());
        DynamicImage::new_rgb8(7, 3).write_to(&mut png, image::ImageFormat::Png)?;
        let mut encrypted = png.into_inner();
        let padding = 16 - encrypted.len() % 16;
        encrypted.extend(std::iter::repeat_n(padding as u8, padding));
        let key = [42u8; 16];
        let cipher = Aes128::new_from_slice(&key).unwrap();
        for block in encrypted.chunks_exact_mut(16) {
            cipher.encrypt_block(<&mut [u8; 16]>::try_from(block)?.into());
        }
        for descriptor in [
            json!({"aeskey":hex::encode(key)}),
            json!({"media":{"aes_key":STANDARD.encode(key)}}),
            json!({"media":{"aes_key":STANDARD.encode(hex::encode(key))}}),
        ] {
            let mut plain = encrypted.clone();
            decrypt(&descriptor, &mut plain)?;
            let picture = model_image(plain)?;
            let jpeg = STANDARD.decode(picture.strip_prefix("data:image/jpeg;base64,").unwrap())?;
            let image = image::load_from_memory(&jpeg)?;
            assert_eq!((image.width(), image.height()), (7, 3));
            let temp = tempfile::tempdir()?;
            let store = ling_store::Store::open(temp.path(), "")?;
            let r = store.append_with_images(
                "user",
                json!({"text":"看图"}),
                std::slice::from_ref(&picture),
            )?;
            assert!(!r.data.to_string().contains("base64"));
            assert_eq!(store.pending_images(&r)?, vec![picture]);
            store.release_pending_images(r.seq)?;
            assert!(store.pending_images(&r).is_err());
        }
        Ok(())
    }

    #[tokio::test]
    async fn outgoing_image_is_uploaded_and_sent_to_the_bound_chat() -> Result<()> {
        transfer_roundtrip(false).await
    }

    #[tokio::test]
    async fn file_attachment_roundtrip_preserves_binary_name_and_retry_progress() -> Result<()> {
        transfer_roundtrip(true).await
    }

    async fn transfer_roundtrip(as_file: bool) -> Result<()> {
        use md5::{Digest, Md5};
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let account = super::super::Account {
            base: base.clone(),
            owner: "owner".into(),
            bot: "bot".into(),
            token: "test".into(),
        };
        let mut png = Cursor::new(Vec::new());
        DynamicImage::new_rgb8(8, 4).write_to(&mut png, image::ImageFormat::Png)?;
        let raw = if as_file {
            vec![0, 255, 1, 128, 0, 13, 10, 42]
        } else {
            png.into_inner()
        };
        let filename = "装配图 v2.STEP";
        let (sent_tx, sent_rx) = tokio::sync::oneshot::channel();
        let mut sent_tx = Some(sent_tx);
        let expected = raw.clone();
        let server = tokio::spawn(async move {
            let mut ticket = Value::Null;
            let mut ciphertext = Vec::new();
            for stage in ["getuploadurl", "upload", "sendmessage", "download"] {
                if stage == "download" && !as_file {
                    break;
                }
                let (socket, _) = listener.accept().await?;
                let mut reader = BufReader::new(socket);
                let mut headers = String::new();
                while !headers.ends_with("\r\n\r\n") {
                    ensure!(reader.read_line(&mut headers).await? > 0);
                }
                if stage == "download" {
                    assert!(
                        headers.starts_with("GET /download?encrypted_query_param=uploaded-test ")
                    );
                    assert!(!headers.to_ascii_lowercase().contains("authorization:"));
                    reader.get_mut().write_all(format!("HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",ciphertext.len()).as_bytes()).await?;
                    reader.get_mut().write_all(&ciphertext).await?;
                    break;
                }
                let n = headers
                    .lines()
                    .find_map(|s| s.strip_prefix("content-length: "))
                    .context("missing length")?
                    .parse()?;
                let mut bytes = vec![0; n];
                reader.read_exact(&mut bytes).await?;
                let (body, extra) = match stage {
                    "getuploadurl" => {
                        assert!(headers.starts_with("POST /ilink/bot/getuploadurl "));
                        ticket = serde_json::from_slice(&bytes)?;
                        assert_eq!(ticket["rawfilemd5"], hex::encode(Md5::digest(&expected)));
                        assert_eq!(ticket["to_user_id"], "owner");
                        assert_eq!(ticket["media_type"], if as_file { 3 } else { 1 });
                        (r#"{"ret":0,"upload_param":"abc+/="}"#, "")
                    }
                    "upload" => {
                        assert!(headers.starts_with(
                            "POST /upload?encrypted_query_param=abc%2B%2F%3D&filekey="
                        ));
                        assert!(!headers.to_ascii_lowercase().contains("authorization:"));
                        assert_eq!(ticket["filesize"], bytes.len());
                        ciphertext = bytes;
                        ("", "x-encrypted-param: uploaded-test\r\n")
                    }
                    _ => {
                        assert!(headers.starts_with("POST /ilink/bot/sendmessage "));
                        let data: Value = serde_json::from_slice(&bytes)?;
                        let msg = &data["msg"];
                        let item = &msg["item_list"][0];
                        assert_eq!(msg["context_token"], "test-context");
                        assert_eq!(msg["to_user_id"], "owner");
                        assert_eq!(item["type"], if as_file { 4 } else { 2 });
                        let payload = if as_file {
                            assert_eq!(item["file_item"]["file_name"], filename);
                            assert_eq!(item["file_item"]["len"], expected.len().to_string());
                            &item["file_item"]
                        } else {
                            &item["image_item"]
                        };
                        assert_eq!(payload["media"]["encrypt_query_param"], "uploaded-test");
                        assert_eq!(
                            payload["media"]["aes_key"],
                            STANDARD.encode(ticket["aeskey"].as_str().unwrap())
                        );
                        let mut plain = ciphertext.clone();
                        decrypt(payload, &mut plain)?;
                        assert_eq!(plain, expected);
                        sent_tx.take().unwrap().send(item.clone()).unwrap();
                        (r#"{"ret":0}"#, "")
                    }
                };
                reader.get_mut().write_all(format!("HTTP/1.1 200 OK\r\nConnection: close\r\n{extra}Content-Length: {}\r\n\r\n{body}",body.len()).as_bytes()).await?;
            }
            Ok::<_, anyhow::Error>(())
        });
        let http = Client::new();
        let temp = tempfile::tempdir()?;
        let store = ling_store::Store::open(temp.path(), "")?;
        let id = format!("wx-{}", super::super::digest(&["example"]));
        let input = store.append("user", json!({"source":"wechat","client_id":id}))?;
        ling_store::private_write(&temp.path().join(id), b"test-context")?;
        let mut pictures = Vec::new();
        let mut files = Vec::new();
        if as_file {
            let source = temp.path().join(filename);
            std::fs::write(&source, &raw)?;
            files.push(store.stage_reply_file(&source,ling_store::WECHAT_FILE_LIMIT)?);
            std::fs::write(&source, b"updated after attachment")?;
        } else {
            pictures.push(format!("data:image/png;base64,{}", STANDARD.encode(&raw)));
        }
        let record = store.append_with_attachments(
            if as_file { "wechat_attachments" } else { "turn_done" },
            json!({"wechat_input":input.seq}),
            &pictures,
            files,
        )?;
        let cdn = format!("{base}/upload");
        super::super::flush(&http, &account, temp.path(), &store, &cdn).await?;
        let item = sent_rx.await?;
        if as_file {
            let msg = json!({"message_type":1,"from_user_id":"owner","context_token":"ctx","message_id":5,"item_list":[item]});
            assert!(account.incoming(&msg).is_some());
            let f = &msg["item_list"][0]["file_item"];
            assert_eq!(super::super::received_name(f), filename);
            assert_eq!(
                super::super::received_name(&json!({"file_name":"../../x/../安全.txt"})),
                "安全.txt"
            );
            let saved = temp.path().join("received").join(filename);
            super::super::save_received_file(&http, f, &saved, &format!("{base}/download")).await?;
            assert_eq!(std::fs::read(&saved)?, raw);
            super::super::save_received_file(&http, f, &saved, &format!("{base}/download")).await?;
            assert!(!store.pending_file_path(record.seq, 0).exists());
        }
        server.await??;
        super::super::flush(&http, &account, temp.path(), &store, &cdn).await?;
        if !as_file {
            assert!(store.pending_images(&record).is_err());
        }
        Ok(())
    }

    #[test]
    fn supports_both_cdn_address_forms() -> Result<()> {
        let url = download_url(&json!({"encrypt_query_param":"a+b/="}), CDN_DOWNLOAD)?;
        assert_eq!(url.query_pairs().next().unwrap().1, "a+b/=");
        let full = "https://novac2c.cdn.weixin.qq.com/c2c/download?key=example";
        assert_eq!(
            download_url(&json!({"full_url":full}), CDN_DOWNLOAD)?.as_str(),
            full
        );
        Ok(())
    }
}
