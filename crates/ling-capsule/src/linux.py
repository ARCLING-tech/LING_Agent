# LING 的 Linux 胶囊（GTK3）：显示状态，能打字、暂停麦克风、左右拖动吸附。
# 样子和 Mac、Windows 一样：上面输入条（说话或打字 + 三根音量竖条 + 白色圆按钮），下面一个状态 / 回话位。
# `ling capsule 状态文件` 在 Linux 上换成系统的 python3 跑这段（要 python3-gi，Ubuntu 桌面自带），
# GDK_BACKEND=x11：Wayland 桌面上也走 XWayland，才能自己摆位置、浮在最上面。
# 只用 GTK 控件 + CSS，不用 cairo（有的系统没装 python3-gi-cairo）。
# 后台写给它 / 它写回去的格式见 ling-daemon 的 capsule.rs；开好了先写 {"ready":true}。stdin 关了就退出。
import json, sys, time
import gi
gi.require_version("Gtk", "3.0")
gi.require_version("Gdk", "3.0")
from gi.repository import Gtk, Gdk, GLib, Pango

TITLE = "LING Capsule"
# 尺寸和 lib.rs 的 size 模块同一组数
W, INPUT_H, GAP, TOP, MARGIN, BUTTON, BUTTON_RIGHT, TEXT_LEFT = 360, 34, 6, 8, 12, 22, 6, 14
BARS, BAR_W, BAR_STEP, BAR_MAX, BAR_MIN, BARS_GAP = 5, 2, 3.5, 13, 3, 8
STATE = sys.argv[1] if len(sys.argv) > 1 else None

CSS = b"""
window { background-color: transparent; }
.pill { background-color: rgba(28, 28, 30, 0.96); border-radius: 17px; }
.slot { background-color: rgba(28, 28, 30, 0.96); border-radius: 13px; padding: 6px 12px; min-height: 14px; }
entry.field { background: transparent; border: none; box-shadow: none; outline: none; color: #ffffff;
  caret-color: #ffffff; font-family: "Noto Sans CJK SC", sans-serif; font-size: 12px; padding: 0; min-height: 18px; }
entry.field:focus { box-shadow: none; }
entry.field image { color: transparent; }
.reply { color: #ffffff; font-family: "Noto Sans CJK SC", sans-serif; font-size: 11.5px; font-weight: 600; }
.bar { background-color: #ffffff; border-radius: 1px; min-width: 2px; }
.bar.quiet { background-color: #808085; }
button.mic { background: #ffffff; background-image: none; border: none; box-shadow: none; border-radius: 11px;
  min-width: 22px; min-height: 22px; padding: 0; color: #000000; -gtk-icon-shadow: none; }
button.mic image { color: #000000; -gtk-icon-transform: scale(0.75); }
"""


def emit(value):
    sys.stdout.write(json.dumps(value, ensure_ascii=False) + "\n")
    sys.stdout.flush()


def reply_time(text):
    return min(3.0 + 0.15 * len(text), 12.0)


def bars(level):
    level = max(0.0, min(1.0, level))
    return [0.25 + 0.75 * level * m for m in (0.5, 0.8, 1.0, 0.75, 0.45)]


def load_spot():
    try:
        with open(STATE, encoding="utf-8") as f:
            spot = json.load(f).get("spot")
        return spot if spot in ("left", "center", "right") else "center"
    except Exception:
        return "center"


def save_spot(spot):
    if not STATE:
        return
    try:
        with open(STATE, "w", encoding="utf-8") as f:
            json.dump({"spot": spot}, f)
    except Exception:
        pass


def spot_x(spot, x0, width):
    if spot == "left":
        return x0 + MARGIN
    if spot == "right":
        return x0 + width - MARGIN - W
    return x0 + (width - W) // 2


