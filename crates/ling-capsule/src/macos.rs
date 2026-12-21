//! macOS 的胶囊：AppKit 不激活的浮动面板（NSPanel + nonactivatingPanel），在所有桌面、全屏 App 上方。
//! 状态都在主线程的 UI 里；后台的话由一个读 stdin 的线程收下，主线程每 30 毫秒取一次。

use crate::{Msg, Spot, TITLE, bars, emit, load_spot, parse, reply_time, save_spot, size::*};
use objc2::{MainThreadMarker, MainThreadOnly, define_class, msg_send, rc::Retained, runtime::AnyObject, sel};
use objc2_app_kit::{
    NSAppearance, NSAppearanceCustomization, NSAppearanceNameDarkAqua, NSApplication, NSApplicationActivationOptions, NSApplicationActivationPolicy,
    NSBackingStoreType, NSBox, NSBoxType, NSButton, NSColor, NSEvent, NSFocusRingType, NSFont, NSImage, NSLineBreakMode,
    NSPanel, NSScreen, NSTextField, NSTitlePosition, NSView, NSWindowCollectionBehavior, NSWindowSharingType,
    NSWindowStyleMask, NSWorkspace,
};
use objc2_foundation::{NSObject, NSPoint, NSRect, NSSize, NSString, NSTimer};
use serde_json::json;
use std::{cell::RefCell, path::{Path, PathBuf}, sync::mpsc, time::Instant};


define_class!(
    // SAFETY: NSPanel 没有子类化的额外要求；不实现 Drop
    #[unsafe(super(NSPanel))]
    #[thread_kind = MainThreadOnly]
    struct CapsulePanel;

    impl CapsulePanel {
        /// 无边框窗口默认拿不到键盘；点进输入条时要拿
        #[unsafe(method(canBecomeKeyWindow))]
        fn can_become_key(&self) -> bool { true }
        #[unsafe(method(canBecomeMainWindow))]
        fn can_become_main(&self) -> bool { false }
    }
);

define_class!(
    // SAFETY: NSView 没有子类化的额外要求；不实现 Drop
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    struct DragView;

    impl DragView {
        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, _e: &NSEvent) { with(|ui| ui.drag_start()); }
        #[unsafe(method(mouseDragged:))]
        fn mouse_dragged(&self, _e: &NSEvent) { with(|ui| ui.drag_move()); }
        #[unsafe(method(mouseUp:))]
        fn mouse_up(&self, _e: &NSEvent) { with(|ui| ui.drag_end()); }
        /// 第一下点击就能拖，不用先点一下让窗口变成当前窗口
        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _e: Option<&NSEvent>) -> bool { true }
    }
);

define_class!(
    // SAFETY: NSObject 没有子类化的额外要求；不实现 Drop
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    struct Target;

    impl Target {
        #[unsafe(method(tick:))]
        fn tick(&self, _t: &AnyObject) { with(|ui| ui.tick()); }
        #[unsafe(method(submit:))]
        fn submit(&self, _s: &AnyObject) { with(|ui| ui.submit()); }
        #[unsafe(method(toggle:))]
        fn toggle(&self, _s: &AnyObject) { with(|ui| ui.toggle()); }
    }
);

thread_local! { static UI: RefCell<Option<Ui>> = const { RefCell::new(None) }; }
fn with(f: impl FnOnce(&mut Ui)) { UI.with(|u| if let Ok(mut u) = u.try_borrow_mut() && let Some(ui) = u.as_mut() { f(ui) }); }

enum Line { Msg(Msg), Quit }

