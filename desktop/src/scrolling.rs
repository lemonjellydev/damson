//! Offscreen layout and interaction tests for desktop windows.
use crate::link::{Body, Row, RowId};
use crate::{ChatWindow, Line, Talk, view};
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Platform, WindowAdapter, WindowEvent, update_timers_and_animations};
use slint::{
    ComponentHandle, Global, LogicalPosition, LogicalSize, Model, ModelRc, PlatformError, VecModel,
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
            quote: None,
            reactions: Default::default(),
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
        let last = i32::try_from(options.get_names().row_count()).unwrap() - 1;
        assert_eq!(selected.get(), Some(last), "layout {layout}");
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
        options.set_part(6);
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

fn draw(window: &slint::Window) {
    update_timers_and_animations();
    window.take_snapshot().unwrap();
}

fn click(window: &slint::Window, position: LogicalPosition) {
    let button = slint::platform::PointerEventButton::Left;
    window.dispatch_event(WindowEvent::PointerPressed { position, button });
    window.dispatch_event(WindowEvent::PointerReleased { position, button });
}

#[test]
fn send_and_return_use_the_same_attachment_check() {
    use slint::platform::Key;
    use std::cell::Cell;

    slint::platform::set_platform(Box::new(Offscreen)).unwrap();
    let chat = ChatWindow::new().unwrap();
    let window = chat.window();
    window.set_size(LogicalSize::new(614.0, 620.0));
    let talk = Talk::get(&chat);
    talk.set_page("talk".into());
    talk.set_parcel(true);
    talk.set_draft("Report".into());
    let sent = Rc::new(Cell::new(0));
    let count = Rc::clone(&sent);
    talk.on_submit(move || count.set(count.get() + 1));
    chat.show().unwrap();
    for ready in [false, true] {
        talk.set_ready(ready);
        draw(window);
        click(window, LogicalPosition::new(110.0, 585.0));
        window.dispatch_event(WindowEvent::KeyPressed {
            text: Key::Return.into(),
        });
        window.dispatch_event(WindowEvent::KeyReleased {
            text: Key::Return.into(),
        });
        assert_eq!(sent.get(), if ready { 1 } else { 0 });
        click(window, LogicalPosition::new(580.0, 585.0));
        assert_eq!(sent.get(), if ready { 2 } else { 0 });
        assert_eq!(talk.get_draft(), "Report");
    }
    chat.hide().unwrap();
}

#[test]
fn a_hidden_message_list_is_not_marked_seen() {
    slint::platform::set_platform(Box::new(Offscreen)).unwrap();
    let chat = ChatWindow::new().unwrap();
    let window = chat.window();
    window.set_size(LogicalSize::new(280.0, 240.0));
    let talk = Talk::get(&chat);
    talk.set_page("talk".into());
    talk.set_lines(ModelRc::new(VecModel::from(lines(8))));
    talk.set_problem("Offline".into());
    chat.show().unwrap();
    draw(window);
    assert!(talk.get_at_end());
    talk.set_parcel(true);
    draw(window);
    draw(window);
    assert!(!talk.get_at_end());
    // A tall caption leaves just a sliver of history after the notice goes away.
    talk.set_draft("First\nSecond\nThird\nFourth".into());
    talk.set_problem("".into());
    draw(window);
    draw(window);
    assert!(!talk.get_at_end());
    window.set_size(LogicalSize::new(280.0, 480.0));
    draw(window);
    draw(window);
    assert!(talk.get_at_end());
    chat.hide().unwrap();
}

#[test]
fn send_approval_shows_the_end_of_the_recipient_name() {
    use crate::{AgentRequest, Agents};

    slint::platform::set_platform(Box::new(Offscreen)).unwrap();
    let chat = ChatWindow::new().unwrap();
    let window = chat.window();
    window.set_size(LogicalSize::new(280.0, 240.0));
    let panel = Agents::get(&chat);
    panel.set_here(true);
    panel.set_can_answer(true);
    chat.show().unwrap();
    let render = |suffix: char| {
        let request = AgentRequest {
            title: format!("Send to {}{suffix}", "W".repeat(31)).into(),
            what: "An agent wrote this".into(),
            text: "Hello".into(),
            action: "Send".into(),
            ..Default::default()
        };
        panel.set_requests(ModelRc::new(VecModel::from(vec![request])));
        draw(window);
        window.take_snapshot().unwrap().as_bytes().to_vec()
    };
    assert!(render('A') != render('B'));
    let call = crate::Call::get(&chat);
    call.set_here(true);
    call.set_now(ModelRc::new(VecModel::from(vec![crate::CallItem {
        stage: "asks".into(),
        ..Default::default()
    }])));
    // No approval controls or message may remain behind the call.
    let ringing = render('A');
    panel.set_here(false);
    assert!(ringing == render('B'));
    chat.hide().unwrap();
}

#[test]
fn switching_between_requests_with_the_same_name_resets_the_scroll() {
    use crate::Invite;

    slint::platform::set_platform(Box::new(Offscreen)).unwrap();
    let chat = ChatWindow::new().unwrap();
    let window = chat.window();
    window.set_size(LogicalSize::new(280.0, 240.0));
    let talk = Talk::get(&chat);
    talk.set_page("request".into());
    talk.set_name("Shared name".into());
    let invite = Invite::get(&chat);
    invite.set_internet(true);
    invite.set_advice("Check the name before accepting. ".repeat(5).into());
    invite.set_request_id("1".into());
    chat.show().unwrap();
    let snapshot = || {
        draw(window);
        window.take_snapshot().unwrap().as_bytes().to_vec()
    };
    let top = snapshot();
    window.dispatch_event(WindowEvent::PointerScrolled {
        position: LogicalPosition::new(130.0, 145.0),
        delta_x: 0.0,
        delta_y: -500.0,
    });
    assert!(top != snapshot());
    invite.set_request_id("2".into());
    assert!(top == snapshot());
    chat.hide().unwrap();
}

#[test]
fn content_zoom_preserves_frame_bounds_and_close_target() {
    use crate::{MainWindow, Options, ScreenWindow};
    use std::cell::Cell;

    slint::platform::set_platform(Box::new(Offscreen)).unwrap();
    let main = MainWindow::new().unwrap();
    let chat = ChatWindow::new().unwrap();
    let screen = ScreenWindow::new().unwrap();
    let closed = Rc::new(Cell::new(0));
    let count = || {
        let closed = Rc::clone(&closed);
        move || closed.set(closed.get() + 1)
    };
    main.on_shut(count());
    chat.on_shut(count());
    screen.on_shut(count());
    for (window, options) in [
        (main.window(), Options::get(&main)),
        (chat.window(), Options::get(&chat)),
        (screen.window(), Options::get(&screen)),
    ] {
        for display in [1.0, 2.0] {
            let size = slint::PhysicalSize::new((860.0 * display) as u32, (620.0 * display) as u32);
            window.set_size(size);
            for percent in [100, 125, 150, 100] {
                options.set_zoom(percent);
                let zoom = percent as f32 / 100.0;
                crate::windows::apply_scale(window, display * zoom);
                update_timers_and_animations();
                let pixels = window.take_snapshot().unwrap();
                assert_eq!(window.size(), size);
                assert_eq!(window.scale_factor(), display * zoom);
                // The first row below the title bar stays at the same display coordinate.
                let at = |y: u32| pixels.as_slice()[(y * size.width + size.width / 2) as usize];
                let end = (29.0 * display) as u32;
                assert_eq!(at(end - 1), at(end / 2));
                assert_ne!(at(end), at(end / 2));
                let before = closed.get();
                click(window, LogicalPosition::new(841.0 / zoom, 15.0 / zoom));
                assert_eq!(closed.get(), before + 1);
            }
        }
    }
}

#[test]
fn largest_zoom_is_selectable_in_both_minimum_layouts() {
    use crate::{MainWindow, Options, Start};
    use std::cell::Cell;

    slint::platform::set_platform(Box::new(Offscreen)).unwrap();
    for (layout, width, height) in [(1, 340.0, 240.0), (2, 280.0, 344.0)] {
        let main = MainWindow::new().unwrap();
        main.set_layout(layout);
        Start::get(&main).set_open(false);
        Talk::get(&main).set_page("settings".into());
        Talk::get(&main).set_joined(true);
        let options = Options::get(&main);
        options.set_layout(layout);
        options.set_part(1);
        let chosen = Rc::new(Cell::new(None));
        let result = Rc::clone(&chosen);
        options.on_choose(move |what, value| {
            assert_eq!(what, "zoom");
            result.set(Some(value));
        });
        let window = main.window();
        window.set_size(LogicalSize::new(width, height));
        main.show().unwrap();
        draw(window);
        let position = LogicalPosition::new(130.0, height - 60.0);
        window.dispatch_event(WindowEvent::PointerScrolled {
            position,
            delta_x: 0.0,
            delta_y: -1800.0,
        });
        draw(window);
        click(window, position);
        assert_eq!(chosen.get(), Some(150), "layout {layout}");
        main.hide().unwrap();
    }
}

#[test]
fn hiding_the_chat_filter_clears_the_search() {
    use crate::{MainWindow, Start};
    use std::cell::Cell;

    slint::platform::set_platform(Box::new(Offscreen)).unwrap();
    for settings in [false, true] {
        let main = MainWindow::new().unwrap();
        main.set_layout(1);
        let talk = Talk::get(&main);
        talk.set_joined(true);
        talk.set_page("talk".into());
        Start::get(&main).set_open(false);
        let window = main.window();
        window.set_size(LogicalSize::new(860., 620.));
        main.show().unwrap();
        let cleared = Rc::new(Cell::new(false));
        let result = Rc::clone(&cleared);
        main.on_search(move |query| result.set(query.is_empty()));
        main.set_query("name".into());
        draw(window);
        assert!(!cleared.get());
        if settings {
            talk.set_page("settings".into());
        } else {
            window.set_size(LogicalSize::new(420., 334.));
        }
        draw(window);
        draw(window);
        assert!(cleared.get());
        main.hide().unwrap();
    }
}

#[test]
fn the_relay_notice_fits_above_retry_in_the_default_window() {
    use crate::{Invite, MainWindow, Mine, Start, link::RelayStatus, talks::Relays};
    use std::cell::Cell;

    slint::platform::set_platform(Box::new(Offscreen)).unwrap();
    let main = MainWindow::new().unwrap();
    main.set_layout(1);
    Start::get(&main).set_open(false);
    Talk::get(&main).set_joined(true);
    Talk::get(&main).set_page("add".into());
    Mine::get(&main).set_standing("Online".into());
    let invite = Invite::get(&main);
    invite.set_internet(true);
    invite.set_relays(
        view::relays(Relays {
            last: Some(RelayStatus::Empty),
            checking: false,
        })
        .into(),
    );
    let retried = Rc::new(Cell::new(false));
    let result = Rc::clone(&retried);
    invite.on_refresh_relays(move || result.set(true));
    let window = main.window();
    window.set_size(LogicalSize::new(860., 620.));
    main.show().unwrap();
    draw(window);
    // Hit the center of Try Again after one line of notice text.
    click(window, LogicalPosition::new(300., 130.));
    assert!(retried.get());
    main.hide().unwrap();
}
