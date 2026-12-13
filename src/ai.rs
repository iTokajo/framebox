//! AI-generated content detection, without any machine learning:
//!
//! 1. The AiSList community lists (https://aisloplist.com, CC BY-NC 4.0):
//!    a block list of channels that post AI-generated videos and a watch list
//!    of likely ones. Both are fetched from GitHub and refreshed every hour.
//!    Entries are channel handles, so channel ids are mapped to handles from
//!    what the API returns, and unknown ones are looked up in the background.
//! 2. YouTube's own "Made with AI" disclosure on the watch page.
//! 3. Simple signals: AI tool names and tags in titles and descriptions, and
//!    channels that upload many videos a day.
//!
//! Only the block list and YouTube's label say "AI-generated"; everything
//! else says "possibly" and is never hidden, because those signals also hit
//! real people.

use crate::innertube::{Details, Item, Kind, Page};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const BLOCK_URL: &str = "https://raw.githubusercontent.com/Override92/AiSList/main/AiSList/aislist_blocklist.txt";
const WARN_URL: &str = "https://raw.githubusercontent.com/Override92/AiSList/main/AiSList/aislist_warnlist.txt";
const REFRESH: Duration = Duration::from_secs(3600);
/// Unknown channels looked up per page, and in the queue at most.
const LOOKUPS_PER_PAGE: usize = 10;
const MAX_QUEUE: usize = 40;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    #[default]
    None = 0,
    /// A hint: shown as a badge, never hidden.
    Possible = 1,
    /// On the block list or labelled by YouTube.
    Ai = 2,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Verdict {
    pub level: Level,
    pub reason: String,
}

impl Verdict {
    fn new(level: Level, reason: impl Into<String>) -> Self {
        Self { level, reason: reason.into() }
    }
}

#[derive(Default, Serialize, Deserialize)]
struct Meta {
    block_etag: Option<String>,
    warn_etag: Option<String>,
    /// Unix time of the last successful check.
    checked: u64,
}

#[derive(Default)]
struct Lists {
    block: HashSet<String>,
    warn: HashSet<String>,
    checked: u64,
    error: Option<String>,
}

#[derive(Default, Serialize, Deserialize)]
struct Known {
    /// Channel id → handle (lowercase, no "@"); "" when it has none or the
    /// lookup failed.
    handles: HashMap<String, String>,
    /// Channels with at least one video YouTube labels as made with AI.
    labelled: HashSet<String>,
}

/// A channel to look up: its id and, when known, one of its videos (the
/// watch data is much smaller than the channel page).
type Lookup = (String, Option<String>);
type ResolveFn = dyn Fn(&str, Option<&str>) -> Vec<(String, String)> + Send + Sync;

pub struct Detector {
    agent: ureq::Agent,
    dir: PathBuf,
    lists: RwLock<Lists>,
    known: Mutex<Known>,
    /// Channels flagged this session (upload cadence).
    session: Mutex<HashMap<String, String>>,
    queue: Mutex<VecDeque<Lookup>>,
    queued: Mutex<HashSet<String>>,
    wake: Condvar,
    refresh_now: (Mutex<bool>, Condvar),
    /// Off when the user chose "do nothing": no downloads, no lookups.
    enabled: AtomicBool,
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// One list file: `!` starts a comment; entries are "@handle", "UC…" ids or
/// channel URLs. Stored lowercase without the "@".
fn parse_list(text: &str) -> HashSet<String> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('!') && !l.starts_with('#'))
        .map(|l| {
            let l = l.rsplit('/').find(|p| !p.is_empty()).unwrap_or(l);
            l.trim_start_matches('@').to_lowercase()
        })
        .filter(|l| !l.is_empty())
        .collect()
}

impl Detector {
    pub fn new(agent: ureq::Agent, dir: PathBuf) -> Arc<Self> {
        let read = |name: &str| std::fs::read_to_string(dir.join(name)).unwrap_or_default();
        let meta: Meta = serde_json::from_str(&read("meta.json")).unwrap_or_default();
        let known: Known = serde_json::from_str(&read("channels.json")).unwrap_or_default();
        let lists = Lists {
            block: parse_list(&read("blocklist.txt")),
            warn: parse_list(&read("warnlist.txt")),
            checked: meta.checked,
            error: None,
        };
        Arc::new(Self {
            agent,
            dir,
            lists: RwLock::new(lists),
            known: Mutex::new(known),
            session: Mutex::default(),
            queue: Mutex::default(),
            queued: Mutex::default(),
            wake: Condvar::new(),
            refresh_now: (Mutex::new(false), Condvar::new()),
            enabled: AtomicBool::new(true),
        })
    }

