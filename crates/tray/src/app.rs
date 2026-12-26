//! The icon and its windows.

use crate::client::{Client, Meter, Status, size};
use crate::single::{Signal, Single};
use native_windows_gui as nwg;
use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::ffi::OsString;
use std::process::Command;
use std::rc::Rc;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

const LINE: i32 = 24;

/// Something another thread found out for the windows.
enum News {
    Status(Option<Status>),
    /// The client cannot be started.
    Broken(String),
    Signal(Signal),
    Paired(Result<(), String>),
    /// Names of the disks of the server.
    Disks(Result<Vec<String>, String>),
    Added(Result<(), String>),
}

#[derive(Clone)]
struct Sender {
    queue: mpsc::Sender<News>,
    notice: nwg::NoticeSender,
}

impl Sender {
    fn send(&self, news: News) {
        let _ = self.queue.send(news);
        self.notice.notice();
    }
}

#[derive(Default)]
struct Icons {
    good: nwg::Icon,
    busy: nwg::Icon,
    bad: nwg::Icon,
    offline: nwg::Icon,
}

#[derive(Default)]
struct App {
    root: nwg::MessageWindow,
    icons: Icons,
    tray: nwg::TrayNotification,
    notice: nwg::Notice,
    menu: nwg::Menu,
    menu_open: nwg::MenuItem,
    menu_show: nwg::MenuItem,
    menu_add: nwg::MenuItem,
    menu_line: nwg::MenuSeparator,
    menu_quit: nwg::MenuItem,
    bold: nwg::Font,

    window: nwg::Window,
    title: nwg::Label,
    detail: nwg::Label,
    up_text: nwg::Label,
    up_bar: nwg::ProgressBar,
    down_text: nwg::Label,
    down_bar: nwg::ProgressBar,
    notes_text: nwg::Label,
    notes: nwg::ListBox<String>,
    open: nwg::Button,
    add: nwg::Button,

    pair: nwg::Window,
    pair_labels: [nwg::Label; 3],
    server: nwg::TextInput,
    code: nwg::TextInput,
    connect: nwg::Button,
    pair_result: nwg::Label,

    disks: nwg::Window,
    disks_labels: [nwg::Label; 2],
    list: nwg::ListBox<String>,
    limit: nwg::TextInput,
    use_disk: nwg::Button,
    disks_result: nwg::Label,

    status: RefCell<Option<Status>>,
    /// Whether the status is known, so nothing is claimed right after the start.
    known: Cell<bool>,
    broken: RefCell<Option<String>>,
    up: RefCell<Meter>,
    down: RefCell<Meter>,
    shown: RefCell<String>,
    seen: RefCell<HashSet<(String, i64, String)>>,
    seen_once: Cell<bool>,
}

fn label(
    parent: &nwg::Window,
    at: (i32, i32),
    size: (i32, i32),
    text: &str,
    font: Option<&nwg::Font>,
) -> Result<nwg::Label, nwg::NwgError> {
    let mut out = nwg::Label::default();
    let label = nwg::Label::builder().text(text).position(at).size(size).parent(parent);
    label.font(font).build(&mut out)?;
    Ok(out)
}

fn window(title: &str, size: (i32, i32), icon: &nwg::Icon) -> Result<nwg::Window, nwg::NwgError> {
    let mut out = nwg::Window::default();
    let screen = [nwg::Monitor::width(), nwg::Monitor::height()];
    nwg::Window::builder()
        .flags(nwg::WindowFlags::WINDOW | nwg::WindowFlags::MINIMIZE_BOX)
        .title(title)
        .size(size)
        .position(((screen[0] - size.0) / 2, (screen[1] - size.1) / 3))
        .icon(Some(icon))
        .build(&mut out)?;
    Ok(out)
}

