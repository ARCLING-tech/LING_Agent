use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use cua_driver_sdk::CuaDriver;
use std::{sync::{Arc, Mutex}, time::Duration};
use tokio::sync::OnceCell;

#[cfg(target_os = "linux")]
mod foreground;

const ACTIONS: &[&str] = &[
    "list_apps", "launch_app", "list_windows", "bring_to_front", "get_window_state",
    "get_desktop_state", "get_screen_size", "click", "double_click", "right_click",
    "drag", "scroll", "press_key", "hotkey", "type_text", "set_value", "invoke_menu",
];
static DESKTOP: Mutex<Option<Lease>> = Mutex::new(None);

#[derive(Clone, Copy, Default)]
enum Focus {
    #[default]
    Unbound,
    Pending,
    #[cfg(target_os = "linux")]
    Observed(foreground::Target),
}

struct Lease {
    owner: String,
    session: String,
    active: bool,
    closing: bool,
    focus: Focus,
    /// 最近一张发给模型的截图被缩小的倍数（实际像素 / 图上像素）；坐标按这个换算回去
    scale: f64,
}

// Calls already sent to the driver must finish before another owner gets the desktop.
struct Action {
    session: String,
    scale: f64,
    #[cfg(target_os = "linux")]
    focus: Focus,
}

impl Action {
    fn begin(owner: &str, selecting: bool) -> Result<Self> {
        let mut slot = DESKTOP.lock().unwrap();
        let lease = slot.get_or_insert_with(|| Lease {
            owner: owner.into(), session: format!("ling-{}", uuid::Uuid::new_v4().simple()),
            active: false, closing: false, focus: Focus::Unbound, scale: 1.0,
        });
        ensure!(lease.owner == owner && !lease.closing, "桌面正由 {} 使用，暂时无法使用", lease.owner);
        ensure!(!lease.active, "桌面动作尚未结束");
        lease.active = true;
        if selecting { lease.focus = Focus::Pending; }
        Ok(Self { session: lease.session.clone(), scale: lease.scale,
            #[cfg(target_os = "linux")] focus: lease.focus,
        })
    }
}

impl Drop for Action {
    fn drop(&mut self) {
        let mut slot = DESKTOP.lock().unwrap();
        if let Some(lease) = slot.as_mut() {
            lease.active = false;
            if lease.closing { close(&mut slot); }
        }
    }
}

static DRIVER: OnceCell<Arc<CuaDriver>> = OnceCell::const_new();

/// 当前图形会话的环境变量，以 systemd 用户管理器里的为准（值为 None 表示没有这个变量）。
/// LING 后台是开机自启的服务，可能比桌面登录先起来，也可能还留着上一次会话（例如 Wayland 换成 Xorg 前）的值。
pub fn session_env() -> Vec<(&'static str, Option<String>)> {
    #[cfg(target_os = "linux")]
    if let Ok(out) = std::process::Command::new("systemctl").args(["--user", "show-environment"]).output() && out.status.success() {
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        return ["DISPLAY", "XAUTHORITY", "WAYLAND_DISPLAY", "XDG_SESSION_TYPE", "XDG_CURRENT_DESKTOP", "DBUS_SESSION_BUS_ADDRESS"].into_iter()
            .map(|k| (k, text.lines().find_map(|l| l.strip_prefix(k).and_then(|r| r.strip_prefix('='))).map(str::to_owned))).collect();
    }
    Vec::new()
}

/// 当前桌面是 X11（没有 Wayland）
fn x11() -> bool {
    static X11: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *X11.get_or_init(|| { let env = session_env(); cfg!(target_os = "linux") && env.iter().any(|(k, v)| *k == "DISPLAY" && v.is_some()) && !env.iter().any(|(k, v)| *k == "WAYLAND_DISPLAY" && v.is_some()) })
}

async fn driver() -> Result<&'static Arc<CuaDriver>> {
    DRIVER.get_or_try_init(|| async {
        // 桌面驱动按 WAYLAND_DISPLAY 有没有来选 Wayland 还是 X11，先对齐到当前登录的桌面会话
        for (key, value) in session_env() {
            // SAFETY: 只在第一次建桌面驱动前改，之后不再改
            unsafe { match value { Some(v) => std::env::set_var(key, v), None => std::env::remove_var(key) } }
        }
        CuaDriver::create(None).context("无法初始化内置桌面驱动")
    }).await
}

