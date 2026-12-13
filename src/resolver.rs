//! Turns a video id into playable stream URLs using yt-dlp.
//!
//! Signed in, yt-dlp asks through the TV client with the account's own
//! token, so it gets exactly the formats YouTube offers that account (for
//! example the higher-bitrate "Premium" formats only when the account has
//! Premium). Nothing is unlocked that the account doesn't have.

use anyhow::{Context, Result, bail};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// googlevideo links are valid for ~6 h; refresh well before that.
const TTL: Duration = Duration::from_secs(60 * 60 * 4);

/// Playable streams plus a label such as "1080p60 · VP9 · Premium".
#[derive(Clone, Debug)]
pub struct Stream {
    pub video: String,
    /// Separate audio stream (DASH); `None` when `video` has both.
    pub audio: Option<String>,
    pub label: String,
}

type Cache = Arc<Mutex<HashMap<(String, u32, bool), (Stream, Instant)>>>;
type TokenFn = Arc<dyn Fn() -> Option<String> + Send + Sync>;
type Status = Arc<dyn Fn(&str) + Send + Sync>;

#[derive(Clone)]
pub struct Resolver {
    ytdlp: Arc<crate::ytdlp::YtDlp>,
    status: Status,
    token: TokenFn,
    cache: Cache,
}

impl Resolver {
    pub fn new(
        agent: ureq::Agent,
        ytdlp: Option<String>,
        status: impl Fn(&str) + Send + Sync + 'static,
        token: impl Fn() -> Option<String> + Send + Sync + 'static,
    ) -> Self {
        let this = Self {
            ytdlp: Arc::new(crate::ytdlp::YtDlp::new(agent, ytdlp)),
            status: Arc::new(status),
            token: Arc::new(token),
            cache: Arc::new(Mutex::new(HashMap::new())),
        };
        // Get yt-dlp ready (download or weekly update) before the first video.
        let t = this.clone();
        std::thread::spawn(move || {
            match t.ytdlp.path(&*t.status) {
                Ok(p) => {
                    t.ytdlp.warm_up(&p);
                    let _ = t.ytdlp.deno();
                }
                Err(e) => (t.status)(&format!("{e:#}")),
            }
            t.ytdlp.maybe_update();
        });
        this
    }

    /// Blocks until the streams are known. `max_height` 0 means best.
    pub fn resolve(&self, video_id: &str, max_height: u32) -> Result<Stream> {
        let token = (self.token)();
        let key = (video_id.to_string(), max_height, token.is_some());
        if let Some((s, t)) = self.cache.lock().unwrap().get(&key)
            && t.elapsed() < TTL
        {
            return Ok(s.clone());
        }
        let deno = self.ytdlp.deno();
        let mut res = Err(anyhow::anyhow!("not tried"));
        if let Some(token) = &token {
            res = self.run(video_id, max_height, Some(token), deno.as_deref());
            if let Err(e) = &res {
                eprintln!("signed-in resolve failed, trying without the account: {e:#}");
            }
        }
        if res.is_err() {
            res = self.run(video_id, max_height, None, deno.as_deref());
        }
        let s = res?;
        let mut cache = self.cache.lock().unwrap();
        cache.retain(|_, (_, t)| t.elapsed() < TTL);
        cache.insert(key, (s.clone(), Instant::now()));
        Ok(s)
    }

    pub fn invalidate(&self, video_id: &str) {
        self.cache.lock().unwrap().retain(|k, _| k.0 != video_id);
    }