impl App {
    fn build() -> Result<Self, nwg::NwgError> {
        let mut a = Self::default();
        // The numbers are given in build.rs.
        let own = nwg::EmbedResource::load(None)?;
        let icon = |id: usize| {
            let mut icon = nwg::Icon::default();
            let side = (16.0 * nwg::scale_factor()) as u32;
            let from = nwg::Icon::builder().source_embed(Some(&own)).source_embed_id(id);
            from.size(Some((side, side))).build(&mut icon).map(|()| icon)
        };
        a.icons = Icons { good: icon(1)?, busy: icon(2)?, bad: icon(3)?, offline: icon(4)? };
        nwg::Font::builder().family("Segoe UI Semibold").size(24).build(&mut a.bold)?;
        nwg::MessageWindow::builder().build(&mut a.root)?;
        nwg::Notice::builder().parent(&a.root).build(&mut a.notice)?;
        nwg::TrayNotification::builder()
            .parent(&a.root)
            .icon(Some(&a.icons.good))
            .tip(Some("Dyskova"))
            .build(&mut a.tray)?;
        nwg::Menu::builder().popup(true).parent(&a.root).build(&mut a.menu)?;
        for (text, item) in [
            ("&Open folder", &mut a.menu_open),
            ("&Show status", &mut a.menu_show),
            ("&Add a disk...", &mut a.menu_add),
        ] {
            nwg::MenuItem::builder().text(text).parent(&a.menu).build(item)?;
        }
        nwg::MenuSeparator::builder().parent(&a.menu).build(&mut a.menu_line)?;
        nwg::MenuItem::builder().text("&Quit").parent(&a.menu).build(&mut a.menu_quit)?;

        a.window = window("Dyskova", (460, 372), &a.icons.good)?;
        let (left, wide) = (16, 428);
        a.title = label(&a.window, (left, 14), (wide, 30), "Starting...", Some(&a.bold))?;
        a.detail = label(&a.window, (left, 46), (wide, LINE), "", None)?;
        a.up_text = label(&a.window, (left, 78), (wide, LINE), "", None)?;
        a.down_text = label(&a.window, (left, 128), (wide, LINE), "", None)?;
        for (y, bar) in [(102, &mut a.up_bar), (152, &mut a.down_bar)] {
            let bar_size = (wide, 14);
            let b = nwg::ProgressBar::builder().parent(&a.window).position((left, y));
            b.size(bar_size).range(0..1000).build(bar)?;
        }
        a.notes_text = label(&a.window, (left, 180), (wide, LINE), "Messages", None)?;
        nwg::ListBox::builder()
            .parent(&a.window)
            .position((left, 206))
            .size((wide, 110))
            .flags(nwg::ListBoxFlags::VISIBLE | nwg::ListBoxFlags::TAB_STOP)
            .build(&mut a.notes)?;
        for (x, text, button) in
            [(left, "Open folder", &mut a.open), (left + 140, "Add a disk...", &mut a.add)]
        {
            let b = nwg::Button::builder().text(text).parent(&a.window);
            b.position((x, 328)).size((130, 30)).build(button)?;
        }

        a.pair = window("Connect to a Dyskova server", (460, 236), &a.icons.good)?;
        a.pair_labels = [
            label(
                &a.pair,
                (left, 12),
                (wide, LINE),
                "The code is shown on the server under Devices.",
                None,
            )?,
            label(&a.pair, (left, 48), (110, LINE), "Server address", None)?,
            label(&a.pair, (left, 84), (110, LINE), "Pairing code", None)?,
        ];
        for (y, input) in [(46, &mut a.server), (82, &mut a.code)] {
            let b = nwg::TextInput::builder().parent(&a.pair).position((left + 116, y));
            b.size((wide - 116, 26)).build(input)?;
        }
        nwg::Button::builder()
            .text("Connect")
            .parent(&a.pair)
            .position((left + 116, 120))
            .size((130, 30))
            .build(&mut a.connect)?;
        a.pair_result = label(&a.pair, (left, 160), (wide, 66), "", None)?;

        a.disks = window("Add a disk", (460, 320), &a.icons.good)?;
        a.disks_labels = [
            label(&a.disks, (left, 12), (wide, LINE), "Disks on the server", None)?,
            label(
                &a.disks,
                (left, 172),
                (250, LINE),
                "Space to use on this computer, in GB",
                None,
            )?,
        ];
        nwg::ListBox::builder()
            .parent(&a.disks)
            .position((left, 38))
            .size((wide, 122))
            .flags(nwg::ListBoxFlags::VISIBLE | nwg::ListBoxFlags::TAB_STOP)
            .build(&mut a.list)?;
        nwg::TextInput::builder()
            .text("15")
            .parent(&a.disks)
            .position((left + 256, 170))
            .size((70, 26))
            .build(&mut a.limit)?;
        nwg::Button::builder()
            .text("Add")
            .parent(&a.disks)
            .position((left, 208))
            .size((130, 30))
            .build(&mut a.use_disk)?;
        a.disks_result = label(&a.disks, (left, 248), (wide, 60), "", None)?;
        Ok(a)
    }