    /// Starts the hourly list refresh and the channel lookup worker.
    /// `changed` runs (on a worker thread) whenever verdicts may differ.
    pub fn start(
        self: &Arc<Self>,
        changed: impl Fn() + Send + Sync + 'static,
        resolve: impl Fn(&str, Option<&str>) -> Vec<(String, String)> + Send + Sync + 'static,
    ) {
        let changed: Arc<dyn Fn() + Send + Sync> = Arc::new(changed);
        {
            let me = self.clone();
            let changed = changed.clone();
            std::thread::spawn(move || me.refresh_loop(&*changed));
        }
        let me = self.clone();
        let resolve: Box<ResolveFn> = Box::new(resolve);
        std::thread::spawn(move || me.lookup_loop(&*resolve, &*changed));
    }

    fn refresh_loop(&self, changed: &(dyn Fn() + Send + Sync)) {
        loop {
            let due = self.lists.read().unwrap().checked + REFRESH.as_secs();
            let wait = due.saturating_sub(now());
            if wait > 0 {
                let (lock, cv) = &self.refresh_now;
                let flag = lock.lock().unwrap();
                let (mut flag, _) = cv
                    .wait_timeout_while(flag, Duration::from_secs(wait), |f| !*f)
                    .unwrap();
                *flag = false;
            }
            if !self.enabled.load(Ordering::Relaxed) {
                let (lock, cv) = &self.refresh_now;
                let flag = lock.lock().unwrap();
                let mut flag = cv.wait_while(flag, |f| !*f).unwrap();
                *flag = false;
                continue;
            }
            let res = self.refresh();
            let mut l = self.lists.write().unwrap();
            match res {
                Ok(_) => {
                    l.error = None;
                }
                Err(e) => {
                    eprintln!("AI list update: {e:#}");
                    l.error = Some(format!("{e:#}"));
                    // Try again in ten minutes rather than an hour.
                    l.checked = now().saturating_sub(REFRESH.as_secs() - 600);
                }
            }
            drop(l);
            changed();
        }
    }

    pub fn set_enabled(&self, on: bool) {
        if self.enabled.swap(on, Ordering::Relaxed) != on && on {
            self.refresh_soon();
        }
    }

    /// Asks the refresh thread to check the lists now.
    pub fn refresh_soon(&self) {
        let (lock, cv) = &self.refresh_now;
        *lock.lock().unwrap() = true;
        cv.notify_all();
    }