fn close(slot: &mut Option<Lease>) {
    if let Some(lease) = slot.take() {
        tokio::spawn(async move {
            if let Some(driver) = DRIVER.get() {
                let _ = driver.call_tool("end_session".into(), json!({"session":lease.session}).to_string()).await;
            }
        });
    }
}

/// 桌面现在有没有被占用（Computer Use 开着）
pub fn in_use() -> bool { DESKTOP.lock().unwrap().is_some() }

pub fn release(owner: &str) -> Result<()> {
    let mut slot = DESKTOP.lock().unwrap();
    if let Some(lease) = slot.as_mut() {
        ensure!(lease.owner == owner, "桌面正由 {} 使用，暂时无法使用", lease.owner);
        if lease.active { lease.closing = true; } else { close(&mut slot); }
    }
    Ok(())
}

pub struct Turn(pub String);
impl Drop for Turn {
    fn drop(&mut self) { let _ = release(&self.0); super::browser::release(&self.0); }
}

/// 发给模型的截图最长边（像素）。模型那边看大图也会自己缩小，缩小倍数不定、坐标就对不上；
/// 这里先缩到固定大小，模型按这张图给坐标，程序换算回实际像素。
pub const MAX_EDGE: u32 = 1280;

/// 把截图缩到最长边不超过 MAX_EDGE、转成 JPEG。返回（新图, 实际像素/图上像素, 宽, 高）
pub fn shrink(data_url: &str) -> Result<(String, f64, u32, u32)> {
    use base64::Engine;
    let b64 = data_url.split_once(";base64,").map(|(_, b)| b).context("截图格式不对")?;
    let bytes = base64::engine::general_purpose::STANDARD.decode(b64)?;
    let img = image::load_from_memory(&bytes).context("截图无法解码")?;
    let (w, h) = (img.width(), img.height());
    let edge = w.max(h);
    let (img, scale) = if edge > MAX_EDGE {
        let s = edge as f64 / MAX_EDGE as f64;
        (img.resize((w as f64 / s).round() as u32, (h as f64 / s).round() as u32, image::imageops::FilterType::Triangle), s)
    } else { (img, 1.0) };
    let mut out = std::io::Cursor::new(Vec::new());
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 85).encode_image(&img.to_rgb8())?;
    Ok((format!("data:image/jpeg;base64,{}", base64::engine::general_purpose::STANDARD.encode(out.into_inner())), scale, img.width(), img.height()))
}

/// 记下这个使用者最近一张截图的缩小倍数
pub fn set_scale(owner: &str, scale: f64) {
    if let Some(lease) = DESKTOP.lock().unwrap().as_mut().filter(|l| l.owner == owner) { lease.scale = scale; }
}

/// 模型按缩小后的图给的坐标，换算回实际像素（用 zoom 图坐标的除外）
fn scale_coordinates(params: &mut Value, scale: f64) {
    if (scale - 1.0).abs() < 1e-6 || params.get("from_zoom") == Some(&json!(true)) { return; }
    for key in ["x", "y", "from_x", "from_y", "to_x", "to_y"] {
        if let Some(v) = params.get(key).and_then(Value::as_f64) { params[key] = json!((v * scale).round()); }
    }
}

async fn invoke(action: &str, params: Value, shot: bool) -> Result<Observation> {
    let result = driver().await?.call_tool(action.into(), params.to_string()).await?;
    if result.is_error {
        bail!("内置桌面驱动：{} {}", result.error_code.as_deref().unwrap_or(""), result.text);
    }
    let image = if shot {
        let image = result.images.first().with_context(|| {
            let state: Option<Value> = result.structured_json.as_deref().and_then(|v| serde_json::from_str(v).ok());
            let reason = state.as_ref().and_then(|v| v.get("screenshot_error")).map(Value::to_string);
            format!("驱动没有返回截图：{}。可用 get_desktop_state 请求全屏图。", reason.as_deref().unwrap_or("当前目标无法取帧"))
        })?;
        ensure!(image.data_base64.len() <= 26_666_668, "截图超过 20 MB");
        Some(format!("data:{};base64,{}",image.mime_type,image.data_base64))
    } else { None };
    Ok(Observation { text: super::truncate(result.structured_json.as_deref().unwrap_or(&result.text)), image, focus: None })
}

pub struct Observation {
    pub text: String,
    pub image: Option<String>,
    pub focus: Option<Value>,
}