    /// Text of the state, details, and the icon for it.
    fn describe(&self) -> (String, String, &nwg::Icon) {
        let icons = &self.icons;
        if let Some(e) = &*self.broken.borrow() {
            return ("Dyskova cannot start".into(), e.clone(), &icons.bad);
        }
        let status = self.status.borrow();
        let Some(status) = &*status else {
            let text = if self.known.get() { "Dyskova does not answer" } else { "Starting..." };
            return (text.into(), String::new(), &icons.offline);
        };
        if !status.paired {
            let text = "Connect this computer to a server first.".to_owned();
            return ("Not connected".into(), text, &icons.offline);
        }
        if status.disks.is_empty() {
            return ("No disk yet".into(), "Add a disk of your server.".into(), &icons.offline);
        }
        if let Some(d) = status.disks.iter().find(|d| !d.mounted) {
            let why = d.problem.clone().unwrap_or_else(|| "its folder was removed".into());
            return (format!("{} is not available", d.name), why, &icons.bad);
        }
        let used: u64 = status.disks.iter().map(|d| d.stats.cache_used).sum();
        let limit: u64 = status.disks.iter().map(|d| d.stats.cache_limit).sum();
        let space = format!("{} of {} used on this computer", size(used), size(limit));
        let waiting: u64 = status.disks.iter().map(|d| d.stats.pending_ops).sum();
        if let Some(d) = status.disks.iter().find(|d| !d.online) {
            let text = if waiting > 0 {
                format!("{waiting} changes wait for the server. {space}")
            } else {
                d.problem.clone().unwrap_or(space)
            };
            return ("The server cannot be reached".into(), text, &icons.offline);
        }
        if let Some(d) = status.disks.iter().find(|d| d.problem.is_some()) {
            let why = d.problem.clone().unwrap_or_default();
            return (format!("{} has a problem", d.name), why, &icons.bad);
        }
        let moving = status.disks.iter().any(|d| d.receiving > 0 || d.stats.pending_bytes > 0);
        if waiting > 0 || moving {
            return ("Syncing".into(), space, &icons.busy);
        }
        ("Everything is up to date".into(), space, &icons.good)
    }

    fn refresh(&self) {
        let (left_up, left_down) = {
            let status = self.status.borrow();
            let disks = status.as_ref().map_or(&[][..], |s| &s.disks);
            (
                disks.iter().map(|d| d.stats.pending_bytes).sum(),
                disks.iter().map(|d| d.receiving).sum(),
            )
        };
        let up = self.up.borrow_mut().update(left_up);
        let down = self.down.borrow_mut().update(left_down);
        let (title, detail, icon) = self.describe();
        let mut tip = format!("Dyskova: {title}");
        for (word, idle, progress, text, bar) in [
            ("Uploading", "Nothing to upload", up, &self.up_text, &self.up_bar),
            ("Downloading", "Nothing to download", down, &self.down_text, &self.down_bar),
        ] {
            let line = progress.map(|(d, t)| format!("{word} {} of {}", size(d), size(t)));
            set(text, line.as_deref().unwrap_or(idle));
            let part = progress.map_or(0, |(d, t)| d.saturating_mul(1000) / t.max(1));
            bar.set_pos(part as u32);
            if let Some(line) = line {
                tip.push('\n');
                tip.push_str(&line);
            }
        }
        set(&self.title, &title);
        set(&self.detail, &detail);
        let paired = self.status.borrow().as_ref().is_some_and(|s| s.paired);
        let button = if paired { "Add a disk..." } else { "Connect..." };
        if self.add.text() != button {
            self.add.set_text(button);
        }
        let has_disk = self.status.borrow().as_ref().is_some_and(|s| !s.disks.is_empty());
        self.open.set_enabled(has_disk);
        self.menu_open.set_enabled(has_disk);
        // Windows cuts longer texts, which could split a character.
        let tip: String = tip.chars().take(120).collect();
        if *self.shown.borrow() != tip {
            self.tray.set_icon(icon);
            self.tray.set_tip(&tip);
            *self.shown.borrow_mut() = tip;
        }
        self.show_notes();
    }

