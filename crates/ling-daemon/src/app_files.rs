//! send_reply 发到 远程网页的「消息」页：没有推送，记一条 app_message，页面刷新时显示。
//! 图片、文件复制到统一文件夹 Output/App/<编号>/<文件名>（记录里写 out/<编号>/<文件名>），页面经 LING 后台（要设备登录）取。
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use ling_store::Store;
use serde_json::{Value, json};
use std::path::Path;

const FILE_LIMIT: u64 = 100 * 1024 * 1024;
/// 统一文件夹里的文件留多久：超过一个月自动清理，LongTerm 不清
pub const KEEP: std::time::Duration = std::time::Duration::from_secs(30 * 24 * 3600);

/// 文件的「新旧」：修改时间和放进来的时间（ctime）取晚的，免得解压、cp -p 带来的旧时间被马上清掉
fn age(meta: &std::fs::Metadata) -> Option<std::time::Duration> {
    #[cfg(unix)]
    let changed = { use std::os::unix::fs::MetadataExt; std::time::UNIX_EPOCH + std::time::Duration::from_secs(meta.ctime().max(0) as u64) };
    // Windows 没有 ctime：用创建时间（放进来的时间）代替
    #[cfg(not(unix))]
    let changed = meta.created().unwrap_or(std::time::UNIX_EPOCH);
    let newest = meta.modified().ok().map_or(changed, |m| m.max(changed));
    newest.elapsed().ok()
}

/// 删掉超过 keep 的文件，再删空文件夹（各大类文件夹本身留着）；返回删了几个文件
fn sweep_dir(dir: &Path, keep: std::time::Duration, top: bool) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else { return 0 };
    let mut removed = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else { continue };
        if meta.is_dir() {
            removed += sweep_dir(&path, keep, false);
        } else if age(&meta).is_some_and(|a| a > keep) && std::fs::remove_file(&path).is_ok() {
            removed += 1;
        }
    }
    if !top {
        let _ = std::fs::remove_dir(dir); // 只有空了才删得掉
    }
    removed
}

/// 清理统一文件夹（除 LongTerm）里超过 keep 的文件
pub fn sweep(root: &Path, keep: std::time::Duration) -> usize {
    let Ok(entries) = std::fs::read_dir(root) else { return 0 };
    let mut removed = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        if entry.file_name() == ling_store::LONG_TERM { continue; }
        match std::fs::symlink_metadata(&path) {
            Ok(m) if m.is_dir() => removed += sweep_dir(&path, keep, ling_store::FILE_FOLDERS.iter().any(|f| entry.file_name() == *f)),
            Ok(m) if age(&m).is_some_and(|a| a > keep) => if std::fs::remove_file(&path).is_ok() { removed += 1 },
            _ => {}
        }
    }
    removed
}

/// 开机建好统一文件夹的几个大类并清一次，之后每天清一次
pub async fn clean_daily(store: Store) {
    let root = ling_store::files_root(&store.home());
    for f in ling_store::FILE_FOLDERS { let _ = std::fs::create_dir_all(root.join(f)); }
    loop {
        let n = sweep(&root, KEEP);
        if n > 0 {
            let _ = store.log(&format!("{} 里超过 30 天的文件已清理 {n} 个", root.display()));
        }
        tokio::time::sleep(std::time::Duration::from_secs(24 * 3600)).await;
    }
}

fn ext(mime: &str) -> &'static str {
    match mime {
        "image/png" => "png",
        "image/gif" => "gif",
        "image/webp" => "webp",
        _ => "jpg",
    }
}

/// data:image/...;base64,... → (字节, 扩展名)
fn decode(url: &str) -> Result<(Vec<u8>, &'static str)> {
    let (head, b64) = url.split_once(";base64,").context("图片格式不对")?;
    let mime = head.strip_prefix("data:").context("图片格式不对")?;
    Ok((STANDARD.decode(b64)?, ext(mime)))
}

