#![cfg_attr(windows, windows_subsystem = "windows")]

mod ai;
mod auth;
mod config;
mod innertube;
mod media;
mod mpv;
mod resolver;
mod sha256;
mod thumbs;
mod unzip;
mod ytdlp;

use auth::Account;
use config::Config;
use innertube::{Client, Details, Item, Kind, Page, Section};
use resolver::Resolver;
use slint::{ComponentHandle, Image, Model, ModelRc, Timer, VecModel};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

slint::include_modules!();

/// Thread-safe context shared with background jobs.
pub struct Ctx {
    agent: ureq::Agent,
    api: Client,
    resolver: Resolver,
    config: Mutex<Config>,
    signin_cancel: Mutex<Arc<AtomicBool>>,
    thumbs: thumbs::Loader,
    ai: Arc<ai::Detector>,
}

impl Ctx {
    /// Access token for the active account, refreshing it when needed.
    fn token(&self) -> anyhow::Result<Option<String>> {
        let (client, mut acc) = {
            let c = self.config.lock().unwrap();
            match c.active() {
                Some(a) => (auth::ClientCredentials::effective(&c.client), a.clone()),
                None => return Ok(None),
            }
        };
        if auth::ensure_token(&self.agent, &client, &mut acc)? {
            let mut c = self.config.lock().unwrap();
            if let Some(slot) = c.accounts.iter_mut().find(|a| a.refresh_token == acc.refresh_token) {
                *slot = acc.clone();
            }
            c.save();
        }
        Ok(Some(acc.access_token))
    }

    fn signed_in(&self) -> bool {
        self.config.lock().unwrap().active().is_some()
    }

    /// 0 do nothing, 1 badge, 2 hide.
    fn ai_mode(&self) -> u8 {
        self.config.lock().unwrap().ai_mode
    }

    /// Feeds what a response taught us to the AI detector.
    fn learn_from(&self, handles: &[(String, String)], items: &[&Item]) {
        self.ai.learn(handles);
        if self.ai_mode() > 0 {
            self.ai.want_handles(items.iter().copied());
        }
    }
}

// ------------------------------------------------------------------ tabs

static NEXT_UID: AtomicU64 = AtomicU64::new(1);

fn uid() -> u64 {
    NEXT_UID.fetch_add(1, Ordering::Relaxed)
}

#[derive(Clone)]
enum Source {
    Browse(String),
    Search(String),
}

struct BrowseView {
    uid: u64,
    title: String,
    /// Sidebar entry this page belongs to (-1 none).
    nav: i32,
    source: Source,
    page: Option<Page>,
    loading: bool,
    /// Shown instead of content (not signed in, errors).
    message: Option<(String, bool)>,
}

struct WatchView {
    uid: u64,
    video_id: String,
    title: String,
    details: Option<Details>,
    /// Where to continue when this tab gets the player back.
    position: f64,
    /// Played at least once (background tabs start when first shown).
    started: bool,
    error: String,
}

enum View {
    Browse(BrowseView),
    Watch(WatchView),
}

impl View {
    fn uid(&self) -> u64 {
        match self {
            View::Browse(b) => b.uid,
            View::Watch(w) => w.uid,
        }
    }
}

struct Tab {
    id: u64,
    stack: Vec<View>,
}

impl Tab {
    fn top(&self) -> &View {
        self.stack.last().expect("tab has a view")
    }
}

/// The video currently in the player.
struct Playback {
    tab_id: u64,
    view_uid: u64,
    video_id: String,
    title: String,
    position: f64,
    duration: f64,
    playing: bool,
    retried: bool,
}

const NAV: [(&str, &str); 6] = [
    ("Home", innertube::HOME),
    ("Subscriptions", innertube::SUBSCRIPTIONS),
    ("History", innertube::HISTORY),
    ("Library", innertube::LIBRARY),
    ("Watch later", innertube::WATCH_LATER),
    ("Liked videos", innertube::LIKED),
];

const SPEEDS: [f64; 5] = [0.75, 1.0, 1.25, 1.5, 2.0];

fn browse_view(title: &str, nav: i32, source: Source) -> View {
    View::Browse(BrowseView {
        uid: uid(),
        title: title.to_string(),
        nav,
        source,
        page: None,
        loading: false,
        message: None,
    })
}

fn watch_view(video_id: &str, title: &str, position: f64) -> View {
    View::Watch(WatchView {
        uid: uid(),
        video_id: video_id.to_string(),
        title: title.to_string(),
        details: None,
        position,
        started: false,
        error: String::new(),
    })
}

fn home_view() -> View {
    browse_view("Home", 0, Source::Browse(innertube::HOME.into()))
}

/// View that opens `item`.
fn view_for(item: &Item) -> View {
    match &item.kind {
        Kind::Video { video_id } => watch_view(video_id, &item.title, 0.0),
        Kind::Browse { browse_id } => browse_view(&item.title, -1, Source::Browse(browse_id.clone())),
    }
}

fn link_for(item: &Item) -> String {
    match &item.kind {
        Kind::Video { video_id } => format!("https://www.youtube.com/watch?v={video_id}"),
        Kind::Browse { browse_id } => {
            let id = browse_id.split('?').next().unwrap_or_default();
            if let Some(list) = id.strip_prefix("VL") {
                format!("https://www.youtube.com/playlist?list={list}")
            } else {
                format!("https://www.youtube.com/channel/{id}")
            }
        }
    }
}

// ------------------------------------------------------------------ app

struct App {
    ui: slint::Weak<AppWindow>,
    ctx: Arc<Ctx>,
    player: Option<mpv::Player>,
    tabs: RefCell<Vec<Tab>>,
    active: Cell<usize>,
    playback: RefCell<Option<Playback>>,
    rows: RefCell<Rc<VecModel<RowData>>>,
    related: RefCell<Rc<VecModel<ItemData>>>,
    /// Bumped whenever the visible content is replaced, so late thumbnails
    /// for a previous page are dropped.
    render_gen: Cell<u64>,
    /// Decoded thumbnails by URL and size, so switching tabs is instant.
    images: RefCell<HashMap<(String, u32), Image>>,
    menu_target: RefCell<Option<Item>>,
    loading_more: Cell<bool>,
    fullscreen: Cell<bool>,
    /// Picture-in-picture window, while open.
    pip: RefCell<Option<PipWindow>>,
    /// Size of the main window's video box, in physical pixels.
    main_area: Cell<(u32, u32)>,
    media: RefCell<Option<media::Media>>,
}

thread_local! {
    static APP: RefCell<Option<Rc<App>>> = const { RefCell::new(None) };
}

/// Runs `f` with the app on the UI thread.
fn with_app(f: impl FnOnce(&Rc<App>) + Send + 'static) {
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(app) = APP.with(|a| a.borrow().clone()) {
            f(&app);
        }
    });
}