fn screenshot_requested(action: &str, args: &Value, params: &Value) -> Result<bool> {
    if !matches!(action, "get_window_state" | "get_desktop_state") { return Ok(false); }
    let boolean = |value: &Value| value.as_bool().context("截图开关必须是布尔值");
    let outer = args.get("screenshot").map(boolean).transpose()?;
    let inner = if action == "get_window_state" {
        params.get("include_screenshot").map(boolean).transpose()?
    } else { None };
    if let (Some(a), Some(b)) = (outer, inner) {
        ensure!(a == b, "screenshot 和 params.include_screenshot 不一致");
    }
    Ok(outer.or(inner).unwrap_or(action == "get_desktop_state"))
}

pub async fn execute(owner: &str, args: &Value) -> Result<Observation> {
    let action = super::string(args, "action")?;
    let mut params = args.get("params").cloned().unwrap_or_else(|| json!({}));
    ensure!(params.is_object(), "params 必须是对象");
    ensure!(params.get("screenshot_out_file").is_none(), "截图只可在内存中传递");
    if action == "release" {
        release(owner)?;
        return Ok(Observation { text: "桌面已释放".into(), image: None, focus: None });
    }
    if action == "describe" {
        let name = super::string(&params, "name")?;
        #[cfg(target_os = "linux")]
        if name == "focus_and_observe" && foreground::available() {
            return Ok(Observation { text: "GNOME Wayland：params 必填 list_windows 返回的 pid 和 window_id。确认置前后返回当前图像和截图范围，后续桌面输入前复核焦点。release 解除绑定。".into(), image: None, focus: None });
        }
        ensure!(ACTIONS.contains(&name), "未知桌面动作：{name}");
        let catalog: Value = serde_json::from_str(&driver().await?.list_tools_json().await?)?;
        let mut tool = catalog["tools"].as_array().and_then(|tools| tools.iter().find(|tool| tool["name"] == name))
            .cloned().context("当前平台不提供这个动作")?;
        if name == "get_window_state" {
            let upstream = tool["description"].as_str().unwrap_or_default();
            tool["description"] = json!(format!("LING 默认只读窗口树。要图请显式请求 screenshot:true 或 params.include_screenshot:true。{upstream}"));
            tool["inputSchema"]["properties"]["include_screenshot"] = json!({"type":"boolean","default":false,"description":"与顶层 screenshot 等效，窗口截图默认关闭。"});
        }
        if let Some(fields) = tool["inputSchema"]["properties"].as_object_mut() { fields.remove("screenshot_out_file"); fields.remove("session"); }
        return Ok(Observation { text: super::truncate(&tool.to_string()), image: None, focus: None });
    }
    #[cfg(target_os = "linux")]
    let selecting = action == "focus_and_observe" && foreground::available();
    #[cfg(not(target_os = "linux"))]
    let selecting = false;
    ensure!(selecting || ACTIONS.contains(&action), "未知桌面动作：{action}");
    // 只看不动的动作不用等本人交还电脑
    if !matches!(action, "list_apps" | "list_windows" | "get_window_state" | "get_desktop_state" | "get_screen_size") { super::wait_for_owner().await?; }
    let shot = screenshot_requested(action, args, &params)?;
    if action == "get_window_state" { params["include_screenshot"] = shot.into(); }
    // X11 上后台投递常失败或恢复不了原焦点（又报错又让模型误判）；桌面是 LING 独占的，默认直接前台投递
    if matches!(action, "click" | "type_text" | "press_key" | "hotkey" | "set_value") && params.get("delivery_mode").is_none() && x11() {
        params["delivery_mode"] = "foreground".into();
    }
    let guard = Action::begin(owner, selecting)?;
    params["session"] = guard.session.clone().into();
    if matches!(action, "click" | "double_click" | "right_click" | "drag" | "scroll") { scale_coordinates(&mut params, guard.scale); }
    let action = action.to_owned();
    let pending = tokio::spawn(async move {
        #[cfg(target_os = "linux")]
        let mut _input_guard = None;
        #[cfg(target_os = "linux")]
        {
            if selecting {
                let target = foreground::target(&params)?;
                let shot = foreground::observe(target, &guard.session).await?;
                if let Some(lease) = DESKTOP.lock().unwrap().as_mut() { lease.focus = Focus::Observed(target); }
                return Ok(shot);
            }
            if !matches!(guard.focus, Focus::Unbound) {
                if matches!(action.as_str(), "bring_to_front" | "launch_app") {
                    bail!("请用 focus_and_observe 选择另一窗口，或先 release");
                }
                if !matches!(action.as_str(), "list_apps" | "list_windows" | "get_window_state" | "get_desktop_state" | "get_screen_size") {
                    let Focus::Observed(bound) = guard.focus else { bail!("上一次置前或截图未确认，请重新 focus_and_observe"); };
                    foreground::check_input(bound, &mut params).await?;
                    _input_guard = Some(platform_linux::atspi::native::foreground::InputGuard::new(bound)?);
                }
            }
        }
        let result = invoke(&action, params, shot).await;
        #[cfg(target_os = "linux")]
        drop(_input_guard);
        drop(guard);
        result
    });
    // Keep the guard with the native operation even when its caller times out.
    match tokio::time::timeout(Duration::from_secs(60), pending).await {
        // 输入已经送到，只是没能把焦点还给原窗口：算成功（桌面是 LING 独占的），免得模型以为没做又重做
        Ok(Ok(Err(e))) if format!("{e:#}").contains("the input was sent, but the prior focus could not be restored") =>
            Ok(Observation { text: "输入已送达（原来的焦点没恢复，不影响）。看一眼界面确认效果再继续。".into(), image: None, focus: None }),
        Ok(result) => result?,
        Err(_) => {
            release(owner)?;
            bail!("桌面动作未在 60 秒内结束，动作完成后自动释放");
        }
    }
}

