//! 无障碍：读绑定 App 的界面树、不动鼠标地操作某个元素。
//!
//! 只在 Private 模式（绑定了某个 App）才会被会话调用；LING 现在用整屏 Drive，会话不会走到这里，
//! 整屏模式下 `tree` 返回空、`act` 返回 `no_target_app`。这里仍把 Private 路径做完整，
//! 以后要做「只看某个 App」时不用重写。
//!
//! 复用 Cua 的 `platform_macos::ax::tree::walk_tree`（AX 树遍历，带预算和超时）和
//! `input::ax_actions`（AXPress、AXFocused）。节点转换（角色归一、坐标换成帧像素、按深度还原层级）是纯函数，有单测。

use core_foundation::base::{CFRelease, CFTypeRef};
use freefall_client_core::{
    backend::{Accessibility, AxAction},
    privacy::{AxNode, ProcessProbe, TargetBinding},
    protocol::AxElement,
};

use super::probe::MacProbe;

/// 遍历出来的一个节点里，我们要用的那部分（和 platform_macos 的 AXNode 解耦，方便单测）
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RawNode {
    pub depth: usize,
    pub role: String,
    pub subrole: Option<String>,
    pub title: Option<String>,
    pub description: Option<String>,
    pub value: Option<String>,
    pub placeholder: Option<String>,
    pub identifier: Option<String>,
    pub enabled: Option<bool>,
    /// 屏幕点：[x, y, w, h]
    pub frame: Option<[f64; 4]>,
    /// 可操作的节点才有（已被 walk_tree 持有一次引用）
    pub ptr: usize,
}

/// AXRole（和 AXSubrole）→ 核心统一的角色名
pub fn normalize_role(role: &str, subrole: Option<&str>) -> String {
    let r = role.strip_prefix("AX").unwrap_or(role);
    let sub = subrole.map(|s| s.strip_prefix("AX").unwrap_or(s));
    match (r, sub) {
        ("RadioButton", Some("TabButton")) => "tab".into(),
        ("Button" | "MenuButton" | "DisclosureTriangle", _) => "button".into(),
        ("PopUpButton" | "ComboBox", _) => "combobox".into(),
        ("TextField" | "TextArea" | "SearchField", _) => "field".into(),
        ("Link", _) => "link".into(),
        ("RadioButton", _) => "radio".into(),
        ("CheckBox", _) => "checkbox".into(),
        ("MenuItem" | "MenuBarItem", _) => "menuitem".into(),
        ("Cell", _) => "cell".into(),
        ("Row", _) => "row".into(),
        ("Slider", _) => "slider".into(),
        ("StaticText", _) => "text".into(),
        ("Image", _) => "image".into(),
        ("WebArea", _) => "document".into(),
        ("Window", _) => "window".into(),
        ("Group" | "ScrollArea" | "SplitGroup" | "List" | "Outline" | "Table" | "Toolbar" | "TabGroup", _) => "group".into(),
        (other, _) => other.to_lowercase(),
    }
}

/// 密码框（及其下面的一切）不列
pub fn is_secure(role: &str, subrole: Option<&str>) -> bool {
    role.ends_with("TextField") && subrole.is_some_and(|s| s.ends_with("SecureTextField"))
}

/// 对话框、弹出表单、警告：它的文字会成为下面元素的 `dialog`
pub fn is_dialog(role: &str, subrole: Option<&str>) -> bool {
    role == "AXSheet" || subrole.is_some_and(|s| matches!(s, "AXDialog" | "AXSystemDialog"))
}

/// 屏幕点矩形 → 帧像素矩形（`region` 是帧显示的区域，点；`frame` 是帧的像素宽高）
pub fn rect_to_frame(rect: [f64; 4], region: [f64; 4], frame: [u32; 2]) -> [i64; 4] {
    if region[2] <= 0.0 || region[3] <= 0.0 { return [0; 4]; }
    let (sx, sy) = (frame[0] as f64 / region[2], frame[1] as f64 / region[3]);
    let x1 = ((rect[0] - region[0]) * sx).round();
    let y1 = ((rect[1] - region[1]) * sy).round();
    let x2 = ((rect[0] + rect[2] - region[0]) * sx).round();
    let y2 = ((rect[1] + rect[3] - region[1]) * sy).round();
    [x1 as i64, y1 as i64, (x2 - x1) as i64, (y2 - y1) as i64]
}