fn fmt_time(secs: f64) -> String {
    let s = secs.max(0.0) as u64;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, (s / 60) % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

fn item_kind(it: &Item) -> i32 {
    match &it.kind {
        Kind::Video { .. } => 0,
        Kind::Browse { browse_id } if it.is_channel || browse_id.starts_with("UC") => 2,
        Kind::Browse { .. } => 1,
    }
}

/// `index` is the item's place in its section, kept when others are hidden.
fn item_data(it: &Item, index: usize, v: &ai::Verdict) -> ItemData {
    let kind = match &it.kind {
        Kind::Video { .. } => 0,
        Kind::Browse { browse_id } if it.is_channel || browse_id.starts_with("UC") => 2,
        Kind::Browse { .. } => 1,
    };
    ItemData {
        title: it.title.as_str().into(),
        channel: it.channel.as_str().into(),
        meta: it.meta.as_str().into(),
        duration: it.duration.as_str().into(),
        thumb: Image::default(),
        kind,
        live: it.live,
        index: index as i32,
        ai: v.level as i32,
        ai_reason: v.reason.as_str().into(),
    }
}

/// Hide mode drops only what is surely AI; hints keep their badge.
fn hidden(mode: u8, v: &ai::Verdict) -> bool {
    mode == 2 && v.level == ai::Level::Ai
}

fn fmt_count(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

fn open_url(url: &str) {
    #[cfg(target_os = "macos")]
    let r = std::process::Command::new("open").arg(url).spawn();
    #[cfg(target_os = "windows")]
    let r = std::process::Command::new("cmd").args(["/C", "start", "", url]).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let r = std::process::Command::new("xdg-open").arg(url).spawn();
    if let Err(e) = r {
        eprintln!("could not open browser: {e}");
    }
}

fn copy_to_clipboard(text: &str) {
    use std::io::Write;
    #[cfg(target_os = "macos")]
    let cmds: &[&[&str]] = &[&["pbcopy"]];
    #[cfg(target_os = "windows")]
    let cmds: &[&[&str]] = &[&["clip"]];
    #[cfg(all(unix, not(target_os = "macos")))]
    let cmds: &[&[&str]] = &[&["wl-copy"], &["xclip", "-selection", "clipboard"], &["xsel", "-b", "-i"]];
    for cmd in cmds {
        if let Ok(mut child) = std::process::Command::new(cmd[0])
            .args(&cmd[1..])
            .stdin(std::process::Stdio::piped())
            .spawn()
        {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(text.as_bytes());
            }
            let _ = child.wait();
            return;
        }
    }
}

impl App {
    fn ui(&self) -> AppWindow {
        self.ui.upgrade().expect("window alive")
    }

    fn set_status(&self, s: &str) {
        self.ui().set_status_text(s.into());
    }

    fn scale(&self) -> f32 {
        self.ui().window().scale_factor()
    }

    fn active_tab_id(&self) -> u64 {
        self.tabs.borrow()[self.active.get()].id
    }

    /// Runs `f` on the view with this uid, wherever it is.
    fn with_view<R>(&self, view_uid: u64, f: impl FnOnce(&mut View) -> R) -> Option<R> {
        let mut tabs = self.tabs.borrow_mut();
        tabs.iter_mut()
            .flat_map(|t| t.stack.iter_mut())
            .find(|v| v.uid() == view_uid)
            .map(f)
    }

    /// Is this view the one on screen?
    fn is_visible(&self, view_uid: u64) -> bool {
        let tabs = self.tabs.borrow();
        tabs.get(self.active.get()).is_some_and(|t| t.top().uid() == view_uid)
    }

    // ------------------------------------------------------------ images

    /// Loads a thumbnail (cached in memory and on disk) and calls `f` with
    /// it on the UI thread, unless the screen changed in the meantime.
    fn image(self: &Rc<Self>, url: &str, w: f32, h: f32, f: impl FnOnce(&Rc<App>, Image) + 'static) {
        if url.is_empty() {
            return;
        }
        let s = self.scale();
        let (pw, ph) = ((w * s).round() as u32, (h * s).round() as u32);
        let key = (url.to_string(), pw);
        if let Some(img) = self.images.borrow().get(&key).cloned() {
            f(self, img);
            return;
        }
        let generation = self.render_gen.get();
        // `f` isn't Send: park it here and pick it up on the UI thread.
        let id = PENDING.with(|p| {
            let mut p = p.borrow_mut();
            let id = p.0;
            p.0 += 1;
            p.1.insert(id, Box::new(f));
            id
        });
        self.ctx.thumbs.request(url.to_string(), pw, ph, move |path| {
            with_app(move |app| {
                let Some(f) = PENDING.with(|p| p.borrow_mut().1.remove(&id)) else { return };
                let Ok(img) = Image::load_from_path(&path) else { return };
                {
                    let mut cache = app.images.borrow_mut();
                    if cache.len() > 600 {
                        cache.clear();
                    }
                    cache.insert(key, img.clone());
                }
                if app.render_gen.get() == generation {
                    f(app, img);
                }
            });
        });
    }

    // ------------------------------------------------------------ rendering

    fn render_tabs(self: &Rc<Self>) {
        let pb = self.playback.borrow().as_ref().map(|p| (p.tab_id, p.playing));
        let list: Vec<(TabData, Option<String>)> = self
            .tabs
            .borrow()
            .iter()
            .map(|t| match t.top() {
                View::Browse(b) => (
                    TabData {
                        title: b.title.as_str().into(),
                        thumb: Image::default(),
                        kind: 0,
                        playing: pb == Some((t.id, true)),
                    },
                    None,
                ),
                View::Watch(w) => (
                    TabData {
                        title: if w.title.is_empty() { "Loading…".into() } else { w.title.as_str().into() },
                        thumb: Image::default(),
                        kind: 1,
                        playing: pb == Some((t.id, true)),
                    },
                    Some(innertube::video_thumb(&w.video_id)),
                ),
            })
            .collect();
        let model = Rc::new(VecModel::from(list.iter().map(|(d, _)| d.clone()).collect::<Vec<_>>()));
        let ui = self.ui();
        ui.set_tabs(ModelRc::from(model.clone()));
        ui.set_active_tab(self.active.get() as i32);
        for (i, (_, url)) in list.into_iter().enumerate() {
            if let Some(url) = url {
                let m = model.clone();
                let s = self.scale();
                let key = (url.clone(), (28.0 * s).round() as u32);
                if let Some(img) = self.images.borrow().get(&key).cloned() {
                    if let Some(mut d) = m.row_data(i) {
                        d.thumb = img;
                        m.set_row_data(i, d);
                    }
                    continue;
                }
                self.image(&url, 28.0, 16.0, move |_, img| {
                    if let Some(mut d) = m.row_data(i) {
                        d.thumb = img;
                        m.set_row_data(i, d);
                    }
                });
            }
        }
        self.save_session();
    }

    /// Shows the active tab's current view.
    fn render(self: &Rc<Self>) {
        self.render_gen.set(self.render_gen.get() + 1);
        self.render_tabs();
        let ui = self.ui();
        ui.set_menu_open(false);
        let (can_back, is_watch) = {
            let tabs = self.tabs.borrow();
            let t = &tabs[self.active.get()];
            (t.stack.len() > 1, matches!(t.top(), View::Watch(_)))
        };
        ui.set_can_go_back(can_back);
        if is_watch {
            self.render_watch();
        } else {
            self.render_browse();
        }
        self.update_mini();
    }

    fn update_mini(&self) {
        let ui = self.ui();
        let pb = self.playback.borrow();
        let tabs = self.tabs.borrow();
        let visible_uid = tabs[self.active.get()].top().uid();
        match pb.as_ref() {
            Some(p) if p.view_uid != visible_uid => {
                ui.set_show_mini(true);
                ui.set_mini_title(p.title.as_str().into());
            }
            _ => ui.set_show_mini(false),
        }
    }

    fn render_browse(self: &Rc<Self>) {
        let ui = self.ui();
        ui.set_view(0);
        let model = Rc::new(VecModel::<RowData>::default());
        ui.set_rows(ModelRc::from(model.clone()));
        *self.rows.borrow_mut() = model.clone();
        let need_load = {
            let tabs = self.tabs.borrow();
            let View::Browse(b) = tabs[self.active.get()].top() else { return };
            ui.set_page_title(b.title.as_str().into());
            ui.set_nav_selected(b.nav);
            ui.set_loading(b.loading);
            ui.set_channel_subscribed(-1);
            ui.set_channel_avatar(Image::default());
            if let Some((msg, signin)) = &b.message {
                model.push(RowData {
                    kind: 4,
                    title: msg.as_str().into(),
                    more: *signin,
                    ..Default::default()
                });
            }
            match &b.page {
                Some(page) => {
                    if let Some(ch) = &page.channel {
                        ui.set_page_title("".into());
                        model.push(RowData {
                            kind: 3,
                            title: ch.name.as_str().into(),
                            item: ItemData { meta: String::new().into(), ..Default::default() },
                            ..Default::default()
                        });
                        ui.set_channel_subscribed(match ch.subscribed {
                            Some(true) => 1,
                            Some(false) => 0,
                            None => -1,
                        });
                        let avatar = ch.avatar.clone();
                        self.image(&avatar, 96.0, 96.0, |app, img| app.ui().set_channel_avatar(img));
                    }
                    let sections = page.sections.clone();
                    let has_channel = page.channel.is_some();
                    drop(tabs);
                    if has_channel {
                        let meta = self.channel_meta(self.ctx.ai_mode());
                        if let Some(mut r) = model.row_data(model.row_count() - 1) {
                            r.item.meta = meta.into();
                            model.set_row_data(model.row_count() - 1, r);
                        }
                    }
                    for (si, s) in sections.iter().enumerate() {
                        self.push_section_rows(si, s, 0);
                    }
                    if sections.is_empty() && model.row_count() == 0 {
                        model.push(RowData {
                            kind: 4,
                            title: "Nothing here yet.".into(),
                            ..Default::default()
                        });
                    }
                    false
                }
                None => !b.loading && b.message.is_none(),
            }
        };
        if need_load {
            self.load_page();
        }
    }

    /// Appends rows for `section.items[from..]`: a header and a carousel for
    /// titled shelves, one row per item for plain lists. Hidden AI items are
    /// left out; rows keep each item's index in its section.
    fn push_section_rows(self: &Rc<Self>, si: usize, section: &Section, from: usize) {
        let model = self.rows.borrow().clone();
        let mode = self.ctx.ai_mode();
        let visible: Vec<(usize, &Item, ai::Verdict)> = section
            .items
            .iter()
            .enumerate()
            .skip(from)
            .map(|(i, it)| (i, it, self.verdict(mode, it)))
            .filter(|(_, _, v)| !hidden(mode, v))
            .collect();
        if !section.title.is_empty() {
            if from > 0 || visible.is_empty() {
                return;
            }
            model.push(RowData {
                kind: 0,
                title: section.title.as_str().into(),
                section: si as i32,
                more: section.more.is_some(),
                ..Default::default()
            });
            let items = Rc::new(VecModel::from(
                visible.iter().map(|(i, it, v)| item_data(it, *i, v)).collect::<Vec<_>>(),
            ));
            model.push(RowData {
                kind: 1,
                items: ModelRc::from(items.clone()),
                section: si as i32,
                ..Default::default()
            });
            for (i, it, _) in &visible {
                let items = items.clone();
                let (i, round) = (*i as i32, item_kind(it) == 2);
                let (w, h) = if round { (140.0, 140.0) } else { (248.0, 140.0) };
                self.image(&it.thumb, w, h, move |_, img| {
                    // Find it by index: rows may have been hidden since.
                    if let Some(pos) = items.iter().position(|d| d.index == i) {
                        let mut d = items.row_data(pos).unwrap();
                        d.thumb = img;
                        items.set_row_data(pos, d);
                    }
                });
            }
        } else {
            for (i, it, v) in &visible {
                model.push(RowData {
                    kind: 2,
                    item: item_data(it, *i, v),
                    section: si as i32,
                    index: *i as i32,
                    ..Default::default()
                });
                let m = model.clone();
                let (i, round) = (*i as i32, item_kind(it) == 2);
                let (w, h) = if round { (135.0, 135.0) } else { (240.0, 135.0) };
                self.image(&it.thumb, w, h, move |_, img| {
                    if let Some(pos) = m.iter().position(|r| r.kind == 2 && r.section == si as i32 && r.index == i) {
                        let mut d = m.row_data(pos).unwrap();
                        d.item.thumb = img;
                        m.set_row_data(pos, d);
                    }
                });
            }
        }
    }

    fn verdict(&self, mode: u8, it: &Item) -> ai::Verdict {
        if mode == 0 { ai::Verdict::default() } else { self.ctx.ai.item(it) }
    }

    /// Re-checks what is on screen after the lists or known channels change:
    /// updates badges in place and drops newly hidden items.
    fn refresh_ai(self: &Rc<Self>) {
        let mode = self.ctx.ai_mode();
        let rows = self.rows.borrow().clone();
        let update = |d: &mut ItemData, it: &Item| -> Option<bool> {
            let v = self.verdict(mode, it);
            if hidden(mode, &v) {
                return Some(true);
            }
            let (level, reason) = (v.level as i32, slint::SharedString::from(v.reason.as_str()));
            if d.ai == level && d.ai_reason == reason {
                return None;
            }
            d.ai = level;
            d.ai_reason = reason;
            Some(false)
        };
        let view_is_browse = matches!(self.tabs.borrow()[self.active.get()].top(), View::Browse(_));
        if view_is_browse {
            for pos in (0..rows.row_count()).rev() {
                let mut r = rows.row_data(pos).unwrap();
                match r.kind {
                    1 => {
                        let items = r.items.clone();
                        let Some(vm) = items.as_any().downcast_ref::<VecModel<ItemData>>() else { continue };
                        for ip in (0..vm.row_count()).rev() {
                            let mut d = vm.row_data(ip).unwrap();
                            let Some(it) = self.page_item(r.section as usize, d.index as usize) else { continue };
                            match update(&mut d, &it) {
                                Some(true) => {
                                    vm.remove(ip);
                                }
                                Some(false) => vm.set_row_data(ip, d),
                                None => {}
                            }
                        }
                        if vm.row_count() == 0 {
                            rows.remove(pos);
                            // Its header sits right above.
                            if pos > 0 && rows.row_data(pos - 1).is_some_and(|h| h.kind == 0) {
                                rows.remove(pos - 1);
                            }
                        }
                    }
                    2 => {
                        let Some(it) = self.page_item(r.section as usize, r.index as usize) else { continue };
                        match update(&mut r.item, &it) {
                            Some(true) => {
                                rows.remove(pos);
                            }
                            Some(false) => rows.set_row_data(pos, r),
                            None => {}
                        }
                    }
                    3 => {
                        let meta = self.channel_meta(mode);
                        if r.item.meta != meta.as_str() {
                            r.item.meta = meta.into();
                            rows.set_row_data(pos, r);
                        }
                    }
                    _ => {}
                }
            }
        } else {
            let related = self.related.borrow().clone();
            for ip in (0..related.row_count()).rev() {
                let mut d = related.row_data(ip).unwrap();
                let Some(it) = self.related_item(d.index as usize) else { continue };
                match update(&mut d, &it) {
                    Some(true) => {
                        related.remove(ip);
                    }
                    Some(false) => related.set_row_data(ip, d),
                    None => {}
                }
            }
            let details = {
                let tabs = self.tabs.borrow();
                match tabs[self.active.get()].top() {
                    View::Watch(w) => w.details.clone(),
                    _ => None,
                }
            };
            if let Some(d) = details {
                self.set_watch_ai(mode, &d);
            }
        }
        self.render_ai_status();
    }

    /// Channel header line, with the AI verdict when there is one.
    fn channel_meta(&self, mode: u8) -> String {
        let tabs = self.tabs.borrow();
        let View::Browse(b) = tabs[self.active.get()].top() else { return String::new() };
        let Some(page) = &b.page else { return String::new() };
        let Some(ch) = &page.channel else { return String::new() };
        let v = if mode == 0 { ai::Verdict::default() } else { self.ctx.ai.channel_page(page) };
        match v.level {
            ai::Level::None => ch.byline.clone(),
            ai::Level::Possible => format!("{}  ·  Possibly AI-generated: {}", ch.byline, v.reason),
            ai::Level::Ai => format!("{}  ·  AI-generated: {}", ch.byline, v.reason),
        }
    }

    fn set_watch_ai(&self, mode: u8, d: &Details) {
        let v = if mode == 0 { ai::Verdict::default() } else { self.ctx.ai.watch(d) };
        let ui = self.ui();
        ui.set_watch_ai(v.level as i32);
        ui.set_watch_ai_reason(v.reason.as_str().into());
    }

    fn render_ai_status(&self) {
        let (block, warn, checked, error) = self.ctx.ai.status();
        let ago = if checked == 0 {
            "not downloaded yet".to_string()
        } else {
            let mins = auth::now().saturating_sub(checked) / 60;
            match mins {
                0 => "checked just now".into(),
                1..=59 => format!("checked {mins} min ago"),
                _ => format!("checked {} h ago", mins / 60),
            }
        };
        let mut s = format!(
            "{} channels on the block list, {} on the watch list, {ago}.",
            fmt_count(block),
            fmt_count(warn)
        );
        if let Some(e) = error {
            s.push_str(&format!(" Last update failed: {e}"));
        }
        self.ui().set_ai_status(s.into());
    }

    fn set_ai_mode(self: &Rc<Self>, mode: i32) {
        {
            let mut c = self.ctx.config.lock().unwrap();
            c.ai_mode = mode.clamp(0, 2) as u8;
            c.save();
        }
        self.ctx.ai.set_enabled(mode > 0);
        self.ui().set_ai_mode(mode);
        self.render();
    }

    fn load_page(self: &Rc<Self>) {
        let (view_uid, source, nav) = {
            let mut tabs = self.tabs.borrow_mut();
            let active = self.active.get();
            let View::Browse(b) = tabs[active].stack.last_mut().unwrap() else { return };
            b.loading = true;
            (b.uid, b.source.clone(), b.nav)
        };
        self.ui().set_loading(true);
        if nav >= 0 && !self.ctx.signed_in() {
            let msg = if nav == 0 {
                "Sign in to see your home feed and subscriptions. Search works without an account."
            } else {
                "Sign in to see this page."
            };
            self.finish_load(view_uid, Err((msg.to_string(), true)));
            return;
        }
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let token = ctx.token();
            let res = token.and_then(|t| match &source {
                Source::Browse(id) => ctx.api.browse(t.as_deref(), id),
                Source::Search(q) => ctx.api.search(t.as_deref(), q),
            });
            with_app(move |app| app.finish_load(view_uid, res.map_err(|e| (format!("{e:#}"), false))));
        });
    }

    fn finish_load(self: &Rc<Self>, view_uid: u64, res: Result<Page, (String, bool)>) {
        self.with_view(view_uid, |v| {
            if let View::Browse(b) = v {
                b.loading = false;
                match res {
                    Ok(page) => {
                        let items: Vec<&Item> = page.sections.iter().flat_map(|s| &s.items).collect();
                        self.ctx.learn_from(&page.handles, &items);
                        if !page.title.is_empty() && b.nav < 0 && !matches!(b.source, Source::Search(_)) {
                            b.title = page.title.clone();
                        }
                        if page.sections.is_empty() && page.channel.is_none() && b.nav == 0 {
                            b.message = Some(("Your home feed is empty. Try searching for something.".into(), false));
                        }
                        b.page = Some(page);
                    }
                    Err(m) => b.message = Some(m),
                }
            }
        });
        if self.is_visible(view_uid) {
            self.ui().set_loading(false);
            self.render();
        } else {
            self.render_tabs();
        }
    }

    /// Loads the next part of a long page when the user scrolls near its end.
    fn load_more(self: &Rc<Self>) {
        if self.loading_more.get() {
            return;
        }
        let (view_uid, cont, search) = {
            let tabs = self.tabs.borrow();
            let View::Browse(b) = tabs[self.active.get()].top() else { return };
            let Some(cont) = b.page.as_ref().and_then(|p| p.continuation.clone()) else { return };
            (b.uid, cont, matches!(b.source, Source::Search(_)))
        };
        self.loading_more.set(true);
        self.ui().set_loading(true);
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let res = ctx.token().and_then(|t| {
                if search {
                    ctx.api.search_continuation(t.as_deref(), &cont)
                } else {
                    ctx.api.continuation(t.as_deref(), &cont)
                }
            });
            with_app(move |app| {
                app.loading_more.set(false);
                app.ui().set_loading(false);
                let more = match res {
                    Ok(p) => p,
                    Err(e) => {
                        eprintln!("load more: {e:#}");
                        return;
                    }
                };
                let items: Vec<&Item> = more.sections.iter().flat_map(|s| &s.items).collect();
                app.ctx.learn_from(&more.handles, &items);
                // Merge into the page; remember what to draw.
                let mut draw: Vec<(usize, Section, usize)> = Vec::new();
                app.with_view(view_uid, |v| {
                    let View::Browse(b) = v else { return };
                    let Some(page) = b.page.as_mut() else { return };
                    page.continuation = more.continuation.clone();
                    for s in more.sections {
                        let last_untitled = page.sections.last().is_some_and(|l| l.title.is_empty());
                        if s.title.is_empty() && last_untitled {
                            let si = page.sections.len() - 1;
                            let last = page.sections.last_mut().unwrap();
                            let from = last.items.len();
                            let seen: std::collections::HashSet<String> =
                                last.items.iter().filter_map(|i| i.video_id().map(str::to_string)).collect();
                            last.items.extend(s.items.into_iter().filter(|i| i.video_id().is_none_or(|id| !seen.contains(id))));
                            draw.push((si, last.clone(), from));
                        } else {
                            page.sections.push(s.clone());
                            draw.push((page.sections.len() - 1, s, 0));
                        }
                    }
                });
                if app.is_visible(view_uid) {
                    for (si, s, from) in draw {
                        app.push_section_rows(si, &s, from);
                    }
                }
            });
        });
    }

    fn render_watch(self: &Rc<Self>) {
        let ui = self.ui();
        ui.set_view(1);
        ui.set_nav_selected(-1);
        ui.set_loading(false);
        let (view_uid, video_id, title, details, started, position, error) = {
            let tabs = self.tabs.borrow();
            let View::Watch(w) = tabs[self.active.get()].top() else { return };
            (w.uid, w.video_id.clone(), w.title.clone(), w.details.clone(), w.started, w.position, w.error.clone())
        };
        let tab_id = self.active_tab_id();
        let owns = self
            .playback
            .borrow()
            .as_ref()
            .is_some_and(|p| p.view_uid == view_uid);
        ui.set_has_player(owns);
        ui.set_watch_error(error.as_str().into());
        ui.set_resume_text(if position > 1.0 {
            format!("Resume from {}", fmt_time(position)).into()
        } else {
            "".into()
        });
        ui.set_poster(Image::default());
        self.image(
            &format!("https://i.ytimg.com/vi/{video_id}/sddefault.jpg"),
            640.0,
            360.0,
            |app, img| app.ui().set_poster(img),
        );
        if !owns {
            ui.set_video_frame(Image::default());
        }
        self.render_details(&title, details.as_ref());
        if details.is_none() {
            self.load_details(view_uid, &video_id);
        }
        // A tab opened in the background starts playing when first shown.
        if !started {
            self.start_video(tab_id, view_uid, position);
        } else if owns {
            self.push_playback_state();
        }
    }

    fn render_details(self: &Rc<Self>, title: &str, d: Option<&Details>) {
        let ui = self.ui();
        let signed_in = self.ctx.signed_in();
        match d {
            Some(d) => {
                ui.set_watch_title(d.title.as_str().into());
                ui.set_watch_channel(d.channel.as_str().into());
                ui.set_watch_subscribers(d.subscribers.as_str().into());
                let info = [d.views.as_str(), d.published.as_str()]
                    .iter()
                    .filter(|s| !s.is_empty())
                    .copied()
                    .collect::<Vec<_>>()
                    .join("  ·  ");
                ui.set_watch_info(info.into());
                ui.set_watch_description(d.description.as_str().into());
                ui.set_watch_like(match d.like_status.as_str() {
                    "LIKE" => 1,
                    "DISLIKE" => -1,
                    _ => 0,
                });
                ui.set_watch_likes(d.likes.as_str().into());
                ui.set_watch_subscribed(match (signed_in, d.subscribed) {
                    (true, Some(true)) => 1,
                    (true, Some(false)) => 0,
                    _ => -1,
                });
                ui.set_watch_channel_thumb(Image::default());
                self.image(&d.channel_thumb, 40.0, 40.0, |app, img| app.ui().set_watch_channel_thumb(img));
                let mode = self.ctx.ai_mode();
                self.set_watch_ai(mode, d);
                let visible: Vec<(usize, &Item, ai::Verdict)> = d
                    .related
                    .iter()
                    .enumerate()
                    .map(|(i, it)| (i, it, self.verdict(mode, it)))
                    .filter(|(_, _, v)| !hidden(mode, v))
                    .collect();
                let model = Rc::new(VecModel::from(
                    visible.iter().map(|(i, it, v)| item_data(it, *i, v)).collect::<Vec<_>>(),
                ));
                ui.set_related(ModelRc::from(model.clone()));
                *self.related.borrow_mut() = model.clone();
                for (i, it, _) in &visible {
                    let m = model.clone();
                    let i = *i as i32;
                    self.image(&it.thumb, 168.0, 94.0, move |_, img| {
                        if let Some(pos) = m.iter().position(|x| x.index == i) {
                            let mut x = m.row_data(pos).unwrap();
                            x.thumb = img;
                            m.set_row_data(pos, x);
                        }
                    });
                }
            }
            None => {
                ui.set_watch_title(title.into());
                ui.set_watch_channel("".into());
                ui.set_watch_subscribers("".into());
                ui.set_watch_info("".into());
                ui.set_watch_description("".into());
                ui.set_watch_likes("".into());
                ui.set_watch_like(0);
                ui.set_watch_subscribed(-1);
                ui.set_watch_channel_thumb(Image::default());
                ui.set_watch_ai(0);
                ui.set_watch_ai_reason("".into());
                let model = Rc::new(VecModel::<ItemData>::default());
                ui.set_related(ModelRc::from(model.clone()));
                *self.related.borrow_mut() = model;
            }
        }
    }

    fn load_details(self: &Rc<Self>, view_uid: u64, video_id: &str) {
        let ctx = self.ctx.clone();
        let id = video_id.to_string();
        std::thread::spawn(move || {
            let res = ctx.token().and_then(|t| ctx.api.details(t.as_deref(), &id));
            with_app(move |app| {
                let d = match res {
                    Ok(d) => d,
                    Err(e) => {
                        eprintln!("details: {e:#}");
                        return;
                    }
                };
                let title = d.title.clone();
                let mut items: Vec<&Item> = d.related.iter().collect();
                let owner = Item {
                    kind: Kind::Video { video_id: String::new() },
                    title: String::new(),
                    channel: String::new(),
                    channel_id: d.channel_id.clone(),
                    handle: String::new(),
                    meta: String::new(),
                    duration: String::new(),
                    thumb: String::new(),
                    live: false,
                    is_channel: false,
                };
                items.insert(0, &owner);
                app.ctx.learn_from(&d.handles, &items);
                if d.ai_label.is_some() && app.ctx.ai.mark_labelled(&d.channel_id) {
                    app.ctx.ai.save();
                }
                app.with_view(view_uid, |v| {
                    if let View::Watch(w) = v {
                        if !title.is_empty() {
                            w.title = title.clone();
                        }
                        w.details = Some(d.clone());
                    }
                });
                if let Some(p) = app.playback.borrow_mut().as_mut()
                    && p.view_uid == view_uid
                    && !title.is_empty()
                {
                    p.title = title.clone();
                }
                if app.is_visible(view_uid) {
                    app.render_details(&title, Some(&d));
                }
                app.render_tabs();
                app.update_media_meta();
            });
        });
    }

    // ------------------------------------------------------------ playback

    /// Gives the player to this watch view, starting at `start` seconds.
    fn start_video(self: &Rc<Self>, tab_id: u64, view_uid: u64, start: f64) {
        let Some(player) = self.player.as_ref() else {
            let msg = "Video playback needs mpv. On macOS: brew install mpv. On Linux: install libmpv2 (or mpv) from your package manager. On Windows: put libmpv-2.dll next to the app.";
            self.with_view(view_uid, |v| {
                if let View::Watch(w) = v {
                    w.error = msg.into();
                    w.started = true;
                }
            });
            self.ui().set_watch_error(msg.into());
            return;
        };
        self.release_player();
        let Some((video_id, title)) = self.with_view(view_uid, |v| match v {
            View::Watch(w) => {
                w.started = true;
                w.error.clear();
                Some((w.video_id.clone(), w.title.clone()))
            }
            _ => None,
        }).flatten() else {
            return;
        };
        *self.playback.borrow_mut() = Some(Playback {
            tab_id,
            view_uid,
            video_id: video_id.clone(),
            title,
            position: start,
            duration: 0.0,
            playing: false,
            retried: false,
        });
        player.stop();
        let ui = self.ui();
        ui.set_video_frame(Image::default());
        ui.set_has_player(self.is_visible(view_uid));
        ui.set_watch_error("".into());
        ui.set_buffering(true);
        ui.set_position(start as f32);
        ui.set_duration(0.0);
        ui.set_position_text(fmt_time(start).into());
        ui.set_duration_text("".into());
        if let Some(pip) = self.pip.borrow().as_ref() {
            pip.set_frame(Image::default());
            let w = Rc::downgrade(self);
            self.image(&format!("https://i.ytimg.com/vi/{video_id}/sddefault.jpg"), 640.0, 360.0, move |_, img| {
                if let Some(a) = w.upgrade()
                    && let Some(p) = a.pip.borrow().as_ref()
                {
                    p.set_poster(img);
                }
            });
        }
        self.sync_pip();
        ui.set_quality_label("".into());
        self.resolve_and_load(view_uid, video_id, start);
        self.update_mini();
        self.render_tabs();
    }

    fn resolve_and_load(self: &Rc<Self>, view_uid: u64, video_id: String, start: f64) {
        let ctx = self.ctx.clone();
        let max_height = ctx.config.lock().unwrap().max_height;
        std::thread::spawn(move || {
            let res = ctx.resolver.resolve(&video_id, max_height);
            with_app(move |app| {
                let current = app.playback.borrow().as_ref().is_some_and(|p| p.view_uid == view_uid);
                if !current {
                    return;
                }
                match res {
                    Ok(stream) => {
                        if let Some(player) = app.player.as_ref() {
                            player.load(&stream.video, stream.audio.as_deref(), start, false);
                        }
                        app.ui().set_quality_label(stream.label.as_str().into());
                    }
                    Err(e) => app.show_watch_error(view_uid, &format!("Couldn't play this video: {e:#}")),
                }
            });
        });
    }

    fn show_watch_error(self: &Rc<Self>, view_uid: u64, msg: &str) {
        self.with_view(view_uid, |v| {
            if let View::Watch(w) = v {
                w.error = msg.to_string();
            }
        });
        if self.is_visible(view_uid) {
            let ui = self.ui();
            ui.set_watch_error(msg.into());
            ui.set_buffering(false);
        }
    }

    /// Takes the video out of the player, remembering where it was.
    fn release_player(self: &Rc<Self>) {
        let Some(pb) = self.playback.borrow_mut().take() else { return };
        let pos = self.player.as_ref().and_then(|p| p.position()).unwrap_or(pb.position);
        self.with_view(pb.view_uid, |v| {
            if let View::Watch(w) = v {
                w.position = pos;
            }
        });
        if let Some(p) = self.player.as_ref() {
            p.stop();
        }
        if let Some(m) = self.media.borrow_mut().as_mut() {
            m.set_stopped();
        }
    }

    fn push_playback_state(&self) {
        self.sync_pip();
        let ui = self.ui();
        if let Some(p) = self.playback.borrow().as_ref() {
            ui.set_playing(p.playing);
            ui.set_position(p.position as f32);
            ui.set_duration(p.duration as f32);
            ui.set_position_text(fmt_time(p.position).into());
            ui.set_duration_text(fmt_time(p.duration).into());
        }
    }

    fn on_player_event(self: &Rc<Self>, ev: mpv::Event) {
        self.on_player_event_inner(ev);
        self.sync_pip();
    }

    fn on_player_event_inner(self: &Rc<Self>, ev: mpv::Event) {
        let ui = self.ui();
        let Some(view_uid) = self.playback.borrow().as_ref().map(|p| p.view_uid) else { return };
        match ev {
            mpv::Event::Position(p) => {
                if let Some(pb) = self.playback.borrow_mut().as_mut() {
                    pb.position = p;
                }
                ui.set_position(p as f32);
                ui.set_position_text(fmt_time(p).into());
                ui.set_buffering(false);
            }
            mpv::Event::Duration(d) => {
                if let Some(pb) = self.playback.borrow_mut().as_mut() {
                    pb.duration = d;
                }
                ui.set_duration(d as f32);
                ui.set_duration_text(fmt_time(d).into());
                self.update_media_meta();
            }
            mpv::Event::Paused(paused) => {
                if let Some(pb) = self.playback.borrow_mut().as_mut() {
                    pb.playing = !paused;
                }
                ui.set_playing(!paused);
                self.render_tabs();
                let pos = self.playback.borrow().as_ref().map(|p| p.position).unwrap_or(0.0);
                if let Some(m) = self.media.borrow_mut().as_mut() {
                    m.set_playing(!paused, pos);
                }
            }
            mpv::Event::Buffering(b) => ui.set_buffering(b),
            mpv::Event::Loaded => {
                ui.set_buffering(false);
                if let Some(pb) = self.playback.borrow_mut().as_mut() {
                    pb.playing = true;
                }
                ui.set_playing(true);
                self.update_media_meta();
            }
            mpv::Event::Ended => self.on_ended(view_uid),
            mpv::Event::Error(e) => {
                // Stream links can expire or be refused; resolve once more.
                let retry = {
                    let mut pb = self.playback.borrow_mut();
                    match pb.as_mut() {
                        Some(p) if !p.retried => {
                            p.retried = true;
                            Some((p.video_id.clone(), p.position))
                        }
                        _ => None,
                    }
                };
                match retry {
                    Some((id, pos)) => {
                        self.ctx.resolver.invalidate(&id);
                        self.resolve_and_load(view_uid, id, pos);
                    }
                    None => self.show_watch_error(view_uid, &format!("Playback failed: {e}")),
                }
            }
        }
    }

    fn on_ended(self: &Rc<Self>, view_uid: u64) {
        if let Some(pb) = self.playback.borrow_mut().as_mut() {
            pb.playing = false;
        }
        self.ui().set_playing(false);
        if !self.ui().get_autoplay() || !self.is_visible(view_uid) {
            return;
        }
        let next = self
            .with_view(view_uid, |v| match v {
                View::Watch(w) => w.details.as_ref().and_then(|d| {
                    let mode = self.ctx.ai_mode();
                    d.related.iter().find(|it| !hidden(mode, &self.verdict(mode, it))).cloned()
                }),
                _ => None,
            })
            .flatten();
        if let Some(item) = next {
            self.open_item(item);
        }
    }

    fn toggle_play(self: &Rc<Self>) {
        let Some(player) = self.player.as_ref() else { return };
        let playing = self.playback.borrow().as_ref().map(|p| p.playing);
        match playing {
            Some(p) => player.set_paused(p),
            None => self.start_here(),
        }
    }

    /// Play button on a tab that doesn't have the player.
    fn start_here(self: &Rc<Self>) {
        let (tab_id, view_uid, pos) = {
            let tabs = self.tabs.borrow();
            let t = &tabs[self.active.get()];
            let View::Watch(w) = t.top() else { return };
            (t.id, w.uid, w.position)
        };
        self.start_video(tab_id, view_uid, pos);
    }

    fn seek(&self, secs: f64) {
        if let Some(p) = self.player.as_ref()
            && self.playback.borrow().is_some()
        {
            p.seek(secs);
        }
    }

    fn seek_by(&self, delta: f64) {
        if let Some(p) = self.player.as_ref()
            && self.playback.borrow().is_some()
        {
            p.seek_relative(delta);
        }
    }

    fn set_quality(self: &Rc<Self>, idx: usize) {
        let h = config::HEIGHTS.get(idx).copied().unwrap_or(1080);
        {
            let mut c = self.ctx.config.lock().unwrap();
            c.max_height = h;
            c.save();
        }
        // Reload the current video at the same spot.
        let cur = self.playback.borrow().as_ref().map(|p| (p.view_uid, p.video_id.clone()));
        if let Some((view_uid, id)) = cur {
            let pos = self.player.as_ref().and_then(|p| p.position()).unwrap_or(0.0);
            self.ui().set_buffering(true);
            self.resolve_and_load(view_uid, id, pos);
        }
    }

    fn toggle_fullscreen(self: &Rc<Self>) {
        use slint::winit_030::WinitWindowAccessor;
        use slint::winit_030::winit::window::Fullscreen;
        let fs = !self.fullscreen.get();
        if fs && self.ui().get_view() != 1 {
            return;
        }
        self.fullscreen.set(fs);
        self.ui().set_fullscreen(fs);
        let _ = self.ui().window().with_winit_window(|w| {
            w.set_fullscreen(fs.then_some(Fullscreen::Borderless(None)));
        });
    }

    // ------------------------------------------------- picture-in-picture

    fn toggle_pip(self: &Rc<Self>) {
        if self.pip.borrow().is_some() {
            self.close_pip();
        } else {
            self.open_pip();
        }
    }

    /// Opens a small always-on-top window with the playing video.
    fn open_pip(self: &Rc<Self>) {
        if self.playback.borrow().is_none() || self.pip.borrow().is_some() {
            return;
        }
        if self.fullscreen.get() {
            self.toggle_fullscreen();
        }
        let pip = match PipWindow::new() {
            Ok(p) => p,
            Err(e) => {
                eprintln!("picture-in-picture: {e}");
                return;
            }
        };
        let w = Rc::downgrade(self);
        macro_rules! on {
            ($on:ident, |$app:ident $(, $arg:ident)*| $body:expr) => {{
                let w = w.clone();
                pip.$on(move |$($arg),*| {
                    if let Some($app) = w.upgrade() {
                        $body
                    }
                });
            }};
        }
        on!(on_toggle_play, |a| a.toggle_play());
        on!(on_seek, |a, s| a.seek(s as f64));
        on!(on_seek_by, |a, s| a.seek_by(s as f64));
        // The window is dropped on the next turn, never inside its own callback.
        on!(on_close_pip, |a| Timer::single_shot(Duration::ZERO, move || a.close_pip()));
        on!(on_back_to_app, |a| Timer::single_shot(Duration::ZERO, move || a.pip_back_to_app()));
        on!(on_area, |a, width, height| {
            let s = a.pip.borrow().as_ref().map(|p| p.window().scale_factor()).unwrap_or(1.0);
            if let Some(p) = a.player.as_ref() {
                p.set_area((width * s) as u32, (height * s) as u32);
            }
        });
        {
            let w = w.clone();
            pip.window().on_close_requested(move || {
                if let Some(a) = w.upgrade() {
                    // Closing from the title bar: drop it on the next turn.
                    Timer::single_shot(Duration::ZERO, move || a.close_pip());
                }
                slint::CloseRequestResponse::HideWindow
            });
        }
        pip.set_poster(self.ui().get_poster());
        pip.set_frame(self.ui().get_video_frame());
        if let Err(e) = pip.show() {
            eprintln!("picture-in-picture: {e}");
            return;
        }
        {
            use slint::winit_030::WinitWindowAccessor;
            use slint::winit_030::winit::window::WindowLevel;
            let _ = pip.window().with_winit_window(|w| w.set_window_level(WindowLevel::AlwaysOnTop));
        }
        let size = pip.window().size();
        if let Some(p) = self.player.as_ref() {
            p.set_area(size.width, size.height);
        }
        *self.pip.borrow_mut() = Some(pip);
        self.ui().set_pip_open(true);
        self.sync_pip();
    }

    fn close_pip(self: &Rc<Self>) {
        let Some(pip) = self.pip.borrow_mut().take() else { return };
        let _ = pip.hide();
        self.ui().set_pip_open(false);
        let (w, h) = self.main_area.get();
        if let Some(p) = self.player.as_ref()
            && w > 0
        {
            p.set_area(w, h);
        }
    }

    /// Closes picture-in-picture and shows the video in the main window.
    fn pip_back_to_app(self: &Rc<Self>) {
        self.close_pip();
        self.show_player();
        use slint::winit_030::WinitWindowAccessor;
        let _ = self.ui().window().with_winit_window(|w| {
            w.set_minimized(false);
            w.focus_window();
        });
    }

    fn sync_pip(&self) {
        let Some(pip) = self.pip.borrow().as_ref().map(|p| p.clone_strong()) else { return };
        match self.playback.borrow().as_ref() {
            Some(p) => {
                pip.set_video_title(p.title.as_str().into());
                pip.set_playing(p.playing);
                pip.set_position(p.position as f32);
                pip.set_duration(p.duration as f32);
            }
            None => {
                pip.set_playing(false);
                pip.set_frame(Image::default());
            }
        }
    }

    fn update_media_meta(&self) {
        let Some(pb) = self.playback.borrow().as_ref().map(|p| (p.title.clone(), p.video_id.clone(), p.duration, p.view_uid))
        else {
            return;
        };
        let channel = self
            .with_view(pb.3, |v| match v {
                View::Watch(w) => w.details.as_ref().map(|d| d.channel.clone()),
                _ => None,
            })
            .flatten()
            .unwrap_or_default();
        if let Some(m) = self.media.borrow_mut().as_mut() {
            m.set_track(&pb.0, &channel, &innertube::video_thumb(&pb.1), Some(pb.2));
        }
    }

    fn on_media_event(self: &Rc<Self>, ev: souvlaki::MediaControlEvent) {
        use souvlaki::MediaControlEvent as E;
        let Some(player) = self.player.as_ref() else { return };
        let playing = self.playback.borrow().as_ref().map(|p| p.playing);
        match ev {
            E::Toggle => self.toggle_play(),
            E::Play if playing == Some(false) => player.set_paused(false),
            E::Pause | E::Stop if playing == Some(true) => player.set_paused(true),
            E::SeekBy(dir, d) => {
                let s = d.as_secs_f64();
                player.seek_relative(if matches!(dir, souvlaki::SeekDirection::Forward) { s } else { -s });
            }
            E::SetPosition(p) => player.seek(p.0.as_secs_f64()),
            _ => {}
        }
    }

    // ------------------------------------------------------------ navigation

    fn push_view(self: &Rc<Self>, view: View) {
        {
            let mut tabs = self.tabs.borrow_mut();
            let active = self.active.get();
            tabs[active].stack.push(view);
            // Keep history bounded.
            if tabs[active].stack.len() > 50 {
                tabs[active].stack.remove(0);
            }
        }
        self.render();
    }

    fn open_item(self: &Rc<Self>, item: Item) {
        self.push_view(view_for(&item));
    }

    /// Opens in a new background tab, right after the current one.
    fn open_item_new_tab(self: &Rc<Self>, item: Item) {
        let tab = Tab { id: uid(), stack: vec![view_for(&item)] };
        {
            let mut tabs = self.tabs.borrow_mut();
            let at = (self.active.get() + 1).min(tabs.len());
            tabs.insert(at, tab);
        }
        self.render_tabs();
        self.set_status("");
    }

    fn page_item(&self, si: usize, ii: usize) -> Option<Item> {
        let tabs = self.tabs.borrow();
        let View::Browse(b) = tabs[self.active.get()].top() else { return None };
        b.page.as_ref()?.sections.get(si)?.items.get(ii).cloned()
    }

    fn related_item(&self, i: usize) -> Option<Item> {
        let tabs = self.tabs.borrow();
        let View::Watch(w) = tabs[self.active.get()].top() else { return None };
        w.details.as_ref()?.related.get(i).cloned()
    }

    fn navigate(self: &Rc<Self>, nav: usize) {
        let Some((title, id)) = NAV.get(nav) else { return };
        self.push_view(browse_view(title, nav as i32, Source::Browse(id.to_string())));
    }

    fn go_back(self: &Rc<Self>) {
        let popped = {
            let mut tabs = self.tabs.borrow_mut();
            let t = &mut tabs[self.active.get()];
            if t.stack.len() > 1 { t.stack.pop() } else { None }
        };
        if popped.is_some() {
            self.render();
        }
    }

    fn search(self: &Rc<Self>, q: String) {
        let q = q.trim().to_string();
        if q.is_empty() {
            return;
        }
        if q.contains("/shorts/") {
            self.set_status("Shorts aren't supported.");
            return;
        }
        self.set_status("");
        if let Some(id) = innertube::video_id_from_input(&q) {
            self.push_view(watch_view(&id, "", 0.0));
            return;
        }
        self.push_view(browse_view(&format!("Results for “{q}”"), -1, Source::Search(q)));
    }

    fn show_all(self: &Rc<Self>, si: usize) {
        let target = {
            let tabs = self.tabs.borrow();
            let View::Browse(b) = tabs[self.active.get()].top() else { return };
            b.page
                .as_ref()
                .and_then(|p| p.sections.get(si))
                .and_then(|s| s.more.clone().map(|m| (s.title.clone(), m)))
        };
        if let Some((title, more)) = target {
            self.push_view(browse_view(&title, -1, Source::Browse(more)));
        }
    }

    fn open_channel_of_watch(self: &Rc<Self>) {
        let ch = {
            let tabs = self.tabs.borrow();
            let View::Watch(w) = tabs[self.active.get()].top() else { return };
            w.details.as_ref().map(|d| (d.channel.clone(), d.channel_id.clone()))
        };
        if let Some((name, id)) = ch
            && !id.is_empty()
        {
            self.push_view(browse_view(&name, -1, Source::Browse(id)));
        }
    }

    /// Mini player click: go to the tab and page that has the video.
    fn show_player(self: &Rc<Self>) {
        let Some((tab_id, view_uid)) = self.playback.borrow().as_ref().map(|p| (p.tab_id, p.view_uid)) else { return };
        {
            let mut tabs = self.tabs.borrow_mut();
            let Some(i) = tabs.iter().position(|t| t.id == tab_id) else { return };
            let t = &mut tabs[i];
            if let Some(pos) = t.stack.iter().position(|v| v.uid() == view_uid) {
                t.stack.truncate(pos + 1);
            }
            self.active.set(i);
        }
        self.render();
    }

    // ------------------------------------------------------------ tabs

    fn new_tab(self: &Rc<Self>) {
        {
            let mut tabs = self.tabs.borrow_mut();
            tabs.push(Tab { id: uid(), stack: vec![home_view()] });
            self.active.set(tabs.len() - 1);
        }
        self.render();
    }

    fn select_tab(self: &Rc<Self>, i: usize) {
        if i >= self.tabs.borrow().len() || i == self.active.get() {
            return;
        }
        self.active.set(i);
        self.render();
    }

    fn next_tab(self: &Rc<Self>, dir: i32) {
        let n = self.tabs.borrow().len() as i32;
        let i = (self.active.get() as i32 + dir).rem_euclid(n.max(1));
        self.select_tab(i as usize);
    }

    fn close_tab(self: &Rc<Self>, i: usize) {
        let tab_id = match self.tabs.borrow().get(i) {
            Some(t) => t.id,
            None => return,
        };
        if self.playback.borrow().as_ref().is_some_and(|p| p.tab_id == tab_id) {
            self.release_player();
            if self.fullscreen.get() {
                self.toggle_fullscreen();
            }
        }
        {
            let mut tabs = self.tabs.borrow_mut();
            tabs.remove(i);
            if tabs.is_empty() {
                tabs.push(Tab { id: uid(), stack: vec![home_view()] });
            }
            let active = self.active.get();
            if active > i || active >= tabs.len() {
                self.active.set(active.saturating_sub(1).min(tabs.len() - 1));
            }
        }
        self.render();
    }

    /// Remembers open video tabs (and where they were) for the next start.
    fn save_session(&self) {
        let pb = self.playback.borrow().as_ref().map(|p| (p.view_uid, p.position));
        let saved: Vec<config::SavedTab> = self
            .tabs
            .borrow()
            .iter()
            .filter_map(|t| match t.top() {
                View::Watch(w) => Some(config::SavedTab {
                    video_id: w.video_id.clone(),
                    title: w.title.clone(),
                    position: match pb {
                        Some((uid, pos)) if uid == w.uid => pos,
                        _ => w.position,
                    },
                }),
                _ => None,
            })
            .collect();
        let mut c = self.ctx.config.lock().unwrap();
        let changed = c.open_tabs.len() != saved.len()
            || c.open_tabs.iter().zip(&saved).any(|(a, b)| a.video_id != b.video_id || (a.position - b.position).abs() > 5.0);
        if changed {
            c.open_tabs = saved;
            c.save();
        }
    }

    // ------------------------------------------------------------ context menu

    fn show_menu(self: &Rc<Self>, item: Option<Item>, x: f32, y: f32) {
        let Some(item) = item else { return };
        let ui = self.ui();
        ui.set_menu_has_channel(!item.channel_id.is_empty() && !item.is_channel);
        *self.menu_target.borrow_mut() = Some(item);
        ui.set_menu_x(x);
        ui.set_menu_y(y);
        ui.set_menu_open(true);
    }

    fn menu_action(self: &Rc<Self>, action: i32) {
        let Some(item) = self.menu_target.borrow_mut().take() else { return };
        match action {
            0 => self.open_item(item),
            1 => self.open_item_new_tab(item),
            2 if !item.channel_id.is_empty() => {
                let name = item.channel.clone();
                self.push_view(browse_view(&name, -1, Source::Browse(item.channel_id)));
            }
            3 => {
                copy_to_clipboard(&link_for(&item));
                self.set_status("Link copied.");
            }
            _ => {}
        }
    }

    // ------------------------------------------------------------ rating

    fn rate(self: &Rc<Self>, up: bool) {
        let (view_uid, video_id, status) = {
            let tabs = self.tabs.borrow();
            let View::Watch(w) = tabs[self.active.get()].top() else { return };
            let Some(d) = w.details.as_ref() else { return };
            let status = match (up, d.like_status.as_str()) {
                (true, "LIKE") | (false, "DISLIKE") => "INDIFFERENT",
                (true, _) => "LIKE",
                (false, _) => "DISLIKE",
            };
            (w.uid, w.video_id.clone(), status.to_string())
        };
        self.with_view(view_uid, |v| {
            if let View::Watch(w) = v
                && let Some(d) = w.details.as_mut()
            {
                d.like_status = status.clone();
            }
        });
        self.ui().set_watch_like(match status.as_str() {
            "LIKE" => 1,
            "DISLIKE" => -1,
            _ => 0,
        });
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let res = ctx
                .token()
                .and_then(|t| ctx.api.set_like(&t.unwrap_or_default(), &video_id, &status));
            if let Err(e) = res {
                with_app(move |app| app.set_status(&format!("Couldn't save the rating: {e:#}")));
            }
        });
    }

    fn set_subscribed(self: &Rc<Self>, channel_id: String, subscribed: bool) {
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let res = ctx
                .token()
                .and_then(|t| ctx.api.set_subscribed(&t.unwrap_or_default(), &channel_id, subscribed));
            if let Err(e) = res {
                with_app(move |app| app.set_status(&format!("Couldn't change the subscription: {e:#}")));
            }
        });
    }

    fn toggle_watch_subscribe(self: &Rc<Self>) {
        let target = {
            let mut tabs = self.tabs.borrow_mut();
            let active = self.active.get();
            let View::Watch(w) = tabs[active].stack.last_mut().unwrap() else { return };
            let Some(d) = w.details.as_mut() else { return };
            let Some(cur) = d.subscribed else { return };
            d.subscribed = Some(!cur);
            (d.channel_id.clone(), !cur)
        };
        self.ui().set_watch_subscribed(target.1 as i32);
        self.set_subscribed(target.0, target.1);
    }

    fn toggle_channel_subscribe(self: &Rc<Self>) {
        let target = {
            let mut tabs = self.tabs.borrow_mut();
            let active = self.active.get();
            let View::Browse(b) = tabs[active].stack.last_mut().unwrap() else { return };
            let Some(ch) = b.page.as_mut().and_then(|p| p.channel.as_mut()) else { return };
            let Some(cur) = ch.subscribed else { return };
            ch.subscribed = Some(!cur);
            (ch.id.clone(), !cur)
        };
        if target.0.is_empty() {
            return;
        }
        self.ui().set_channel_subscribed(target.1 as i32);
        self.set_subscribed(target.0, target.1);
    }

    // ------------------------------------------------------------ accounts

    fn render_accounts(self: &Rc<Self>) {
        let ui = self.ui();
        let c = self.ctx.config.lock().unwrap();
        let list: Vec<AccountData> = c
            .accounts
            .iter()
            .enumerate()
            .map(|(i, a)| AccountData {
                name: a.name.as_str().into(),
                byline: a.byline.as_str().into(),
                photo: Image::default(),
                active: i == c.active_account,
            })
            .collect();
        ui.set_signed_in(c.active().is_some());
        ui.set_active_account(list.get(c.active_account).cloned().unwrap_or_default());
        ui.set_accounts(ModelRc::new(VecModel::from(list)));
        let photos: Vec<(usize, String)> = c
            .accounts
            .iter()
            .enumerate()
            .filter(|(_, a)| !a.photo_url.is_empty())
            .map(|(i, a)| (i, a.photo_url.clone()))
            .collect();
        drop(c);
        let s = self.scale();
        for (i, url) in photos {
            self.ctx.thumbs.request(url, (40.0 * s) as u32, (40.0 * s) as u32, move |path| {
                with_app(move |app| {
                    let Ok(img) = Image::load_from_path(&path) else { return };
                    let m = app.ui().get_accounts();
                    if let Some(mut a) = m.row_data(i) {
                        a.photo = img;
                        let active = a.active;
                        m.set_row_data(i, a.clone());
                        if active {
                            app.ui().set_active_account(a);
                        }
                    }
                });
            });
        }
    }

    /// Fills in name/photo for accounts saved without them.
    fn refresh_account_info(self: &Rc<Self>) {
        let needs = {
            let c = self.ctx.config.lock().unwrap();
            c.active().is_some_and(|a| a.photo_url.is_empty())
        };
        if !needs {
            return;
        }
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let Ok(Some(token)) = ctx.token() else { return };
            let Ok(info) = ctx.api.account_info(&token) else { return };
            {
                let mut c = ctx.config.lock().unwrap();
                let i = c.active_account;
                if let Some(a) = c.accounts.get_mut(i) {
                    a.name = info.name;
                    a.byline = info.handle;
                    a.photo_url = info.photo;
                }
                c.save();
            }
            with_app(|app| app.render_accounts());
        });
    }

    fn add_account(self: &Rc<Self>) {
        let ui = self.ui();
        ui.set_signin_error("".into());
        let creds = auth::ClientCredentials::effective(&self.ctx.config.lock().unwrap().client);
        if !creds.is_set() {
            ui.set_client_id(creds.client_id.as_str().into());
            ui.set_client_secret(creds.client_secret.as_str().into());
            ui.set_signin_step(1);
            return;
        }
        self.start_device_flow();
    }

    fn save_client(self: &Rc<Self>) {
        let ui = self.ui();
        {
            let mut c = self.ctx.config.lock().unwrap();
            c.client.client_id = ui.get_client_id().trim().to_string();
            c.client.client_secret = ui.get_client_secret().trim().to_string();
            c.save();
        }
        self.start_device_flow();
    }

    fn start_device_flow(self: &Rc<Self>) {
        let ui = self.ui();
        ui.set_signin_step(3);
        ui.set_signin_error("".into());
        let cancel = Arc::new(AtomicBool::new(false));
        *self.ctx.signin_cancel.lock().unwrap() = cancel.clone();
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let creds = auth::ClientCredentials::effective(&ctx.config.lock().unwrap().client);
            let code = match auth::request_device_code(&ctx.agent, &creds) {
                Ok(c) => c,
                Err(e) => {
                    with_app(move |app| {
                        let ui = app.ui();
                        ui.set_signin_step(1);
                        ui.set_signin_error(format!("{e:#}").into());
                    });
                    return;
                }
            };
            let (user_code, url) = (code.user_code.clone(), code.verification_url.clone());
            with_app(move |app| {
                let ui = app.ui();
                ui.set_device_code(user_code.as_str().into());
                ui.set_device_url(url.as_str().into());
                ui.set_signin_step(2);
                open_url(&url);
            });
            let c2 = cancel.clone();
            let result = auth::wait_for_approval(&ctx.agent, &creds, &code, &move || c2.load(Ordering::Relaxed)).map(
                |mut acc| {
                    // The profile lookup is cosmetic; keep the sign-in even if it fails.
                    match ctx.api.account_info(&acc.access_token) {
                        Ok(info) => {
                            acc.name = info.name;
                            acc.byline = info.handle;
                            acc.photo_url = info.photo;
                        }
                        Err(e) => {
                            eprintln!("account info failed: {e:#}");
                            acc.name = "Google account".into();
                        }
                    }
                    acc
                },
            );
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            with_app(move |app| match result {
                Ok(acc) => app.finish_signin(acc),
                Err(e) => {
                    let ui = app.ui();
                    ui.set_signin_step(4);
                    ui.set_signin_error(format!("{e:#}").into());
                }
            });
        });
    }

    fn finish_signin(self: &Rc<Self>, acc: Account) {
        {
            let mut c = self.ctx.config.lock().unwrap();
            // Same channel signed in again: replace it.
            if let Some(i) = c.accounts.iter().position(|a| a.name == acc.name && a.byline == acc.byline) {
                c.accounts[i] = acc;
                c.active_account = i;
            } else {
                c.accounts.push(acc);
                c.active_account = c.accounts.len() - 1;
            }
            c.save();
        }
        self.ui().set_signin_step(0);
        self.account_changed();
    }

    /// Personal pages belong to the account: reload them everywhere.
    fn account_changed(self: &Rc<Self>) {
        self.render_accounts();
        {
            let mut tabs = self.tabs.borrow_mut();
            for v in tabs.iter_mut().flat_map(|t| t.stack.iter_mut()) {
                match v {
                    View::Browse(b) => {
                        b.page = None;
                        b.message = None;
                        b.loading = false;
                    }
                    View::Watch(w) => w.details = None,
                }
            }
        }
        self.render();
    }

    fn switch_account(self: &Rc<Self>, i: usize) {
        {
            let mut c = self.ctx.config.lock().unwrap();
            if i >= c.accounts.len() {
                return;
            }
            c.active_account = i;
            c.save();
        }
        self.account_changed();
    }

    fn remove_account(self: &Rc<Self>, i: usize) {
        {
            let mut c = self.ctx.config.lock().unwrap();
            if i >= c.accounts.len() {
                return;
            }
            c.accounts.remove(i);
            if c.active_account >= c.accounts.len() {
                c.active_account = c.accounts.len().saturating_sub(1);
            }
            c.save();
        }
        self.account_changed();
    }
}

