//! Video playback through libmpv, loaded at run time so the app still starts
//! (and can browse) when mpv isn't installed.
//!
//! Frames are drawn with mpv's software render API on a dedicated thread,
//! straight into a pixel buffer that the UI shows as an image. That keeps the
//! app on Slint's software renderer, like the rest of the UI: no GPU context
//! to share, and the window never draws more pixels than it shows.

use anyhow::{Context, Result, anyhow, bail};
use libloading::Library;
use std::ffi::{CStr, CString, c_char, c_double, c_int, c_void};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};

type Handle = *mut c_void;
type RenderCtx = *mut c_void;

#[repr(C)]
struct RenderParam {
    kind: c_int,
    data: *mut c_void,
}

#[repr(C)]
struct RawEvent {
    event_id: c_int,
    error: c_int,
    reply_userdata: u64,
    data: *mut c_void,
}

#[repr(C)]
struct RawProperty {
    name: *const c_char,
    format: c_int,
    data: *mut c_void,
}

#[repr(C)]
struct RawEndFile {
    reason: c_int,
    error: c_int,
}

const FORMAT_FLAG: c_int = 3;
const FORMAT_DOUBLE: c_int = 5;

const EV_SHUTDOWN: c_int = 1;
const EV_END_FILE: c_int = 7;
const EV_FILE_LOADED: c_int = 8;
const EV_VIDEO_RECONFIG: c_int = 17;
const EV_PROPERTY_CHANGE: c_int = 22;

const END_ERROR: c_int = 4;

const P_API_TYPE: c_int = 1;
const P_SW_SIZE: c_int = 17;
const P_SW_FORMAT: c_int = 18;
const P_SW_STRIDE: c_int = 19;
const P_SW_POINTER: c_int = 20;
const UPDATE_FRAME: u64 = 1;

/// The libmpv functions we use, resolved from the shared library.
struct Api {
    _lib: Library,
    create: unsafe extern "C" fn() -> Handle,
    initialize: unsafe extern "C" fn(Handle) -> c_int,
    terminate_destroy: unsafe extern "C" fn(Handle),
    set_option_string: unsafe extern "C" fn(Handle, *const c_char, *const c_char) -> c_int,
    set_property_string: unsafe extern "C" fn(Handle, *const c_char, *const c_char) -> c_int,
    get_property: unsafe extern "C" fn(Handle, *const c_char, c_int, *mut c_void) -> c_int,
    command: unsafe extern "C" fn(Handle, *const *const c_char) -> c_int,
    observe_property: unsafe extern "C" fn(Handle, u64, *const c_char, c_int) -> c_int,
    wait_event: unsafe extern "C" fn(Handle, c_double) -> *mut RawEvent,
    wakeup: unsafe extern "C" fn(Handle),
    error_string: unsafe extern "C" fn(c_int) -> *const c_char,
    render_create: unsafe extern "C" fn(*mut RenderCtx, Handle, *mut RenderParam) -> c_int,
    render_set_update_callback:
        unsafe extern "C" fn(RenderCtx, Option<unsafe extern "C" fn(*mut c_void)>, *mut c_void),
    render_update: unsafe extern "C" fn(RenderCtx) -> u64,
    render_render: unsafe extern "C" fn(RenderCtx, *mut RenderParam) -> c_int,
    render_free: unsafe extern "C" fn(RenderCtx),
}

/// Library names to try, most specific first. A copy next to the executable
/// (or in a macOS bundle's Frameworks folder) wins over a system install.
fn candidates() -> Vec<std::path::PathBuf> {
    let names: &[&str] = if cfg!(target_os = "macos") {
        &["libmpv.2.dylib", "libmpv.dylib"]
    } else if cfg!(windows) {
        &["libmpv-2.dll", "mpv-2.dll", "mpv-1.dll"]
    } else {
        &["libmpv.so.2", "libmpv.so.1", "libmpv.so"]
    };
    let mut dirs: Vec<std::path::PathBuf> = Vec::new();
    if let Some(exe_dir) = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.to_path_buf())) {
        dirs.push(exe_dir.join("../Frameworks"));
        dirs.push(exe_dir.clone());
    }
    if cfg!(target_os = "macos") {
        // GUI apps don't see Homebrew's paths.
        dirs.push("/opt/homebrew/lib".into());
        dirs.push("/usr/local/lib".into());
        dirs.push("/opt/local/lib".into());
    }
    let mut out = Vec::new();
    for d in &dirs {
        for n in names {
            out.push(d.join(n));
        }
    }
    // Finally let the system loader search its default paths.
    for n in names {
        out.push(n.into());
    }
    out
}