fn clean(s: &Option<String>) -> Option<String> {
    s.as_ref().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

/// 一个节点（不含孩子）
pub fn convert_one(n: &RawNode, binding: TargetBinding, region: [f64; 4], frame: [u32; 2]) -> AxNode {
    let secure = is_secure(&n.role, n.subrole.as_deref());
    let title = clean(&n.title);
    let label = clean(&n.description).filter(|d| Some(d) != title.as_ref());
    AxNode {
        role: normalize_role(&n.role, n.subrole.as_deref()),
        title,
        label,
        placeholder: clean(&n.placeholder),
        id: clean(&n.identifier),
        // 密码框的值永远不读
        value: if secure { None } else { clean(&n.value) },
        enabled: n.enabled != Some(false),
        secure,
        owner: Some(binding),
        rect: n.frame.map(|r| rect_to_frame(r, region, frame)).unwrap_or([0; 4]),
        dialog: is_dialog(&n.role, n.subrole.as_deref()),
        children: Vec::new(),
        ..Default::default()
    }
}

/// 按深度（深度优先顺序）还原父子层级
pub fn nest(flat: Vec<(usize, AxNode)>) -> Vec<AxNode> {
    // 先算每个节点的父亲下标
    let mut parent: Vec<Option<usize>> = Vec::with_capacity(flat.len());
    let mut stack: Vec<usize> = Vec::new();
    for (i, (depth, _)) in flat.iter().enumerate() {
        while stack.last().is_some_and(|&top| flat[top].0 >= *depth) { stack.pop(); }
        parent.push(stack.last().copied());
        stack.push(i);
    }
    // 从后往前把每个节点装进父亲（孩子的孩子先装好）
    let mut nodes: Vec<Option<AxNode>> = flat.into_iter().map(|(_, n)| Some(n)).collect();
    for i in (0..nodes.len()).rev() {
        if let Some(p) = parent[i] {
            let child = nodes[i].take().expect("每个节点只装一次");
            nodes[p].as_mut().expect("父亲还在").children.insert(0, child);
        }
    }
    nodes.into_iter().flatten().collect()
}

pub fn convert_tree(raw: &[RawNode], binding: TargetBinding, region: [f64; 4], frame: [u32; 2]) -> Vec<AxNode> {
    nest(raw.iter().map(|n| (n.depth, convert_one(n, binding, region, frame))).collect())
}

/// 会话里「重读后认同一个元素」的判据（和核心 `run_element` 一致）：角色、名字、标签、占位、id 相同，框差 ≤1 像素
pub fn same_element(n: &AxNode, e: &AxElement) -> bool {
    n.role == e.role
        && (n.title.as_ref(), n.label.as_ref(), n.placeholder.as_ref(), n.id.as_ref())
            == (e.title.as_ref(), e.label.as_ref(), e.placeholder.as_ref(), e.id.as_ref())
        && (n.rect[0] - e.x).abs() <= 1
        && (n.rect[1] - e.y).abs() <= 1
        && (n.rect[2] - e.w).abs() <= 1
        && (n.rect[3] - e.h).abs() <= 1
}

fn raw_from(n: &platform_macos::ax::tree::AXNode) -> RawNode {
    RawNode {
        depth: n.depth,
        role: n.role.clone(),
        subrole: n.subrole.clone(),
        title: n.title.clone(),
        description: n.description.clone(),
        value: n.value.clone(),
        placeholder: n.placeholder.clone(),
        identifier: n.identifier.clone(),
        enabled: n.enabled,
        frame: n.frame,
        ptr: if n.element_index.is_some() { n.element_ptr } else { 0 },
    }
}

/// walk_tree 给每个可操作节点留了一次引用，用完要放掉
fn release(nodes: &[RawNode]) {
    for n in nodes.iter().filter(|n| n.ptr != 0) {
        // SAFETY: ptr 是 walk_tree 为可操作节点 CFRetain 过的 AXUIElementRef，这里只放一次
        unsafe { CFRelease(n.ptr as CFTypeRef) };
    }
}

pub const AX_DENIED: &str = "没有「辅助功能」权限，读不了界面。请到「系统设置 → 隐私与安全性 → 辅助功能」为运行 ling 的程序打开开关，完全退出再重开。";

pub struct MacAx {
    probe: MacProbe,
    /// 最近一次 `tree` 用的区域和帧大小，`act` 重读时要用同一套换算
    last: Option<([f64; 4], [u32; 2])>,
}

impl MacAx {
    pub fn new() -> MacAx { MacAx { probe: MacProbe, last: None } }

    fn check(&self, target: TargetBinding) -> Result<(), String> {
        if !platform_macos::permissions::status::accessibility_granted() { return Err(AX_DENIED.into()); }
        if self.probe.start_time(target.pid) != Some(target.start_time) { return Err("stale_target".into()); }
        Ok(())
    }

    fn walk(target: TargetBinding) -> Vec<RawNode> {
        let result = platform_macos::ax::tree::walk_tree(target.pid as i32, None, None);
        result.nodes.iter().map(raw_from).collect()
    }
}

impl Default for MacAx {
    fn default() -> Self { Self::new() }
}

impl Accessibility for MacAx {
    fn tree(&mut self, target: TargetBinding, region: [f64; 4], frame: [u32; 2]) -> Result<Vec<AxNode>, String> {
        self.check(target)?;
        self.last = Some((region, frame));
        let raw = Self::walk(target);
        let out = convert_tree(&raw, target, region, frame);
        release(&raw);
        Ok(out)
    }

    fn act(&mut self, target: TargetBinding, element: &AxElement, action: &AxAction) -> Result<&'static str, String> {
        self.check(target)?;
        let (region, frame) = self.last.ok_or("no_frame_mapping")?;
        let raw = Self::walk(target);
        // 找到和表里同一个、且有引用的元素
        let found = raw
            .iter()
            .find(|n| n.ptr != 0 && same_element(&convert_one(n, target, region, frame), element))
            .map(|n| n.ptr);
        let done = match found {
            None => Err("stale_target".to_string()),
            Some(ptr) => match action {
                AxAction::Press => platform_macos::input::ax_actions::perform_ax_action(ptr, "AXPress")
                    .map(|()| "ax-press")
                    .map_err(|e| format!("bad_command: AXPress 失败：{e:#}")),
                AxAction::Focus => platform_macos::input::ax_actions::focus_element(ptr)
                    .map(|()| "ax-focus")
                    .map_err(|e| format!("bad_command: 聚焦失败：{e:#}")),
                AxAction::Insert(text) => set_value(ptr, text).map(|()| "ax-value"),
            },
        };
        release(&raw);
        done
    }
}