struct Ui {
    mtm: MainThreadMarker,
    state: PathBuf,
    spot: Spot,
    lines: mpsc::Receiver<Line>,
    panel: Retained<CapsulePanel>,
    root: Retained<DragView>,
    input: Retained<NSBox>,
    field: Retained<NSTextField>,
    bars: Vec<Retained<NSBox>>,
    button_bg: Retained<NSBox>,
    button: Retained<NSButton>,
    status: Retained<NSBox>,
    label: Retained<NSTextField>,
    /// 正在操作电脑…（空 = 没在做）
    working: String,
    /// 回话和什么时候收起（None = 一直留着）
    reply: Option<(String, Option<Instant>)>,
    level: f32,
    muted: bool,
    mic_busy: Option<String>,
    drag: Option<(f64, f64)>,
    shown: (bool, f64, f64),
}

pub fn run(state: &Path) -> anyhow::Result<()> {
    let mtm = MainThreadMarker::new().ok_or_else(|| anyhow::anyhow!("胶囊要在主线程上开"))?;
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);

    let (tx, lines) = mpsc::channel();
    std::thread::spawn(move || {
        use std::io::BufRead;
        for line in std::io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            if let Some(m) = parse(&line) && tx.send(Line::Msg(m)).is_err() { return; }
        }
        let _ = tx.send(Line::Quit);
    });

    let target: Retained<Target> = unsafe { msg_send![mtm.alloc::<Target>(), init] };
    let rect = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(W, INPUT_H));
    let style = NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel;
    let panel: Retained<CapsulePanel> = unsafe {
        msg_send![mtm.alloc::<CapsulePanel>(), initWithContentRect: rect, styleMask: style, backing: NSBackingStoreType::Buffered, defer: false]
    };
    unsafe { panel.setReleasedWhenClosed(false) };
    panel.setTitle(&NSString::from_str(TITLE));
    // 状态栏那一层：比普通窗口、浮动窗口都高
    panel.setLevel(25);
    panel.setCollectionBehavior(NSWindowCollectionBehavior::CanJoinAllSpaces | NSWindowCollectionBehavior::Stationary
        | NSWindowCollectionBehavior::FullScreenAuxiliary | NSWindowCollectionBehavior::IgnoresCycle);
    panel.setOpaque(false);
    panel.setBackgroundColor(Some(&NSColor::clearColor()));
    panel.setHasShadow(true);
    // 录屏、截屏不收它（新系统的 ScreenCaptureKit 不认这个，Computer Live 截屏时另外按标题排除）
    panel.setSharingType(NSWindowSharingType::None);
    panel.setFloatingPanel(true);
    panel.setHidesOnDeactivate(false);
    panel.setBecomesKeyOnlyIfNeeded(true);
    panel.setMovable(false);
    if let Some(dark) = NSAppearance::appearanceNamed(unsafe { NSAppearanceNameDarkAqua }) { panel.setAppearance(Some(&dark)); }

    let root: Retained<DragView> = unsafe { msg_send![mtm.alloc::<DragView>(), initWithFrame: rect] };
    panel.setContentView(Some(&root));

    let dark = NSColor::colorWithSRGBRed_green_blue_alpha(0.11, 0.11, 0.12, 0.96);
    let input = capsule_box(mtm, &dark, INPUT_H / 2.0);
    root.addSubview(&input);
    let field = NSTextField::textFieldWithString(&NSString::from_str(""), mtm);
    field.setBezeled(false);
    field.setBordered(false);
    field.setDrawsBackground(false);
    field.setFocusRingType(NSFocusRingType::None);
    field.setFont(Some(&NSFont::systemFontOfSize(FONT)));
    field.setTextColor(Some(&NSColor::whiteColor()));
    field.setUsesSingleLineMode(true);
    field.setLineBreakMode(NSLineBreakMode::ByTruncatingHead);
    field.setPlaceholderString(Some(&NSString::from_str("说话或打字")));
    unsafe { field.setTarget(Some(&target)); field.setAction(Some(sel!(submit:))); }
    root.addSubview(&field);
    let white = NSColor::whiteColor();
    let bars: Vec<_> = (0..BARS).map(|_| capsule_box(mtm, &white, BAR_W / 2.0)).collect();
    for b in &bars { root.addSubview(b); }
    let button_bg = capsule_box(mtm, &white, BUTTON / 2.0);
    root.addSubview(&button_bg);
    let button = unsafe { NSButton::buttonWithImage_target_action(&symbol("stop.fill"), Some(&target), Some(sel!(toggle:)), mtm) };
    button.setBordered(false);
    button.setContentTintColor(Some(&NSColor::blackColor()));
    root.addSubview(&button);

    let status = capsule_box(mtm, &dark, SLOT_MIN_H / 2.0);
    root.addSubview(&status);
    let label = NSTextField::wrappingLabelWithString(&NSString::from_str(""), mtm);
    label.setFont(Some(&NSFont::systemFontOfSize(SMALL)));
    label.setTextColor(Some(&NSColor::whiteColor()));
    label.setPreferredMaxLayoutWidth(W - 30.0);
    label.setMaximumNumberOfLines(4);
    root.addSubview(&label);

    let spot = load_spot(state);
    let ui = Ui { mtm, state: state.to_path_buf(), spot, lines, panel, root, input, field, bars, button_bg, button, status, label,
        working: String::new(), reply: None, level: 0.0, muted: false, mic_busy: None, drag: None, shown: (false, -1.0, -1.0) };
    UI.with(|u| *u.borrow_mut() = Some(ui));
    with(|ui| { ui.layout(); ui.panel.orderFrontRegardless(); ui.panel.makeFirstResponder(None); });
    emit(json!({"ready":true}));
    let _timer = unsafe { NSTimer::scheduledTimerWithTimeInterval_target_selector_userInfo_repeats(0.03, &target, sel!(tick:), None, true) };
    app.run();
    Ok(())
}

