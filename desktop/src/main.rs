//! Initializes the Slint event loop and binds the windows to a single profile worker.
#![cfg_attr(windows, windows_subsystem = "windows")]

mod agents;
mod alerts;
mod app;
mod art;
mod calls;
mod choose;
mod clips;
mod clock;
mod dock;
mod faces;
mod hotkeys;
mod keys;
mod link;
mod media;
mod notify;
#[path = "../preview/src/lib.rs"]
pub mod picture;
mod runtime;
mod screens;
mod smileys;
use runtime::routing;
#[cfg(test)]
mod scrolling;
mod talks;
mod view;
mod windows;

use app::{APP, App, Item, Page, ask_app, item, soon, with_app};
use link::Ask;
use slint::winit_030::WinitWindowAccessor;
use slint::{ComponentHandle, Global, ModelRc, VecModel};
use std::cell::RefCell;
use std::rc::Rc;
use windows::{Ending, Which, center, finish, listen, show_scale};

slint::include_modules!();

/// Windows decoder pipes are inheritable only during process creation.
/// A profile launched in that interval could keep a pipe open past its deadline.
fn launch_child<T>(start: impl FnOnce() -> std::io::Result<T>) -> std::io::Result<T> {
    #[cfg(windows)]
    static LAUNCH: std::sync::Mutex<()> = std::sync::Mutex::new(());
    #[cfg(windows)]
    let _guard = LAUNCH.lock().map_err(|_| std::io::ErrorKind::Other)?;
    start()
}

#[cfg(target_os = "macos")]
#[expect(unsafe_code, reason = "Query availability of XPC peer checks")]
fn previews_supported() -> bool {
    unsafe extern "C" {
        fn damson_preview_supported() -> bool;
    }
    // SAFETY: The native availability query takes no arguments or resources.
    unsafe { damson_preview_supported() }
}

#[cfg(target_os = "macos")]
#[expect(unsafe_code, reason = "Query the two bundled video services")]
fn clips_supported() -> bool {
    unsafe extern "C" {
        fn damson_clips_supported() -> bool;
    }
    // SAFETY: The bundled service check takes no arguments or resources.
    static AVAILABLE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *AVAILABLE.get_or_init(|| unsafe { damson_clips_supported() })
}

#[cfg(windows)]
use runtime::{clips_supported, previews_supported};

#[cfg(not(any(windows, target_os = "macos")))]
fn clips_supported() -> bool {
    false
}

#[cfg(not(any(windows, target_os = "macos")))]
fn previews_supported() -> bool {
    false
}

fn pixels(size: f32, scale: f32) -> u32 {
    (size * scale).round().max(0.0) as u32
}

fn connect_art(art: Art, faces: &Rc<RefCell<faces::Faces>>) {
    let shown = faces.clone();
    art.on_face(move |number, size, radius, gray, frame, scale| {
        let (size, radius) = (pixels(size, scale), pixels(radius, scale));
        let cut = faces::Cut { size, radius, gray };
        shown.borrow_mut().image(number, frame, cut)
    });
    let shown = faces.clone();
    art.on_frames(move |number| shown.borrow().frames(number));
    let shown = faces.clone();
    art.on_next(move |number, frame| shown.borrow().next(number, frame).0);
    let shown = faces.clone();
    art.on_delay(move |number, frame| shown.borrow().next(number, frame).1);
    art.on_logo(move |size, scale| art::logo(pixels(size, scale)));
    art.on_person(move |size, scale| art::person(pixels(size, scale)));
}

/// Schedule event delivery on the UI thread. Retry after a reentrant callback
/// releases its borrow so the final worker event cannot be stranded.
fn wake() {
    let _ = slint::invoke_from_event_loop(|| {
        let busy = APP.with(|app| app.try_borrow_mut().is_err());
        if busy {
            wake();
        } else {
            with_app(App::listen_to_core);
        }
    });
}