/// 给文本元素写入文字（AXValue）。元素不允许写就报 bad_command，决策端会改用键盘输入。
fn set_value(ptr: usize, text: &str) -> Result<(), String> {
    use core_foundation::{base::TCFType, string::CFString};
    use platform_macos::ax::bindings::{AXUIElementIsAttributeSettable, AXUIElementSetAttributeValue};
    let attr = CFString::new("AXValue");
    let value = CFString::new(text);
    let mut settable: u8 = 0;
    // SAFETY: ptr 是仍持有引用的 AXUIElementRef；attr / value 是有效的 CFString
    let (ok, err) = unsafe {
        let e = AXUIElementIsAttributeSettable(ptr as _, attr.as_concrete_TypeRef(), &mut settable);
        if e != 0 || settable == 0 {
            (false, e)
        } else {
            let e = AXUIElementSetAttributeValue(ptr as _, attr.as_concrete_TypeRef(), value.as_CFTypeRef());
            (e == 0, e)
        }
    };
    if ok { Ok(()) } else { Err(format!("bad_command: 这个元素不能直接写入文字（AX 错误 {err}），请改用键盘输入")) }
}

#[cfg(test)]
mod tests {
    use super::*;

    const B: TargetBinding = TargetBinding { pid: 42, start_time: 7 };

    fn raw(depth: usize, role: &str, title: &str, frame: [f64; 4]) -> RawNode {
        RawNode { depth, role: role.into(), title: Some(title.into()), frame: Some(frame), ..Default::default() }
    }

    #[test]
    fn roles_are_normalized() {
        assert_eq!(normalize_role("AXButton", None), "button");
        assert_eq!(normalize_role("AXTextField", None), "field");
        assert_eq!(normalize_role("AXTextArea", Some("AXFoo")), "field");
        assert_eq!(normalize_role("AXPopUpButton", None), "combobox");
        assert_eq!(normalize_role("AXRadioButton", Some("AXTabButton")), "tab");
        assert_eq!(normalize_role("AXRadioButton", None), "radio");
        assert_eq!(normalize_role("AXStaticText", None), "text");
        assert_eq!(normalize_role("AXWebArea", None), "document");
        assert_eq!(normalize_role("AXScrollArea", None), "group");
        assert_eq!(normalize_role("AXWeirdThing", None), "weirdthing");
    }