fn capsule_box(mtm: MainThreadMarker, fill: &NSColor, radius: f64) -> Retained<NSBox> {
    let b = NSBox::initWithFrame(mtm.alloc::<NSBox>(), NSRect::ZERO);
    b.setBoxType(NSBoxType::Custom);
    b.setBorderWidth(0.0);
    b.setCornerRadius(radius);
    b.setFillColor(fill);
    b.setTitlePosition(NSTitlePosition::NoTitle);
    b.setContentViewMargins(NSSize::ZERO);
    b
}

fn symbol(name: &str) -> Retained<NSImage> {
    use objc2_app_kit::{NSFontWeightSemibold, NSImageSymbolConfiguration};
    let image = NSImage::imageWithSystemSymbolName_accessibilityDescription(&NSString::from_str(name), None).unwrap_or_else(NSImage::new);
    // 按钮小了，图标跟着小
    let config = NSImageSymbolConfiguration::configurationWithPointSize_weight(ICON, unsafe { NSFontWeightSemibold });
    image.imageWithSymbolConfiguration(&config).unwrap_or(image)
}

fn frame(x: f64, y: f64, w: f64, h: f64) -> NSRect { NSRect::new(NSPoint::new(x, y), NSSize::new(w, h)) }

impl Ui {
    /// 主屏的可用区（菜单栏下面）
    fn screen(&self) -> NSRect {
        NSScreen::screens(self.mtm).firstObject().map(|s| s.visibleFrame()).unwrap_or(frame(0.0, 0.0, 1440.0, 900.0))
    }

    /// 用户点进输入条在打字（窗口拿到了键盘）；这时不拿听到的字盖掉
    fn editing(&self) -> bool { self.panel.isKeyWindow() && self.field.currentEditor().is_some() }

    fn tick(&mut self) {
        loop {
            match self.lines.try_recv() {
                Ok(Line::Msg(m)) => self.apply(m),
                Ok(Line::Quit) | Err(mpsc::TryRecvError::Disconnected) => std::process::exit(0),
                Err(mpsc::TryRecvError::Empty) => break,
            }
        }
        if let Some((_, Some(until))) = &self.reply && Instant::now() >= *until { self.reply = None; }
        self.layout();
        #[cfg(debug_assertions)]
        self.snapshot();
    }