type ImageFn = Box<dyn FnOnce(&Rc<App>, Image)>;

thread_local! {
    /// Thumbnail callbacks waiting for their image (they aren't Send).
    static PENDING: RefCell<(u64, HashMap<u64, ImageFn>)> = RefCell::new((0, HashMap::new()));
}

fn main() -> anyhow::Result<()> {
    let cfg = Config::load();
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(10)))
        .timeout_recv_body(Some(Duration::from_secs(30)))
        .build()
        .into();

    // macOS: draw under a transparent title bar, like most modern Mac apps.
    #[cfg(target_os = "macos")]
    {
        use slint::winit_030::winit::platform::macos::WindowAttributesExtMacOS;
        slint::BackendSelector::new()
            .with_winit_window_attributes_hook(|a| {
                a.with_titlebar_transparent(true)
                    .with_fullsize_content_view(true)
                    .with_title_hidden(true)
            })
            .select()?;
    }
    let ctx_cell: Arc<std::sync::OnceLock<std::sync::Weak<Ctx>>> = Default::default();
    let ui = AppWindow::new()?;
    ui.set_inline_titlebar(cfg!(target_os = "macos"));
    let ctx = Arc::new(Ctx {
        api: Client::new(agent.clone()),
        resolver: Resolver::new(
            agent.clone(),
            cfg.ytdlp_path.clone(),
            |msg| {
                let msg = msg.to_string();
                with_app(move |app| app.set_status(&msg));
            },
            {
                let cell = ctx_cell.clone();
                move || cell.get()?.upgrade()?.token().ok().flatten()
            },
        ),
        thumbs: thumbs::Loader::new(agent.clone(), config::cache_dir().join("thumbs")),
        ai: ai::Detector::new(agent.clone(), config::cache_dir().join("ai")),
        agent,
        config: Mutex::new(cfg.clone()),
        signin_cancel: Mutex::new(Arc::new(AtomicBool::new(false))),
    });
    let _ = ctx_cell.set(Arc::downgrade(&ctx));

    // Video frames arrive on mpv's render thread; only the newest one is
    // handed to the UI, so a slow redraw never builds a backlog.
    let frame_slot: Arc<Mutex<Option<mpv::Frame>>> = Default::default();
    let frame_pending = Arc::new(AtomicBool::new(false));
    let player = {
        let (slot, pending) = (frame_slot.clone(), frame_pending.clone());
        mpv::Player::new(
            |ev| with_app(move |app| app.on_player_event(ev)),
            move |frame| {
                *slot.lock().unwrap() = Some(frame);
                if !pending.swap(true, Ordering::AcqRel) {
                    let (slot, pending) = (slot.clone(), pending.clone());
                    let _ = slint::invoke_from_event_loop(move || {
                        pending.store(false, Ordering::Release);
                        let Some(frame) = slot.lock().unwrap().take() else { return };
                        if let Some(app) = APP.with(|a| a.borrow().clone())
                            && app.playback.borrow().is_some()
                        {
                            let img = Image::from_rgba8(frame);
                            if let Some(pip) = app.pip.borrow().as_ref() {
                                pip.set_frame(img.clone());
                            }
                            app.ui().set_video_frame(img);
                        }
                    });
                }
            },
        )
    };
    let player = match player {
        Ok(p) => {
            p.set_volume(cfg.volume);
            Some(p)
        }
        Err(e) => {
            eprintln!("video playback unavailable: {e:#}");
            None
        }
    };
    ui.set_volume(cfg.volume);
    ui.set_quality_index(config::HEIGHTS.iter().position(|h| *h == cfg.max_height).unwrap_or(3) as i32);

    // Home first, then the video tabs that were open last time.
    let mut tabs = vec![Tab { id: uid(), stack: vec![home_view()] }];
    for t in &cfg.open_tabs {
        tabs.push(Tab { id: uid(), stack: vec![watch_view(&t.video_id, &t.title, t.position)] });
    }

    let app = Rc::new(App {
        ui: ui.as_weak(),
        ctx,
        player,
        tabs: RefCell::new(tabs),
        active: Cell::new(0),
        playback: RefCell::new(None),
        rows: RefCell::new(Rc::new(VecModel::default())),
        related: RefCell::new(Rc::new(VecModel::default())),
        render_gen: Cell::new(0),
        images: RefCell::new(HashMap::new()),
        menu_target: RefCell::new(None),
        loading_more: Cell::new(false),
        fullscreen: Cell::new(false),
        pip: RefCell::new(None),
        main_area: Cell::new((0, 0)),
        media: RefCell::new(None),
    });
    APP.with(|a| *a.borrow_mut() = Some(app.clone()));

    macro_rules! cb {
        ($on:ident, |$app:ident $(, $arg:ident)*| $body:expr) => {{
            let w = Rc::downgrade(&app);
            ui.$on(move |$($arg),*| {
                if let Some($app) = w.upgrade() {
                    $body
                }
            });
        }};
    }

    // Tabs
    cb!(on_select_tab, |a, i| a.select_tab(i as usize));
    cb!(on_close_tab, |a, i| a.close_tab(i as usize));
    cb!(on_new_tab, |a| a.new_tab());
    cb!(on_next_tab, |a, d| a.next_tab(d));
    // Pages
    cb!(on_navigate, |a, p| a.navigate(p as usize));
    cb!(on_go_back, |a| a.go_back());
    cb!(on_search, |a, q| a.search(q.to_string()));
    cb!(on_open, |a, s, i| if let Some(it) = a.page_item(s as usize, i as usize) { a.open_item(it) });
    cb!(on_open_new_tab, |a, s, i| if let Some(it) = a.page_item(s as usize, i as usize) { a.open_item_new_tab(it) });
    cb!(on_item_menu, |a, s, i, x, y| {
        let it = a.page_item(s as usize, i as usize);
        a.show_menu(it, x, y)
    });
    cb!(on_show_all, |a, si| a.show_all(si as usize));
    cb!(on_load_more, |a| a.load_more());
    cb!(on_toggle_channel_subscribe, |a| a.toggle_channel_subscribe());
    cb!(on_menu_action, |a, act| a.menu_action(act));
    // Watch page
    cb!(on_toggle_play, |a| a.toggle_play());
    cb!(on_start_here, |a| a.start_here());
    cb!(on_seek, |a, s| a.seek(s as f64));
    cb!(on_seek_by, |a, s| a.seek_by(s as f64));
    cb!(on_set_volume, |a, v| {
        if let Some(p) = a.player.as_ref() {
            p.set_volume(v);
        }
        let mut c = a.ctx.config.lock().unwrap();
        c.volume = v;
        c.save();
    });
    cb!(on_set_quality, |a, i| a.set_quality(i as usize));
    cb!(on_set_speed, |a, i| if let Some(p) = a.player.as_ref() {
        p.set_speed(SPEEDS.get(i as usize).copied().unwrap_or(1.0))
    });
    cb!(on_toggle_fullscreen, |a| a.toggle_fullscreen());
    cb!(on_video_area, |a, w, h| {
        let s = a.scale();
        let area = ((w * s) as u32, (h * s) as u32);
        a.main_area.set(area);
        // While picture-in-picture is open, frames are sized for it.
        if a.pip.borrow().is_none()
            && let Some(p) = a.player.as_ref()
        {
            p.set_area(area.0, area.1)
        }
    });
    cb!(on_toggle_pip, |a| a.toggle_pip());
    cb!(on_like, |a| a.rate(true));
    cb!(on_dislike, |a| a.rate(false));
    cb!(on_toggle_subscribe, |a| a.toggle_watch_subscribe());
    cb!(on_open_channel, |a| a.open_channel_of_watch());
    cb!(on_open_related, |a, i| if let Some(it) = a.related_item(i as usize) { a.open_item(it) });
    cb!(on_open_related_new_tab, |a, i| if let Some(it) = a.related_item(i as usize) { a.open_item_new_tab(it) });
    cb!(on_related_menu, |a, i, x, y| {
        let it = a.related_item(i as usize);
        a.show_menu(it, x, y)
    });
    cb!(on_set_autoplay, |_a, _v| {});
    cb!(on_show_player, |a| a.show_player());
    // Window
    cb!(on_toggle_maximize, |a| {
        use slint::winit_030::WinitWindowAccessor;
        let _ = a.ui().window().with_winit_window(|w| w.set_maximized(!w.is_maximized()));
    });
    cb!(on_drag_window, |a| {
        use slint::winit_030::WinitWindowAccessor;
        let _ = a.ui().window().with_winit_window(|w| w.drag_window());
    });
    // Accounts
    cb!(on_switch_account, |a, i| a.switch_account(i as usize));
    cb!(on_add_account, |a| a.add_account());
    cb!(on_remove_account, |a, i| a.remove_account(i as usize));
    cb!(on_save_client, |a| a.save_client());
    cb!(on_start_signin, |a| a.add_account());
    cb!(on_open_device_url, |a| open_url(&a.ui().get_device_url()));
    cb!(on_copy_code, |a| copy_to_clipboard(&a.ui().get_device_code()));
    cb!(on_cancel_signin, |a| {
        a.ctx.signin_cancel.lock().unwrap().store(true, Ordering::Relaxed);
        a.ui().set_signin_step(0);
    });

    cb!(on_set_ai_mode, |a, m| a.set_ai_mode(m));
    cb!(on_ai_refresh, |a| {
        a.ctx.ai.refresh_soon();
        a.ui().set_ai_status("Checking for an update…".into());
    });
    cb!(on_ai_settings_opened, |a| a.render_ai_status());
    cb!(on_open_ai_site, |_a| open_url("https://aisloplist.com"));
    app.ui().set_ai_mode(app.ctx.ai_mode() as i32);
    app.ctx.ai.set_enabled(app.ctx.ai_mode() > 0);
    {
        let ctx = app.ctx.clone();
        let weak = Arc::downgrade(&ctx);
        ctx.ai.start(
            || with_app(|app| app.refresh_ai()),
            move |channel_id, video_id| {
                let Some(ctx) = weak.upgrade() else { return Vec::new() };
                // Watch data is ~4x smaller than a channel page and lists the
                // handles of the related videos' channels too.
                let res = match video_id {
                    Some(v) => ctx.api.details(None, v).map(|d| d.handles),
                    None => ctx.api.browse(None, channel_id).map(|p| p.handles),
                };
                res.unwrap_or_else(|e| {
                    eprintln!("channel lookup {channel_id}: {e:#}");
                    Vec::new()
                })
            },
        );
    }

    app.render_accounts();
    app.refresh_account_info();
    app.render();
    // First run: offer sign-in (the user can skip and browse anonymously).
    if app.ctx.config.lock().unwrap().accounts.is_empty() {
        app.ui().set_signin_step(4);
    }

    // Keep resume positions fresh in case the app is killed.
    let saver = Timer::default();
    {
        let w = Rc::downgrade(&app);
        saver.start(slint::TimerMode::Repeated, Duration::from_secs(15), move || {
            if let Some(app) = w.upgrade() {
                app.save_session();
            }
        });
    }

    {
        let w = Rc::downgrade(&app);
        Timer::single_shot(Duration::from_millis(50), move || {
            let Some(app) = w.upgrade() else { return };
            #[cfg(target_os = "windows")]
            let hwnd = {
                use slint::winit_030::WinitWindowAccessor;
                use slint::winit_030::winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
                app.ui()
                    .window()
                    .with_winit_window(|w| match w.window_handle().map(|h| h.as_raw()) {
                        Ok(RawWindowHandle::Win32(h)) => Some(h.hwnd.get() as *mut std::ffi::c_void),
                        _ => None,
                    })
                    .flatten()
            };
            #[cfg(not(target_os = "windows"))]
            let hwnd = None;
            let m = media::Media::new(hwnd, |ev| with_app(move |app| app.on_media_event(ev)));
            *app.media.borrow_mut() = Some(m);
        });
    }

    ui.run()?;
    app.save_session();
    APP.with(|a| a.borrow_mut().take());
    Ok(())
}