fn connect_invite(invite: Invite, internet: bool) {
    invite.set_internet(internet);
    invite.on_refresh_relays(|| with_app(App::refresh_relays));
    invite.on_create(|| with_app(App::invite));
    invite.on_stop_creating(|| with_app(App::stop_inviting));
    invite.on_revoke(|| with_app(|app| app.ask(Ask::Revoke)));
    invite.on_join(|code| with_app(|app| app.join_with(&code)));
    invite.on_stop(|| with_app(App::stop_joining));
    invite.on_open(|id| with_app(|app| app.pick(&id)));
    invite.on_answer(|accept| with_app(|app| app.answer(accept)));
    invite.on_resume(|id| with_app(|app| app.resume(&id)));
    invite.on_dismiss(|id| with_app(|app| app.dismiss(&id)));
}

fn connect_smileys(all: Smileys) {
    let model = |list: Vec<Smile>| ModelRc::from(Rc::new(VecModel::from(list)));
    let names = smileys::names().enumerate().map(|(id, name)| Smile {
        id: id as i32,
        name: name.into(),
        ..Default::default()
    });
    let names: Vec<_> = names.collect();
    all.set_all(model(names.clone()));
    all.on_under(move |mine, theirs| {
        let chosen = smileys::under(mine, theirs);
        let shown = chosen.map(|(id, mine, theirs)| Smile {
            count: i32::from(mine) + i32::from(theirs),
            mine,
            theirs,
            ..names[id as usize].clone()
        });
        model(shown.collect())
    });
    all.on_alone(|text| ModelRc::from(Rc::new(VecModel::from(smileys::alone(&text)))));
    all.on_picture(|number, size, scale| smileys::picture(number, pixels(size, scale)));
    all.on_react(|chat, id, smiley| soon(move |app| app.react(&chat, &id, smiley)));
    all.on_reply(|chat, id| with_app(|app| app.reply(&chat, &id)));
    all.on_write(|smiley, from, to| {
        ask_app(|app| app.write_smiley(smiley, from, to)).unwrap_or(to)
    });
}

fn connect_lookup(lookup: Lookup) {
    lookup.on_begin(|| soon(|app| app.show_page(Page::Search)));
    lookup.on_typed(|text| with_app(|app| app.look_for(&text)));
}

fn fill_about(about: About) {
    const OTHERS: &str = "Slint draws the window. GNU General Public License, version 3.\n\
        Swash and Parley Engine shape and draw the text. Apache License 2.0 or MIT License.\n\
        Scada is the typeface. SIL Open Font License 1.1.";
    let paragraphs = |text: &str| {
        let lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
        ModelRc::from(Rc::new(lines.map(Into::into).collect::<VecModel<_>>()))
    };
    about.set_version(env!("CARGO_PKG_VERSION").into());
    about.set_license(paragraphs(include_str!("../../LICENSE")));
    about.set_others(paragraphs(OTHERS));
}

fn connect_talk(talk: Talk, lines: &Rc<VecModel<Line>>) {
    talk.set_lines(ModelRc::from(Rc::clone(lines)));
    talk.set_unviewable(view::unviewable(previews_supported()).into());
    talk.on_submit(|| with_app(App::submit));
    talk.on_typed(|draft, from, to, cursor| {
        with_app(|app| app.typed(&draft, (from, to), cursor));
    });
    talk.on_stop_answering(|| with_app(App::stop_answering));
    talk.on_place(|id| ask_app(|app| app.place_of(&id)).unwrap_or(-1));
    talk.on_split_or_join(|| soon(App::split_or_join));
    talk.on_grab(|| with_app(App::grab_talk));
    talk.on_older(|| soon(App::older));
    talk.set_can_choose(choose::READY);
    talk.on_choose(|chat| soon(move |app| app.choose_file(&chat)));
    talk.on_detach(|| soon(App::detach));
    talk.on_file(|chat, what, id| soon(move |app| app.file(&chat, &what, &id)));
    talk.on_export(|chat, what, id| soon(move |app| app.export_file(&chat, &what, &id)));
    talk.on_want(|chat, id, play, width| {
        soon(move |app| app.want(&chat, &id, play, width));
    });
    talk.on_looked(|| soon(App::look));
    talk.on_back(|| soon(App::go_back));
    talk.on_help(|what| soon(move |app| app.help(&what)));
    talk.on_do(|what| {
        soon(move |app| {
            if let Some(chat) = app.current {
                app.friend(chat, &what, app.chat_window());
            }
        });
    });
}

