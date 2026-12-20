pub fn tag(source: &str, system: bool) -> Option<String> {
    match source {
        ling_protocol::SOURCE_TELEGRAM if !system => Some("[Telegram 私聊｜{{owner.call}} 本人]".into()),
        ling_protocol::SOURCE_WECHAT if !system => Some("[微信私聊｜{{owner.call}} 本人]".into()),
        "app" if !system => Some("[{{name}} 网页｜{{owner.call}} 本人]".into()),
        source if !system && ling_protocol::is_social_source(source) => Some(format!("[{source} 私聊｜{{{{owner.call}}}} 本人]")),
        _ => None,
    }
}