impl Api {
    fn load() -> Result<Self> {
        let mut last = None;
        for path in candidates() {
            if path.is_absolute() && !path.exists() {
                continue;
            }
            // SAFETY: loading libmpv runs only its own initialisers.
            match unsafe { Library::new(&path) } {
                Ok(lib) => return unsafe { Self::from_lib(lib) },
                Err(e) => last = Some(e),
            }
        }
        Err(match last {
            Some(e) => anyhow!("libmpv not found ({e})"),
            None => anyhow!("libmpv not found"),
        })
    }

    unsafe fn from_lib(lib: Library) -> Result<Self> {
        macro_rules! sym {
            ($name:literal) => {
                *unsafe { lib.get(concat!($name, "\0").as_bytes()) }.context(concat!("libmpv lacks ", $name))?
            };
        }
        Ok(Self {
            create: sym!("mpv_create"),
            initialize: sym!("mpv_initialize"),
            terminate_destroy: sym!("mpv_terminate_destroy"),
            set_option_string: sym!("mpv_set_option_string"),
            set_property_string: sym!("mpv_set_property_string"),
            get_property: sym!("mpv_get_property"),
            command: sym!("mpv_command"),
            observe_property: sym!("mpv_observe_property"),
            wait_event: sym!("mpv_wait_event"),
            wakeup: sym!("mpv_wakeup"),
            error_string: sym!("mpv_error_string"),
            render_create: sym!("mpv_render_context_create"),
            render_set_update_callback: sym!("mpv_render_context_set_update_callback"),
            render_update: sym!("mpv_render_context_update"),
            render_render: sym!("mpv_render_context_render"),
            render_free: sym!("mpv_render_context_free"),
            _lib: lib,
        })
    }

    fn err(&self, code: c_int) -> String {
        // SAFETY: mpv_error_string returns a static string for any code.
        unsafe { CStr::from_ptr((self.error_string)(code)) }
            .to_string_lossy()
            .into_owned()
    }
}

/// What the player reports back to the app (from its event thread).
#[derive(Debug, Clone)]
pub enum Event {
    Position(f64),
    Duration(f64),
    Paused(bool),
    Buffering(bool),
    /// The file is open and playing (or paused at its start position).
    Loaded,
    /// Playback reached the end.
    Ended,
    Error(String),
}

/// One rendered frame, ready to hand to the UI.
pub type Frame = slint::SharedPixelBuffer<slint::Rgba8Pixel>;

struct Shared {
    api: Api,
    handle: Handle,
    /// Size of the video area on screen, in physical pixels.
    area: (AtomicU32, AtomicU32),
    /// Native video size, once known.
    video: (AtomicU32, AtomicU32),
    /// Set by mpv's update callback; the render thread waits on it.
    wake: (Mutex<bool>, Condvar),
    quit: AtomicBool,
}

// SAFETY: libmpv's client API is thread-safe; the render context is only
// used on the render thread.
unsafe impl Send for Shared {}
unsafe impl Sync for Shared {}

pub struct Player {
    shared: Arc<Shared>,
    threads: Vec<std::thread::JoinHandle<()>>,
}

unsafe extern "C" fn on_update(ctx: *mut c_void) {
    // SAFETY: ctx is the Arc<Shared> pointer we registered; it outlives the
    // render context, which is freed before the Arc is dropped.
    let shared = unsafe { &*(ctx as *const Shared) };
    let (lock, cvar) = &shared.wake;
    *lock.lock().unwrap() = true;
    cvar.notify_one();
}

