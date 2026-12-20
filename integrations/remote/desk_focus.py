# 远程桌面：LING 后台在「电脑」标签连着时启动本脚本，读运行主机桌面的无障碍事件，
# 光标进了输入框就输出 {"edit": true, ...}，离开输出 {"edit": false}，一行一个 JSON。
# Chrome 要带 --force-renderer-accessibility 才报这些事件。
import json, sys, gi
gi.require_version("Atspi", "2.0")
from gi.repository import Atspi

TEXT_ROLES = {"entry", "password text", "text", "terminal", "editbar", "paragraph", "document text", "spin button", "combo box"}
last = None

def say(edit, kind=""):
    global last
    if edit == last:
        return
    last = edit
    print(json.dumps({"edit": edit, "kind": kind}, ensure_ascii=False), flush=True)

def on_focus(ev):
    try:
        if not ev.detail1:
            return
        o = ev.source
        st = o.get_state_set()
        role = o.get_role_name()
        editable = st.contains(Atspi.StateType.EDITABLE) and role in TEXT_ROLES or role in ("entry", "password text")
        say(bool(editable), "password" if role == "password text" else role)
    except Exception:
        pass

listener = Atspi.EventListener.new(on_focus)
listener.register("object:state-changed:focused")
say(False)
Atspi.event_main()
