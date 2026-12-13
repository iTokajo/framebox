//! Minimal YouTube InnerTube client, using the TV app's API (TVHTML5).
//!
//! Google only accepts tokens from third-party OAuth clients through the TV
//! client, so everything personal (home feed, subscriptions, history,
//! playlists, likes) goes through it, and anonymous requests use it too so
//! there is one response format to understand.
//!
//! Responses are large and deeply nested; instead of modelling them we walk
//! the JSON and pick out the few renderers that carry videos, channels and
//! playlists. Shorts are skipped everywhere: they never become items.

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::time::{SystemTime, UNIX_EPOCH};

const BASE: &str = "https://www.youtube.com/youtubei/v1/";
const TV_UA: &str = "Mozilla/5.0 (ChromiumStylePlatform) Cobalt/Version";

pub const HOME: &str = "default";
pub const SUBSCRIPTIONS: &str = "FEsubscriptions";
pub const HISTORY: &str = "FEhistory";
pub const LIBRARY: &str = "FElibrary";
pub const WATCH_LATER: &str = "VLWL";
pub const LIKED: &str = "VLLL";

#[derive(Clone, Debug, PartialEq)]
pub enum Kind {
    Video { video_id: String },
    /// A page: channel ("UC…"), playlist ("VL…"), or "browseId?params".
    Browse { browse_id: String },
}

#[derive(Clone, Debug)]
pub struct Item {
    pub kind: Kind,
    pub title: String,
    /// Channel name.
    pub channel: String,
    /// Channel page ("UC…") when known.
    pub channel_id: String,
    /// Channel handle without the "@", when the response carries it.
    pub handle: String,
    /// Views, age and similar, joined with " • ".
    pub meta: String,
    pub duration: String,
    pub thumb: String,
    pub live: bool,
    /// A channel (shown with a round avatar).
    pub is_channel: bool,
}