    #[test]
    fn secure_fields_and_dialogs_are_recognized() {
        assert!(is_secure("AXTextField", Some("AXSecureTextField")));
        assert!(!is_secure("AXTextField", None));
        assert!(!is_secure("AXButton", Some("AXSecureTextField")));
        assert!(is_dialog("AXSheet", None));
        assert!(is_dialog("AXWindow", Some("AXDialog")));
        assert!(!is_dialog("AXWindow", Some("AXStandardWindow")));
    }

    #[test]
    fn points_become_frame_pixels() {
        // 帧是 1512x982 点缩到 1280 宽：倍数约 0.8466
        let frame = [1280, 831];
        let r = rect_to_frame([100.0, 200.0, 50.0, 20.0], [0.0, 0.0, 1512.0, 982.0], frame);
        assert_eq!(r, [85, 169, 42, 17]);
        // 裁剪区域不在原点：先减去区域起点
        let r = rect_to_frame([300.0, 300.0, 100.0, 50.0], [200.0, 250.0, 400.0, 200.0], [800, 400]);
        assert_eq!(r, [200, 100, 200, 100]);
        assert_eq!(rect_to_frame([0.0; 4], [0.0, 0.0, 0.0, 0.0], [1, 1]), [0; 4]);
    }

    #[test]
    fn one_node_keeps_title_label_and_hides_secret_values() {
        let mut n = raw(0, "AXTextField", "密码", [0.0, 0.0, 10.0, 10.0]);
        n.subrole = Some("AXSecureTextField".into());
        n.value = Some("hunter2".into());
        n.description = Some(" 输入密码 ".into());
        let c = convert_one(&n, B, [0.0, 0.0, 10.0, 10.0], [10, 10]);
        assert!(c.secure && c.value.is_none(), "密码框不带值");
        assert_eq!(c.label.as_deref(), Some("输入密码"));
        assert_eq!(c.owner, Some(B));
        // 描述和标题一样就不重复
        let mut same = raw(0, "AXButton", "好", [0.0; 4]);
        same.description = Some("好".into());
        assert_eq!(convert_one(&same, B, [0.0, 0.0, 1.0, 1.0], [1, 1]).label, None);
        // 明确禁用
        let mut off = raw(0, "AXButton", "x", [0.0; 4]);
        off.enabled = Some(false);
        assert!(!convert_one(&off, B, [0.0, 0.0, 1.0, 1.0], [1, 1]).enabled);
    }

    #[test]
    fn depth_order_becomes_a_tree() {
        let flat = vec![
            raw(0, "AXWindow", "w", [0.0; 4]),
            raw(1, "AXGroup", "g", [0.0; 4]),
            raw(2, "AXButton", "b1", [0.0; 4]),
            raw(2, "AXButton", "b2", [0.0; 4]),
            raw(1, "AXButton", "b3", [0.0; 4]),
            raw(0, "AXMenuBarItem", "m", [0.0; 4]),
        ];
        let tree = convert_tree(&flat, B, [0.0, 0.0, 1.0, 1.0], [1, 1]);
        assert_eq!(tree.len(), 2, "窗口和菜单栏两棵");
        assert_eq!(tree[0].children.len(), 2);
        let titles: Vec<_> = tree[0].children[0].children.iter().map(|c| c.title.clone().unwrap()).collect();
        assert_eq!(titles, vec!["b1", "b2"], "兄弟顺序不变");
        assert_eq!(tree[0].children[1].title.as_deref(), Some("b3"));
        assert!(tree[1].children.is_empty());
        assert!(nest(Vec::new()).is_empty());
    }

    #[test]
    fn same_element_tolerates_one_pixel() {
        let n = convert_one(&raw(0, "AXButton", "好", [10.0, 10.0, 40.0, 20.0]), B, [0.0, 0.0, 100.0, 100.0], [100, 100]);
        let mut e = AxElement { n: Some(1), role: "button".into(), title: Some("好".into()), x: 10, y: 11, w: 40, h: 20, ..Default::default() };
        assert!(same_element(&n, &e));
        e.x = 13;
        assert!(!same_element(&n, &e));
        e.x = 10;
        e.title = Some("取消".into());
        assert!(!same_element(&n, &e));
    }
}