    /// Adds the icon once more, for a new Explorer.
    fn icon_again(&self) {
        let mut same = nwg::TrayNotification::default();
        let icon = Some(&self.icons.good);
        let _ = nwg::TrayNotification::builder().parent(&self.root).icon(icon).build(&mut same);
        // `tray` stands for the same icon and removes it at the end.
        std::mem::forget(same);
        // The next status sets the right picture and text.
        self.shown.borrow_mut().clear();
    }

    /// Lists past problems and shows new ones as a notification.
    fn show_notes(&self) {
        let status = self.status.borrow();
        let Some(status) = &*status else { return };
        let mut all: Vec<_> = status
            .disks
            .iter()
            .flat_map(|d| d.problems.iter().map(|(t, p)| (d.name.clone(), *t, p.clone())))
            .collect();
        all.sort_by_key(|n| std::cmp::Reverse(n.1));
        let mut seen = self.seen.borrow_mut();
        let new: Vec<_> = all.iter().filter(|n| !seen.contains(*n)).cloned().collect();
        if let (Some((disk, _, text)), true) = (new.first(), self.seen_once.get()) {
            let more =
                if new.len() > 1 { format!(" (and {} more)", new.len() - 1) } else { "".into() };
            let text: String = format!("{text}{more}").chars().take(250).collect();
            let kind = nwg::TrayNotificationFlags::WARNING_ICON;
            self.tray.show(&text, Some(disk), Some(kind), None);
        }
        self.seen_once.set(true);
        if !new.is_empty() {
            seen.extend(new);
            self.notes.set_collection(all.into_iter().map(|(_, _, text)| text).collect());
        }
    }

    fn show(&self, window: &nwg::Window) {
        window.set_visible(true);
        window.restore();
        window.set_focus();
        bring_to_front(window);
    }

    /// The window that helps next: connect, add a disk, or the state.
    fn show_next(&self) {
        match self.status.borrow().as_ref() {
            Some(s) if !s.paired => {
                self.show(&self.pair);
                self.server.set_focus();
            }
            _ => self.show(&self.window),
        }
    }

    fn open_folders(&self) {
        for disk in self.status.borrow().iter().flat_map(|s| &s.disks) {
            let _ = Command::new("explorer.exe").arg(&disk.mountpoint).spawn();
        }
    }
}

/// Changes a text only when needed, because it flickers otherwise.
fn set(label: &nwg::Label, text: &str) {
    if label.text() != text {
        label.set_text(text);
    }
}

fn bring_to_front(window: &nwg::Window) {
    if let Some(handle) = window.handle.hwnd() {
        // SAFETY: the window exists as long as the program runs.
        unsafe {
            windows_sys::Win32::UI::WindowsAndMessaging::SetForegroundWindow(handle.cast());
        }
    }
}

/// Runs a job in the background. Its result comes back as news.
fn work(
    sender: &Sender,
    client: &Arc<Mutex<Client>>,
    job: impl FnOnce(&Client) -> News + Send + 'static,
) {
    let sender = sender.clone();
    let client = client.lock().map(|c| c.commands());
    if let Ok(client) = client {
        std::thread::spawn(move || sender.send(job(&client)));
    }
}

fn pair(client: &Client, server: &str, code: &str) -> Result<(), String> {
    if server.is_empty() || code.is_empty() {
        return Err("Enter the address of the server and the code.".into());
    }
    let quic = client.run(&["pair", server], code);
    match quic {
        // Some networks block UDP. The code is still valid when no server answered.
        Err(e) if e.contains("cannot connect") && !server.contains("://") => {
            let tcp = client.run(&["pair", server, "--transport", "tcp"], code);
            tcp.map(drop).map_err(|_| e)
        }
        other => other.map(drop),
    }
}

/// Disks of the server that have no folder here yet.
fn free_disks(client: &Client) -> Result<Vec<String>, String> {
    let first = |text: String| -> Vec<String> {
        text.lines().filter_map(|l| l.split('\t').next()).map(str::to_owned).collect()
    };
    let used = first(client.run(&["mount", "list"], "")?);
    let all = first(client.run(&["disks"], "")?);
    Ok(all.into_iter().filter(|d| !used.contains(d)).collect())
}

fn add_disk(client: &Client, disk: &str, limit: &str) -> Result<(), String> {
    let limit: u64 = limit.trim().parse().map_err(|_| "The space must be a whole number.")?;
    client.run(&["mount", "add", disk, "--cache", &format!("{limit}G")], "").map(drop)
}

struct Options {
    data: Option<OsString>,
    background: bool,
    quit: bool,
    forget: bool,
}