    fn run(
        &self,
        video_id: &str,
        max_height: u32,
        token: Option<&str>,
        deno: Option<&std::path::Path>,
    ) -> Result<Stream> {
        let exe = self.ytdlp.path(&*self.status)?;
        let mut cmd = crate::ytdlp::command(&exe);
        cmd.args(["--no-warnings", "--no-playlist", "--no-update"]);
        if let Some(deno) = deno {
            cmd.arg("--js-runtimes").arg(format!("deno:{}", deno.display()));
        }
        // Keep the token off the command line (visible to other processes):
        // pass it through a private, short-lived config file.
        let mut conf_file = None;
        if let Some(token) = token {
            let dir = crate::ytdlp::managed_dir();
            let path = dir.join(format!("auth-{}-{video_id}.conf", std::process::id()));
            write_private(&path, &format!("--add-header \"Authorization:Bearer {token}\"\n"))?;
            cmd.arg("--config-locations").arg(&path);
            cmd.args([
                "--extractor-args",
                "youtube:player_client=tv_downgraded;player_skip=initial_data",
            ]);
            conf_file = Some(path);
        }
        cmd.args(["-f", &format_spec(max_height)]);
        // Higher resolution first, then frame rate; within that yt-dlp's own
        // preference (which ranks Premium formats only if they were offered).
        let sort = if max_height > 0 { format!("res:{max_height},fps") } else { "res,fps".into() };
        cmd.args(["-S", &sort]);
        cmd.args([
            "--print",
            "INFO\t%(format_id)s\t%(height)s\t%(fps)s\t%(vcodec)s\t%(format_note)s",
            "--print",
            "urls",
        ]);
        cmd.arg(format!("https://www.youtube.com/watch?v={video_id}"));
        let out = cmd.output();
        if let Some(p) = conf_file {
            let _ = std::fs::remove_file(p);
        }
        let out = out.with_context(|| format!("running {}", exe.display()))?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            let line = err
                .lines()
                .rev()
                .find(|l| l.starts_with("ERROR"))
                .unwrap_or(err.trim());
            bail!("{}", line.trim_start_matches("ERROR: ").trim_start_matches("[youtube] "));
        }
        parse_output(&String::from_utf8_lossy(&out.stdout))
    }
}

/// Video and audio up to `max_height`, falling back to a combined file.
fn format_spec(max_height: u32) -> String {
    if max_height == 0 {
        "bv*+ba/b".into()
    } else {
        format!("bv*[height<={max_height}]+ba/b[height<={max_height}]/bv*+ba/b")
    }
}

fn parse_output(stdout: &str) -> Result<Stream> {
    let info = stdout.lines().find(|l| l.starts_with("INFO\t")).unwrap_or_default();
    let urls: Vec<&str> = stdout
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with("http"))
        .collect();
    if urls.is_empty() {
        bail!("yt-dlp returned no stream");
    }
    Ok(Stream {
        video: urls[0].to_string(),
        audio: urls.get(1).map(|s| s.to_string()),
        label: label_of(info),
    })
}

/// "INFO\t616+251\t1080\t30\tvp09.00.40.08\tPremium" → "1080p · VP9 · Premium"
fn label_of(info: &str) -> String {
    let f: Vec<&str> = info.split('\t').collect();
    let get = |i: usize| f.get(i).copied().filter(|s| *s != "NA" && !s.is_empty());
    let mut parts = Vec::new();
    if let Some(h) = get(2) {
        let fps = get(3)
            .and_then(|s| s.parse::<f64>().ok())
            .filter(|fps| *fps > 30.5)
            .map(|fps| format!("{}", fps.round() as u32))
            .unwrap_or_default();
        parts.push(format!("{h}p{fps}"));
    }
    if let Some(c) = get(4) {
        let c = c.to_lowercase();
        let name = if c.starts_with("avc") {
            "H.264"
        } else if c.starts_with("vp09") || c.starts_with("vp9") {
            "VP9"
        } else if c.starts_with("av01") {
            "AV1"
        } else {
            ""
        };
        if !name.is_empty() {
            parts.push(name.to_string());
        }
    }
    let premium = get(5).is_some_and(|n| n.to_lowercase().contains("premium"))
        || get(1).is_some_and(|id| id.split('+').any(|p| p == "616"));
    if premium {
        parts.push("Premium".into());
    }
    parts.join(" · ")
}

fn write_private(path: &std::path::Path, text: &str) -> Result<()> {
    use std::io::Write;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(path)?;
    f.write_all(text.as_bytes())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_dash_output() {
        let s = parse_output(
            "INFO\t616+251\t1080\t30\tvp09.00.40.08\tPremium\nhttps://v.example/video\nhttps://v.example/audio\n",
        )
        .unwrap();
        assert_eq!(s.video, "https://v.example/video");
        assert_eq!(s.audio.as_deref(), Some("https://v.example/audio"));
        assert_eq!(s.label, "1080p · VP9 · Premium");
    }

    #[test]
    fn parses_single_file() {
        let s = parse_output("INFO\t18\t360\t30\tavc1.42001E\tNA\nhttps://v.example/both\n").unwrap();
        assert!(s.audio.is_none());
        assert_eq!(s.label, "360p · H.264");
    }

    #[test]
    fn high_fps_shown() {
        assert_eq!(label_of("INFO\t299+140\t1080\t60\tavc1.64002a\t1080p60"), "1080p60 · H.264");
    }

    #[test]
    fn format_spec_caps_height() {
        assert!(format_spec(720).starts_with("bv*[height<=720]+ba"));
        assert_eq!(format_spec(0), "bv*+ba/b");
    }
}