impl Item {
    pub fn video_id(&self) -> Option<&str> {
        match &self.kind {
            Kind::Video { video_id } => Some(video_id),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Section {
    pub title: String,
    pub items: Vec<Item>,
    /// "Show all" target ("browseId" or "browseId?params").
    pub more: Option<String>,
}

/// One loaded page: its sections and the token for the next part, if any.
#[derive(Clone, Debug, Default)]
pub struct Page {
    pub title: String,
    pub sections: Vec<Section>,
    pub continuation: Option<String>,
    /// Channel pages: the channel and whether the account is subscribed.
    pub channel: Option<ChannelHeader>,
    /// Every (channel id, handle) pair seen in the response.
    pub handles: Vec<(String, String)>,
}

#[derive(Clone, Debug, Default)]
pub struct ChannelHeader {
    pub id: String,
    pub name: String,
    pub byline: String,
    pub avatar: String,
    pub subscribed: Option<bool>,
    pub handle: String,
}

/// Everything the watch page shows besides the video itself.
#[derive(Clone, Debug, Default)]
pub struct Details {
    pub title: String,
    pub channel: String,
    pub channel_id: String,
    pub channel_thumb: String,
    pub subscribers: String,
    pub views: String,
    pub published: String,
    pub description: String,
    /// "LIKE", "DISLIKE" or "INDIFFERENT".
    pub like_status: String,
    pub likes: String,
    /// `None` when not signed in.
    pub subscribed: Option<bool>,
    pub related: Vec<Item>,
    /// YouTube's own disclosure ("Made with AI: Sounds or visuals were
    /// altered or fully generated."), when the uploader set it.
    pub ai_label: Option<String>,
    /// Every (channel id, handle) pair seen in the response.
    pub handles: Vec<(String, String)>,
}

#[derive(Clone, Debug, Default)]
pub struct AccountInfo {
    pub name: String,
    pub handle: String,
    pub photo: String,
}

pub struct Client {
    agent: ureq::Agent,
    hl: String,
}

fn client_version() -> String {
    // Same scheme the TV app uses: 7.YYYYMMDD.19.00 (a few days back so we
    // never claim a version from the future).
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
        .saturating_sub(3 * 86_400);
    let (y, m, d) = civil_from_days((secs / 86_400) as i64);
    format!("7.{y:04}{m:02}{d:02}.19.00")
}

/// Howard Hinnant's days → civil date.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

impl Client {
    pub fn new(agent: ureq::Agent) -> Self {
        Self { agent, hl: "en".into() }
    }

    fn post(&self, endpoint: &str, token: Option<&str>, mut body: Value) -> Result<Value> {
        body["context"] = json!({
            "client": { "clientName": "TVHTML5", "clientVersion": client_version(), "hl": self.hl },
            "user": {},
        });
        let mut req = self
            .agent
            .post(format!("{BASE}{endpoint}?prettyPrint=false"))
            .header("Content-Type", "application/json")
            .header("Origin", "https://www.youtube.com")
            .header("User-Agent", TV_UA);
        if let Some(t) = token {
            req = req
                .header("Authorization", &format!("Bearer {t}"))
                .header("X-Goog-Request-Time", &crate::auth::now().to_string());
        }
        let mut resp = req
            .config()
            .http_status_as_error(false)
            .build()
            .send(body.to_string())
            .with_context(|| format!("POST {endpoint}"))?;
        let status = resp.status();
        let text = resp.body_mut().with_config().limit(32 << 20).read_to_string()?;
        if !status.is_success() {
            eprintln!("{endpoint} -> {status}: {}", text.chars().take(2000).collect::<String>());
            let msg = serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|v| v["error"]["message"].as_str().map(str::to_string))
                .unwrap_or_else(|| text.chars().take(200).collect());
            bail!("YouTube returned {status}: {msg}");
        }
        serde_json::from_str(&text).context("invalid JSON from YouTube")
    }

    /// A browse page (home, subscriptions, channel, playlist…). `browse_id`
    /// may carry params as "id?params".
    pub fn browse(&self, token: Option<&str>, browse_id: &str) -> Result<Page> {
        let mut body = json!({});
        match browse_id.split_once('?') {
            Some((id, params)) => {
                body["browseId"] = json!(id);
                body["params"] = json!(params);
            }
            None => body["browseId"] = json!(browse_id),
        }
        let v = self.post("browse", token, body)?;
        Ok(parse_page(&v))
    }

    /// The next part of a page, from its continuation token.
    pub fn continuation(&self, token: Option<&str>, continuation: &str) -> Result<Page> {
        let v = self.post("browse", token, json!({ "continuation": continuation }))?;
        Ok(parse_page(&v))
    }

    pub fn search(&self, token: Option<&str>, query: &str) -> Result<Page> {
        let v = self.post("search", token, json!({ "query": query }))?;
        let mut page = parse_page(&v);
        // The first shelf is titled "Search results for …"; the page title says that.
        if let Some(s) = page.sections.first_mut()
            && s.title.starts_with("Search results")
        {
            s.title.clear();
        }
        Ok(page)
    }

    pub fn search_continuation(&self, token: Option<&str>, continuation: &str) -> Result<Page> {
        let v = self.post("search", token, json!({ "continuation": continuation }))?;
        Ok(parse_page(&v))
    }

    /// Title, channel, description, rating and related videos.
    pub fn details(&self, token: Option<&str>, video_id: &str) -> Result<Details> {
        let v = self.post("next", token, json!({ "videoId": video_id }))?;
        let mut d = parse_details(&v, video_id);
        if token.is_none() {
            d.subscribed = None;
        }
        Ok(d)
    }

    /// Sets a video's rating: "LIKE", "DISLIKE" or "INDIFFERENT" (remove).
    pub fn set_like(&self, token: &str, video_id: &str, status: &str) -> Result<()> {
        let endpoint = match status {
            "LIKE" => "like/like",
            "DISLIKE" => "like/dislike",
            _ => "like/removelike",
        };
        self.post(endpoint, Some(token), json!({ "target": { "videoId": video_id } }))?;
        Ok(())
    }

    pub fn set_subscribed(&self, token: &str, channel_id: &str, subscribed: bool) -> Result<()> {
        let endpoint = if subscribed { "subscription/subscribe" } else { "subscription/unsubscribe" };
        self.post(endpoint, Some(token), json!({ "channelIds": [channel_id] }))?;
        Ok(())
    }

    pub fn account_info(&self, token: &str) -> Result<AccountInfo> {
        let v = self.post("account/accounts_list", Some(token), json!({}))?;
        let mut info = None;
        walk(&v, &mut |k, r| {
            if k == "accountItem" {
                if info.is_none() || r["isSelected"].as_bool() == Some(true) {
                    info = Some(AccountInfo {
                        name: text(&r["accountName"]),
                        handle: text(&r["channelHandle"]),
                        photo: best_thumb(&r["accountPhoto"]["thumbnails"], 88),
                    });
                }
                return false;
            }
            true
        });
        info.context("Google did not return the signed-in account")
    }
}

// ------------------------------------------------------------------ parsing

/// Depth-first walk calling `f(key, value)` for every object member; if `f`
/// returns false the value's children are skipped.
fn walk(v: &Value, f: &mut dyn FnMut(&str, &Value) -> bool) {
    match v {
        Value::Object(m) => {
            for (k, child) in m {
                if f(k, child) {
                    walk(child, f);
                }
            }
        }
        Value::Array(a) => {
            for child in a {
                walk(child, f);
            }
        }
        _ => {}
    }
}

/// First value stored under `key` anywhere inside `v`.
fn find<'a>(v: &'a Value, key: &str) -> Option<&'a Value> {
    let mut found: Option<&'a Value> = None;
    fn go<'a>(v: &'a Value, key: &str, found: &mut Option<&'a Value>) {
        if found.is_some() {
            return;
        }
        match v {
            Value::Object(m) => {
                if let Some(x) = m.get(key) {
                    *found = Some(x);
                    return;
                }
                for child in m.values() {
                    go(child, key, found);
                }
            }
            Value::Array(a) => {
                for child in a {
                    go(child, key, found);
                }
            }
            _ => {}
        }
    }
    go(v, key, &mut found);
    found
}

