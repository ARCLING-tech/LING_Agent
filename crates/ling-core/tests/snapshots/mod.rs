use super::*;
use std::{fs, path::Path};

fn check(file: &str, actual: &str) -> Result<()> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden")
        .join(file);
    // 有意改了提示词或配置：LING_BLESS=1 重写快照，再逐个看 git diff
    if std::env::var_os("LING_BLESS").is_some() { fs::write(&path, actual)?; return Ok(()); }
    let expected = fs::read_to_string(path)?;
    if expected != actual {
        let byte = expected
            .bytes()
            .zip(actual.bytes())
            .take_while(|(a, b)| a == b)
            .count();
        let line = expected.bytes().take(byte).filter(|b| *b == 10).count();
        bail!(
            "{file} 第 {byte} 字节不同，长度 {} → {}，第 {} 行\n- {:?}\n+ {:?}",
            expected.len(),
            actual.len(),
            line + 1,
            expected.lines().nth(line),
            actual.lines().nth(line)
        );
    }
    Ok(())
}

#[test]
fn snapshots() -> Result<()> {
    let dir = tempfile::tempdir()?;
    for (name, input) in [
        ("full.json", include_str!("../fixtures/full.toml")),
        ("minimal.json", include_str!("../fixtures/minimal.toml")),
    ] {
        fs::write(dir.path().join("config.toml"), input)?;
        let config = Config::load(dir.path())?;
        check(name, &serde_json::to_string_pretty(&config)?)?;
    }
    let mut config = Config::default();
    config.workers.default_cwd = "/tmp/ling-test/files".into();
    let store = Store::open(dir.path(), "")?;
    let memory = ling_memory::Memory::open(store.clone(), &config)?;
    let (events, _) = broadcast::channel(8);
    let tools = |front| {
        Tools::new(config.cwd().unwrap(), events.clone())
            .managed(front, None, mpsc::unbounded_channel().0, None)
            .remember(memory.clone(), store.clone())
    };
    let mut agent = Agent::new(&config, store.clone(), tools(true), events.clone())?;
    let worker = Agent::worker(&config, store.clone(), tools(false), events.clone())?;
    check("front.txt", &agent.instructions)?;
    check("worker.txt", &worker.instructions)?;
    check("compact.txt", include_str!("../../templates/compact.txt"))?;
    check("handoff.txt", &prompts::handoff())?;
    check("steward.txt", include_str!("../../templates/steward.txt"))?;
    check(
        "front.json",
        &serde_json::to_string_pretty(&agent.tools.definitions())?,
    )?;
    check(
        "worker.json",
        &serde_json::to_string_pretty(&worker.tools.definitions())?,
    )?;
    let mut tags = Vec::new();
    // 不插入首条的动态时钟。群聊、远程等未单独打标的来源也锁定其原始行为。
    for (source, note, system) in [
        ("", "", false),
        ("terminal", "", false),
        ("wechat", "", false),
        ("wechat_group", "", false),
        ("telegram", "", false),
        ("app", "", false),
        ("remote", "", false),
        ("feishu", "", false),
        ("dingtalk", "", false),
        ("wecom", "", false),
        ("qq", "", false),
        ("whatsapp", "", false),
        ("grok", "【Grok Bot助手｜{{owner.call}}本人】", false),
        ("dot", "【ChatGPT Dot助手｜{{owner.call}}本人】", false),
    ] {
        agent.history.clear();
        agent.accept(
            Input {
                source: source.into(),
                note: ling_store::profile::render(note),
                system,
                seq: 1,
                text: "你好".into(),
                images: vec![],
                proactive: false,
                ignore_quiet_hours: false,
            },
            false,
        )?;
        tags.push(json!([source, system, agent.history]));
    }
    check("sources.json", &serde_json::to_string_pretty(&tags)?)?;
    Ok(())
}

#[test]
fn disabled_modules_hide_tools_and_prompt_parts() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut config = Config::default();
    config.modules.computer_use = false;
    config.modules.chatgpt_web = false;
    config.modules.computer_live = false;
    let store = Store::open(dir.path(), "")?;
    let (events, _) = broadcast::channel(8);
    let tools = |front| {
        Tools::new(dir.path().into(), events.clone()).managed(
            front,
            None,
            mpsc::unbounded_channel().0,
            None,
        )
    };
    let front = Agent::new(&config, store.clone(), tools(true), events.clone())?;
    let worker = Agent::worker(&config, store, tools(false), events.clone())?;
    for agent in [&front, &worker] {
        let request = agent.request();
        assert!(!request.instructions.contains("{{part:"));
        assert!(!request.instructions.contains("Computer Live"));
        for tool in request.tools {
            let name = tool["name"].as_str().unwrap();
            assert!(!matches!(
                name,
                "generate_image" | "computer_live" | "browser" | "computer_use"
            ));
        }
    }
    Ok(())
}

