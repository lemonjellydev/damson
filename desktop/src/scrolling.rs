//! Offscreen scrolling tests for conversations and Settings.
use crate::link::{Body, Row, RowId};
use crate::{ChatWindow, Line, Talk, view};
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Platform, WindowAdapter, WindowEvent, update_timers_and_animations};
use slint::{
    ComponentHandle, Global, LogicalPosition, LogicalSize, ModelRc, PlatformError, VecModel,
};
use std::rc::Rc;

const NOW: i64 = 1_798_145_400;

pub struct Offscreen;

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

#[test]
fn the_last_settings_tab_is_reachable_at_minimum_height() {
    use crate::{MainWindow, Options, Start};
    use slint::platform::PointerEventButton;
    use std::cell::Cell;

    slint::platform::set_platform(Box::new(Offscreen)).unwrap();
    for (layout, width, height, bottom) in [(1, 340.0, 240.0, 102.0), (2, 280.0, 344.0, 320.0)] {
        let main = MainWindow::new().unwrap();
        main.set_layout(layout);
        Start::get(&main).set_open(false);
        let talk = Talk::get(&main);
        talk.set_page("settings".into());
        talk.set_joined(true);
        let options = Options::get(&main);
        options.set_layout(layout);
        let selected = Rc::new(Cell::new(None));
        let result = Rc::clone(&selected);
        options.on_choose(move |what, tab| {
            assert_eq!(what, "part");
            result.set(Some(tab));
        });

        let window = main.window();
        window.set_size(LogicalSize::new(width, height));
        main.show().unwrap();
        let draw = || {
            update_timers_and_animations();
            window.take_snapshot().unwrap();
        };
        draw();
        // Scroll the navigation column independently of the settings form.
        let position = LogicalPosition::new(28.0, bottom);
        window.dispatch_event(WindowEvent::PointerScrolled {
            position,
            delta_x: 0.0,
            delta_y: -300.0,
        });
        draw();
        let button = PointerEventButton::Left;
        window.dispatch_event(WindowEvent::PointerPressed { position, button });
        window.dispatch_event(WindowEvent::PointerReleased { position, button });
        assert_eq!(selected.get(), Some(5), "layout {layout}");
        main.hide().unwrap();
    }
}

#[test]
fn the_license_buttons_are_reachable_at_minimum_height() {
    use crate::{About, MainWindow, Options, Start};
    use slint::platform::PointerEventButton;

    slint::platform::set_platform(Box::new(Offscreen)).unwrap();
    for (layout, width, height) in [(1, 340.0, 240.0), (2, 280.0, 344.0)] {
        let main = MainWindow::new().unwrap();
        main.set_layout(layout);
        Start::get(&main).set_open(false);
        let talk = Talk::get(&main);
        talk.set_page("settings".into());
        talk.set_joined(true);
        let options = Options::get(&main);
        options.set_layout(layout);
        options.set_part(5);
        // Without license text, the end of the page is just below the buttons.
        About::get(&main).set_others(ModelRc::new(VecModel::from(vec!["Notice".into()])));

        let window = main.window();
        window.set_size(LogicalSize::new(width, height));
        main.show().unwrap();
        // Whether there is any text in the last rows of the page.
        let text = || {
            update_timers_and_animations();
            let pixels = window.take_snapshot().unwrap();
            let row = pixels.width() as usize * 4;
            let rows = pixels.as_bytes().chunks(row).skip(height as usize - 16);
            let rows: Vec<_> = rows.take(12).map(|r| &r[80 * 4..row - 80]).collect();
            rows.concat().chunks(4).any(|p| p != &rows[0][..4])
        };
        text();
        let position = LogicalPosition::new(200.0, height - 48.0);
        window.dispatch_event(WindowEvent::PointerScrolled {
            position,
            delta_x: 0.0,
            delta_y: -300.0,
        });
        assert!(!text(), "layout {layout} ends below the buttons");
        let button = PointerEventButton::Left;
        window.dispatch_event(WindowEvent::PointerPressed { position, button });
        window.dispatch_event(WindowEvent::PointerReleased { position, button });
        assert!(text(), "layout {layout} shows the other software");
        main.hide().unwrap();
    }
}