/// Text of a `{runs:[{text}]}`, `{simpleText}` or `{content}` node.
fn text(v: &Value) -> String {
    if let Some(s) = v["simpleText"].as_str() {
        return s.to_string();
    }
    if let Some(s) = v["content"].as_str() {
        return s.to_string();
    }
    if let Some(s) = v.as_str() {
        return s.to_string();
    }
    v["runs"]
        .as_array()
        .map(|runs| runs.iter().filter_map(|r| r["text"].as_str()).collect())
        .unwrap_or_default()
}

/// Picks the smallest thumbnail at least `px` wide, else the largest.
fn best_thumb(thumbs: &Value, px: u64) -> String {
    let Some(list) = thumbs.as_array() else {
        return String::new();
    };
    let width = |t: &Value| t["width"].as_u64().unwrap_or(0);
    let pick = list
        .iter()
        .filter(|t| width(t) >= px)
        .min_by_key(|t| width(t))
        .or_else(|| list.iter().max_by_key(|t| width(t)));
    let url = pick.and_then(|t| t["url"].as_str()).unwrap_or_default();
    if url.starts_with("//") {
        format!("https:{url}")
    } else {
        url.to_string()
    }
}

/// Better quality thumbnail for a video id (the API often lists 320 px).
pub fn video_thumb(video_id: &str) -> String {
    format!("https://i.ytimg.com/vi/{video_id}/mqdefault.jpg")
}

fn browse_target(ep: &Value) -> Option<String> {
    let b = &ep["browseEndpoint"];
    let id = b["browseId"].as_str()?;
    Some(match b["params"].as_str() {
        Some(p) => format!("{id}?{p}"),
        None => id.to_string(),
    })
}

/// Kind for a command; `None` for Shorts and anything we don't open.
fn command_kind(cmd: &Value) -> Option<Kind> {
    if cmd.get("reelWatchEndpoint").is_some() {
        return None;
    }
    if let Some(v) = cmd["watchEndpoint"]["videoId"].as_str() {
        return Some(Kind::Video { video_id: v.to_string() });
    }
    browse_target(cmd).map(|browse_id| Kind::Browse { browse_id })
}

/// "Go to channel" target and name from a long-press menu.
fn channel_from_menu(v: &Value) -> Option<String> {
    let mut found = None;
    walk(v, &mut |k, r| {
        if found.is_none()
            && k == "browseEndpoint"
            && let Some(id) = r["browseId"].as_str()
            && id.starts_with("UC")
        {
            found = Some(id.to_string());
        }
        found.is_none()
    });
    found
}

/// "/@name" (or a full URL ending in it) → "name".
fn handle_from_url(url: &str) -> Option<String> {
    let h = url.rsplit_once("/@")?.1.split(['/', '?']).next()?;
    (!h.is_empty()).then(|| h.to_string())
}

/// Every channel id → handle pair in a response: browse endpoints carry the
/// channel's "/@handle" as canonicalBaseUrl.
pub fn harvest_handles(v: &Value) -> Vec<(String, String)> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    walk(v, &mut |k, r| {
        if k == "browseEndpoint"
            && let Some(id) = r["browseId"].as_str()
            && id.starts_with("UC")
            && let Some(h) = r["canonicalBaseUrl"].as_str().and_then(handle_from_url)
            && seen.insert(id.to_string())
        {
            out.push((id.to_string(), h));
        }
        true
    });
    out
}

/// The handle of `channel_id` inside one item, if any link carries it.
fn handle_in(v: &Value, channel_id: &str) -> String {
    if channel_id.is_empty() {
        return String::new();
    }
    harvest_handles(v)
        .into_iter()
        .find(|(id, _)| id == channel_id)
        .map(|(_, h)| h)
        .unwrap_or_default()
}

/// TV tile (tileRenderer): videos, playlists and channels.
fn parse_tile(r: &Value) -> Option<Item> {
    let content = r["contentType"].as_str().unwrap_or_default();
    if content.contains("SHORTS") {
        return None;
    }
    let kind = command_kind(&r["onSelectCommand"])?;
    let header = &r["header"]["tileHeaderRenderer"];
    let mut duration = String::new();
    let mut live = false;
    if let Some(ovs) = header["thumbnailOverlays"].as_array() {
        for o in ovs {
            let ts = &o["thumbnailOverlayTimeStatusRenderer"];
            match ts["style"].as_str() {
                Some("SHORTS") => return None,
                Some("LIVE") => live = true,
                _ => {}
            }
            let t = text(&ts["text"]);
            if !t.is_empty() {
                duration = t;
            }
        }
    }
    let meta = &r["metadata"]["tileMetadataRenderer"];
    let mut channel = String::new();
    let mut channel_id = String::new();
    let mut parts = Vec::new();
    if let Some(lines) = meta["lines"].as_array() {
        for l in lines {
            for it in l["lineRenderer"]["items"].as_array().into_iter().flatten() {
                let t = &it["lineItemRenderer"]["text"];
                let s = text(t);
                let s = s.trim();
                if s.is_empty() || s == "•" {
                    continue;
                }
                if channel.is_empty()
                    && let Some(id) = t["runs"][0]["navigationEndpoint"]["browseEndpoint"]["browseId"].as_str()
                    && id.starts_with("UC")
                {
                    channel = s.to_string();
                    channel_id = id.to_string();
                    continue;
                }
                parts.push(s.to_string());
            }
        }
    }
    if channel_id.is_empty()
        && let Some(id) = channel_from_menu(&r["onLongPressCommand"])
    {
        channel_id = id;
    }
    let is_channel = content.contains("CHANNEL");
    if channel.is_empty() && !is_channel && matches!(kind, Kind::Video { .. }) && !parts.is_empty() {
        channel = parts.remove(0);
    }
    let thumb = match &kind {
        Kind::Video { video_id } => video_thumb(video_id),
        _ => best_thumb(&header["thumbnail"]["thumbnails"], 320),
    };
    if channel_id.is_empty()
        && let Kind::Browse { browse_id } = &kind
        && browse_id.starts_with("UC")
    {
        channel_id = browse_id.clone();
    }
    Some(Item {
        kind,
        title: text(&meta["title"]),
        channel,
        handle: handle_in(r, &channel_id),
        channel_id,
        meta: parts.join(" • "),
        duration: if live { "LIVE".into() } else { duration },
        thumb,
        live,
        is_channel,
    })
}

