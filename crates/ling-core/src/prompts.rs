use ling_store::profile;

// 原位填槽，片段自带正文，换行保留在模板。
const PARTS: &[(&str, &str)] = &[
    (
        "{{part:dot.contact}}",
        include_str!("../../ling-daemon/templates/dot-contact.txt"),
    ),
    (
        "{{part:grok.contact}}",
        include_str!("../../ling-daemon/templates/grok-contact.txt"),
    ),
    (
        "{{part:channels.reply}}",
        include_str!("../../ling-daemon/templates/channels-reply.txt"),
    ),
    (
        "{{part:wechat.delivery}}",
        include_str!("../../ling-daemon/templates/wechat-delivery.txt"),
    ),
    (
        "{{part:app.messages}}",
        include_str!("../../ling-daemon/templates/app-messages.txt"),
    ),
    (
        "{{part:channels.files}}",
        include_str!("../../ling-daemon/templates/channels-files.txt"),
    ),
    (
        "{{part:image.dispatch}}",
        include_str!("../../ling-model/templates/image-dispatch.txt"),
    ),
    (
        "{{part:computer.dispatch}}",
        include_str!("../../ling-tools/templates/computer-dispatch.txt"),
    ),
    (
        "{{part:app.questions}}",
        include_str!("../../ling-daemon/templates/app-questions.txt"),
    ),
    (
        "{{part:channels.fallback}}",
        include_str!("../../ling-daemon/templates/channels-fallback.txt"),
    ),
    (
        "{{part:channels.worker}}",
        include_str!("../../ling-daemon/templates/channels-worker.txt"),
    ),
    (
        "{{part:computer.screenshot}}",
        include_str!("../../ling-tools/templates/computer-screenshot.txt"),
    ),
    (
        "{{part:image.worker}}",
        include_str!("../../ling-model/templates/image-worker.txt"),
    ),
    (
        "{{part:computer.worker}}",
        include_str!("../../ling-tools/templates/computer-worker.txt"),
    ),
];

/// 能不能联网搜索，填不同的话
const SEARCH: &[(&str, &str, &str)] = &[
    ("{{part:search.front}}", include_str!("../templates/search-front.txt"), include_str!("../templates/search-front-off.txt")),
    ("{{part:search.worker}}", include_str!("../templates/search-worker.txt"), include_str!("../templates/search-worker-off.txt")),
];

pub fn render(template: &str, config: &ling_store::Config) -> String {
    let mut text = template.to_owned();
    if SEARCH.iter().any(|(slot, ..)| text.contains(slot)) {
        let on = ling_model::Client::configured(config, &config.models.front).can_search();
        for (slot, yes, no) in SEARCH { text = text.replace(slot, (if on { yes } else { no }).trim_end()); }
    }
    for (slot, part) in PARTS {
        if !text.contains(slot) {
            continue;
        }
        let enabled = match slot.split('.').next().unwrap_or_default() {
            "{{part:computer" => config.modules.computer(),
            "{{part:image" => config.modules.image() && config.backends().iter().any(|p| p.image_model().is_some()),
            "{{part:dot" => config.modules.dot(),
            "{{part:grok" => config.modules.grok(),
            "{{part:wechat" => config.modules.wechat(),
            _ => true,
        };
        text = text.replace(slot, if enabled { part } else { "" });
    }
    // 关闭可选模块时，空槽不额外占用段落间距。
    while text.contains("\n\n\n") {
        text = text.replace("\n\n\n", "\n\n");
    }
    profile::render(&text).replace("{{data.home}}", ling_store::DEFAULT_HOME_LABEL)
}

pub fn handoff() -> String {
    profile::render(include_str!("../templates/handoff.txt"))
}