fn connect_person(person: Person, window: Which) {
    person.on_look(move |id| soon(move |app| app.look_at(&id, window)));
    person.on_compare(|| soon(App::compare));
    person.on_verify(|value| soon(move |app| app.verify(&value)));
    person.on_rename(|name| soon(move |app| app.rename(&name)));
    person.on_write_note(|text| with_app(|app| app.write_note(&text)));
    person.on_save_note(|| with_app(App::save_note));
    person.on_do(|what| {
        soon(move |app| {
            if let Some((chat, window)) = app.looking {
                app.friend(chat, &what, window);
            }
        });
    });
}

/// Share title bar callbacks between the main and detached windows.
macro_rules! connect_band {
    ($window:expr, $which:expr) => {
        $window.on_grab(|| with_app(|app| app.grab($which)));
        $window.on_minimize(|| with_app(|app| app.window($which).set_minimized(true)));
        $window.on_maximize(|| with_app(|app| app.maximize($which)));
    };
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    // A plain Cargo build lacks the outbound discovery filter.
    if option_env!("DAMSON_NETWORK_PATCHES") != Some("1") {
        return Err("Build Damson with sh desktop/build.sh to apply the network patches.".into());
    }
    let mut instance = match runtime::agenthub::Instance::claim() {
        Ok(None) if runtime::agenthub::managed() => return Ok(()),
        Ok(instance) => instance,
        Err(e) if runtime::agenthub::managed() => return Err(e.into()),
        Err(_) => None,
    };
    let deployment = routing::DEPLOYMENT;
    let pool = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let entered = pool.enter();
    let links = deployment.map(routing::Deployment::open).transpose()?;
    let selector = slint::BackendSelector::new()
        .backend_name("winit".into())
        .with_winit_custom_application_handler(Ending)
        // Keep small text rendering consistent across both windows.
        .renderer_name("software".into());
    selector.select()?;
    let (main, chat, screen) = (MainWindow::new()?, ChatWindow::new()?, ScreenWindow::new()?);
    let (list, lines) = (Rc::default(), Rc::default());
    main.set_chats(ModelRc::from(Rc::clone(&list)));
    let faces = Rc::default();
    connect_art(Art::get(&main), &faces);
    connect_art(Art::get(&chat), &faces);
    connect_art(Art::get(&screen), &faces);
    connect_talk(Talk::get(&main), &lines);
    connect_talk(Talk::get(&chat), &lines);
    connect_invite(Invite::get(&main), true);
    connect_invite(Invite::get(&chat), true);
    connect_smileys(Smileys::get(&main));
    connect_smileys(Smileys::get(&chat));
    connect_lookup(Lookup::get(&main));
    connect_lookup(Lookup::get(&chat));
    connect_person(Person::get(&main), Which::Main);
    connect_person(Person::get(&chat), Which::Chat);
    Start::get(&main).on_has_name(|name| !name.trim().is_empty());
    Start::get(&main).on_create(|name| with_app(|app| app.create_profile(&name)));
    Start::get(&main).on_pick(|id| with_app(|app| app.open_profile(&id)));
    for mine in [Mine::get(&main), Mine::get(&chat)] {
        mine.on_do(|what| soon(move |app| app.my_menu(&what)));
        mine.on_write(|text| with_app(|app| app.write_status(&text)));
        mine.on_save(|| with_app(App::save_status));
        mine.on_rename(|text| with_app(|app| app.write_name(&text)));
        mine.on_save_name(|| with_app(App::save_name));
        mine.on_pick_picture(|| soon(App::pick_portrait));
        mine.on_remove_picture(|| soon(|app| app.change_portrait(None)));
    }
    Question::get(&main).on_yes(|| soon(|app| app.confirm(Which::Main)));
    Question::get(&chat).on_yes(|| soon(|app| app.confirm(Which::Chat)));
    fill_about(About::get(&main));
    fill_about(About::get(&chat));
    connect_band!(main, Which::Main);
    connect_band!(chat, Which::Chat);
    connect_band!(screen, Which::Screen);
    for call in [Call::get(&main), Call::get(&chat), Call::get(&screen)] {
        call.on_do(|id, what| soon(move |app| app.call_button(&id, &what)));
        call.set_system_audio(screens::SYSTEM_AUDIO);
        call.on_share(|id, audio| soon(move |app| app.share_screen(&id, audio)));
        call.on_watch(|id, to| soon(move |app| app.watch_screen(&id, &to)));
    }
    main.on_add(|| soon(|app| app.show_page(Page::Add)));
    main.on_shut(|| soon(App::quit));
    chat.on_shut(|| soon(App::close_chat));
    screen.on_shut(|| soon(App::stop_watching));
    main.on_pick(|id| with_app(|app| app.pick(&id)));
    main.on_step(|by| with_app(|app| app.step(by)));
    main.on_settings(|| soon(App::settings));
    main.set_orders(ModelRc::from(view::ORDERS.map(|(name, _)| name.into())));
    main.set_order(view::ORDERS[0].0.into());
    main.on_sort(|order| soon(move |app| app.sort(&order)));
    main.on_friend(|id, what| {
        soon(move |app| {
            if let Some(Item::Chat(chat)) = item(&id) {
                app.friend(chat, &what, Which::Main);
            }
        });
    });
    for (options, window) in [
        (Options::get(&main), Which::Main),
        (Options::get(&chat), Which::Chat),
    ] {
        options.set_download_limit_mib((picture::MAX_INPUT / (1024 * 1024)) as i32);
        options.set_video_downloads(clips_supported());
        options.on_choose(|what, value| soon(move |app| app.choose(&what, value)));
        options.on_media(|what, value| soon(move |app| app.choose_media(&what, value)));
        options.on_alerts(|what, on| soon(move |app| app.choose_alerts(&what, on)));
        options.on_shares(|what, on| soon(move |app| app.choose_shares(&what, on)));
        options.on_unblock(move |id| {
            soon(move |app| {
                if let Some(Item::Chat(chat)) = item(&id) {
                    app.friend(chat, view::UNBLOCK, window);
                }
            });
        });
    }
    agents::connect(&Agents::get(&main), Which::Main);
    agents::connect(&Agents::get(&chat), Which::Chat);
    for shortcuts in [Shortcuts::get(&main), Shortcuts::get(&chat)] {
        shortcuts.on_change(|id| with_app(|app| app.change_key(id)));
        shortcuts.on_remove(|id| with_app(|app| app.remove_key(id)));
        shortcuts.on_move_here(|| with_app(App::move_key));
        shortcuts.on_reset(|| with_app(App::reset_keys));
        shortcuts.on_retry(|| with_app(App::retry_keys));
    }
    main.on_search(|find| {
        with_app(|app| app.search(&find));
    });
    main.window().on_close_requested(|| {
        soon(App::quit);
        slint::CloseRequestResponse::KeepWindowShown
    });
    chat.window().on_close_requested(|| {
        soon(App::close_chat);
        slint::CloseRequestResponse::KeepWindowShown
    });
    screen.window().on_close_requested(|| {
        soon(App::stop_watching);
        slint::CloseRequestResponse::KeepWindowShown
    });
    listen(main.window(), Which::Main);
    listen(chat.window(), Which::Chat);
    listen(screen.window(), Which::Screen);

    main.show()?;
    let core = runtime::start(wake, links.clone());
    if let Some(instance) = &mut instance {
        instance.listen(&core)?;
    }
    let mut app = App::new(main, chat, screen, list, lines, core);
    app.talks.faces = faces;
    for talk in app.talks() {
        let previews = Rc::clone(&app.talks.previews);
        talk.on_picture(move |id, at, _| view::shown(&previews.borrow(), &id, at));
    }
    for player in app.players() {
        player.on_time(|ms| clips::time(ms).into());
        player.on_open(|chat, row| soon(move |app| app.open_clip(&chat, &row)));
        player.on_run(|on| soon(move |app| app.run_clip(on)));
        player.on_seek(|to_ms| soon(move |app| app.seek_clip(to_ms)));
        player.on_silence(|on| soon(move |app| app.mute_clip(on)));
        let clips = Rc::clone(&app.talks.clips);
        player.on_picture(move |_, width, height| {
            // Only a window that draws the clip evaluates this.
            soon(App::clip_drawn);
            let side = |pixels| usize::try_from(pixels).unwrap_or(0);
            clips.borrow().draw(side(width), side(height))
        });
    }
    for call in app.phones() {
        call.set_now(ModelRc::from(Rc::clone(&app.calls)));
        let screen = Rc::clone(&app.talks.screen);
        call.on_picture(move |_, width| {
            // Only a window that draws evaluates this.
            soon(App::picture_drawn);
            screen.borrow().draw(usize::try_from(width).unwrap_or(0))
        });
    }
    for invite in app.invites() {
        invite.set_requests(ModelRc::from(Rc::clone(&app.requests)));
    }
    for shortcuts in [Shortcuts::get(&app.main), Shortcuts::get(&app.chat)] {
        let [general, calls] = app.shortcuts.each_ref().map(Rc::clone);
        shortcuts.set_general(ModelRc::from(general));
        shortcuts.set_calls(ModelRc::from(calls));
    }
    for agents in [Agents::get(&app.main), Agents::get(&app.chat)] {
        agents.set_chats(ModelRc::from(Rc::clone(&app.agent_chats)));
        agents.set_requests(ModelRc::from(Rc::clone(&app.agent_requests)));
    }
    APP.set(Some(app));
    notify::start();
    with_app(App::listen_to_core);
    soon(|app| {
        show_scale(app);
        center(app);
        app.main.window().with_winit_window(finish);
    });
    slint::run_event_loop_until_quit()?;
    let hidden = match APP.take() {
        Some(mut app) => {
            app.end_alerts();
            let _ = app.screen_window.hide();
            app.chat.hide().and(app.main.hide())
        }
        None => Ok(()),
    };
    // The worker has already saved the profile. An endpoint that misses its
    // shutdown deadline must not be reported as a startup failure.
    if let Some(links) = &links
        && pool.block_on(links.close()).is_err()
        && cfg!(debug_assertions)
    {
        eprintln!("A relay endpoint did not close in time.");
    }
    // A system name lookup cannot be canceled. Dropping the runtime would wait
    // for it and keep the process open.
    drop(entered);
    pool.shutdown_background();
    hidden?;
    Ok(())
}

#[cfg(windows)]
fn main() {
    // A GUI launch has no console for a startup or event-loop error.
    runtime::agenthub::command();
    runtime::prepare_previews();
    let result = std::panic::catch_unwind(run);
    runtime::finish_previews();
    if !matches!(result, Ok(Ok(()))) {
        runtime::window_error();
        std::process::exit(1);
    }
}

#[cfg(not(windows))]
fn main() {
    runtime::agenthub::command();
    if let Err(error) = run() {
        // Startup errors can contain local paths. Restrict detailed diagnostics to debug builds.
        if cfg!(debug_assertions) {
            eprintln!("{error}");
        }
        eprintln!("Damson can't open its window on this computer.");
        std::process::exit(1);
    }
}
