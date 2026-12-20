// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use std::{
    path::Path,
    sync::{Mutex, OnceLock},
};

use clipboard_rs::{common::RustImage, Clipboard, ClipboardContext, ContentFormat};
use cua_driver_core::clipboard::ClipboardBackend;

pub struct LinuxClipboard {
    context: OnceLock<Result<Mutex<ClipboardContext>, String>>,
}

impl LinuxClipboard {
    pub fn new() -> Self {
        Self {
            context: OnceLock::new(),
        }
    }

    fn context(&self) -> Result<std::sync::MutexGuard<'_, ClipboardContext>, String> {
        self.context
            .get_or_init(|| {
                ClipboardContext::new()
                    .map(Mutex::new)
                    .map_err(|error| error.to_string())
            })
            .as_ref()
            .map_err(Clone::clone)?
            .lock()
            .map_err(|_| "clipboard lock was poisoned".to_owned())
    }
}

fn absolute_existing_file(path: &str) -> Result<String, String> {
    let path = Path::new(path);
    if !path.is_absolute() {
        return Err("clipboard file paths must be absolute".into());
    }
    let canonical = path.canonicalize().map_err(|error| error.to_string())?;
    if !canonical.is_file() {
        return Err("clipboard path must identify an existing file".into());
    }
    Ok(canonical.to_string_lossy().into_owned())
}

impl ClipboardBackend for LinuxClipboard {
    fn available_formats(&self) -> Result<Vec<String>, String> {
        self.context()?
            .available_formats()
            .map_err(|e| e.to_string())
    }

    fn read_text(&self) -> Result<Option<String>, String> {
        let context = self.context()?;
        if context.has(ContentFormat::Text) {
            context.get_text().map(Some).map_err(|e| e.to_string())
        } else {
            Ok(None)
        }
    }

    fn write_text(&self, text: String) -> Result<(), String> {
        self.context()?.set_text(text).map_err(|e| e.to_string())
    }

    fn write_image(&self, absolute_path: &str) -> Result<(), String> {
        let path = absolute_existing_file(absolute_path)?;
        let image = clipboard_rs::RustImageData::from_path(&path).map_err(|e| e.to_string())?;
        self.context()?.set_image(image).map_err(|e| e.to_string())
    }

    fn write_file_url(&self, absolute_path: &str) -> Result<(), String> {
        let path = absolute_existing_file(absolute_path)?;
        self.context()?
            .set_files(vec![path])
            .map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn construction_does_not_start_native_clipboard() {
        let backend = LinuxClipboard::new();
        assert!(backend.context.get().is_none());
    }

    #[test]
    fn rejects_relative_local_paths_before_clipboard_access() {
        let backend = LinuxClipboard::new();
        assert!(backend
            .write_file_url("relative.txt")
            .unwrap_err()
            .contains("absolute"));
        assert!(backend
            .write_image("relative.png")
            .unwrap_err()
            .contains("absolute"));
    }

    /// Needs an X server; CI runs it under `xvfb-run` in ci-rust-linux.yml.
    #[test]
    #[ignore = "requires an X11 display (run under xvfb-run)"]
    fn native_clipboard_round_trips_text_on_x11() {
        let backend = LinuxClipboard::new();
        backend
            .write_text("cua-driver clipboard test".into())
            .unwrap();
        assert_eq!(
            backend.read_text().unwrap().as_deref(),
            Some("cua-driver clipboard test")
        );
    }
}

// Stage one paste on GNOME when a foreground keyboard refusal guarantees that
// no characters went out. Preserve each existing plain-text representation;
// leave richer or unknown clipboard formats with their original owner.
pub(crate) fn paste_focused_text(text: &str) -> anyhow::Result<()> {
    use clipboard_rs::ClipboardContent;
    use std::time::Duration;
    use x11rb::protocol::xproto::ConnectionExt;

    static BOARD: OnceLock<LinuxClipboard> = OnceLock::new();
    let context = BOARD
        .get_or_init(LinuxClipboard::new)
        .context()
        .map_err(anyhow::Error::msg)?;
    let clipboard_error =
        |error: Box<dyn std::error::Error + Send + Sync>| anyhow::anyhow!("{error}");
    let owner = || -> anyhow::Result<Option<u32>> {
        if !matches!(&*context, ClipboardContext::X11(_)) {
            return Ok(None);
        }
        let (conn, _) = x11rb::connect(None)?;
        let atom = conn.intern_atom(false, b"CLIPBOARD")?.reply()?.atom;
        let current = conn.get_selection_owner(atom)?.reply()?.owner;
        Ok(Some(current))
    };
    let before = owner()?;
    let formats = match context.available_formats() {
        Ok(formats) => formats,
        Err(error) => {
            // X11 conversion to TARGETS fails on a genuinely empty selection.
            // An unreadable existing selection must never be treated as empty.
            anyhow::ensure!(
                before == Some(0),
                "cannot preserve the current clipboard: {error}"
            );
            Vec::new()
        }
    };
    let mut saved = Vec::new();
    for format in &formats {
        let plain = matches!(
            format.as_str(),
            "UTF8_STRING" | "TEXT" | "STRING" | "COMPOUND_TEXT"
        ) || format.eq_ignore_ascii_case("text/plain")
            || format.to_ascii_lowercase().starts_with("text/plain;");
        anyhow::ensure!(
            plain,
            "clipboard contains non-text data; use an editable element_token"
        );
        let bytes = context.get_buffer(format).map_err(clipboard_error)?;
        saved.push(ClipboardContent::Other(format.clone(), bytes));
    }
    const RECEIPT: &str = "application/x-ling-temporary-paste";
    let receipt = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_nanos()
        .to_le_bytes();
    anyhow::ensure!(
        owner()? == before,
        "clipboard changed while preparing paste"
    );
    let active = || {
        crate::input::action::current().is_none_or(|action| {
            !action.is_abandoned() && std::time::Instant::now() < action.deadline()
        })
    };
    anyhow::ensure!(active(), "input was cancelled before paste");
    context
        .set(vec![
            ClipboardContent::Text(text.to_owned()),
            ClipboardContent::Other("text/plain;charset=utf-8".into(), text.as_bytes().to_vec()),
            ClipboardContent::Other(RECEIPT.into(), receipt.to_vec()),
        ])
        .map_err(clipboard_error)?;
    std::thread::sleep(Duration::from_millis(100));
    let paste = if active() {
        crate::wayland::hotkey_focused(&["ctrl".into(), "v".into()])
    } else {
        Err(anyhow::anyhow!("input was cancelled before paste"))
    };
    std::thread::sleep(Duration::from_millis(250));
    if context.get_buffer(RECEIPT).ok().as_deref() == Some(&receipt[..]) {
        let restored = if saved.is_empty() {
            context.clear()
        } else {
            context.set(saved)
        };
        restored.map_err(|e| {
            anyhow::anyhow!(
                "paste attempted; clipboard restore failed: {e}; check the field before retrying"
            )
        })?;
    }
    paste.map_err(|e| {
        anyhow::anyhow!("paste delivery uncertain: {e}; check the field before retrying")
    })
}