pub async fn deliver(store: &Store, args: &Value, image: Option<String>) -> Result<Value> {
    let text = args["text"].as_str().unwrap_or("").trim().to_owned();
    ensure!(text.chars().count() <= 4000, "单条最多 4000 字，可分次发送");
    let id = uuid::Uuid::new_v4().simple().to_string();
    let dir = ling_store::files_root(&store.home()).join(ling_store::OUTPUT).join("App").join(&id);
    let save = |name: &str, bytes: &[u8]| -> Result<String> {
        std::fs::create_dir_all(&dir)?;
        std::fs::write(dir.join(name), bytes)?;
        Ok(format!("out/{id}/{name}"))
    };
    let (file, name, is_image) = match args["kind"].as_str() {
        Some("text") => {
            ensure!(!text.is_empty(), "缺少正文");
            (None, None, false)
        }
        Some(kind @ ("image" | "screen")) => {
            let url = match kind {
                "image" => image.context("image 要给 image_path（PNG、JPEG、GIF 或 WebP）")?,
                _ => ling_tools::desktop::capture_for_reply().await?,
            };
            let (bytes, ext) = decode(&url)?;
            let name = format!("{kind}.{ext}");
            (Some(save(&name, &bytes)?), Some(name), true)
        }
        Some("file") => {
            let path = Path::new(args["file_path"].as_str().context("缺少文件路径")?);
            ensure!(path.is_absolute(), "请给文件绝对路径");
            let meta = std::fs::metadata(path).with_context(|| format!("文件不存在：{}", path.display()))?;
            ensure!(meta.is_file() && meta.len() <= FILE_LIMIT, "只能发 100 MB 以内的普通文件");
            let name = path.file_name().and_then(|s| s.to_str()).context("文件名无效")?.replace('/', "_");
            std::fs::create_dir_all(&dir)?;
            std::fs::copy(path, dir.join(&name))?;
            let image = matches!(name.rsplit('.').next().map(str::to_ascii_lowercase).as_deref(), Some("jpg" | "jpeg" | "png" | "gif" | "webp" | "heic"));
            (Some(format!("out/{id}/{name}")), Some(name), image)
        }
        _ => bail!("远程网页支持 text、image、screen、file"),
    };
    store.append("app_message", json!({"text":text,"file":file,"name":name,"image":is_image}))?;
    Ok(json!("已放进远程网页的「消息」页（没有推送，用户打开网页才看得到）"))
}

#[cfg(test)]
mod tests {
    #[test]
    fn sweep_removes_only_old_files_outside_keep() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let old_file = root.join("Input/微信/a/1/old.jpg");
        let new_file = root.join("Output/new.txt");
        let kept = root.join("LongTerm/old.pdf");
        for f in [&old_file, &new_file, &kept] { std::fs::create_dir_all(f.parent().unwrap()).unwrap(); std::fs::write(f, b"x").unwrap(); }
        // 改不了 ctime，用 0 天的保留期模拟「都过期了」，看保留和大类文件夹是否留着
        assert_eq!(super::sweep(root, std::time::Duration::from_secs(3600)), 0);
        std::thread::sleep(std::time::Duration::from_millis(1100));
        assert_eq!(super::sweep(root, std::time::Duration::from_secs(1)), 2);
        assert!(!old_file.exists() && !new_file.exists() && kept.exists());
        assert!(!root.join("Input/微信").exists(), "空文件夹删掉");
        assert!(root.join("Input").is_dir() && root.join("Output").is_dir(), "大类文件夹留着");
    }
    #[tokio::test]
    async fn app_gets_text_and_image_records() {
        let dir = tempfile::tempdir().unwrap();
        let store = ling_store::Store::open(dir.path(), "").unwrap();
        super::deliver(&store, &serde_json::json!({"kind":"text","text":"你好"}), None).await.unwrap();
        let png = format!("data:image/png;base64,{}", base64::Engine::encode(&base64::engine::general_purpose::STANDARD, b"\x89PNG\r\n\x1a\nxx"));
        super::deliver(&store, &serde_json::json!({"kind":"image","text":"看图"}), Some(png)).await.unwrap();
        let rows = store.history(None, 10).unwrap();
        assert_eq!(rows[0].data["text"], "你好");
        let file = rows[1].data["file"].as_str().unwrap();
        assert!(file.starts_with("out/") && file.ends_with("/image.png"));
        assert!(ling_store::files_root(dir.path()).join("Output/App").join(file.trim_start_matches("out/")).is_file());
        assert_eq!(rows[1].data["image"], true);
        assert!(super::deliver(&store, &serde_json::json!({"kind":"text","text":" "}), None).await.is_err());
    }
}
