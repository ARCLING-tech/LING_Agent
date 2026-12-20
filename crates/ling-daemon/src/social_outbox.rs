use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use ling_protocol::Event;
use ling_store::{Store, private_write};
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, fs, path::Path, time::Duration};
use tokio::{sync::broadcast, time::sleep};

pub(super) enum Part<'a> {
    Text(&'a str),
    Photo(Vec<u8>),
    Document(&'a str, Vec<u8>),
}
pub(super) trait Transport: Sync {
    fn source(&self) -> &'static str;
    /// 仅接受当前账号已登记的入站消息编号。
    fn context(&self, dir: &Path, id: &str) -> Result<Option<String>>;
    fn owner_context(&self, dir: &Path, store: &Store) -> Result<String> {
        for r in store.all_records()?.iter().rev().filter(|r| r.kind == "user" && r.data["source"] == self.source()) {
            if let Some(id) = r.data["client_id"].as_str() && let Some(ctx) = self.context(dir, id)? { return Ok(ctx); }
        }
        anyhow::bail!("缺少当前绑定账号的私聊上下文，请先从该渠道发一条消息")
    }
    async fn send(&self, context: &str, id: &str, part: Part<'_>) -> Result<()>;
    /// 平台明确拒收、重试也不会成功的错误（例如微信超过额度的 -2）：这条回复跳过，不卡住后面的回复。
    fn rejected(&self, _error: &anyhow::Error) -> bool {
        false
    }
}

/// 发送一部分；平台明确拒收时记日志、清掉这条的暂存附件、把进度推到下一条，并跳到下一条记录。
macro_rules! send_or_skip {
    ($next:lifetime, $channel:expr, $store:expr, $path:expr, $sent:expr, $record:expr, $files:expr, $send:expr) => {
        match $send.await {
            Ok(()) => {}
            Err(e) if $channel.rejected(&e) => {
                let _ = $store.log(&format!("{} 第 {} 条回复被平台拒收，已跳过：{e}", $channel.source(), $record.seq));
                let _ = $store.release_pending_images($record.seq);
                for index in 0..$files {
                    let _ = fs::remove_file($store.pending_file_path($record.seq, index));
                }
                $sent = Sent { seq: $record.seq + 1, parts: 0 };
                private_write(&$path, &serde_json::to_vec(&$sent)?)?;
                continue $next;
            }
            Err(e) => return Err(e),
        }
    };
}
#[derive(Serialize, Deserialize, Default)]
struct Sent {
    seq: u64,
    parts: usize,
}

pub(super) async fn flush<T: Transport>(channel: &T, dir: &Path, store: &Store) -> Result<()> {
    let source = channel.source();
    let input_key = format!("{source}_input");
    let reply_key = format!("{source}_reply");
    let batch_kind = format!("{source}_attachments");
    let path = dir.join("sent.json");
    let mut sent: Sent = if path.try_exists()? {
        serde_json::from_slice(&fs::read(&path)?)?
    } else {
        Sent::default()
    };
    let records = store.all_records()?;
    let inputs: HashMap<_, _> = records
        .iter()
        .filter(|r| r.kind == "user" && r.data["source"] == source)
        .filter_map(|r| Some((r.seq, r.data["client_id"].as_str()?)))
        .collect();
    'records: for record in &records {
        let grok_result = record.kind == "user" && record.data["source"] == "grok" && record.data["grok_kind"] == "grok_incoming";
        let dot_result = record.kind == "user" && record.data["source"] == "dot" && record.data["phase"] == "final";
        if record.seq < sent.seq || (record.kind != "turn_done" && record.kind != batch_kind && record.kind != "grok_incoming" && !grok_result && !dot_result) {
            continue;
        }
        let Some(id) = record.data[&input_key]
            .as_u64()
            .and_then(|s| inputs.get(&s))
        else {
            continue;
        };
        // 只认本账号已接收、已保存回复令牌的消息，换绑后绝不投递旧账号的回复。
        let Some(context) = channel.context(dir, id)? else {
            continue;
        };
        let text = record.data[&reply_key].as_str().unwrap_or_default();
        let image_count = record.data["image_count"].as_u64().unwrap_or(0) as usize;
        let file_count = record.data["file_names"].as_array().map_or(0, Vec::len);
        if image_count > 0 {
            let done = if sent.seq == record.seq {
                sent.parts.min(image_count)
            } else {
                0
            };
            if done < image_count {
                let images = store.pending_images(record)?;
                ensure!(images.len() == image_count, "待发送图片数量不符");
                for (index, image) in images.iter().enumerate().skip(done) {
                    let payload = image
                        .split_once(";base64,")
                        .filter(|(mime, _)| mime.starts_with("data:image/"))
                        .context("未取得回复图片")?
                        .1;
                    let client_id = format!("ling-img-{}-{}-{index}", &id[3..19], record.seq);
                    send_or_skip!('records, channel, store, path, sent, record, file_count,
                        channel.send(&context, &client_id, Part::Photo(STANDARD.decode(payload)?)));
                    sent = Sent {
                        seq: record.seq,
                        parts: index + 1,
                    };
                    private_write(&path, &serde_json::to_vec(&sent)?)?;
                }
            }
            store.release_pending_images(record.seq)?;
        }
        let files = record.data["file_names"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        for (index, name) in files.iter().enumerate() {
            let part = image_count + index;
            let spool = store.pending_file_path(record.seq, index);
            if sent.seq != record.seq || sent.parts <= part {
                let bytes = tokio::fs::read(&spool)
                    .await
                    .context("待发文件无法读取")?;
                let name = name.as_str().context("附件文件名无效")?;
                let client_id = format!("ling-file-{}-{}-{index}", &id[3..19], record.seq);
                send_or_skip!('records, channel, store, path, sent, record, file_count,
                    channel.send(&context, &client_id, Part::Document(name, bytes)));
                sent = Sent {
                    seq: record.seq,
                    parts: part + 1,
                };
                private_write(&path, &serde_json::to_vec(&sent)?)?;
            }
            if spool.try_exists()? {
                fs::remove_file(spool)?;
            }
        }
        let mut chars = text.chars();
        for part in image_count + files.len().. {
            let chunk: String = chars.by_ref().take(1000).collect();
            if chunk.is_empty() {
                break;
            }
            if sent.seq == record.seq && part < sent.parts {
                continue;
            }
            let client_id = format!("ling-{}-{}-{part}", &id[3..19], record.seq);
            send_or_skip!('records, channel, store, path, sent, record, file_count,
                channel.send(&context, &client_id, Part::Text(&chunk)));
            sent = Sent {
                seq: record.seq,
                parts: part + 1,
            };
            private_write(&path, &serde_json::to_vec(&sent)?)?;
        }
    }
    Ok(())
}

pub(super) async fn deliver<T: Transport>(
    channel: &T,
    dir: &Path,
    store: &Store,
    mut events: broadcast::Receiver<Event>,
) -> Result<()> {
    let mut channel_turn = true;
    loop {
        if let Err(e) = flush(channel, dir, store).await {
            let _ = store.log(&format!("{} 回复尚未送达：{e}", channel.source()));
            sleep(Duration::from_secs(30)).await;
            continue;
        }
        loop {
            match events.recv().await {
                Ok(Event::MessageStarted { source, .. }) => {
                    channel_turn = source == channel.source()
                }
                Ok(Event::Route { source }) => channel_turn |= source == channel.source(),
                Ok(Event::MessageDone { .. }) if channel_turn => break,
                Ok(Event::Notice {kind,..}) if kind == "grok_incoming" || kind == "dot_final" => break,
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    channel_turn = true;
                    break;
                }
                Err(broadcast::error::RecvError::Closed) => return Ok(()),
                _ => {}
            }
        }
    }
}

/// 社交渠道收到的图片：给模型看的同时落盘到 Input，存的是转正方向、长边≤2048 的 JPEG（view_image 能打开），
/// 这样 LING 能把路径交给子 Agent、生图或转发。落盘失败不影响 LING 看图，返回的路径为 None。
pub(super) fn received_image(bytes: Vec<u8>, path: &Path) -> Result<(String, Option<std::path::PathBuf>)> {
    let picture = model_image(bytes)?;
    let saved = (|| -> Result<()> {
        if path.is_file() {
            return Ok(());
        }
        let jpeg = STANDARD.decode(picture.strip_prefix("data:image/jpeg;base64,").context("图片编码异常")?)?;
        fs::create_dir_all(path.parent().context("图片路径无效")?)?;
        private_write(path, &jpeg)
    })();
    Ok((picture, saved.ok().map(|_| path.to_path_buf())))
}

pub(super) fn model_image(bytes: Vec<u8>) -> Result<String> {
    use image::{DynamicImage, ImageDecoder, ImageReader, codecs::jpeg::JpegEncoder};
    use std::io::Cursor;
    let mut reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(256 * 1024 * 1024);
    reader.limits(limits);
    let mut decoder = reader.into_decoder()?;
    ensure!(decoder.total_bytes() <= 256 * 1024 * 1024, "图片解码后太大");
    let orientation = decoder.orientation()?;
    let mut image = DynamicImage::from_decoder(decoder)?;
    image.apply_orientation(orientation);
    if image.width().max(image.height()) > 2048 {
        image = image.thumbnail(2048, 2048);
    }
    let mut jpeg = Vec::new();
    JpegEncoder::new_with_quality(&mut jpeg, 88).encode_image(&image.to_rgb8())?;
    Ok(format!("data:image/jpeg;base64,{}", STANDARD.encode(jpeg)))
}