/// Newer layout (lockupViewModel), used for search results among others.
fn parse_lockup(r: &Value) -> Option<Item> {
    let content = r["contentType"].as_str().unwrap_or_default();
    if content.contains("SHORT") {
        return None;
    }
    let tap = &r["rendererContext"]["commandContext"]["onTap"]["innertubeCommand"];
    let kind = command_kind(tap).or_else(|| {
        let id = r["contentId"].as_str()?;
        (content == "LOCKUP_CONTENT_TYPE_VIDEO").then(|| Kind::Video { video_id: id.to_string() })
    })?;
    let meta = &r["metadata"]["lockupMetadataViewModel"];
    let mut channel = String::new();
    let mut channel_id = String::new();
    let mut parts = Vec::new();
    let rows = &meta["metadata"]["contentMetadataViewModel"]["metadataRows"];
    for row in rows.as_array().into_iter().flatten() {
        for p in row["metadataParts"].as_array().into_iter().flatten() {
            let s = text(&p["text"]);
            let s = s.trim();
            if s.is_empty() {
                continue;
            }
            let link = p["text"]["commandRuns"][0]["onTap"]["innertubeCommand"]["browseEndpoint"]["browseId"]
                .as_str()
                .filter(|id| id.starts_with("UC"));
            if channel.is_empty()
                && let Some(id) = link
            {
                channel = s.to_string();
                channel_id = id.to_string();
                continue;
            }
            // "738K" with a play icon means views.
            if p["leadingIcon"]["name"].as_str().is_some_and(|n| n.starts_with("PLAY_ARROW")) {
                parts.push(format!("{s} views"));
            } else {
                parts.push(s.to_string());
            }
        }
    }
    let menu = &r["rendererContext"]["commandContext"]["onLongPress"]["innertubeCommand"]["showMenuCommand"];
    if channel.is_empty() {
        let sub = text(&menu["subtitle"]);
        if !sub.is_empty() {
            if parts.first() == Some(&sub) {
                parts.remove(0);
            }
            channel = sub;
        }
    }
    if channel_id.is_empty()
        && let Some(id) = channel_from_menu(menu)
    {
        channel_id = id;
    }
    if !channel.is_empty() && parts.first() == Some(&channel) {
        parts.remove(0);
    }
    let duration = find(r, "thumbnailBadgeViewModel").map(|b| text(&b["text"])).unwrap_or_default();
    let live = duration.eq_ignore_ascii_case("live");
    let thumb = match &kind {
        Kind::Video { video_id } => video_thumb(video_id),
        _ => find(&r["contentImage"], "sources")
            .map(|s| best_thumb(s, 320))
            .unwrap_or_default(),
    };
    if channel_id.is_empty()
        && let Kind::Browse { browse_id } = &kind
        && browse_id.starts_with("UC")
    {
        channel_id = browse_id.clone();
    }
    Some(Item {
        kind,
        title: text(&meta["title"]),
        channel,
        handle: handle_in(r, &channel_id),
        channel_id,
        meta: parts.join(" • "),
        duration: if live { "LIVE".into() } else { duration },
        thumb,
        live,
        is_channel: content.contains("CHANNEL"),
    })
}

/// All items under `v`, in order, without duplicates.
fn collect_items(v: &Value, out: &mut Vec<Item>) {
    let mut seen: HashSet<String> = out.iter().map(item_key).collect();
    walk(v, &mut |k, r| {
        let it = match k {
            "tileRenderer" => parse_tile(r),
            "lockupViewModel" => parse_lockup(r),
            _ => return true,
        };
        if let Some(it) = it
            && seen.insert(item_key(&it))
        {
            out.push(it);
        }
        false
    });
}

fn item_key(it: &Item) -> String {
    match &it.kind {
        Kind::Video { video_id } => video_id.clone(),
        Kind::Browse { browse_id } => browse_id.clone(),
    }
}