class Capsule(Gtk.Window):
    def __init__(self):
        # POPUP：不经过窗口管理器，自己摆位置、浮在最上面、不抢焦点（打字时临时抓键盘）
        super().__init__(type=Gtk.WindowType.POPUP)
        self.set_title(TITLE)
        self.set_app_paintable(True)
        self.set_keep_above(True)
        visual = self.get_screen().get_rgba_visual()
        if visual is not None:
            self.set_visual(visual)
        provider = Gtk.CssProvider()
        provider.load_from_data(CSS)
        Gtk.StyleContext.add_provider_for_screen(self.get_screen(), provider, Gtk.STYLE_PROVIDER_PRIORITY_APPLICATION)

        self.spot = load_spot()
        self.working = ""
        self.reply_text = None
        self.until = None
        self.level = 0.0
        self.muted = False
        self.mic_busy = None
        self.editing = False
        self.drag = None

        box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=GAP)
        self.add(box)
        pill = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=0)
        pill.get_style_context().add_class("pill")
        pill.set_size_request(W, INPUT_H)
        box.pack_start(pill, False, False, 0)

        self.field = Gtk.Entry()
        self.field.get_style_context().add_class("field")
        self.field.set_has_frame(False)
        self.field.set_hexpand(True)
        self.field.set_valign(Gtk.Align.CENTER)
        self.field.set_margin_start(TEXT_LEFT)
        self.field.connect("button-press-event", self.on_field_press)
        self.field.connect("activate", lambda *_: self.submit())
        self.field.connect("key-press-event", self.on_key)
        pill.pack_start(self.field, True, True, 0)

        meter = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=int(BAR_STEP - BAR_W))
        meter.set_margin_start(BARS_GAP)
        meter.set_margin_end(BARS_GAP)
        meter.set_valign(Gtk.Align.CENTER)
        meter.set_size_request(-1, BAR_MAX)
        self.bars = []
        for _ in range(BARS):
            b = Gtk.Box()
            b.get_style_context().add_class("bar")
            b.set_valign(Gtk.Align.CENTER)
            b.set_size_request(BAR_W, BAR_MIN)
            meter.pack_start(b, False, False, 0)
            self.bars.append(b)
        pill.pack_start(meter, False, False, 0)

        self.icon = Gtk.Image.new_from_icon_name("media-playback-stop-symbolic", Gtk.IconSize.BUTTON)
        self.button = Gtk.Button()
        self.button.set_image(self.icon)
        self.button.set_relief(Gtk.ReliefStyle.NONE)
        self.button.set_can_focus(False)
        self.button.get_style_context().add_class("mic")
        self.button.set_size_request(BUTTON, BUTTON)
        self.button.set_valign(Gtk.Align.CENTER)
        self.button.set_margin_end(BUTTON_RIGHT)
        self.button.connect("clicked", lambda *_: self.toggle())
        pill.pack_start(self.button, False, False, 0)

        self.slot = Gtk.Box()
        self.slot.get_style_context().add_class("slot")
        self.slot.set_halign(Gtk.Align.CENTER)
        self.label = Gtk.Label(label="")
        self.label.get_style_context().add_class("reply")
        self.label.set_line_wrap(True)
        self.label.set_line_wrap_mode(Pango.WrapMode.WORD_CHAR)
        self.label.set_max_width_chars(30)
        self.label.set_lines(4)
        self.label.set_ellipsize(Pango.EllipsizeMode.END)
        self.label.set_justify(Gtk.Justification.CENTER)
        self.slot.pack_start(self.label, False, False, 0)
        box.pack_start(self.slot, False, False, 0)

        # 输入条空白处按住可以左右拖，松手吸到左 / 中 / 右
        self.add_events(Gdk.EventMask.BUTTON_PRESS_MASK | Gdk.EventMask.BUTTON_RELEASE_MASK | Gdk.EventMask.POINTER_MOTION_MASK)
        self.connect("button-press-event", self.on_press)
        self.connect("motion-notify-event", self.on_motion)
        self.connect("button-release-event", self.on_release)
        self.connect("grab-broken-event", lambda *_: self.stop_editing() or False)

        box.show_all()
        self.slot.hide()
        self.placeholder()
        self.paint_bars()
        self.place()
        self.show()

    # ---------- 摆放 ----------
    def area(self):
        display = Gdk.Display.get_default()
        mon = display.get_primary_monitor() or display.get_monitor(0)
        return mon.get_workarea()

    def place(self):
        text = self.reply_text or self.working
        if text:
            self.label.set_text(text)
            self.slot.show()
        else:
            self.slot.hide()
        if self.drag is not None:
            return
        a = self.area()
        self.resize(W, 1)
        self.move(spot_x(self.spot, a.x, a.width), a.y + TOP)

    def placeholder(self):
        if self.mic_busy:
            p = self.mic_busy
        elif self.muted:
            p = "已暂停听，可以打字"
        else:
            p = "说话或打字"
        self.field.set_placeholder_text(p)

    def paint_bars(self):
        quiet = self.muted or bool(self.mic_busy)
        for b, k in zip(self.bars, bars(0.0 if quiet else self.level)):
            b.set_size_request(BAR_W, max(int(BAR_MAX * k), BAR_MIN))
            ctx = b.get_style_context()
            if quiet:
                ctx.add_class("quiet")
            else:
                ctx.remove_class("quiet")

    # ---------- 后台送来的 ----------
    def apply(self, m):
        if "reply" in m:
            text = m.get("reply") or ""
            self.reply_text = text or None
            self.until = None if m.get("hold") else time.monotonic() + reply_time(text)
        elif "status" in m:
            self.working = m.get("status") or ""
        elif "heard" in m:
            # 下一句话发出：清空输入条，回话收起
            if not self.editing:
                self.field.set_text("")
            self.reply_text = None
        elif "partial" in m:
            if not self.editing:
                self.field.set_text(m.get("partial") or "")
                self.field.set_position(-1)
        elif "level" in m:
            try:
                self.level = max(0.0, min(1.0, float(m["level"])))
            except (TypeError, ValueError):
                pass
            self.paint_bars()
            return
        elif "mic" in m:
            self.mic_busy = m.get("mic")
            self.placeholder()
            self.paint_bars()
            return
        elif "muted" in m:
            # 后台设成暂停或在听：「直接做」开场先暂停
            self.muted = bool(m.get("muted"))
            self.icon.set_from_icon_name("audio-input-microphone-symbolic" if self.muted else "media-playback-stop-symbolic", Gtk.IconSize.BUTTON)
            if self.muted:
                self.level = 0.0
            self.placeholder()
            self.paint_bars()
            return
        else:
            return
        self.place()

    def tick(self):
        if self.reply_text and self.until and time.monotonic() >= self.until:
            self.reply_text = None
            self.until = None
            self.place()
        return True

    # ---------- 打字 ----------
    def on_field_press(self, _w, event):
        if not self.editing:
            self.start_editing(event)
        return False

    def start_editing(self, event=None):
        """POPUP 窗口拿不到窗口管理器给的焦点：临时把键盘和鼠标抓过来，点到胶囊外面就放掉"""
        gdkwin = self.get_window()
        seat = Gdk.Display.get_default().get_default_seat()
        status = seat.grab(gdkwin, Gdk.SeatCapabilities.ALL, True, None, event, None, None)
        if status != Gdk.GrabStatus.SUCCESS:
            return
        self.editing = True
        if self.field.get_text() and not self.field.get_text().strip():
            self.field.set_text("")
        self.field.grab_focus()
        self.focus_change(True)

    def stop_editing(self):
        if not self.editing:
            return
        self.editing = False
        self.focus_change(False)
        Gdk.Display.get_default().get_default_seat().ungrab()

    def focus_change(self, on):
        ev = Gdk.Event.new(Gdk.EventType.FOCUS_CHANGE)
        ev.focus_change.window = self.get_window()
        ev.focus_change.send_event = 1
        ev.focus_change.in_ = 1 if on else 0
        self.field.send_focus_change(ev)

    def on_key(self, _w, event):
        if event.keyval == Gdk.KEY_Escape:
            self.stop_editing()
            return True
        return False

    def submit(self):
        text = self.field.get_text().strip()
        if text:
            emit({"text": text})
            self.reply_text = None
            self.place()
        self.field.set_text("")
        # 回车后键盘还给原来的窗口
        self.stop_editing()

    # ---------- 圆按钮：只管麦克风 ----------
    def toggle(self):
        self.muted = not self.muted
        emit({"mute": self.muted})
        self.icon.set_from_icon_name("audio-input-microphone-symbolic" if self.muted else "media-playback-stop-symbolic", Gtk.IconSize.BUTTON)
        if self.muted:
            self.level = 0.0
        self.placeholder()
        self.paint_bars()

    # ---------- 拖动 ----------
    def inside(self, event):
        alloc = self.get_allocation()
        return 0 <= event.x < alloc.width and 0 <= event.y < alloc.height

    def on_press(self, _w, event):
        if self.editing and not self.inside(event):
            # 打字时点到胶囊外面：不打了
            self.stop_editing()
            return True
        if event.button == 1 and event.y < INPUT_H:
            self.drag = (event.x_root, self.get_position()[0])
        return False

    def on_motion(self, _w, event):
        if self.drag is None:
            return False
        start, origin = self.drag
        a = self.area()
        x = int(min(max(origin + event.x_root - start, a.x), a.x + a.width - W))
        self.move(x, self.get_position()[1])
        return True

    def on_release(self, _w, _event):
        if self.drag is None:
            return False
        self.drag = None
        a = self.area()
        x = self.get_position()[0]
        self.spot = min(("left", "center", "right"), key=lambda s: abs(spot_x(s, a.x, a.width) - x))
        save_spot(self.spot)
        self.place()
        return False


def main():
    win = Capsule()
    channel = GLib.IOChannel.unix_new(sys.stdin.fileno())
    channel.set_encoding("utf-8")

    def readable(ch, cond):
        if cond & (GLib.IOCondition.HUP | GLib.IOCondition.ERR) and not cond & GLib.IOCondition.IN:
            Gtk.main_quit()
            return False
        status, line, _, _ = ch.read_line()
        if status == GLib.IOStatus.EOF:
            Gtk.main_quit()
            return False
        if line:
            try:
                m = json.loads(line)
            except ValueError:
                return True
            if isinstance(m, dict):
                win.apply(m)
        return True

    GLib.io_add_watch(channel, GLib.PRIORITY_DEFAULT, GLib.IOCondition.IN | GLib.IOCondition.HUP | GLib.IOCondition.ERR, readable)
    GLib.timeout_add(100, win.tick)
    GLib.idle_add(lambda: emit({"ready": True}) or False)
    Gtk.main()


main()
