pub mod desk_hold;
mod chat;
mod clock;
pub use clock::Clock;
mod state;
pub use state::{Task, ScheduledTask};
use anyhow::{Context, Result};
use chrono::{Local, Utc};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{fs::{self, OpenOptions}, io::{BufRead, BufReader, Write}, path::{Path, PathBuf}, sync::{Arc, Mutex}};

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    #[serde(skip_serializing_if = "Modules::is_default")]
    pub modules: Modules,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub providers: Vec<Backend>,
    #[serde(skip_serializing_if = "Remote::is_default")]
    pub remote: Remote,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallback_channel: Option<String>,
    pub models: Models,
    pub daemon: Daemon,
    pub tasks: Tasks,
    pub schedule: Schedule,
    pub workers: Workers,
    #[serde(skip_serializing_if = "Voice::is_default")]
    pub voice: Voice,
    pub chatgpt: ChatGpt,
    #[serde(skip_serializing_if = "Search::is_default")]
    pub search: Search,
}
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Model {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    pub model: String, pub effort: String }
#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Models { pub front: Model, pub worker: Model, pub helper: Model, #[serde(skip_serializing_if = "Option::is_none")] pub live: Option<Model>, pub fallback: Option<Model>, pub context_window: usize, pub max_output_tokens: usize, pub handoff_check: usize, pub handoff_force: usize }
#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Daemon { pub port: u16 }
#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Tasks { pub max_concurrent: usize, pub timeout_hours: u64 }
#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Schedule { pub quiet_hours: String, pub timezone: String }
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Workers { pub default_cwd: String }
/// 用用户的 ChatGPT 账号调 GPT（登录信息在数据目录 chatgpt_auth.json，`ling chatgpt login`）；proxy 连 chatgpt.com 用的代理，空 = 直连；
/// fast 里列的模型走 Fast（service_tier priority，官方说约 2 倍速、多耗额度）
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ChatGpt { pub proxy: String, pub fast: Vec<String> }
impl Default for Models {
    fn default() -> Self {
        Self {
            front: Model::default(),
            worker: Model::default(),
            helper: Model::default(),
            live: None,
            fallback: None,
            context_window: 1_048_576,
            max_output_tokens: 32768,
            handoff_check: 200_000,
            handoff_force: 256_000,
        }
    }
}
impl Default for Daemon { fn default() -> Self { Self { port: 47821 } } }
impl Default for Tasks { fn default() -> Self { Self { max_concurrent: 5, timeout_hours: 5 } } }
impl Default for Schedule { fn default() -> Self { Self { quiet_hours: "23:30-07:30".into(), timezone: String::new() } } }
mod providers;
pub use providers::*;
pub mod names;
pub mod profile;
pub const DEFAULT_HOME_LABEL: &str = "~/.ling";

#[derive(Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Remote { pub public_host: Option<String>, pub username: Option<String> }
impl Remote {
    fn is_default(&self) -> bool { self.public_host.is_none() && self.username.is_none() }
    pub fn host(&self) -> &str { self.public_host.as_deref().unwrap_or_default() }
}

