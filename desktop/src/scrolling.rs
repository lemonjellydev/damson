//! Tests for the scroll position of a conversation, drawn without a window system.
use crate::link::{Body, Row, RowId};
use crate::{ChatWindow, Line, Talk, view};
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Platform, WindowAdapter, WindowEvent, update_timers_and_animations};
use slint::{
    ComponentHandle, Global, LogicalPosition, LogicalSize, ModelRc, PlatformError, VecModel,
};
use std::rc::Rc;

const NOW: i64 = 1_798_145_400;

struct Offscreen;

impl Platform for Offscreen {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer))
    }
}

/// Handle pending property changes and draw, as the event loop does for a frame.
/// Return the middle of the message list, without the scroll bar.
fn frame(chat: &ChatWindow) -> Vec<u8> {
    update_timers_and_animations();
    let pixels = chat.window().take_snapshot().unwrap();
    let row = pixels.width() as usize * 4;
    let rows = pixels.as_bytes().chunks(row).take(480).skip(100);
    rows.flat_map(|pixels| &pixels[..row - 80])
        .copied()
        .collect()
}

/// Turn the wheel in small steps, as a trackpad does. Positive values move up.
fn scroll(chat: &ChatWindow, step: f32, times: u32) -> Vec<u8> {
    for _ in 0..times {
        chat.window().dispatch_event(WindowEvent::PointerScrolled {
            position: LogicalPosition::new(300.0, 300.0),
            delta_x: 0.0,
            delta_y: step,
        });
        frame(chat);
    }
    frame(chat)
}

/// Mostly single lines, so that rows of another height soon come into view and
/// change the estimated height of the list.
fn lines(count: u64) -> Vec<Line> {
    let row = |i: u64| {
        let words = if i.is_multiple_of(3) { 40 } else { 2 };
        Row {
            id: RowId(i),
            at: Some(NOW + i as i64 * 20),
            body: Body::Theirs(format!("{i} {}", "words ".repeat(words))),
        }
    };
    view::lines(&(0..count).map(row).collect::<Vec<_>>(), NOW, &chrono::Utc)
}

#[test]
fn small_steps_leave_the_newest_message() {
    slint::platform::set_platform(Box::new(Offscreen)).unwrap();
    let chat = ChatWindow::new().unwrap();
    chat.window().set_size(LogicalSize::new(614.0, 620.0));
    let talk = Talk::get(&chat);
    talk.set_page("talk".into());
    let shown = Rc::new(VecModel::from(lines(80)));
    talk.set_lines(ModelRc::from(Rc::clone(&shown)));
    let arrive = |count| shown.push(lines(count).pop().unwrap());
    chat.show().unwrap();
    frame(&chat);
    let newest = frame(&chat);
    assert!(newest == frame(&chat) && talk.get_at_end());

    // The newest message still counts as visible, but nothing pulls it back.
    let near = scroll(&chat, 0.5, 6);
    assert!(near != newest && talk.get_at_end());
    let up = scroll(&chat, 3.0, 40);
    assert!(up != near && !talk.get_at_end());
    assert!(up == frame(&chat), "the list moved without a step");
    arrive(81);
    frame(&chat);
    assert!(up == frame(&chat), "a new message moved the list");

    // At the end, the list follows new messages again.
    let end = scroll(&chat, -6.0, 60);
    assert!(end != up && talk.get_at_end());
    arrive(82);
    frame(&chat);
    assert!(end != frame(&chat) && talk.get_at_end());
}