    /// Downloads whichever list changed (conditional requests via ETag).
    fn refresh(&self) -> anyhow::Result<bool> {
        let _ = std::fs::create_dir_all(&self.dir);
        let meta_path = self.dir.join("meta.json");
        let mut meta: Meta = std::fs::read_to_string(&meta_path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        let have = |f: &str| self.dir.join(f).exists();
        let block = self.fetch(BLOCK_URL, if have("blocklist.txt") { meta.block_etag.as_deref() } else { None })?;
        let warn = self.fetch(WARN_URL, if have("warnlist.txt") { meta.warn_etag.as_deref() } else { None })?;
        let mut updated = false;
        let mut l = self.lists.write().unwrap();
        if let Some((text, etag)) = block {
            let set = parse_list(&text);
            anyhow::ensure!(set.len() > 100, "the block list looks truncated");
            std::fs::write(self.dir.join("blocklist.txt"), &text)?;
            meta.block_etag = etag;
            l.block = set;
            updated = true;
        }
        if let Some((text, etag)) = warn {
            std::fs::write(self.dir.join("warnlist.txt"), &text)?;
            meta.warn_etag = etag;
            l.warn = parse_list(&text);
            updated = true;
        }
        meta.checked = now();
        l.checked = meta.checked;
        drop(l);
        std::fs::write(meta_path, serde_json::to_string(&meta)?)?;
        Ok(updated)
    }

    /// `None` when unchanged since `etag`.
    fn fetch(&self, url: &str, etag: Option<&str>) -> anyhow::Result<Option<(String, Option<String>)>> {
        let mut req = self.agent.get(url);
        if let Some(e) = etag {
            req = req.header("If-None-Match", e);
        }
        let mut resp = req.call()?;
        if resp.status() == 304 {
            return Ok(None);
        }
        let etag = resp.headers().get("etag").and_then(|v| v.to_str().ok()).map(str::to_string);
        let text = resp.body_mut().with_config().limit(64 << 20).read_to_string()?;
        Ok(Some((text, etag)))
    }

    /// (block list size, watch list size, last check, last error).
    pub fn status(&self) -> (usize, usize, u64, Option<String>) {
        let l = self.lists.read().unwrap();
        (l.block.len(), l.warn.len(), l.checked, l.error.clone())
    }

    // ------------------------------------------------------------ channels

    /// Remembers channel handles seen in API responses. True if any is new.
    pub fn learn(&self, pairs: &[(String, String)]) -> bool {
        if pairs.is_empty() {
            return false;
        }
        let mut k = self.known.lock().unwrap();
        let mut new = false;
        for (id, h) in pairs {
            let h = h.to_lowercase();
            if k.handles.get(id) != Some(&h) {
                k.handles.insert(id.clone(), h);
                new = true;
            }
        }
        new
    }

    pub fn mark_labelled(&self, channel_id: &str) -> bool {
        !channel_id.is_empty() && self.known.lock().unwrap().labelled.insert(channel_id.to_string())
    }

    pub fn save(&self) {
        let json = serde_json::to_string(&*self.known.lock().unwrap());
        if let Ok(json) = json {
            let _ = std::fs::create_dir_all(&self.dir);
            let tmp = self.dir.join("channels.json.tmp");
            if std::fs::write(&tmp, json).is_ok() {
                let _ = std::fs::rename(tmp, self.dir.join("channels.json"));
            }
        }
    }

    fn handle_of(&self, channel_id: &str, handle: &str) -> Option<String> {
        if !handle.is_empty() {
            return Some(handle.to_lowercase());
        }
        self.known.lock().unwrap().handles.get(channel_id).cloned()
    }

    /// Queues lookups for channels whose handle is unknown.
    pub fn want_handles<'a>(&self, items: impl IntoIterator<Item = &'a Item>) {
        let known = self.known.lock().unwrap();
        let mut queued = self.queued.lock().unwrap();
        let mut q = self.queue.lock().unwrap();
        let mut added = 0;
        for it in items {
            if added >= LOOKUPS_PER_PAGE || q.len() >= MAX_QUEUE {
                break;
            }
            let id = &it.channel_id;
            if !id.starts_with("UC") || !it.handle.is_empty() || known.handles.contains_key(id) || queued.contains(id) {
                continue;
            }
            let video = match &it.kind {
                Kind::Video { video_id } => Some(video_id.clone()),
                _ => None,
            };
            queued.insert(id.clone());
            q.push_back((id.clone(), video));
            added += 1;
        }
        if added > 0 {
            self.wake.notify_all();
        }
    }

    fn lookup_loop(&self, resolve: &ResolveFn, changed: &(dyn Fn() + Send + Sync)) {
        loop {
            let (id, video) = {
                let mut q = self.queue.lock().unwrap();
                while q.is_empty() {
                    q = self.wake.wait(q).unwrap();
                }
                q.pop_front().unwrap()
            };
            let pairs = resolve(&id, video.as_deref());
            let mut new = self.learn(&pairs);
            {
                let mut k = self.known.lock().unwrap();
                if !k.handles.contains_key(&id) {
                    // No handle: don't ask again.
                    k.handles.insert(id.clone(), String::new());
                }
            }
            // Others queued may have been answered by this response.
            {
                let k = self.known.lock().unwrap();
                let mut q = self.queue.lock().unwrap();
                q.retain(|(c, _)| !k.handles.contains_key(c));
            }
            self.queued.lock().unwrap().remove(&id);
            let empty = self.queue.lock().unwrap().is_empty();
            new |= empty;
            if empty {
                self.save();
            }
            if new {
                changed();
            }
            // Be gentle with the API.
            std::thread::sleep(Duration::from_millis(400));
        }
    }

    // ------------------------------------------------------------ verdicts