/// 逐个关掉一个模块，工具表只少这个模块自己的那几项，提示词只少它自己的段落
#[test]
fn each_module_off_removes_only_its_part() -> Result<()> {
    use std::collections::BTreeSet;
    type Flip = fn(&mut ling_store::Modules);
    // (模块, 关掉它, 前台少的工具, 子 Agent 少的工具, send_reply 少的渠道, 提示词里应消失的一句)
    let cases: [(&str, Flip, &[&str], &[&str], &[&str], Option<&str>); 9] = [
        ("grok", |m| m.grok = false, &["grok_check", "grok_send"], &[], &[], Some("# Grok 联络员")),
        ("dot", |m| m.dot = false, &["dot_send"], &[], &[], Some("# ChatGPT Dot")),
        ("telegram", |m| m.telegram = false, &[], &[], &["telegram"], None),
        ("wechat", |m| m.wechat = false, &[], &[], &["wechat"], Some("微信业务错误 -2」，{{owner.call}} 再发一条才恢复")),
        ("channels", |m| m.channels = false, &[], &[], &["dingtalk", "feishu", "qq", "wecom", "whatsapp"], None),
        ("mcp", |m| m.mcp = false, &[], &[], &[], None),
        ("vault", |m| m.vault = false, &["secret_delete", "secret_list", "secret_save"], &["secret_list"], &[], None),
        ("browser", |m| m.browser = false, &[], &["browser"], &[], None),
        ("image", |m| m.image = false, &[], &["generate_image"], &[], Some("generate_image")),
    ];
    let dir = tempfile::tempdir()?;
    let store = Store::open(dir.path(), "")?;
    let (events, _) = broadcast::channel(8);
    let look = |config: &Config| -> Result<_> {
        let tools = |front| {
            let mut t = Tools::new(dir.path().into(), events.clone()).managed(front, None, mpsc::unbounded_channel().0, None);
            t.modules = config.modules.clone();
            t
        };
        let front = Agent::new(config, store.clone(), tools(true), events.clone())?;
        let worker = Agent::worker(config, store.clone(), tools(false), events.clone())?;
        let names = |a: &Agent| a.tools.definitions().iter().map(|d| d["name"].as_str().unwrap().to_owned()).collect::<BTreeSet<_>>();
        let channels = front.tools.definitions().iter().find(|d| d["name"] == "send_reply")
            .map(|d| d["parameters"]["properties"]["channel"]["enum"].as_array().unwrap().iter().map(|c| c.as_str().unwrap().to_owned()).collect::<BTreeSet<_>>())
            .unwrap_or_default();
        Ok((names(&front), names(&worker), channels, front.instructions.clone() + &worker.instructions))
    };
    std::fs::write(dir.path().join("config.toml"), r#"
[modules]
grok = true
dot = true
telegram = true
wechat = true
channels = true
computer_use = true
browser = true
image = true

[[providers]]
name = "fixture"
kind = "openai_compatible"
image = "test-image"
base_url = "https://model.invalid"
"#)?;
    let config = Config::load(dir.path())?;
    let all = look(&config)?;
    for (name, flip, front, worker, channels, prompt) in cases {
        let mut config = config.clone();
        flip(&mut config.modules);
        let off = look(&config)?;
        let gone = |a: &BTreeSet<String>, b: &BTreeSet<String>| a.difference(b).cloned().collect::<Vec<_>>();
        assert_eq!(gone(&all.0, &off.0), front, "{name}：前台工具");
        assert_eq!(gone(&all.1, &off.1), worker, "{name}：子 Agent 工具");
        assert_eq!(gone(&all.2, &off.2), channels, "{name}：send_reply 渠道");
        assert!(off.0.is_subset(&all.0) && off.1.is_subset(&all.1) && off.2.is_subset(&all.2), "{name}：不该多出东西");
        // mcp 工具只在数据目录配了 mcp.json 时才有，测试环境里没有，这里直接查开关
        if name == "mcp" { assert!(!config.modules.tool("mcp") && Config::default().modules.tool("mcp")); }
        match prompt {
            None => assert_eq!(off.3, all.3, "{name}：提示词不该变"),
            Some(line) => {
                let line = ling_store::profile::render(line);
                assert!(all.3.contains(&line) && !off.3.contains(&line) && off.3.len() < all.3.len(), "{name}：提示词段落");
            }
        }
    }
    Ok(())
}