/// 听写（LING 不出声，只在 Computer Live 里听）。models_dir 空 = 数据目录下的 models，没有再用发布包里和 ling 放在一起的 models。
/// 以前的 enabled、tts、timbre 等项留在旧配置里也不报错，直接忽略
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Voice { #[serde(skip_serializing_if = "String::is_empty")] pub models_dir: String }
impl Voice { fn is_default(&self) -> bool { self.models_dir.is_empty() } }

impl Default for Config { fn default() -> Self { Self { modules: Modules::default(), providers: Vec::new(), remote: Remote::default(), fallback_channel: None, models: Models::default(), daemon: Daemon::default(), tasks: Tasks::default(), schedule: Schedule::default(), workers: Workers::default(), voice: Voice::default(), chatgpt: ChatGpt::default(), search: Search::default() } } }

/// LING 处理的所有文件统一放这里：收到的、下载、生成、临时、保留。
/// 正式数据目录 ~/.ling 对应 ~/LingFiles；别的数据目录（测试）用它里面的 LingFiles；LING_FILES 可直接指定。
/// 文件夹名都用英文，写命令不用加引号。
/// 除 LongTerm 外超过 30 天的文件每天自动清理。LING 自己的数据（记忆、聊天、密码库、配置）不放这里。
pub const INPUT: &str = "Input";
pub const DOWNLOADS: &str = "Downloads";
pub const OUTPUT: &str = "Output";
pub const TEMP: &str = "Temp";
pub const LONG_TERM: &str = "LongTerm";
pub const FILE_FOLDERS: [&str; 5] = [INPUT, DOWNLOADS, OUTPUT, TEMP, LONG_TERM];
pub fn files_root(ling_home: &Path) -> PathBuf {
    if let Some(dir) = std::env::var_os("LING_FILES") { return dir.into(); }
    match dirs::home_dir() {
        Some(user) if user.join(".ling") == ling_home => user.join("LingFiles"),
        _ => ling_home.join("LingFiles"),
    }
}
/// 渠道数据目录是 <数据目录>/<渠道>/<账号>，由它反推数据目录
pub fn channel_home(channel_dir: &Path) -> &Path {
    channel_dir.parent().and_then(Path::parent).unwrap_or(channel_dir)
}
/// 用户从任何渠道发来的东西：全部平铺在 Input，不分子文件夹。
pub enum Received<'a> {
    /// 图片：<渠道>-<年.月.日>-<编号>.<扩展名>，编号按渠道、按天从 01 数
    Image(&'a str),
    /// 文件：<渠道>-<原名>，重名才在原名后加 -01、-02
    File(&'a str),
}
static RECEIVED_LOCK: Mutex<()> = Mutex::new(());
/// 给收到的东西取一个Input 里的路径。key 是这条消息（和第几个附件）的编号：网络重试时同一个 key 拿回同一个名字，
/// 不会存成两份；登记放在 <数据目录>/received-names.json，31 天前的登记自动丢掉。
pub fn received_path(ling_home: &Path, label: &str, key: Option<&str>, what: Received) -> Result<PathBuf> {
    let _lock = RECEIVED_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let inbox = files_root(ling_home).join(INPUT);
    fs::create_dir_all(&inbox)?;
    let index_path = ling_home.join("received-names.json");
    let mut index: serde_json::Map<String, Value> = fs::read(&index_path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    let now = Utc::now().timestamp();
    index.retain(|_, v| v["t"].as_i64().is_some_and(|t| now - t < 31 * 86400));
    let key = key.map(|k| format!("{label}/{k}"));
    if let Some(name) = key.as_ref().and_then(|k| index.get(k)).and_then(|v| v["name"].as_str()) {
        return Ok(inbox.join(name));
    }
    let clean = |text: &str| -> String { text.chars().map(|c| if c.is_control() || matches!(c, '/' | '\\' | ':') { '_' } else { c }).collect::<String>().trim().to_owned() };
    let mut taken: std::collections::HashSet<String> = fs::read_dir(&inbox)?.filter_map(|e| e.ok()?.file_name().into_string().ok()).collect();
    taken.extend(index.values().filter_map(|v| v["name"].as_str().map(str::to_owned)));
    let label = clean(label);
    let name = match what {
        Received::Image(ext) => {
            let prefix = format!("{label}-{}-", Local::now().format("%Y.%m.%d"));
            let last = taken.iter().filter_map(|n| n.strip_prefix(&prefix)?.split('.').next()?.parse::<u32>().ok()).max().unwrap_or(0);
            let ext = clean(ext).to_ascii_lowercase();
            let ext = if ext.is_empty() { "jpg".to_owned() } else { ext };
            format!("{prefix}{:02}.{ext}", last + 1)
        }
        Received::File(original) => {
            let original = clean(original.rsplit(['/', '\\']).next().unwrap_or(""));
            let original = if matches!(original.as_str(), "" | "." | "..") || original.starts_with('.') { format!("附件{original}") } else { original };
            let first = format!("{label}-{original}");
            if !taken.contains(&first) { first } else {
                let (stem, ext) = match original.rsplit_once('.') { Some((s, e)) if !s.is_empty() => (s.to_owned(), format!(".{e}")), _ => (original.clone(), String::new()) };
                (1..).map(|n| format!("{label}-{stem}-{n:02}{ext}")).find(|n| !taken.contains(n)).unwrap()
            }
        }
    };
    if let Some(key) = key {
        index.insert(key, serde_json::json!({"name":name,"t":now}));
        private_write(&index_path, &serde_json::to_vec(&index)?)?;
    }
    Ok(inbox.join(name))
}

// 正式安装沿用用户目录，独立实例的外部工具和控制口跟随数据目录。
pub fn tool_home() -> PathBuf {
    let user = dirs::home_dir().unwrap_or_default();
    match home() {
        Ok(data) if data != user.join(".ling") => data,
        _ => user,
    }
}

pub fn shared_tool(name: &str) -> PathBuf {
    tool_home().join(".local/share").join(format!("ling-{name}"))
}

pub fn home() -> Result<PathBuf> {
    std::env::var_os("LING_HOME").map(PathBuf::from).or_else(|| dirs::home_dir().map(|p| p.join(".ling"))).context("找不到用户目录")
}
pub fn private_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut f = tempfile::NamedTempFile::new_in(path.parent().context("文件缺少父目录")?)?;
    #[cfg(unix)] { use std::os::unix::fs::PermissionsExt; f.as_file().set_permissions(fs::Permissions::from_mode(0o600))?; }
    f.write_all(bytes)?; f.as_file().sync_all()?; f.persist(path)?; Ok(())
}
/// 只改 config.toml 里 [section] 下的一行 key = 布尔值，别的内容（注释、钥匙）原样不动；没有这行就加在这段末尾，没有这段就加在文件末尾
impl Config {
    pub fn load(home: &Path) -> Result<Self> {
        fs::create_dir_all(home)?;
        let path = home.join("config.toml");
        let mut config: Self = if path.exists() { toml::from_str(&fs::read_to_string(path)?).map_err(|_| anyhow::anyhow!("config.toml 格式有误，请检查配置"))? } else { Self::default() };
        if config.models.worker.model.is_empty() { config.models.worker = config.models.front.clone(); }
        if config.models.helper.model.is_empty() { config.models.helper = config.models.front.clone(); }
        config.validate_providers(home)?;
        Ok(config)
    }
    /// 文件里原样写的内容，不补子 Agent、杂活的默认模型，也不读密钥：改一部分再存回去时用（设置页）
    pub fn load_raw(home: &Path) -> Result<Self> {
        let path = home.join("config.toml");
        if !path.exists() { return Ok(Self::default()); }
        toml::from_str(&fs::read_to_string(path)?).map_err(|_| anyhow::anyhow!("config.toml 格式有误，请检查配置"))
    }
    pub fn save(&self, home: &Path) -> Result<()> { private_write(&home.join("config.toml"), toml::to_string_pretty(self)?.as_bytes()) }
    pub fn cwd(&self) -> Result<PathBuf> {
        // 没单独设工作目录时用统一文件夹
        if self.workers.default_cwd.is_empty() { let root = files_root(&home()?); fs::create_dir_all(&root)?; Ok(root) } else { Ok(PathBuf::from(&self.workers.default_cwd)) }
    }
}

/// 微信单个普通文件的本地收发上限，单位为字节。
pub const WECHAT_FILE_LIMIT: u64 = 100 * 1024 * 1024;

pub struct StagedFile {
    name: String,
    snapshot: tempfile::NamedTempFile,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Record { pub seq: u64, pub time: String, pub kind: String, pub data: Value }
struct Inner { db: Connection, seq: u64, segment: u64 }
#[derive(Clone)]
pub struct Store { task_id: Option<String>, home: PathBuf, secret: Arc<Vec<String>>, inner: Arc<Mutex<Inner>> }
impl Store {
    pub fn open(home: &Path, secret: &str) -> Result<Self> {
        for dir in [home.join("chat").join("segments"), home.join("tasks"), home.join("logs")] { fs::create_dir_all(dir)?; }
        let db = Connection::open(home.join("state.sqlite"))?;
        db.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS tasks(id INTEGER PRIMARY KEY AUTOINCREMENT,title TEXT NOT NULL,description TEXT NOT NULL,cwd TEXT NOT NULL,state TEXT NOT NULL,created_at INTEGER NOT NULL,started_at INTEGER,ended_at INTEGER,plan TEXT NOT NULL,activity TEXT NOT NULL,result TEXT NOT NULL,ignore_quiet_hours INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS schedules(id INTEGER PRIMARY KEY AUTOINCREMENT,cron TEXT NOT NULL,prompt TEXT NOT NULL,recurring INTEGER NOT NULL,ignore_quiet_hours INTEGER NOT NULL,next_run INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS inbox(id INTEGER PRIMARY KEY AUTOINCREMENT,text TEXT NOT NULL,ignore_quiet_hours INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS deliveries(id INTEGER PRIMARY KEY AUTOINCREMENT,text TEXT NOT NULL,release_at INTEGER NOT NULL,released INTEGER NOT NULL DEFAULT 0);")?;
        let has_released: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('deliveries') WHERE name='released')",
            [],
            |row| row.get(0),
        )?;
        if !has_released {
            db.execute("ALTER TABLE deliveries ADD COLUMN released INTEGER NOT NULL DEFAULT 0", [])?;
        }
        let segment = Self::segment_paths(home)?.last().map_or(1, |(n,_)| *n);
        let path = home.join("chat").join("segments").join(format!("{segment:04}.jsonl"));
        if path.exists() {
            let bytes = fs::read(&path)?;
            if !bytes.is_empty() && bytes.last() != Some(&b'\n') {
                let end = bytes.iter().rposition(|b| *b == b'\n').map_or(0, |p| p + 1);
                OpenOptions::new().write(true).open(&path)?.set_len(end as u64)?;
            }
        }
        let seq = Self::read_path(&path)?.last().map_or(0, |r| r.seq).max(db.query_row("SELECT value FROM meta WHERE key='last_seq'", [], |r| r.get::<_,String>(0)).ok().and_then(|s| s.parse().ok()).unwrap_or(0));
        Ok(Self { task_id: None, home: home.into(), secret: Arc::new(vec![secret.into()]), inner: Arc::new(Mutex::new(Inner { db, seq, segment })) })
    }
    pub fn with_provider_keys(mut self, config: &Config) -> Self {
        Arc::make_mut(&mut self.secret).extend(config.providers.iter().map(|p|p.key().to_owned()));
        self
    }
    pub fn redact(&self, text: &str) -> String {
        self.secret.iter().filter(|s| !s.is_empty()).fold(text.to_owned(), |s,key|s.replace(key,"[密钥已隐藏]"))
    }
    fn read_path(path: &Path) -> Result<Vec<Record>> {
        if !path.exists() { return Ok(vec![]); }
        BufReader::new(fs::File::open(path)?).lines().map(|line| Ok(serde_json::from_str(&line?)?)).collect()
    }
    fn path(&self, segment:u64) -> PathBuf { match &self.task_id { Some(id)=>self.home.join("tasks").join(format!("{id}.jsonl")),None=>self.home.join("chat").join("segments").join(format!("{segment:04}.jsonl")) } }
    pub fn records(&self) -> Result<Vec<Record>> { let inner = self.inner.lock().unwrap(); Self::read_path(&self.path(inner.segment)) }
    pub fn append(&self, kind: &str, data: Value) -> Result<Record> {
        self.append_with_images(kind, data, &[])
    }
    /// 等待前台接收的图片单独暂存，聊天记录中只写数量。
    pub fn append_with_images(&self, kind: &str, data: Value, images: &[String]) -> Result<Record> {
        self.append_with_attachments(kind,data,images,Vec::new())
    }
    pub fn append_with_attachments(&self, kind:&str, mut data:Value, images:&[String], files:Vec<StagedFile>) -> Result<Record> {
        let mut inner = self.inner.lock().unwrap(); inner.seq += 1;
        if !images.is_empty() {
            let path = self.pending_image_path(inner.seq);
            fs::create_dir_all(path.parent().unwrap())?;
            private_write(&path, &serde_json::to_vec(images)?)?;
            data["image_count"] = images.len().into();
        }
        if !files.is_empty() {
            let mut names = Vec::with_capacity(files.len());
            for (index, file) in files.into_iter().enumerate() {
                file.snapshot.persist(self.pending_file_path(inner.seq,index))?;
                names.push(file.name);
            }
            data["file_names"] = serde_json::json!(names);
        }
        let data = serde_json::from_str(&self.redact(&serde_json::to_string(&data)?))?;
        let record = Record { seq: inner.seq, time: Utc::now().to_rfc3339(), kind: kind.into(), data };
        let mut f = OpenOptions::new().create(true).append(true).open(self.path(inner.segment))?;
        serde_json::to_writer(&mut f, &record)?; f.write_all(b"\n")?; f.sync_data()?;
        inner.db.execute("INSERT INTO meta(key,value) VALUES('last_seq',?1) ON CONFLICT(key) DO UPDATE SET value=excluded.value", params![inner.seq.to_string()])?;
        Ok(record)
    }
    /// 在回合结束之前保留独立快照；取消回合时临时文件随对象释放。
    pub fn stage_reply_file(&self,path:&Path,limit:u64)->Result<StagedFile> {
        use std::io::Read;
        let name=path.file_name().and_then(|s|s.to_str()).context("文件名无效")?.to_owned();
        let meta=fs::metadata(path).context("找不到要发送的文件")?;
        anyhow::ensure!(meta.is_file(),"只能发送普通文件");
        anyhow::ensure!(meta.len()<=limit,"文件超过当前渠道上限（{limit} 字节）");
        let dir=self.home.join("wechat/pending-files");
        fs::create_dir_all(&dir)?;
        let mut snapshot=tempfile::NamedTempFile::new_in(dir)?;
        let bytes=std::io::copy(&mut fs::File::open(path)?.take(limit+1),&mut snapshot)?;
        anyhow::ensure!(bytes<=limit,"文件超过当前渠道上限（{limit} 字节）");
        snapshot.as_file().sync_all()?;
        Ok(StagedFile{name,snapshot})
    }
    pub fn pending_file_path(&self,seq:u64,index:usize)->PathBuf {
        self.home.join("wechat/pending-files").join(format!("{seq}-{index}"))
    }
    fn pending_image_path(&self, seq: u64) -> PathBuf {
        self.home.join("wechat").join("pending-images").join(seq.to_string())
    }
    pub fn pending_images(&self, record: &Record) -> Result<Vec<String>> {
        if record.data["image_count"].as_u64().unwrap_or(0) == 0 { return Ok(Vec::new()); }
        Ok(serde_json::from_slice(&fs::read(self.pending_image_path(record.seq))?)?)
    }
    pub fn release_pending_images(&self, seq: u64) -> Result<()> {
        let path = self.pending_image_path(seq);
        if path.try_exists()? { fs::remove_file(path)?; }
        Ok(())
    }
    pub fn history(&self, before: Option<u64>, limit: usize) -> Result<Vec<Record>> {
        let mut rows: Vec<_> = self.all_records()?.into_iter().filter(|r| matches!(r.kind.as_str(), "user" | "assistant" | "app_message") && before.is_none_or(|b| r.seq < b)).collect();
        let start = rows.len().saturating_sub(limit.min(1000)); Ok(rows.drain(start..).collect())
    }
    pub fn log(&self, text: &str) -> Result<()> {
        let _lock = self.inner.lock().unwrap();
        let dir = self.home.join("logs");
        let cutoff = Local::now().date_naive() - chrono::Duration::days(14);
        for entry in fs::read_dir(&dir)? {
            let p = entry?.path();
            if let Some(name) = p.file_name().and_then(|n| n.to_str()) && let Some(date) = name.strip_prefix("daemon-").and_then(|n| n.strip_suffix(".log")) && let Ok(date) = chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d") && date < cutoff { fs::remove_file(p)?; }
        }
        let mut file = OpenOptions::new().create(true).append(true).open(dir.join(format!("daemon-{}.log", Local::now().format("%Y-%m-%d"))))?;
        writeln!(file, "{} {}", Local::now().to_rfc3339(), self.redact(text))?; Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn persistence_and_redaction() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(dir.path(), "secret-key").unwrap();
        s.append("user", serde_json::json!({"text":"hello secret-key"})).unwrap();
        drop(s);
        let s = Store::open(dir.path(), "secret-key").unwrap();
        assert_eq!(s.history(None, 20).unwrap()[0].data["text"], "hello [密钥已隐藏]");
        assert_eq!(s.append("assistant", serde_json::json!({"text":"好"})).unwrap().seq, 2);
    }
    #[test]
    fn default_config_roundtrip() {
        let c: Config = toml::from_str(&toml::to_string(&Config::default()).unwrap()).unwrap();
        assert!(c.models.front.model.is_empty()); assert!(c.models.worker.model.is_empty()); assert_eq!(c.tasks.max_concurrent, 5);
        assert_eq!(c.daemon.port, 47821);
    }
}

#[cfg(test)]
mod received_tests {
    use super::*;
    #[test]
    fn received_names_flat_numbered_and_stable_on_retry() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let home = temp.path();
        let day = Local::now().format("%Y.%m.%d").to_string();
        let a = received_path(home, "Telegram", Some("71/11"), Received::Image("jpg"))?;
        assert_eq!(a.file_name().unwrap().to_str().unwrap(), format!("Telegram-{day}-01.jpg"));
        assert_eq!(received_path(home, "Telegram", Some("71/11"), Received::Image("jpg"))?, a, "重试拿回同一个名字");
        let b = received_path(home, "Telegram", Some("71/12"), Received::Image("png"))?;
        assert_eq!(b.file_name().unwrap().to_str().unwrap(), format!("Telegram-{day}-02.png"));
        let c = received_path(home, "微信", Some("x/0"), Received::Image("jpg"))?;
        assert_eq!(c.file_name().unwrap().to_str().unwrap(), format!("微信-{day}-01.jpg"));
        assert_eq!(a.parent().unwrap(), files_root(home).join(INPUT));
        let f = received_path(home, "Telegram", Some("71/13"), Received::File("学生名单.xlsx"))?;
        assert_eq!(f.file_name().unwrap(), "Telegram-学生名单.xlsx");
        fs::write(&f, b"1")?;
        let g = received_path(home, "Telegram", None, Received::File("学生名单.xlsx"))?;
        assert_eq!(g.file_name().unwrap(), "Telegram-学生名单-01.xlsx");
        fs::write(&g, b"2")?;
        let h = received_path(home, "Telegram", None, Received::File("../学生名单.xlsx"))?;
        assert_eq!(h.file_name().unwrap(), "Telegram-学生名单-02.xlsx");
        Ok(())
    }
}