impl Player {
    /// Loads libmpv and starts the event and render threads. `on_event` and
    /// `on_frame` are called from those threads.
    pub fn new(
        on_event: impl Fn(Event) + Send + 'static,
        on_frame: impl Fn(Frame) + Send + 'static,
    ) -> Result<Self> {
        let api = Api::load()?;
        // mpv parses numbers with the C locale.
        #[cfg(unix)]
        unsafe {
            unsafe extern "C" {
                fn setlocale(category: c_int, locale: *const c_char) -> *mut c_char;
            }
            #[cfg(target_os = "macos")]
            const LC_NUMERIC: c_int = 4;
            #[cfg(not(target_os = "macos"))]
            const LC_NUMERIC: c_int = 1;
            setlocale(LC_NUMERIC, c"C".as_ptr());
        }
        // SAFETY: plain libmpv calls on a handle we own.
        let handle = unsafe { (api.create)() };
        if handle.is_null() {
            bail!("mpv_create failed");
        }
        let shared = Arc::new(Shared {
            api,
            handle,
            area: (AtomicU32::new(1280), AtomicU32::new(720)),
            video: (AtomicU32::new(0), AtomicU32::new(0)),
            wake: (Mutex::new(false), Condvar::new()),
            quit: AtomicBool::new(false),
        });
        for (k, v) in [
            ("vo", "libmpv"),
            ("hwdec", "auto-copy-safe"),
            ("ytdl", "no"),
            ("idle", "yes"),
            ("keep-open", "yes"),
            ("osc", "no"),
            ("input-default-bindings", "no"),
            ("input-vo-keyboard", "no"),
            ("terminal", "no"),
            ("cache", "yes"),
            ("demuxer-max-bytes", "150MiB"),
            ("demuxer-max-back-bytes", "50MiB"),
            ("audio-client-name", "Framebox"),
            ("title", "Framebox"),
        ] {
            shared.set_option(k, v);
        }
        // SAFETY: as above.
        let rc = unsafe { (shared.api.initialize)(handle) };
        if rc < 0 {
            let e = shared.api.err(rc);
            unsafe { (shared.api.terminate_destroy)(handle) };
            bail!("mpv_initialize: {e}");
        }
        for (id, name, fmt) in [
            (1, "time-pos", FORMAT_DOUBLE),
            (2, "duration", FORMAT_DOUBLE),
            (3, "pause", FORMAT_FLAG),
            (4, "paused-for-cache", FORMAT_FLAG),
            (5, "eof-reached", FORMAT_FLAG),
        ] {
            let n = CString::new(name).unwrap();
            unsafe { (shared.api.observe_property)(handle, id, n.as_ptr(), fmt) };
        }

        // Render context: must be created and used on one thread.
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<()>>();
        let render = {
            let shared = shared.clone();
            std::thread::Builder::new()
                .name("mpv-render".into())
                .spawn(move || render_loop(shared, ready_tx, on_frame))?
        };
        ready_rx
            .recv()
            .unwrap_or_else(|_| Err(anyhow!("render thread died")))?;
        let events = {
            let shared = shared.clone();
            std::thread::Builder::new()
                .name("mpv-events".into())
                .spawn(move || event_loop(shared, on_event))?
        };
        Ok(Self {
            shared,
            threads: vec![render, events],
        })
    }

    /// Opens a video. `audio` is a separate audio stream (DASH), if any.
    pub fn load(&self, video: &str, audio: Option<&str>, start: f64, paused: bool) {
        self.shared.video.0.store(0, Ordering::Relaxed);
        self.shared.video.1.store(0, Ordering::Relaxed);
        self.shared.set_property("start", &format!("{:.3}", start.max(0.0)));
        self.shared.set_property("pause", if paused { "yes" } else { "no" });
        let url = match audio {
            Some(a) if a != video => edl(&[video, a]),
            _ => video.to_string(),
        };
        self.shared.command(&["loadfile", &url, "replace"]);
    }

    pub fn stop(&self) {
        self.shared.command(&["stop"]);
    }

    pub fn set_paused(&self, paused: bool) {
        self.shared.set_property("pause", if paused { "yes" } else { "no" });
    }

    pub fn seek(&self, secs: f64) {
        self.shared.command(&["seek", &format!("{:.3}", secs.max(0.0)), "absolute"]);
    }

    pub fn seek_relative(&self, secs: f64) {
        self.shared.command(&["seek", &format!("{secs:.3}"), "relative"]);
    }

    /// 0.0..=1.0
    pub fn set_volume(&self, v: f32) {
        self.shared
            .set_property("volume", &format!("{:.1}", (v.clamp(0.0, 1.0) * 100.0)));
    }

    pub fn set_speed(&self, speed: f64) {
        self.shared.set_property("speed", &format!("{speed:.2}"));
    }

    pub fn position(&self) -> Option<f64> {
        self.shared.get_double("time-pos")
    }

