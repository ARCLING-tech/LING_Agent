use super::*;
use platform_linux::atspi::native::foreground;

pub(super) type Target = (u32, u64);

pub(super) fn available() -> bool {
    platform_linux::wayland::is_wayland()
        && platform_linux::wayland::shell_helper::gnome_shell_session()
}

pub(super) fn target(params: &Value) -> Result<Target> {
    let pid = params["pid"]
        .as_u64()
        .and_then(|p| u32::try_from(p).ok())
        .filter(|p| *p != 0)
        .context("请从 list_windows 提供有效 pid")?;
    let id = params["window_id"]
        .as_u64()
        .filter(|id| *id != 0)
        .context("请从 list_windows 提供准确的 window_id")?;
    Ok((pid, id))
}

async fn verify((pid, id): Target) -> Result<()> {
    let active = tokio::task::spawn_blocking(move || foreground::active(pid, id)).await??;
    ensure!(
        active,
        "目标窗口已失去焦点。请重新 focus_and_observe；此次没有发送输入。"
    );
    Ok(())
}

pub(super) async fn check_input(target: Target, params: &mut Value) -> Result<()> {
    ensure!(
        params
            .get("pid")
            .is_none_or(|p| p.as_u64() == Some(target.0.into()))
            && params
                .get("window_id")
                .is_none_or(|w| w.as_u64() == Some(target.1)),
        "操作目标和已确认窗口不一致"
    );
    // The SDK checks the token's snapshot against both identifiers, including
    // when another window of the same process has a valid snapshot.
    if params.get("element_token").is_some() || params.get("pid").is_some() || params.get("window_id").is_some() {
        params["pid"] = json!(target.0);
        params["window_id"] = json!(target.1);
    }
    verify(target).await
}

pub(super) async fn observe(target @ (pid, id): Target, session: &str) -> Result<Observation> {
    let route = tokio::task::spawn_blocking(move || foreground::select(pid, id)).await??;
    verify(target).await?;
    // GNOME accessibility IDs carry no compositor-attested monitor origin.
    // The Shell adapter can capture the real window directly, even if covered.
    let exact = if id < (1 << 52) {
        invoke(
            "get_window_state",
            json!({"pid":pid,"window_id":id,"session":session,
            "include_accessibility_tree":false,"include_screenshot":true}),
            true,
        )
        .await
        .ok()
    } else {
        None
    };
    let (mut observation, scope) = match exact {
        Some(window) => (window, "window"),
        None => (
            invoke("get_desktop_state", json!({"session":session}), true).await?,
            "desktop",
        ),
    };
    verify(target).await?;
    let metadata: Option<Value> = serde_json::from_str(&observation.text).ok();
    let title = metadata.as_ref().and_then(|state| {
        if scope == "window" { return state["window_title"].as_str(); }
        state["windows"].as_array()?.iter()
            .find(|window| window["pid"].as_u64() == Some(pid.into()) && window["window_id"].as_u64() == Some(id))?
            .get("title")?.as_str()
    });
    observation.focus = Some(json!({
        "pid": pid, "window_id": id, "title": title.map(|s| s.chars().take(120).collect::<String>()),
        "image_scope": scope, "activation": route
    }));
    observation.text = format!(
        "已确认前台窗口 pid={pid}, window_id={id}。激活方式={route}，截图范围={scope}。\n{}",
        observation.text
    );
    Ok(observation)
}
