# Framebox

A small, fast, native desktop video player with tabs, for macOS, Linux and Windows.
Written in Rust, with a UI that draws without a GPU process and stays light on memory.

## Features

- Home, Subscriptions, History, Library, Watch later and Liked videos
- Tabs: open any video, channel or playlist in a new tab with middle-click, Ctrl/⌘-click or the right-click menu
- One player shared by all tabs: a background tab starts when you first open it, and keeps its place when another tab takes over
- Mini player while you browse other tabs, full screen, playback speed, quality choice
- Search, or paste a video link straight into the search box
- Sign in with Google (device-code flow, works with any browser); switch between accounts and channels
- Higher-quality formats only when your account has them (for example Premium bitrates), shown in the player
- Like, dislike and subscribe; channel pages and playlists load more as you scroll
- Open tabs are restored with their position on the next start
- System media keys and Now Playing (macOS), SMTC (Windows) and MPRIS (Linux)
- Shorts are not shown

Keyboard: <kbd>Space</kbd>/<kbd>K</kbd> play/pause, <kbd>J</kbd>/<kbd>L</kbd> ±10 s, <kbd>←</kbd>/<kbd>→</kbd> ±5 s, <kbd>F</kbd> full screen,
<kbd>Ctrl/⌘ T</kbd> new tab, <kbd>Ctrl/⌘ W</kbd> close tab, <kbd>Ctrl Tab</kbd> next tab, <kbd>Ctrl/⌘ L</kbd> search, <kbd>Esc</kbd> leave full screen.

## How it works

- UI: [Slint](https://slint.dev) with its software renderer
- Video: [libmpv](https://mpv.io), loaded at run time. Frames are drawn with mpv's software render API on their own thread, at the size they are shown, and handed to the UI as images
- Pages come from the same API the TV apps use, which is also the only one that accepts the sign-in from a third-party app
- Streams are resolved with [yt-dlp](https://github.com/yt-dlp/yt-dlp), which uses [Deno](https://deno.com) as its JavaScript runtime. Both are downloaded once on first run from their official GitHub releases into the app's data folder, checksum-verified, and kept up to date automatically

## Setup

### 1. Install mpv

| | |
|---|---|
| macOS | `brew install mpv` |
| Debian/Ubuntu | `sudo apt install libmpv2` (or `libmpv1` on older releases) |
| Fedora | `sudo dnf install mpv-libs` |
| Windows | put `libmpv-2.dll` (from an mpv "dev" build) next to `Framebox.exe` |

The app also looks for the library next to its executable and, on macOS, in the bundle's `Frameworks` folder. Without it the app still opens and browses, and says what's missing when you play something.

### 2. Create a Google OAuth client (once)

The app signs in with Google's device-code flow, which needs an OAuth client of your own.

1. Open [Google Cloud Console](https://console.cloud.google.com/) and create a project.
2. In **APIs & Services → Library**, enable **YouTube Data API v3**.
3. In **Google Auth Platform → Branding**, choose **External** and fill in the app name, support email, home page and privacy policy links.
4. In **Audience**, click **Publish app**. Apps left in *Testing* must sign in again every 7 days.
5. In **Clients → Create client**, choose **TVs and Limited Input devices**, then **Download JSON**.
6. Save the file as `oauth_client.json` in the repository root. It is git-ignored and is compiled into your build, so your users only ever see "Sign in with Google".

You can use the environment variables `FRAMEBOX_CLIENT_ID` and `FRAMEBOX_CLIENT_SECRET` instead of the file.

> For installed apps Google treats the client secret as non-confidential, but keep it out of version control anyway. Until Google verifies your app, users see an "unverified app" screen once (**Advanced → Go to …**), and at most 100 accounts can sign in.

### 3. Build

You need a recent stable [Rust](https://rustup.rs) toolchain.

```sh
cargo run --release
```

On Linux, install the development packages first (Debian/Ubuntu names):

```sh
sudo apt install pkg-config libdbus-1-dev libfontconfig1-dev libxkbcommon-dev libwayland-dev
```

### 4. Package

```sh
scripts/bundle-macos.sh   # macOS: target/release/Framebox.app (bundles libmpv if dylibbundler is installed)
scripts/build-docker.sh   # Linux x86_64 + Windows x64 in Docker (works from a Mac)
scripts/package.sh        # zips/tarballs into dist/
```

## Where things are stored

| | macOS | Linux | Windows |
|---|---|---|---|
| Settings, sign-in, open tabs | `~/Library/Application Support/framebox` | `~/.config/framebox` | `%APPDATA%\framebox` |
| yt-dlp, Deno | same as settings, `bin/` | `~/.local/share/framebox/bin` | `%APPDATA%\framebox\bin` |
| Thumbnail cache | `~/Library/Caches/framebox` | `~/.cache/framebox` | `%LOCALAPPDATA%\framebox` |

Sign-in tokens are stored only on your computer, readable by your user only. To sign out, use the account menu in the app, or delete the settings folder.

## Status

Early beta. Builds are unsigned: on macOS open the app with right-click → Open the first time, and on Windows choose **More info → Run anyway** if SmartScreen warns.

The `docs/` folder hosts the app's home page and privacy policy (GitHub Pages).