    /// 只在调试版：LING_CAPSULE_SNAPSHOT=文件夹 时每秒把胶囊画面存成 PNG（终端没有录屏权限时核对样子用）
    #[cfg(debug_assertions)]
    fn snapshot(&mut self) {
        use objc2_app_kit::{NSBitmapImageFileType, NSBitmapImageRep};
        let Some(dir) = std::env::var_os("LING_CAPSULE_SNAPSHOT") else { return };
        thread_local! { static LAST: std::cell::Cell<Option<Instant>> = const { std::cell::Cell::new(None) }; static N: std::cell::Cell<u32> = const { std::cell::Cell::new(0) }; }
        if LAST.with(|l| l.get().is_some_and(|t| t.elapsed().as_millis() < 1000)) { return; }
        LAST.with(|l| l.set(Some(Instant::now())));
        let bounds = self.root.bounds();
        let Some(rep) = self.root.bitmapImageRepForCachingDisplayInRect(bounds) else { return };
        self.root.cacheDisplayInRect_toBitmapImageRep(bounds, &rep);
        let Some(data) = (unsafe { rep.representationUsingType_properties(NSBitmapImageFileType::PNG, &objc2_foundation::NSDictionary::new()) }) else { return };
        let n = N.with(|n| { let v = n.get(); n.set(v + 1); v });
        let _ = std::fs::write(std::path::Path::new(&dir).join(format!("cap{n}.png")), data.to_vec());
        let _: &NSBitmapImageRep = &rep;
    }

    fn apply(&mut self, m: Msg) {
        match m {
            Msg::Status(t) => self.working = t,
            // 下一句话发出：清空输入条，回话收起
            Msg::Heard(_) => { if !self.editing() { self.field.setStringValue(&NSString::from_str("")); } self.reply = None; }
            Msg::Partial(t) => if !self.editing() { self.field.setStringValue(&NSString::from_str(&t)); },
            Msg::Level(l) => self.level = l,
            Msg::Mic(busy) => {
                self.mic_busy = busy;
                self.placeholder();
            }
            Msg::Muted(on) => {
                self.muted = on;
                self.button.setImage(Some(&symbol(if on { "mic.fill" } else { "stop.fill" })));
                if on { self.level = 0.0; }
                self.placeholder();
            }
            Msg::Reply { text, hold } => {
                let until = (!hold).then(|| Instant::now() + reply_time(&text));
                self.reply = Some((text, until));
            }
        }
    }

    fn placeholder(&self) {
        let p = match (&self.mic_busy, self.muted) {
            (Some(why), _) => why.as_str(),
            (None, true) => "已暂停听，可以打字",
            (None, false) => "说话或打字",
        };
        self.field.setPlaceholderString(Some(&NSString::from_str(p)));
    }

    /// 回车：交出去，清空，键盘还给原来的窗口
    fn submit(&mut self) {
        let text = self.field.stringValue().to_string();
        let text = text.trim();
        if !text.is_empty() { emit(json!({"text":text})); self.reply = None; }
        self.field.setStringValue(&NSString::from_str(""));
        self.panel.makeFirstResponder(None);
        if let Some(front) = NSWorkspace::sharedWorkspace().frontmostApplication() {
            #[allow(deprecated)]
            front.activateWithOptions(NSApplicationActivationOptions::empty());
        }
    }

    /// 圆按钮：只管麦克风
    fn toggle(&mut self) {
        self.muted = !self.muted;
        emit(json!({"mute":self.muted}));
        self.button.setImage(Some(&symbol(if self.muted { "mic.fill" } else { "stop.fill" })));
        if self.muted { self.level = 0.0; }
        self.placeholder();
    }