fn continuation_of(v: &Value) -> Option<String> {
    let mut found = None;
    walk(v, &mut |k, r| {
        if found.is_none() && k == "nextContinuationData" {
            found = r["continuation"].as_str().map(str::to_string);
        }
        found.is_none()
    });
    if found.is_none() {
        walk(v, &mut |k, r| {
            if found.is_none() && k == "continuationCommand" {
                found = r["token"].as_str().map(str::to_string);
            }
            found.is_none()
        });
    }
    found
}

fn is_shorts_shelf(title: &str, header: &Value) -> bool {
    title.eq_ignore_ascii_case("shorts")
        || find(header, "iconType")
            .and_then(Value::as_str)
            .is_some_and(|i| i.contains("SHORTS"))
}

/// Shelves (each a horizontal row), or one untitled section for pages that
/// are a plain list (playlists, grids, continuations).
fn parse_page(v: &Value) -> Page {
    let mut sections = Vec::new();
    let mut shelf_conts = HashSet::new();
    walk(v, &mut |k, r| {
        if k != "shelfRenderer" {
            return true;
        }
        let header = &r["headerRenderer"];
        let title = find(header, "title").map(text).unwrap_or_default().trim().to_string();
        if let Some(c) = continuation_of(&r["content"]) {
            shelf_conts.insert(c);
        }
        if is_shorts_shelf(&title, header) {
            return false;
        }
        let more = find(header, "title")
            .and_then(|t| t["runs"][0].get("navigationEndpoint"))
            .and_then(browse_target);
        let mut items = Vec::new();
        collect_items(&r["content"], &mut items);
        if !items.is_empty() {
            sections.push(Section { title, items, more });
        }
        false
    });
    if sections.is_empty() {
        let mut items = Vec::new();
        collect_items(v, &mut items);
        if !items.is_empty() {
            sections.push(Section { title: String::new(), items, more: None });
        }
    }
    // The page continuation is the one that doesn't belong to a shelf.
    let mut continuation = None;
    walk(v, &mut |k, r| {
        let c = match k {
            "nextContinuationData" => r["continuation"].as_str(),
            "continuationCommand" => r["token"].as_str(),
            _ => return continuation.is_none(),
        };
        if continuation.is_none()
            && let Some(c) = c
            && !shelf_conts.contains(c)
        {
            continuation = Some(c.to_string());
        }
        continuation.is_none()
    });
    let channel = find(v, "channelHeaderRenderer").map(parse_channel_header);
    let title = channel
        .as_ref()
        .map(|c| c.name.clone())
        .or_else(|| find(v, "entityMetadataRenderer").map(|e| text(&e["title"])))
        .unwrap_or_default();
    let mut channel = channel;
    let handles = harvest_handles(v);
    if let Some(ch) = channel.as_mut()
        && let Some((_, h)) = handles.iter().find(|(id, _)| *id == ch.id)
    {
        ch.handle = h.clone();
    }
    Page { title, sections, continuation, channel, handles }
}

fn parse_channel_header(h: &Value) -> ChannelHeader {
    let sub = find(h, "subscribeButtonRenderer");
    let mut byline = Vec::new();
    for it in h["subtitle"]["lineRenderer"]["items"].as_array().into_iter().flatten() {
        let s = text(&it["lineItemRenderer"]["text"]);
        let s = s.trim();
        if !s.is_empty() && s != "•" {
            byline.push(s.to_string());
        }
    }
    ChannelHeader {
        id: sub
            .and_then(|s| s["channelId"].as_str())
            .unwrap_or_default()
            .to_string(),
        name: text(&h["title"]),
        byline: byline.join(" • "),
        avatar: find(&h["avatar"], "thumbnails")
            .map(|t| best_thumb(t, 88))
            .unwrap_or_default(),
        subscribed: sub.and_then(|s| s["subscribed"].as_bool()),
        handle: String::new(),
    }
}