    fn channel_verdict(&self, channel_id: &str, handle: &str) -> Verdict {
        let handle = self.handle_of(channel_id, handle).unwrap_or_default();
        let id = channel_id.to_lowercase();
        {
            let l = self.lists.read().unwrap();
            let on = |set: &HashSet<String>| (!handle.is_empty() && set.contains(&handle)) || (!id.is_empty() && set.contains(&id));
            if on(&l.block) {
                return Verdict::new(Level::Ai, "Channel is on the AiSList community block list");
            }
            if on(&l.warn) {
                return Verdict::new(Level::Possible, "Channel is on the AiSList community watch list");
            }
        }
        if self.known.lock().unwrap().labelled.contains(channel_id) {
            return Verdict::new(Level::Possible, "Channel has videos YouTube labels \"Made with AI\"");
        }
        if let Some(r) = self.session.lock().unwrap().get(channel_id) {
            return Verdict::new(Level::Possible, r.clone());
        }
        Verdict::default()
    }

    /// For a card or list row.
    pub fn item(&self, it: &Item) -> Verdict {
        let v = self.channel_verdict(&it.channel_id, &it.handle);
        if v.level > Level::None {
            return v;
        }
        if let Some(k) = ai_keyword(&it.title) {
            return Verdict::new(Level::Possible, format!("Title mentions \"{k}\""));
        }
        Verdict::default()
    }

    /// For the watch page.
    pub fn watch(&self, d: &Details) -> Verdict {
        let handle = d
            .handles
            .iter()
            .find(|(id, _)| *id == d.channel_id)
            .map(|(_, h)| h.as_str())
            .unwrap_or_default();
        if let Some(label) = &d.ai_label {
            return Verdict::new(Level::Ai, format!("YouTube label: {label}"));
        }
        let v = self.channel_verdict(&d.channel_id, handle);
        if v.level > Level::None {
            return v;
        }
        if let Some(k) = ai_keyword(&d.title) {
            return Verdict::new(Level::Possible, format!("Title mentions \"{k}\""));
        }
        if let Some(k) = ai_keyword(&d.description) {
            return Verdict::new(Level::Possible, format!("Description mentions \"{k}\""));
        }
        Verdict::default()
    }

    /// For a channel page header; also looks at its upload cadence.
    pub fn channel_page(&self, page: &Page) -> Verdict {
        let Some(ch) = &page.channel else { return Verdict::default() };
        let recent = page
            .sections
            .iter()
            .flat_map(|s| &s.items)
            .filter(|i| i.video_id().is_some() && age_hours(&i.meta).is_some_and(|h| h <= 24.0))
            .count();
        if recent >= CADENCE_PER_DAY {
            self.session
                .lock()
                .unwrap()
                .insert(ch.id.clone(), format!("Channel uploaded {recent} videos in the last day"));
        }
        self.channel_verdict(&ch.id, &ch.handle)
    }
}

/// Uploads in one day that look like a content farm rather than a person.
const CADENCE_PER_DAY: usize = 8;

/// Phrases that name AI generation or AI video, image and music tools.
/// Matched on whole words, so "audio" never matches "udio".
const PHRASES: &[&str] = &[
    "ai generated",
    "generated by ai",
    "generated with ai",
    "made with ai",
    "made by ai",
    "created with ai",
    "created by ai",
    "100 ai",
    "fully ai",
    "ai cover",
    "ai song",
    "ai music",
    "ai animation",
    "ai animated",
    "ai movie",
    "ai film",
    "ai short film",
    "ai art",
    "ai story",
    "ai stories",
    "sora 2",
    "sora ai",
    "veo 3",
    "veo3",
    "google veo",
    "kling ai",
    "hailuo ai",
    "suno ai",
    "udio ai",
    "midjourney",
    "#aiart",
    "#aigenerated",
    "#aivideo",
    "#aimusic",
    "#aianimation",
    "#aicover",
    "#aiartwork",
    "#sora",
    "#sora2",
    "#veo3",
    "#veo",
    "#midjourney",
    "#suno",
    "#kling",
];

