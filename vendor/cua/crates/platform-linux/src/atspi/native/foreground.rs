// Exact GNOME targets from list_windows. Re-read state from the live object;
// a title, process name or remembered focus event does not identify a window.
use super::*;
use anyhow::ensure;
use std::time::Instant;

// LING owns one desktop lease. Carry its target across the SDK's blocking
// workers to the last keyboard/pointer submission (including clipboard paste).
static INPUT_TARGET: Mutex<Option<(u32, u64)>> = Mutex::new(None);

pub struct InputGuard(());
impl InputGuard {
    pub fn new(target: (u32, u64)) -> Result<Self> {
        let mut slot = INPUT_TARGET.lock().unwrap();
        ensure!(slot.is_none(), "another guarded input is in flight");
        *slot = Some(target);
        Ok(Self(()))
    }
}
impl Drop for InputGuard {
    fn drop(&mut self) {
        *INPUT_TARGET.lock().unwrap() = None;
    }
}

pub(crate) fn input_target() -> Option<(u32, u64)> {
    *INPUT_TARGET.lock().unwrap()
}

pub(crate) fn check_before_send() -> Result<()> {
    if let Some((pid, id)) = input_target() {
        ensure!(
            active(pid, id)?,
            "target lost focus before input; no new input was sent"
        );
    }
    Ok(())
}

pub(crate) fn unlocked() -> Result<()> {
    bounded_for(
        Duration::from_secs(2),
        async {
            let bus = zbus::Connection::session().await?;
            let proxy = zbus::Proxy::new(
                &bus,
                "org.gnome.ScreenSaver",
                "/org/gnome/ScreenSaver",
                "org.gnome.ScreenSaver",
            )
            .await?;
            let shield: bool = proxy.call("GetActive", &()).await?;
            ensure!(!shield, "GNOME 桌面当前锁定，请解锁后重试");
            Ok(())
        },
        || Err(anyhow!("unable to confirm GNOME desktop is unlocked")),
    )
}

fn inspect(pid: u32, id: u64, request_focus: bool) -> Result<bool> {
    bounded_for(
        Duration::from_secs(2),
        async {
            let conn = shared_connection().await?;
            let app = app_for_pid(conn, pid)
                .await?
                .context("target application disappeared")?;
            let dbus = atspi::zbus::fdo::DBusProxy::new(conn.connection()).await?;
            for child in app.get_children().await? {
                let Some(object) = RawObjectRef::from_atspi(&child) else {
                    continue;
                };
                if gnome_accessible_id(pid, &object) != id {
                    continue;
                }
                ensure!(
                    pid_of(&dbus, &child).await == Some(pid),
                    "window owner changed"
                );
                let frame = accessible_for(conn, &object).await?;
                if request_focus {
                    if let Ok(component) = frame.proxies().await?.component().await {
                        let _ = call(component.grab_focus()).await;
                    }
                }
                return Ok(frame.get_state().await?.contains(State::Active));
            }
            anyhow::bail!("window does not belong to this PID or has closed")
        },
        || Err(anyhow!("timed out verifying window focus")),
    )
}

pub fn active(pid: u32, id: u64) -> Result<bool> {
    ensure!(
        crate::wayland::is_wayland() && crate::wayland::shell_helper::gnome_shell_session(),
        "verified focus requires GNOME Wayland"
    );
    unlocked()?;
    if is_gnome_accessible_handle(id) {
        return inspect(pid, id, false);
    }
    Ok(
        crate::wayland::shell_helper::trusted_focus(Instant::now() + Duration::from_secs(1))?
            == Some((Some(pid), id)),
    )
}

#[cfg(feature = "portal-input")]
pub fn select(pid: u32, id: u64) -> Result<&'static str> {
    use crate::wayland::libei::{
        key_sequence,
        KeyTransition::{Press, Release},
    };
    if active(pid, id)? {
        return Ok("already_active");
    }
    if !is_gnome_accessible_handle(id) {
        ensure!(
            crate::wayland::shell_helper::trusted_window_ids_for_pid(pid)
                .is_some_and(|ids| ids.contains(&id)),
            "window owner unverified"
        );
        crate::wayland::shell_helper::trusted_focus_window(
            pid,
            id,
            Instant::now() + Duration::from_secs(2),
        )?;
        return Ok("shell");
    }
    inspect(pid, id, true)?;
    std::thread::sleep(Duration::from_millis(120));
    if active(pid, id)? {
        return Ok("accessibility");
    }
    let binding = std::process::Command::new("gsettings")
        .args(["get", "org.gnome.desktop.wm.keybindings", "cycle-windows"])
        .output()?;
    ensure!(
        binding.status.success()
            && String::from_utf8_lossy(&binding.stdout)
                .to_ascii_lowercase()
                .contains("'<alt>escape'"),
        "GNOME Alt+Escape window cycle is not configured"
    );
    crate::wayland::libei::wait_keyboard_ready()?;
    // Each committed switch changes the MRU order. Advance by increasing
    // distances within a single Alt hold, so same-app siblings are reachable.
    let deadline = Instant::now() + Duration::from_secs(12);
    for distance in 1..=8 {
        key_sequence(&[Press(56)])?;
        let cycle = (|| -> Result<()> {
            for _ in 0..distance {
                ensure!(Instant::now() < deadline, "window switching timed out");
                key_sequence(&[Press(1), Release(1)])?;
                std::thread::sleep(Duration::from_millis(100));
            }
            Ok(())
        })();
        let release = key_sequence(&[Release(56)]);
        cycle.and(release)?;
        std::thread::sleep(Duration::from_millis(180));
        if active(pid, id)? {
            return Ok("window_switcher");
        }
    }
    anyhow::bail!("could not verify the requested window after bounded GNOME window switching")
}