    /// Tells the renderer how big the video area is on screen (physical px).
    pub fn set_area(&self, w: u32, h: u32) {
        let old = (
            self.shared.area.0.swap(w.max(16), Ordering::Relaxed),
            self.shared.area.1.swap(h.max(16), Ordering::Relaxed),
        );
        if old != (w.max(16), h.max(16)) {
            self.shared.redraw();
        }
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.shared.quit.store(true, Ordering::Relaxed);
        self.shared.redraw();
        // The render thread frees its context; only then may mpv go away.
        if !self.threads.is_empty() {
            let _ = self.threads.remove(0).join();
        }
        unsafe { (self.shared.api.wakeup)(self.shared.handle) };
        self.shared.command(&["quit"]);
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
        unsafe { (self.shared.api.terminate_destroy)(self.shared.handle) };
    }
}

impl Shared {
    fn set_option(&self, k: &str, v: &str) {
        let (k, v) = (CString::new(k).unwrap(), CString::new(v).unwrap_or_default());
        let rc = unsafe { (self.api.set_option_string)(self.handle, k.as_ptr(), v.as_ptr()) };
        if rc < 0 {
            eprintln!("mpv option {k:?}: {}", self.api.err(rc));
        }
    }

    fn set_property(&self, k: &str, v: &str) {
        let (k, v) = (CString::new(k).unwrap(), CString::new(v).unwrap_or_default());
        let rc = unsafe { (self.api.set_property_string)(self.handle, k.as_ptr(), v.as_ptr()) };
        if rc < 0 {
            eprintln!("mpv property {k:?}: {}", self.api.err(rc));
        }
    }

    fn get_double(&self, k: &str) -> Option<f64> {
        let k = CString::new(k).unwrap();
        let mut v: c_double = 0.0;
        let rc = unsafe {
            (self.api.get_property)(self.handle, k.as_ptr(), FORMAT_DOUBLE, &mut v as *mut _ as *mut c_void)
        };
        (rc >= 0).then_some(v)
    }

    fn command(&self, args: &[&str]) {
        let owned: Vec<CString> = args.iter().map(|a| CString::new(*a).unwrap_or_default()).collect();
        let mut ptrs: Vec<*const c_char> = owned.iter().map(|c| c.as_ptr()).collect();
        ptrs.push(std::ptr::null());
        let rc = unsafe { (self.api.command)(self.handle, ptrs.as_ptr()) };
        if rc < 0 {
            eprintln!("mpv command {}: {}", args[0], self.api.err(rc));
        }
    }

    fn redraw(&self) {
        let (lock, cvar) = &self.wake;
        *lock.lock().unwrap() = true;
        cvar.notify_one();
    }

    /// Output size: the native video size fitted into the on-screen area
    /// (never upscaled; the UI scales the image up if it must), with the
    /// width rounded to 16 px so rows stay aligned for mpv's fast paths.
    fn target_size(&self) -> Option<(u32, u32)> {
        let (vw, vh) = (self.video.0.load(Ordering::Relaxed), self.video.1.load(Ordering::Relaxed));
        if vw == 0 || vh == 0 {
            return None;
        }
        let (aw, ah) = (self.area.0.load(Ordering::Relaxed), self.area.1.load(Ordering::Relaxed));
        let scale = (aw as f64 / vw as f64).min(ah as f64 / vh as f64).min(1.0);
        let w = ((vw as f64 * scale) as u32).max(16) / 16 * 16;
        let h = ((w as f64 * vh as f64 / vw as f64).round() as u32).max(8);
        Some((w, h))
    }
}

/// mpv "EDL" URL that plays several streams (video + audio) as one file.
fn edl(urls: &[&str]) -> String {
    let parts: Vec<String> = urls
        .iter()
        .map(|u| format!("!no_clip;!no_chapters;%{}%{}", u.len(), u))
        .collect();
    format!("edl://{}", parts.join(";!new_stream;"))
}

