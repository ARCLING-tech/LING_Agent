use super::{Config, Model};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Modules {
    #[serde(alias = "devices")]
    #[serde(alias = "computer-live")]
    pub computer_live: bool,
    #[serde(alias = "chatgpt-web")]
    pub chatgpt_web: bool,
    #[serde(alias = "computer-use")]
    pub computer_use: bool,
    // 工具和渠道
    pub grok: bool,
    pub dot: bool,
    pub telegram: bool,
    pub wechat: bool,
    /// 飞书一组：feishu、dingtalk、wecom、qq、whatsapp
    #[serde(alias = "feishu")]
    pub channels: bool,
    pub mcp: bool,
    /// 密码库（secret_* 工具）
    #[serde(alias = "secrets")]
    pub vault: bool,
    pub browser: bool,
    #[serde(alias = "image-generation")]
    pub image: bool,
}
impl Default for Modules {
    fn default() -> Self {
        Self {
            // Computer Live 是 LING 的基本功能（发布包自带 FreeFall），默认开
            computer_live: true,
            chatgpt_web: false,
            computer_use: false,
            grok: false,
            dot: false,
            telegram: false,
            wechat: false,
            channels: false,
            mcp: true,
            vault: true,
            browser: false,
            image: false,
        }
    }
}
impl Modules {
    pub fn is_default(&self) -> bool {
        self == &Self::default()
    }
    pub fn live(&self) -> bool {
        cfg!(feature = "computer-live") && self.computer_live
    }
    pub fn web(&self) -> bool {
        cfg!(feature = "chatgpt-web") && self.chatgpt_web
    }
    pub fn computer(&self) -> bool {
        cfg!(feature = "computer-use") && self.computer_use
    }
    pub fn grok(&self) -> bool {
        cfg!(feature = "grok") && self.grok
    }
    pub fn dot(&self) -> bool {
        cfg!(feature = "dot") && self.dot
    }
    pub fn telegram(&self) -> bool {
        cfg!(feature = "telegram") && self.telegram
    }
    pub fn wechat(&self) -> bool {
        cfg!(feature = "wechat") && self.wechat
    }
    /// 飞书一组渠道（feishu、dingtalk、wecom、qq、whatsapp）
    pub fn channels(&self) -> bool {
        cfg!(feature = "channels") && self.channels
    }
    pub fn mcp(&self) -> bool {
        cfg!(feature = "mcp") && self.mcp
    }
    pub fn vault(&self) -> bool {
        cfg!(feature = "vault") && self.vault
    }
    pub fn browser(&self) -> bool {
        self.computer() && cfg!(feature = "browser") && self.browser
    }
    pub fn image(&self) -> bool {
        cfg!(feature = "image") && self.image
    }
    pub fn tool(&self, name: &str) -> bool {
        match name {
            "computer_use" => self.computer(),
            "computer_live" => self.live(),
            "browser" => self.browser(),
            "dot_send" => self.dot(),
            "grok_send" | "grok_check" => self.grok(),
            n if n.starts_with("secret_") => self.vault(),
            "generate_image" => self.image(),
            "mcp" => self.mcp(),
            _ => true,
        }
    }
    /// send_reply 的渠道：属于关掉的模块就从可选渠道里去掉
    pub fn channel(&self, name: &str) -> bool {
        match name {
            "telegram" => self.telegram(),
            "wechat" => self.wechat(),
            "feishu" | "dingtalk" | "wecom" | "qq" | "whatsapp" => self.channels(),
            _ => true,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// OpenAI Responses 格式（`/responses`），DeepSeek 等
    OpenaiCompatible,
    ChatgptWeb,
    /// OpenAI Chat Completions 格式（`/chat/completions`），大多数国产模型、Ollama、OpenRouter 等
    ChatCompletions,
    /// Anthropic Messages 格式（`/v1/messages`），Claude
    Anthropic,
    /// Google Gemini 原生格式（`:streamGenerateContent`）
    Gemini,
}
impl Kind {
    /// 没填 base_url 时用的官方地址；空 = 必须填
    pub fn default_base(self) -> &'static str {
        match self {
            Self::Anthropic => "https://api.anthropic.com/v1",
            Self::Gemini => "https://generativelanguage.googleapis.com/v1beta",
            _ => "",
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Capability {
    Enabled(bool),
    Model(String),
}
impl Capability {
    pub fn model(&self) -> Option<&str> {
        match self {
            Self::Model(s) if !s.trim().is_empty() => Some(s),
            _ => None,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Backend {
    pub name: String,
    pub kind: Kind,
    #[serde(default)]
    pub base_url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub api_key: String,
    pub key_file: Option<PathBuf>,
    pub key_env: Option<String>,
    #[serde(skip)]
    file_key: String,
    pub search: Option<Capability>,
    pub image: Option<Capability>,
    pub context_window: Option<usize>,
}
impl Backend {
    pub fn new(name: &str, kind: Kind, base_url: String) -> Self {
        Self {
            name: name.into(), kind, base_url, api_key: String::new(),
            key_file: None, key_env: None, file_key: String::new(),
            search: None, image: None, context_window: None,
        }
    }

    pub fn key(&self) -> &str {
        if self.key_file.is_some() || self.key_env.is_some() {
            &self.file_key
        } else {
            &self.api_key
        }
    }
    pub fn web(&self) -> bool {
        self.kind == Kind::ChatgptWeb
    }
    /// 搜索能力需要明确指定模型名。
    pub fn search_model(&self) -> Option<&str> {
        if self.kind == Kind::ChatCompletions { return None; }
        self.search.as_ref()?.model()
    }
    /// 生图走兼容的 images 接口，需要明确指定模型名。
    pub fn image_model(&self) -> Option<&str> {
        if matches!(self.kind, Kind::Anthropic | Kind::Gemini) { return None; }
        self.image.as_ref()?.model()
    }
}

/// 联网搜索怎么做（引导页「搜索」一步写这里）
#[derive(Clone, Copy, Default, PartialEq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchMode {
    /// 用子模型（不支持时用主模型）那家服务自带的搜索
    #[default]
    Model,
    /// 另配一个搜索服务（博查、Tavily、Brave、DeepSeek 搜索接口）
    Service,
    /// 不联网搜索
    Off,
}
/// 另配搜索服务时可选的几家：(配置名, 显示名, 说明, 去哪拿密钥)
pub const SEARCH_SERVICES: [(&str, &str, &str, &str); 4] = [
    ("bocha", "博查", "国内服务，中文结果好", "在 open.bochaai.com 注册后创建 API Key"),
    ("tavily", "Tavily", "为 AI 设计的搜索，有免费额度", "在 app.tavily.com 注册后创建 API Key"),
    ("brave", "Brave Search", "独立索引，结果偏英文", "在 api-dashboard.search.brave.com 订阅后创建 API Key"),
    ("deepseek", "DeepSeek 搜索接口", "按次计费，可用 DeepSeek 的密钥", "在 platform.deepseek.com 的「API Keys」里创建"),
];
#[derive(Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Search {
    pub mode: SearchMode,
    /// mode = service 时用哪家，见 SEARCH_SERVICES
    #[serde(skip_serializing_if = "String::is_empty")]
    pub service: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub api_key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key_file: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key_env: Option<String>,
    #[serde(skip)]
    file_key: String,
}
impl Search {
    pub fn is_default(&self) -> bool { self == &Self::default() }
    pub fn key(&self) -> &str {
        if self.key_file.is_some() || self.key_env.is_some() { &self.file_key } else { &self.api_key }
    }
    fn load_key(&mut self, home: &Path) -> Result<()> {
        if self.mode != SearchMode::Service { return Ok(()); }
        ensure!(SEARCH_SERVICES.iter().any(|(id, ..)| *id == self.service), "search.service 只能是 bocha、tavily、brave、deepseek");
        if let Some(var) = &self.key_env {
            self.file_key = std::env::var(var).map_err(|_| anyhow::anyhow!("请设置搜索服务的环境变量 {var}"))?.trim().into();
        }
        if let Some(path) = &self.key_file {
            self.file_key = std::fs::read_to_string(home.join(path)).context("无法读取搜索服务密钥文件")?.trim().into();
        }
        ensure!(!self.key().is_empty(), "搜索服务 {} 缺少密钥", self.service);
        Ok(())
    }
}

impl Config {
    pub(crate) fn validate_providers(&mut self, home: &Path) -> Result<()> {
        let mut names = std::collections::HashSet::new();
        for p in &mut self.providers {
            ensure!(
                !p.name.is_empty() && names.insert(p.name.clone()),
                "提供方名称为空或重复"
            );
            if p.base_url.is_empty() {
                p.base_url = p.kind.default_base().into();
            }
            ensure!(
                p.web() || !p.base_url.is_empty(),
                "提供方 {} 缺少 base_url",
                p.name
            );
            ensure!(p.context_window != Some(0), "上下文窗口不能为零");
            let sources = usize::from(!p.api_key.is_empty()) + usize::from(p.key_file.is_some()) + usize::from(p.key_env.is_some());
            ensure!(sources <= 1, "提供方 {} 请只指定一种密钥来源", p.name);
            if let Some(var) = &p.key_env {
                p.file_key = std::env::var(var).map_err(|_| anyhow::anyhow!("请设置提供方 {} 的环境变量 {var}", p.name))?.trim().into();
                ensure!(!p.file_key.is_empty(), "环境变量 {var} 中的密钥为空");
            }
            if let Some(path) = &p.key_file {
                p.file_key = std::fs::read_to_string(home.join(path))
                    .context("无法读取提供方密钥文件")?
                    .trim()
                    .into();
            }
        }
        ensure!(
            self.providers.is_empty()
                || self
                    .providers
                    .iter()
                    .any(|p| !p.web() || self.modules.web()),
            "没有已启用的模型提供方"
        );
        for model in [&self.models.front, &self.models.worker, &self.models.helper].into_iter().chain(self.models.fallback.iter()).chain(self.models.live.iter()) {
            if let Some(name) = &model.provider {
                ensure!(names.contains(name), "未定义的提供方 {name}");
                ensure!(self.backend(model).is_some(), "提供方 {name} 未启用");
            }
        }
        if let Some(live) = &self.models.live {
            ensure!(!live.model.trim().is_empty(), "models.live 缺少 model");
        }
        if let Some(fallback) = &self.models.fallback {
            ensure!(fallback.provider.is_some() && !fallback.model.trim().is_empty(), "备用模型需填写 provider 和 model");
        }
        self.search.load_key(home)?;
        Ok(())
    }
    pub fn backends(&self) -> Vec<Backend> {
        self.providers.iter().filter(|p| !p.web() || self.modules.web()).cloned().collect()
    }

    pub fn backend(&self, role: &Model) -> Option<Backend> {
        self.backends().into_iter().find(|p| role.provider.as_ref().is_none_or(|name| &p.name == name))
    }

    pub fn needs_setup(&self) -> bool {
        self.models.front.model.trim().is_empty() || self.backend(&self.models.front).is_none()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn named_provider_and_invalid_references() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("config.toml");
        let input = r#"
[[providers]]
name = "api"
kind = "openai_compatible"
base_url = "https://example.invalid"

[[providers]]
name = "web"
kind = "chatgpt_web"
search = true
image = true
context_window = 128000

[models.worker]
provider = "api"
model = "custom"
effort = "medium"
"#;
        std::fs::write(&path, input)?;
        let cfg = Config::load(root.path())?;
        let worker = cfg.backend(&cfg.models.worker).unwrap();
        assert!(!worker.web());
        assert!(cfg.modules.live(), "Computer Live 默认开");
        std::fs::write(
            &path,
            input.replace("provider = \"api\"", "provider = \"missing\""),
        )?;
        assert!(Config::load(root.path()).is_err());
        std::fs::write(&path, input.replace("name = \"web\"", "name = \"api\""))?;
        assert!(Config::load(root.path()).is_err());
        Ok(())
    }
}