fn parse_details(v: &Value, video_id: &str) -> Details {
    let mut d = Details::default();
    if let Some(m) = find(v, "videoMetadataRenderer") {
        d.title = text(&m["title"]);
        let owner = &m["owner"]["videoOwnerRenderer"];
        d.channel = text(&owner["title"]);
        d.channel_id = owner["navigationEndpoint"]["browseEndpoint"]["browseId"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        d.channel_thumb = best_thumb(&owner["thumbnail"]["thumbnails"], 88);
        d.subscribers = text(&owner["subscriberCountText"]);
        d.views = text(&m["viewCount"]["videoViewCountRenderer"]["viewCount"]);
        d.published = text(&m["publishedTimeText"]);
        if d.published.is_empty() {
            d.published = text(&m["dateText"]);
        }
        d.subscribed = find(owner, "subscribeButtonRenderer").and_then(|s| s["subscribed"].as_bool());
    }
    if let Some(desc) = find(v, "expandableVideoDescriptionBodyRenderer") {
        d.description = text(&desc["descriptionBodyText"]);
    }
    if d.subscribed.is_none() {
        d.subscribed = find(v, "subscribeButtonRenderer").and_then(|s| s["subscribed"].as_bool());
    }
    if let Some(l) = find(v, "likeButtonRenderer") {
        d.like_status = l["likeStatus"].as_str().unwrap_or("INDIFFERENT").to_string();
        d.likes = text(&l["likeCountText"]);
    } else {
        d.like_status = "INDIFFERENT".into();
    }
    let mut related = Vec::new();
    collect_items(v, &mut related);
    related.retain(|i| i.video_id() != Some(video_id) && !i.is_channel);
    d.related = related;
    d.ai_label = ai_label(v);
    d.handles = harvest_handles(v);
    d
}

/// YouTube's "How this was made" section. It also announces auto-dubbed
/// audio, which says nothing about the video itself, so only the altered or
/// synthetic content disclosure counts.
fn ai_label(v: &Value) -> Option<String> {
    let mut found = None;
    walk(v, &mut |k, r| {
        if found.is_none() && k == "howThisWasMadeSectionViewModel" {
            let header = text(&r["bodyHeader"]);
            let body = text(&r["bodyText"]);
            let body = body.trim().trim_end_matches("Learn more").trim().to_string();
            let all = format!("{header} {body}").to_lowercase();
            let links_disclosure = r.to_string().contains("answer/15447836");
            let dub = all.contains("dub") || all.contains("audio track");
            if links_disclosure || (!dub && (all.contains("made with ai") || all.contains("altered") || all.contains("synthetic"))) {
                found = Some(if header.is_empty() { body } else { format!("{header}: {body}") });
            }
        }
        found.is_none()
    });
    found
}

/// Video id from a pasted link or bare id; `None` for Shorts and anything else.
pub fn video_id_from_input(s: &str) -> Option<String> {
    let s = s.trim();
    let valid = |id: &str| id.len() == 11 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if valid(s) {
        return Some(s.to_string());
    }
    let rest = s
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .trim_start_matches("www.")
        .trim_start_matches("m.");
    let id = if let Some(r) = rest.strip_prefix("youtu.be/") {
        r.split(['?', '&', '/', '#']).next()?
    } else {
        let r = rest.strip_prefix("youtube.com/")?;
        if let Some(q) = r.strip_prefix("watch?").or_else(|| r.split_once("watch?").map(|x| x.1)) {
            q.split('&').find_map(|kv| kv.strip_prefix("v="))?
        } else {
            let r = r.strip_prefix("live/").or_else(|| r.strip_prefix("embed/"))?;
            r.split(['?', '&', '/', '#']).next()?
        }
    };
    valid(id).then(|| id.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_date() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(20_433), (2025, 12, 11));
    }

    #[test]
    fn links() {
        assert_eq!(video_id_from_input("https://www.youtube.com/watch?v=rQ_J9WH6CGk&t=3").as_deref(), Some("rQ_J9WH6CGk"));
        assert_eq!(video_id_from_input("youtu.be/rQ_J9WH6CGk?si=x").as_deref(), Some("rQ_J9WH6CGk"));
        assert_eq!(video_id_from_input("rQ_J9WH6CGk").as_deref(), Some("rQ_J9WH6CGk"));
        assert_eq!(video_id_from_input("https://youtube.com/shorts/rQ_J9WH6CGk"), None);
        assert_eq!(video_id_from_input("rust tutorial"), None);
    }

    /// Trimmed from a real TV search response (December 2026).
    #[test]
    fn parses_lockups_and_skips_shorts() {
        let v = json!({"contents":{"sectionListRenderer":{"contents":[
          {"shelfRenderer":{"headerRenderer":{"shelfHeaderRenderer":{"avatarLockup":{"avatarLockupRenderer":{"title":{"simpleText":"Search results for rust programming"}}}}},
            "content":{"horizontalListRenderer":{"items":[
              {"lockupViewModel":{"contentImage":{"thumbnailViewModel":{"image":{"sources":[{"url":"https://i.ytimg.com/vi/rQ_J9WH6CGk/hqdefault.jpg","width":320,"height":180}]},
                "overlays":[{"thumbnailBottomOverlayViewModel":{"badges":[{"thumbnailBadgeViewModel":{"text":"3:05:04"}}]}}]}},
                "metadata":{"lockupMetadataViewModel":{"title":{"content":"Rust Programming Full Course"},"metadata":{"contentMetadataViewModel":{"metadataRows":[{"metadataParts":[
                  {"text":{"content":"BekBrace"}},{"text":{"content":"738K"},"leadingIcon":{"name":"PLAY_ARROW_OUTLINED"}},{"text":{"content":"2y ago"}}]}]}}}},
                "contentId":"rQ_J9WH6CGk","contentType":"LOCKUP_CONTENT_TYPE_VIDEO",
                "rendererContext":{"commandContext":{"onTap":{"innertubeCommand":{"watchEndpoint":{"videoId":"rQ_J9WH6CGk"}}},
                  "onLongPress":{"innertubeCommand":{"showMenuCommand":{"subtitle":{"simpleText":"BekBrace"},"menu":{"menuRenderer":{"items":[
                    {"menuNavigationItemRenderer":{"navigationEndpoint":{"browseEndpoint":{"browseId":"UC7EVSn5inapL20oPSwAwEUg"}}}}]}}}}}}}}},
              {"lockupViewModel":{"contentId":"abcdefghijk","contentType":"LOCKUP_CONTENT_TYPE_SHORT",
                "rendererContext":{"commandContext":{"onTap":{"innertubeCommand":{"reelWatchEndpoint":{"videoId":"abcdefghijk"}}}}}}},
              {"lockupViewModel":{"contentImage":{"collectionThumbnailViewModel":{"primaryThumbnail":{"thumbnailViewModel":{"image":{"sources":[{"url":"https://i.ytimg.com/vi/T/hq.jpg","width":320}]}}}}},
                "metadata":{"lockupMetadataViewModel":{"title":{"content":"Rust Programming Tutorial"},"metadata":{"contentMetadataViewModel":{"metadataRows":[{"metadataParts":[
                  {"text":{"content":"Tech With Tim","commandRuns":[{"onTap":{"innertubeCommand":{"browseEndpoint":{"browseId":"UC4JX40jDee_tINbkjycV4Sg"}}}}]}}]}]}}}},
                "contentId":"PLzM","contentType":"LOCKUP_CONTENT_TYPE_COURSE",
                "rendererContext":{"commandContext":{"onTap":{"innertubeCommand":{"browseEndpoint":{"browseId":"VLPLzM"}}}}}}}
            ]}}}},
          {"shelfRenderer":{"headerRenderer":{"shelfHeaderRenderer":{"avatarLockup":{"avatarLockupRenderer":{"title":{"simpleText":"Shorts"},"icon":{"iconType":"YOUTUBE_SHORTS_FILL_24"}}}}},
            "content":{"horizontalListRenderer":{"items":[{"tileRenderer":{"contentType":"TILE_CONTENT_TYPE_SHORTS","onSelectCommand":{"reelWatchEndpoint":{"videoId":"x"}}}}]}}}}
        ]}}});
        let p = parse_page(&v);
        assert_eq!(p.sections.len(), 1);
        let items = &p.sections[0].items;
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].video_id(), Some("rQ_J9WH6CGk"));
        assert_eq!(items[0].channel, "BekBrace");
        assert_eq!(items[0].channel_id, "UC7EVSn5inapL20oPSwAwEUg");
        assert_eq!(items[0].meta, "738K views • 2y ago");
        assert_eq!(items[0].duration, "3:05:04");
        assert_eq!(items[1].kind, Kind::Browse { browse_id: "VLPLzM".into() });
        assert_eq!(items[1].channel_id, "UC4JX40jDee_tINbkjycV4Sg");
    }

    /// Trimmed from a real TV "next" response (December 2026).
    #[test]
    fn parses_watch_details() {
        let v = json!({"contents":{
          "videoMetadataRenderer":{"title":{"runs":[{"text":"Rust Programming Full Course"}]},"dateText":{"simpleText":"2y ago"},
            "owner":{"videoOwnerRenderer":{"thumbnail":{"thumbnails":[{"url":"https://yt3.ggpht.com/a=s88","width":88}]},
              "title":{"simpleText":"BekBrace"},"navigationEndpoint":{"browseEndpoint":{"browseId":"UC7EVSn5inapL20oPSwAwEUg"}},
              "subscriberCountText":{"simpleText":"46.5K subscribers"},
              "subscribeButton":{"subscribeButtonRenderer":{"subscribed":false,"channelId":"UC7EVSn5inapL20oPSwAwEUg"}}}},
            "viewCount":{"videoViewCountRenderer":{"viewCount":{"simpleText":"738,613 views"}}},
            "publishedTimeText":{"simpleText":"Premiered May 21, 2024"}},
          "expandableVideoDescriptionBodyRenderer":{"descriptionBodyText":{"runs":[{"text":"Line one\n"},{"text":"Line two"}]}},
          "likeButtonRenderer":{"likeStatus":"INDIFFERENT","likeCountText":{"simpleText":"14K"}},
          "shelfRenderer":{"content":{"horizontalListRenderer":{"items":[
            {"tileRenderer":{"header":{"tileHeaderRenderer":{"thumbnailOverlays":[{"thumbnailOverlayTimeStatusRenderer":{"text":{"simpleText":"1:17:30"},"style":"DEFAULT"}}]}},
              "metadata":{"tileMetadataRenderer":{"title":{"simpleText":"Rust Course"},"lines":[
                {"lineRenderer":{"items":[{"lineItemRenderer":{"text":{"runs":[{"text":"Codynn","navigationEndpoint":{"browseEndpoint":{"browseId":"UCLAWA"}}}]}}}]}},
                {"lineRenderer":{"items":[{"lineItemRenderer":{"text":{"simpleText":"110K views"}}},{"lineItemRenderer":{"text":{"simpleText":"•"}}},{"lineItemRenderer":{"text":{"simpleText":"4 months ago"}}}]}}]}},
              "onSelectCommand":{"watchEndpoint":{"videoId":"tS1PFlTmpuU"}},"contentType":"TILE_CONTENT_TYPE_VIDEO"}},
            {"tileRenderer":{"onSelectCommand":{"watchEndpoint":{"videoId":"rQ_J9WH6CGk"}},"contentType":"TILE_CONTENT_TYPE_VIDEO"}}
          ]}}}}});
        let d = parse_details(&v, "rQ_J9WH6CGk");
        assert_eq!(d.title, "Rust Programming Full Course");
        assert_eq!(d.channel, "BekBrace");
        assert_eq!(d.channel_id, "UC7EVSn5inapL20oPSwAwEUg");
        assert_eq!(d.subscribers, "46.5K subscribers");
        assert_eq!(d.views, "738,613 views");
        assert_eq!(d.published, "Premiered May 21, 2024");
        assert_eq!(d.description, "Line one\nLine two");
        assert_eq!(d.likes, "14K");
        assert_eq!(d.subscribed, Some(false));
        assert_eq!(d.related.len(), 1);
        let r = &d.related[0];
        assert_eq!(r.channel, "Codynn");
        assert_eq!(r.meta, "110K views • 4 months ago");
        assert_eq!(r.duration, "1:17:30");
    }

    #[test]
    fn channel_shelf_has_show_all_and_skips_shorts() {
        let v = json!({"contents":{"sectionListRenderer":{"contents":[
          {"shelfRenderer":{"headerRenderer":{"shelfHeaderRenderer":{"title":{"runs":[{"text":"Videos","navigationEndpoint":{"browseEndpoint":{"browseId":"UC7E","params":"EgZ2aWRlb3M"}}}]}}},
            "content":{"horizontalListRenderer":{"items":[{"tileRenderer":{"onSelectCommand":{"watchEndpoint":{"videoId":"tS1PFlTmpuU"}},"contentType":"TILE_CONTENT_TYPE_VIDEO"}}],
              "continuations":[{"nextContinuationData":{"continuation":"SHELF"}}]}}}},
          {"shelfRenderer":{"headerRenderer":{"shelfHeaderRenderer":{"title":{"runs":[{"text":"Shorts"}]}}},
            "content":{"horizontalListRenderer":{"items":[{"tileRenderer":{"onSelectCommand":{"reelWatchEndpoint":{"videoId":"x"}},"contentType":"TILE_CONTENT_TYPE_SHORTS"}}]}}}}
        ],"continuations":[{"nextContinuationData":{"continuation":"PAGE"}}]}},
        "header":{"channelHeaderRenderer":{"title":{"simpleText":"BekBrace"},"buttons":[{"subscribeButtonRenderer":{"subscribed":true,"channelId":"UC7E"}}]}}});
        let p = parse_page(&v);
        assert_eq!(p.sections.len(), 1);
        assert_eq!(p.sections[0].more.as_deref(), Some("UC7E?EgZ2aWRlb3M"));
        assert_eq!(p.continuation.as_deref(), Some("PAGE"));
        assert_eq!(p.title, "BekBrace");
        let ch = p.channel.unwrap();
        assert_eq!(ch.subscribed, Some(true));
        assert_eq!(ch.id, "UC7E");
    }

    /// Trimmed from a real TV "next" response with YouTube's AI disclosure
    /// (December 2026); an auto-dub note must not count.
    #[test]
    fn ai_label_and_handles() {
        let v = json!({"contents":{
          "videoMetadataRenderer":{"owner":{"videoOwnerRenderer":{"title":{"simpleText":"Impekable"},
            "navigationEndpoint":{"browseEndpoint":{"browseId":"UCimp","canonicalBaseUrl":"/@Impekable"}}}}},
          "items":[
            {"howThisWasMadeSectionViewModel":{"sectionTitle":{"content":"How this was made"},
              "bodyText":{"content":"Audio tracks for some languages were automatically generated."},"bodyHeader":{"content":"Auto-dubbed"}}},
            {"howThisWasMadeSectionViewModel":{"sectionTitle":{"content":"How this was made"},
              "bodyText":{"content":"Sounds or visuals were altered or fully generated."},"bodyHeader":{"content":"Made with AI"}}}
          ],
          "tileRenderer":{"onSelectCommand":{"watchEndpoint":{"videoId":"abcdefghijk"}},
            "metadata":{"tileMetadataRenderer":{"title":{"simpleText":"Clip"},"lines":[
              {"lineRenderer":{"items":[{"lineItemRenderer":{"text":{"runs":[{"text":"Other","navigationEndpoint":{"browseEndpoint":{"browseId":"UCother","canonicalBaseUrl":"/@Other.Name"}}}]}}}]}}]}}}
        }});
        let d = parse_details(&v, "x");
        assert_eq!(d.ai_label.as_deref(), Some("Made with AI: Sounds or visuals were altered or fully generated."));
        let mut handles = d.handles.clone();
        handles.sort();
        assert_eq!(handles, vec![("UCimp".to_string(), "Impekable".to_string()), ("UCother".to_string(), "Other.Name".to_string())]);
        assert_eq!(d.related[0].handle, "Other.Name");
        let dub = json!({"howThisWasMadeSectionViewModel":{"bodyText":{"content":"Audio tracks for some languages were automatically generated."},"bodyHeader":{"content":"Auto-dubbed"}}});
        assert_eq!(ai_label(&dub), None);
    }
}