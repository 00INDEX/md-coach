use eframe::egui::{self, Event, ImeEvent, Key};

/// Consume a send key before the multiline editor sees it. Shift+Enter remains
/// the editor's newline shortcut; an IME confirmation can never send a message.
pub(super) fn take_send_key(ctx: &egui::Context, editor: egui::Id, allowed: bool) -> bool {
    let state_id = editor.with("composing");
    let was_composing = ctx.data(|data| data.get_temp::<bool>(state_id).unwrap_or(false));
    let focused = ctx.memory(|memory| memory.has_focus(editor));
    let (composing, ime_event) = ctx.input(|input| {
        let mut composing = was_composing;
        let mut changed = false;
        for event in &input.events {
            if let Event::Ime(event) = event {
                changed = true;
                match event {
                    ImeEvent::Preedit { text, .. } => composing = !text.is_empty(),
                    ImeEvent::Commit(_) => composing = false,
                    _ => {}
                }
            }
        }
        (composing, changed)
    });
    ctx.data_mut(|data| data.insert_temp(state_id, focused && composing));
    if !allowed || !focused || was_composing || composing || ime_event {
        return false;
    }
    let send_key = |event: &Event| {
        matches!(event,
        Event::Key {key:Key::Enter, pressed:true, repeat:false, modifiers, ..}
            if !modifiers.shift && !modifiers.alt)
    };
    ctx.input_mut(|input| {
        let send = input.events.iter().any(send_key);
        if send {
            input.events.retain(|event| !send_key(event));
        }
        send
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(shift: bool) -> Event {
        Event::Key {
            key: Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers {
                shift,
                ..Default::default()
            },
        }
    }

    fn frame(ctx: &egui::Context, id: egui::Id, mut events: Vec<Event>) -> bool {
        // Separate key presses rather than one held key auto-repeating.
        events.insert(
            0,
            Event::Key {
                key: Key::Enter,
                physical_key: None,
                pressed: false,
                repeat: false,
                modifiers: Default::default(),
            },
        );
        let mut send = false;
        ctx.run_ui(
            egui::RawInput {
                events,
                ..Default::default()
            },
            |root| {
                let ctx = &root.ctx().clone();
                ctx.memory_mut(|memory| memory.request_focus(id));
                send = take_send_key(ctx, id, true);
            },
        )
        .textures_delta
        .clear();
        send
    }

    #[test]
    fn enter_sends_shift_enter_and_ime_confirmation_do_not() {
        let ctx = egui::Context::default();
        let id = egui::Id::unique("draft");
        assert!(frame(&ctx, id, vec![key(false)]));
        assert!(!frame(&ctx, id, vec![key(true)]));
        assert!(!frame(
            &ctx,
            id,
            vec![Event::Ime(ImeEvent::Preedit {
                text: "ka".into(),
                active_range_chars: None,
            })]
        ));
        assert!(!frame(&ctx, id, vec![key(false)]));
        assert!(!frame(
            &ctx,
            id,
            vec![Event::Ime(ImeEvent::Commit("卡".into())), key(false)]
        ));
        assert!(frame(&ctx, id, vec![key(false)]));
    }
}