fn options() -> Options {
    let mut out = Options { data: None, background: false, quit: false, forget: false };
    let mut args = std::env::args_os().skip(1);
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--data-dir") => out.data = args.next(),
            Some("--background") => out.background = true,
            Some("--quit") => out.quit = true,
            Some("--forget") => out.forget = true,
            _ => {}
        }
    }
    out
}

pub fn main() {
    let options = options();
    // The installer runs these without anybody watching.
    let silent = options.quit || options.forget;
    if let Err(e) = run(options) {
        if !silent && nwg::init().is_ok() {
            nwg::error_message("Dyskova", &e);
        }
        std::process::exit(1);
    }
}

fn run(options: Options) -> Result<(), String> {
    let instance = options.data.as_ref().map_or_else(String::new, |d| {
        dyskova_common::ids::ChunkHash::of(d.as_encoded_bytes()).to_string()[..16].to_owned()
    });
    let single = Single::new(&instance).map_err(|e| e.to_string())?;
    if options.forget {
        let client = Client::new(options.data).map_err(|e| e.to_string())?;
        return client.run(&["forget"], "").map(drop);
    }
    if options.quit {
        if !single.first {
            single.quit_and_wait();
        }
        return Ok(());
    }
    if !single.first {
        single.send(Signal::Show);
        return Ok(());
    }

    nwg::init().map_err(|e| e.to_string())?;
    let mut font = nwg::Font::default();
    if nwg::Font::builder().family("Segoe UI").size(18).build(&mut font).is_ok() {
        nwg::Font::set_global_default(Some(font));
    }
    let app = Rc::new(App::build().map_err(|e| e.to_string())?);
    let client = Client::new(options.data).map_err(|e| e.to_string())?;
    let client = Arc::new(Mutex::new(client));
    let (queue, news) = mpsc::channel();
    let sender = Sender { queue, notice: app.notice.sender() };

    std::thread::spawn({
        let (client, sender) = (client.clone(), sender.clone());
        move || {
            loop {
                // The windows need the lock, so it is not held while waiting for an answer.
                let Ok(asking) = client.lock().map(|c| c.commands()) else { return };
                let status = asking.status();
                let started = match client.lock() {
                    Ok(mut client) if status.is_none() => client.keep_running(),
                    _ => Ok(()),
                };
                sender.send(started.map_or_else(News::Broken, |()| News::Status(status)));
                std::thread::sleep(Duration::from_secs(1));
            }
        }
    });
    let single = Arc::new(single);
    std::thread::spawn({
        let (single, sender) = (single.clone(), sender.clone());
        move || {
            loop {
                sender.send(News::Signal(single.wait()));
            }
        }
    });

    // Shown when the first status arrives, unless Windows started the program.
    let show_first = Cell::new(!options.background);
    let handle = {
        let (app, client, sender) = (app.clone(), client.clone(), sender.clone());
        move |event: nwg::Event, _: &nwg::EventData, source: nwg::ControlHandle| {
            use nwg::Event as E;
            match event {
                E::OnNotice => {
                    while let Ok(item) = news.try_recv() {
                        receive(&app, &sender, &client, item, &show_first);
                    }
                }
                E::OnContextMenu if source == app.tray.handle => {
                    let (x, y) = nwg::GlobalCursor::position();
                    app.menu.popup(x, y);
                }
                E::OnMousePress(nwg::MousePressEvent::MousePressLeftUp)
                    if source == app.tray.handle =>
                {
                    app.show_next();
                }
                E::OnMenuItemSelected if source == app.menu_open.handle => app.open_folders(),
                E::OnMenuItemSelected if source == app.menu_show.handle => app.show(&app.window),
                E::OnMenuItemSelected if source == app.menu_add.handle => {
                    add(&app, &sender, &client)
                }
                E::OnMenuItemSelected if source == app.menu_quit.handle => {
                    nwg::stop_thread_dispatch();
                }
                E::OnButtonClick if source == app.open.handle => app.open_folders(),
                E::OnButtonClick if source == app.add.handle => add(&app, &sender, &client),
                E::OnButtonClick if source == app.connect.handle => {
                    let (server, code) = (app.server.text(), app.code.text());
                    app.connect.set_enabled(false);
                    app.pair_result.set_text("Connecting...");
                    work(&sender, &client, move |c| {
                        News::Paired(pair(c, server.trim(), code.trim()))
                    });
                }
                E::OnButtonClick if source == app.use_disk.handle => {
                    let Some(disk) = app.list.selection_string() else {
                        app.disks_result.set_text("Select a disk.");
                        return;
                    };
                    let limit = app.limit.text();
                    app.use_disk.set_enabled(false);
                    app.disks_result.set_text("Creating the folder...");
                    work(&sender, &client, move |c| News::Added(add_disk(c, &disk, &limit)));
                }
                _ => {}
            }
        }
    };
    let handle = Rc::new(handle);
    let handlers: Vec<_> =
        [&app.root.handle, &app.window.handle, &app.pair.handle, &app.disks.handle]
            .into_iter()
            .map(|window| {
                let handle = handle.clone();
                nwg::full_bind_event_handler(window, move |event, data, source| {
                    handle(event, &data, source);
                })
            })
            .collect();
    // Explorer forgets all icons when it is started again, and tells every window about it.
    let created: Vec<u16> = "TaskbarCreated\0".encode_utf16().collect();
    // SAFETY: the text ends with a zero.
    let created = unsafe {
        windows_sys::Win32::UI::WindowsAndMessaging::RegisterWindowMessageW(created.as_ptr())
    };
    let explorer = nwg::bind_raw_event_handler(&app.window.handle, 0x10000, {
        let app = app.clone();
        move |_, message, _, _| {
            if message == created {
                app.icon_again();
            }
            None
        }
    });
    nwg::dispatch_thread_events();

    if let Ok(handler) = &explorer {
        let _ = nwg::unbind_raw_event_handler(handler);
    }
    app.tray.set_visibility(false);
    for handler in &handlers {
        nwg::unbind_event_handler(handler);
    }
    if let Ok(mut client) = client.lock() {
        client.stop();
    }
    single.finished();
    // The other threads still wait for something.
    std::process::exit(0);
}