    fn drag_start(&mut self) { self.drag = Some((NSEvent::mouseLocation().x, self.panel.frame().origin.x)); }
    fn drag_move(&mut self) {
        let Some((start, origin)) = self.drag else { return };
        let mut f = self.panel.frame();
        let s = self.screen();
        f.origin.x = (origin + NSEvent::mouseLocation().x - start).clamp(s.origin.x, s.origin.x + s.size.width - W);
        self.panel.setFrame_display(f, true);
    }
    fn drag_end(&mut self) {
        if self.drag.take().is_none() { return; }
        let s = self.screen();
        self.spot = Spot::nearest(self.panel.frame().origin.x, s.origin.x, s.origin.x + s.size.width, W, MARGIN);
        save_spot(&self.state, self.spot);
        self.shown.0 = false;
        self.layout();
    }

    /// 摆好两个胶囊；下面那个显示回话，没有回话时显示「正在操作电脑…」，都没有就收起
    fn layout(&mut self) {
        let text = match (&self.reply, self.working.is_empty()) { (Some((t, _)), _) => t.clone(), (None, false) => self.working.clone(), (None, true) => String::new() };
        let show = !text.is_empty();
        let (lw, lh) = if show {
            self.label.setStringValue(&NSString::from_str(&text));
            let size = self.label.fittingSize();
            (size.width.min(W - 30.0).ceil(), size.height.ceil())
        } else { (0.0, 0.0) };
        let sh = if show { (lh + SLOT_PAD_Y).max(SLOT_MIN_H) } else { 0.0 };
        let h = INPUT_H + if show { GAP + sh } else { 0.0 };
        let s = self.screen();
        if self.drag.is_none() && self.shown != (show, h, lw) {
            self.shown = (show, h, lw);
            let x = self.spot.x(s.origin.x, s.origin.x + s.size.width, W, MARGIN);
            let y = s.origin.y + s.size.height - TOP - h;
            self.panel.setFrame_display(frame(x, y, W, h), true);
            self.root.setFrame(frame(0.0, 0.0, W, h));
            self.input.setFrame(frame(0.0, h - INPUT_H, W, INPUT_H));
            let right = W - BUTTON_RIGHT - BUTTON;
            self.button_bg.setFrame(frame(right, h - INPUT_H + (INPUT_H - BUTTON) / 2.0, BUTTON, BUTTON));
            self.button.setFrame(frame(right, h - INPUT_H + (INPUT_H - BUTTON) / 2.0, BUTTON, BUTTON));
            let fh = (FONT + 6.0).ceil();
            self.field.setFrame(frame(TEXT_LEFT, h - INPUT_H + (INPUT_H - fh) / 2.0, right - TEXT_LEFT - BARS_W - 2.0 * BARS_GAP, fh));
            let sw = lw + SLOT_PAD_X;
            self.status.setHidden(!show);
            self.label.setHidden(!show);
            self.status.setFrame(frame((W - sw) / 2.0, 0.0, sw, sh));
            self.status.setCornerRadius((sh / 2.0).min(SLOT_MIN_H / 2.0));
            self.label.setFrame(frame((W - lw) / 2.0, (sh - lh) / 2.0, lw, lh));
        }
        // 五条竖线：暂停或麦克风被占用时灰着不动
        let quiet = self.muted || self.mic_busy.is_some();
        let heights = bars(if quiet { 0.0 } else { self.level });
        let color = if quiet { NSColor::colorWithSRGBRed_green_blue_alpha(0.5, 0.5, 0.52, 1.0) } else { NSColor::whiteColor() };
        let base = h - INPUT_H;
        let left = W - BUTTON_RIGHT - BUTTON - BARS_GAP - BARS_W;
        for (i, (bar, k)) in self.bars.iter().zip(heights).enumerate() {
            let bh = (BAR_MAX * k).max(BAR_MIN);
            bar.setFrame(frame(left + i as f64 * BAR_STEP, base + (INPUT_H - bh) / 2.0, BAR_W, bh));
            bar.setFillColor(&color);
        }
    }
}
