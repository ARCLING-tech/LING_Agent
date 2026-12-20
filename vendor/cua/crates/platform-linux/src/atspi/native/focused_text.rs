// A GNOME input method can consume synthetic keystrokes as composition.
// Insert UTF-8 only into a currently focused editable in an active window.
use super::*;

async fn active_ancestor(conn: &AccessibilityConnection, mut current: RawObjectRef) -> bool {
    for _ in 0..48 {
        let Some(Ok(acc)) = call(accessible_for(conn, &current)).await else {
            break;
        };
        if call(acc.get_state())
            .await
            .is_some_and(|s| s.is_ok_and(|s| s.contains(State::Active)))
        {
            return match super::foreground::input_target() {
                Some((pid, id)) if is_gnome_accessible_handle(id) => gnome_accessible_id(pid, &current) == id,
                _ => true,
            };
        }
        let Some(Ok(parent)) = call(acc.parent()).await else {
            break;
        };
        let Some(parent) = RawObjectRef::from_atspi(&parent) else {
            break;
        };
        if parent.name != current.name || parent.path == current.path {
            break;
        }
        current = parent;
    }
    false
}

pub(crate) fn insert_desktop_text(text: &str) -> Result<bool> {
    let dispatched = std::cell::Cell::new(false);
    bounded(
        async {
            let conn = shared_connection().await?;
            let candidates = focus_map().lock().unwrap().clone();
            let mut target = None;
            for (name, path) in candidates {
                let object = RawObjectRef { name, path };
                let Some(Ok(acc)) = call(accessible_for(conn, &object)).await else {
                    continue;
                };
                let focused = call(acc.get_state())
                    .await
                    .is_some_and(|v| v.is_ok_and(|s| s.contains(State::Focused)));
                if !focused || !active_ancestor(conn, object).await {
                    continue;
                }
                if target.replace(acc).is_some() {
                    return Ok(false);
                }
            }
            let Some(acc) = target else { return Ok(false) };
            let interfaces = acc.get_interfaces().await?;
            if !interfaces.contains(Interface::EditableText) {
                return Ok(false);
            }
            let proxies = acc.proxies().await?;
            let field = proxies.text().await?;
            let edit = proxies.editable_text().await?;
            let selections = field.get_n_selections().await?;
            let whole = selections == 1 && full_selection(&field).await;
            let offset = field.caret_offset().await?;
            let len = editable_insert_length_for(text, toolkit_of(&acc)).await;
            if !acc.get_state().await?.contains(State::Focused) {
                return Ok(false);
            }
            if whole {
                dispatched.set(true);
                send_input("EditableText.SetTextContents", edit.set_text_contents(text)).await
            } else if selections == 0 && offset >= 0 {
                let Some(len) = len else { return Ok(false) };
                dispatched.set(true);
                send_input(
                    "EditableText.InsertText",
                    edit.insert_text(offset, text, len),
                )
                .await
            } else {
                Ok(false)
            }
        },
        || {
            if dispatched.get() {
                Err(
                    InputMayHaveLanded("editable text write timed out; check the field".into())
                        .into(),
                )
            } else {
                Ok(false)
            }
        },
    )
}
