Source: trycua/cua, commit `cac33bb5539dcc09d25b077e517ff92372b89ab2`, Rust package `platform-linux` (0.81.2). The SDK's platform dependency is patched locally so its existing capture IDs, coordinate mapping and native input handling use the same backend as LING.

LING's GNOME path selects the monitor on the RemoteDesktop session before Start. The libei worker owns that session. Each desktop image request reads one PipeWire frame from the authorized monitor and returns an in-memory PNG. Changing LING task ownership does not change the portal grant. The portal decides whether to supply and accept a restore token.

The LING changes carried from 0.62.1 to 0.81.2:
- `src/atspi/native/foreground.rs` and `src/atspi/native/focused_text.rs`: foreground binding and focus checks for GNOME Wayland windows that AT-SPI identifies.
- `src/wayland/libei.rs`, `src/wayland/shared_capture.rs`: desktop images come from the same RemoteDesktop session as input; `capture::screenshot_display_bytes` uses it first on GNOME Wayland.
- `src/atspi/native.rs`: top-level windows are recognised by their AT-SPI role, since GTK4 may report the role name "application".
- `src/tools/launch_app.rs`: PID-only placeholders are not reported as launched windows.
- `src/tools/get_window_state.rs`: windows without a verified desktop position say so and steer to element tokens or a full desktop image.
- `src/capture.rs`: the X11 root image is read directly without ImageMagick; window capture runs ImageMagick with `-silent`.
- `src/clipboard.rs`, `src/tools/type_text.rs`, `src/tools/impl_.rs`, `src/wayland/{mod,portal,shell_helper,text_keys}.rs`: small adjustments that these paths depend on.