/// The first AI phrase in `text`, if any.
pub fn ai_keyword(text: &str) -> Option<&'static str> {
    let mut norm = String::with_capacity(text.len() + 2);
    norm.push(' ');
    for c in text.to_lowercase().chars() {
        if c.is_alphanumeric() || c == '#' {
            norm.push(c);
        } else if !norm.ends_with(' ') {
            norm.push(' ');
        }
    }
    norm.push(' ');
    PHRASES.iter().copied().find(|p| norm.contains(&format!(" {p} ")))
}

/// Age in hours from metadata such as "1.2K views • 5 hours ago" or "3h ago".
pub fn age_hours(meta: &str) -> Option<f64> {
    let lower = meta.to_lowercase();
    let part = lower.split('•').map(str::trim).find(|p| p.ends_with(" ago"))?;
    let words: Vec<&str> = part.trim_end_matches(" ago").split_whitespace().collect();
    let (num, unit) = match words.as_slice() {
        [.., n, u] if n.parse::<f64>().is_ok() => (n.parse::<f64>().ok()?, u.to_string()),
        [.., compact] => {
            let split = compact.find(|c: char| !c.is_ascii_digit())?;
            (compact[..split].parse().ok()?, compact[split..].to_string())
        }
        _ => return None,
    };
    let unit = unit.trim_end_matches('s');
    let hours = match unit {
        "second" | "sec" => 0.0,
        "minute" | "min" | "m" => 1.0 / 60.0,
        "hour" | "hr" | "h" => 1.0,
        "day" | "d" => 24.0,
        "week" | "wk" | "w" => 168.0,
        "month" | "mo" => 720.0,
        "year" | "yr" | "y" => 8760.0,
        _ => return None,
    };
    Some(num * hours)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_lists() {
        let set = parse_list("! Title: AiSList\n! comment\n\n@SomeChannel\nUCabcDEF\nhttps://www.youtube.com/@Other\n");
        assert!(set.contains("somechannel"));
        assert!(set.contains("ucabcdef"));
        assert!(set.contains("other"));
        assert_eq!(set.len(), 3);
    }

    #[test]
    fn keywords_match_whole_words() {
        assert_eq!(ai_keyword("Cats in space | AI-generated short"), Some("ai generated"));
        assert_eq!(ai_keyword("Prompt theory #Veo3"), Some("#veo3"));
        assert_eq!(ai_keyword("Studio audio tips for podcasts"), None);
        assert_eq!(ai_keyword("Kingdom Hearts: Sora's story"), None);
        assert_eq!(ai_keyword("Rust Programming Full Course"), None);
    }

    #[test]
    fn ages() {
        assert_eq!(age_hours("1.2K views • 5 hours ago"), Some(5.0));
        assert_eq!(age_hours("738K views • 2y ago"), Some(2.0 * 8760.0));
        assert_eq!(age_hours("Streamed 30 minutes ago"), Some(0.5));
        assert_eq!(age_hours("3h ago"), Some(3.0));
        assert_eq!(age_hours("110K views"), None);
    }

    fn item(channel_id: &str, handle: &str, title: &str) -> Item {
        Item {
            kind: Kind::Video { video_id: "abcdefghijk".into() },
            title: title.into(),
            channel: String::new(),
            channel_id: channel_id.into(),
            handle: handle.into(),
            meta: String::new(),
            duration: String::new(),
            thumb: String::new(),
            live: false,
            is_channel: false,
        }
    }

    #[test]
    fn verdicts() {
        let dir = std::env::temp_dir().join(format!("framebox-ai-test-{}", std::process::id()));
        let d = Detector::new(ureq::Agent::new_with_defaults(), dir.clone());
        {
            let mut l = d.lists.write().unwrap();
            l.block = parse_list("@SlopFactory\n");
            l.warn = parse_list("@maybeslop\n");
        }
        assert_eq!(d.item(&item("UC1", "slopfactory", "x")).level, Level::Ai);
        // Handle learned from another response.
        assert_eq!(d.item(&item("UC2", "", "x")).level, Level::None);
        d.learn(&[("UC2".into(), "MaybeSlop".into())]);
        assert_eq!(d.item(&item("UC2", "", "x")).level, Level::Possible);
        assert_eq!(d.item(&item("UC3", "", "My Sora 2 movie")).level, Level::Possible);
        d.mark_labelled("UC4");
        assert_eq!(d.item(&item("UC4", "", "x")).level, Level::Possible);
        let _ = std::fs::remove_dir_all(dir);
    }
}