/// 用同一个桌面驱动取一帧全屏图片，遵守已有桌面任务的独占约定。
pub async fn capture_for_reply() -> Result<String> {
    let owner = Turn(format!("微信截图-{}", uuid::Uuid::new_v4()));
    let observation = execute(&owner.0, &json!({"action":"get_desktop_state","screenshot":true})).await?;
    observation.image.context("桌面驱动没有返回截图")
}

pub fn definition() -> Value {
    let mut actions = ACTIONS.to_vec();
    #[cfg(target_os = "linux")]
    if foreground::available() { actions.push("focus_and_observe"); }
    actions.extend(["describe", "release"]);
    super::spec("computer_use","操作这台电脑的桌面和软件（网页优先用 browser）。首次动作自动独占；用完 release。截图会缩小，x、y 按图上位置给，程序换算回实际像素；能用 element_token 就别用坐标。describe 的 params.name 查询指定动作参数。press_key 用 params.key，hotkey 用 params.keys 数组。窗口树的 tree_format 可用 elements 获取控件令牌；session 由 LING 管理。按驱动格式传 params；查看窗口/桌面时 screenshot=true 请求图片。",json!({
        "action":{"type":"string","enum":actions}, "params":{"type":"object"}, "screenshot":{"type":"boolean"}
    }), &["action"])
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn window_screenshot_alias() {
        let params = json!({"include_screenshot":true});
        assert!(screenshot_requested("get_window_state", &json!({}), &params).unwrap());
        assert!(screenshot_requested("get_window_state", &json!({"screenshot":false}), &params).is_err());
    }
    #[tokio::test]
    async fn desktop_exclusive_until_release_and_inflight_completion() {
        let active = Action::begin("前台", false).unwrap();
        assert!(Action::begin("t1", false).is_err());
        assert!(release("t1").is_err());
        drop(active);
        assert!(Action::begin("t1", false).is_err());
        let next = Action::begin("前台", false).unwrap();
        drop(Turn("前台".into()));
        assert!(Action::begin("t1", false).is_err());
        drop(next);
        drop(Action::begin("t1", false).unwrap());
        release("t1").unwrap();
    }
    #[test]
    fn shrink_and_scale_back() {
        use base64::Engine;
        let img = image::RgbImage::new(2560, 1440);
        let mut png = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(img).write_to(&mut png, image::ImageFormat::Png).unwrap();
        let url = format!("data:image/png;base64,{}", base64::engine::general_purpose::STANDARD.encode(png.into_inner()));
        let (out, scale, w, h) = shrink(&url).unwrap();
        assert!(out.starts_with("data:image/jpeg;base64,"));
        assert_eq!((w, h), (1280, 720));
        assert_eq!(scale, 2.0);
        let mut p = json!({"x":100,"y":50.5,"to_x":3});
        scale_coordinates(&mut p, scale);
        assert_eq!(p, json!({"x":200.0,"y":101.0,"to_x":6.0}));
        let mut z = json!({"x":100,"from_zoom":true});
        scale_coordinates(&mut z, scale);
        assert_eq!(z["x"], 100);
    }
}