fn render_loop(shared: Arc<Shared>, ready: std::sync::mpsc::Sender<Result<()>>, on_frame: impl Fn(Frame)) {
    let api_type = c"sw";
    let mut params = [
        RenderParam { kind: P_API_TYPE, data: api_type.as_ptr() as *mut c_void },
        RenderParam { kind: 0, data: std::ptr::null_mut() },
    ];
    let mut ctx: RenderCtx = std::ptr::null_mut();
    let rc = unsafe { (shared.api.render_create)(&mut ctx, shared.handle, params.as_mut_ptr()) };
    if rc < 0 {
        let _ = ready.send(Err(anyhow!("mpv render context: {}", shared.api.err(rc))));
        return;
    }
    unsafe {
        (shared.api.render_set_update_callback)(ctx, Some(on_update), Arc::as_ptr(&shared) as *mut c_void)
    };
    let _ = ready.send(Ok(()));
    let format = c"rgb0";
    let mut last_size = (0, 0);
    loop {
        {
            let (lock, cvar) = &shared.wake;
            let mut woke = lock.lock().unwrap();
            while !*woke {
                woke = cvar.wait(woke).unwrap();
            }
            *woke = false;
        }
        if shared.quit.load(Ordering::Relaxed) {
            break;
        }
        let flags = unsafe { (shared.api.render_update)(ctx) };
        let Some((w, h)) = shared.target_size() else { continue };
        // Redraw on a new frame, or when the area was resized while paused.
        if flags & UPDATE_FRAME == 0 && (w, h) == last_size {
            continue;
        }
        last_size = (w, h);
        let mut buf = Frame::new(w, h);
        let mut size = [w as c_int, h as c_int];
        let mut stride: usize = w as usize * 4;
        let bytes = buf.make_mut_bytes();
        let mut params = [
            RenderParam { kind: P_SW_SIZE, data: size.as_mut_ptr() as *mut c_void },
            RenderParam { kind: P_SW_FORMAT, data: format.as_ptr() as *mut c_void },
            RenderParam { kind: P_SW_STRIDE, data: &mut stride as *mut usize as *mut c_void },
            RenderParam { kind: P_SW_POINTER, data: bytes.as_mut_ptr() as *mut c_void },
            RenderParam { kind: 0, data: std::ptr::null_mut() },
        ];
        let rc = unsafe { (shared.api.render_render)(ctx, params.as_mut_ptr()) };
        if rc < 0 {
            eprintln!("mpv render: {}", shared.api.err(rc));
            continue;
        }
        // "rgb0" leaves the 4th byte undefined; make every pixel opaque.
        for px in bytes.chunks_exact_mut(4) {
            px[3] = 255;
        }
        on_frame(buf);
    }
    unsafe { (shared.api.render_free)(ctx) };
}

fn event_loop(shared: Arc<Shared>, on_event: impl Fn(Event)) {
    // time-pos changes every frame; the UI only needs a few updates a second.
    let mut last_pos = f64::NAN;
    loop {
        let ev = unsafe { &*(shared.api.wait_event)(shared.handle, -1.0) };
        match ev.event_id {
            EV_SHUTDOWN => break,
            EV_FILE_LOADED => on_event(Event::Loaded),
            EV_VIDEO_RECONFIG => {
                let w = shared.get_double("dwidth").unwrap_or(0.0) as u32;
                let h = shared.get_double("dheight").unwrap_or(0.0) as u32;
                shared.video.0.store(w, Ordering::Relaxed);
                shared.video.1.store(h, Ordering::Relaxed);
                shared.redraw();
            }
            EV_END_FILE if !ev.data.is_null() => {
                let end = unsafe { &*(ev.data as *const RawEndFile) };
                if end.reason == END_ERROR {
                    on_event(Event::Error(shared.api.err(end.error)));
                }
            }
            EV_PROPERTY_CHANGE if !ev.data.is_null() => {
                let p = unsafe { &*(ev.data as *const RawProperty) };
                if p.data.is_null() {
                    continue;
                }
                match (ev.reply_userdata, p.format) {
                    (1, FORMAT_DOUBLE) => {
                        let pos = unsafe { *(p.data as *const f64) };
                        if last_pos.is_nan() || (pos - last_pos).abs() >= 0.25 {
                            last_pos = pos;
                            on_event(Event::Position(pos));
                        }
                    }
                    (2, FORMAT_DOUBLE) => on_event(Event::Duration(unsafe { *(p.data as *const f64) })),
                    (3, FORMAT_FLAG) => on_event(Event::Paused(unsafe { *(p.data as *const c_int) } != 0)),
                    (4, FORMAT_FLAG) => on_event(Event::Buffering(unsafe { *(p.data as *const c_int) } != 0)),
                    (5, FORMAT_FLAG) if unsafe { *(p.data as *const c_int) } != 0 => on_event(Event::Ended),
                    _ => {}
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn edl_prefixes_lengths() {
        assert_eq!(
            super::edl(&["http://a/v;x", "http://b/a"]),
            "edl://!no_clip;!no_chapters;%12%http://a/v;x;!new_stream;!no_clip;!no_chapters;%10%http://b/a"
        );
    }
}
