//! 在运行主机上单独试 Computer Live：起 FreeFall 决策端、接上手，依次做命令行给的几件事，打印它说的话。
//! 用法（运行主机上）：try_live "看一下屏幕上有什么，用一句话告诉我" "打开文本编辑器"
//! 模型和密钥来源取自 config.toml 的前台模型配置。

use std::{sync::Arc, time::{Duration, Instant}};

use ling_live::{Out, Session, Settings};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let home = ling_store::home()?;
    let config = ling_store::Config::load(&home)?;
    anyhow::ensure!(!config.needs_setup(), "请配置前台模型");
    let start = Instant::now();
    let log: ling_live::Log = Arc::new(move |line: &str| eprintln!("[{:6.1}s] {line}", start.elapsed().as_secs_f64()));
    #[cfg(feature="chatgpt-web")]
    let gpt_log = log.clone();
    #[cfg(feature="chatgpt-web")]
    ling_model::chatgpt::init(home.join("chatgpt_auth.json"), &config.chatgpt.proxy, config.chatgpt.fast.clone(), Some(Box::new(move |t: &str| gpt_log(t))))?;
    let client = ling_model::Client::configured(&config, &config.models.front);
    let settings = Settings {
        exe: ling_live::default_exe(), data_dir: std::env::temp_dir().join("ling-freefall-try"),
        model: config.models.front.model, effort: config.models.front.effort, frame_width: 1280,
    };
    let mut s = Session::open(settings, client, log.clone()).await?;
    log("Computer Live 开好了");
    // 以 + 开头的一句：上一句交代 2 秒后就补上（模拟用户说话中间停了一下）
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        let task = args[i].clone();
        let t0 = Instant::now();
        log(&format!("交代：{task}"));
        s.task(&task);
        while let Some(more) = args.get(i + 1).and_then(|a| a.strip_prefix('+')) {
            tokio::time::sleep(Duration::from_secs(2)).await;
            log(&format!("补一句：{more}"));
            s.task(more);
            i += 1;
        }
        i += 1;
        loop {
            match tokio::time::timeout(Duration::from_secs(180), s.out.recv()).await {
                Ok(Some(Out::Say(t))) => log(&format!("说：{t}（{:.1} 秒）", t0.elapsed().as_secs_f64())),
                Ok(Some(Out::Acting)) => log("开始动电脑"),
                Ok(Some(Out::Done(r))) => { log(&format!("这件结束：{r:?}，用了 {:.1} 秒", t0.elapsed().as_secs_f64())); break; }
                Ok(Some(Out::Lost(why))) => { log(&format!("手断了：{why}")); s.close().await; return Ok(()); }
                Ok(None) => { log("通道关了"); return Ok(()); }
                Err(_) => { log("3 分钟没结束，放弃"); break; }
            }
        }
    }
    s.close().await;
    log("收工");
    Ok(())
}