/// The button and menu entry for the next step of the setup.
fn add(app: &App, sender: &Sender, client: &Arc<Mutex<Client>>) {
    let paired = app.status.borrow().as_ref().is_some_and(|s| s.paired);
    if !paired {
        app.show(&app.pair);
        app.server.set_focus();
        return;
    }
    app.list.set_collection(Vec::new());
    app.use_disk.set_enabled(false);
    app.disks_result.set_text("Asking the server...");
    app.show(&app.disks);
    work(sender, client, |c| News::Disks(free_disks(c)));
}

fn receive(
    app: &App,
    sender: &Sender,
    client: &Arc<Mutex<Client>>,
    news: News,
    show_first: &Cell<bool>,
) {
    match news {
        News::Status(status) => {
            let answered = status.is_some();
            // One missing answer is normal while the client starts.
            if answered || app.status.borrow().is_none() {
                app.known.set(app.known.get() || answered);
            }
            *app.broken.borrow_mut() = None;
            *app.status.borrow_mut() = status;
            app.refresh();
            if answered && show_first.replace(false) {
                app.show_next();
            }
        }
        News::Broken(e) => {
            *app.broken.borrow_mut() = Some(e);
            app.refresh();
            if show_first.replace(false) {
                app.show(&app.window);
            }
        }
        News::Signal(Signal::Show) => app.show_next(),
        News::Signal(Signal::Quit) => nwg::stop_thread_dispatch(),
        News::Paired(result) => {
            app.connect.set_enabled(true);
            match result {
                Ok(()) => {
                    app.pair_result.set_text("");
                    app.code.set_text("");
                    app.pair.set_visible(false);
                    if let Some(s) = app.status.borrow_mut().as_mut() {
                        s.paired = true;
                    }
                    add(app, sender, client);
                }
                Err(e) => app.pair_result.set_text(&e),
            }
        }
        News::Disks(Ok(disks)) => {
            let none = disks.is_empty();
            app.use_disk.set_enabled(!none);
            let text = "The server has no other disk for this computer. Create one on the server \
                        under Virtual disks.";
            app.disks_result.set_text(if none { text } else { "" });
            app.list.set_collection(disks);
            app.list.set_selection((!none).then_some(0));
        }
        News::Added(Ok(())) => {
            app.use_disk.set_enabled(true);
            app.disks.set_visible(false);
            app.show(&app.window);
        }
        News::Disks(Err(e)) | News::Added(Err(e)) => {
            app.use_disk.set_enabled(app.list.len() > 0);
            app.disks_result.set_text(&e);
        }
    }
}
