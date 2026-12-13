Framebox — beta

Before you start
- Install mpv's library:
    macOS: brew install mpv
    Debian/Ubuntu: sudo apt install libmpv2
    Fedora: sudo dnf install mpv-libs
    Windows: libmpv-2.dll is next to Framebox.exe in this zip (if not, get it
    from an mpv "dev" build and put it there)

First launch
- Click "Sign in with Google", enter the code shown on google.com/device and
  pick your account. Google shows an "unverified app" screen: click
  Advanced -> Go to Framebox. This is expected for this private beta.
- The first video after the very first launch takes a bit longer: the app
  downloads its streaming helpers once (yt-dlp and Deno, about 95 MB).
- The quality in use is shown in the player. Higher-bitrate formats appear
  only when your account has them.

Tabs
- Middle-click, Ctrl/Cmd-click or right-click -> "Open in new tab".
- A video opened in a background tab starts when you first switch to it.

macOS
- Unzip, move "Framebox.app" to Applications.
- First open: right-click the app -> Open -> Open (the beta is not signed).

Windows
- Unzip anywhere and run "Framebox.exe".
- If SmartScreen warns: More info -> Run anyway (the beta is not signed).

Linux (x86_64, glibc 2.35+: Ubuntu 22.04+, Debian 12+, Fedora 36+)
- Extract, then run ./install.sh (or just run ./framebox).

Keys: Space/K play/pause, J/L -/+10 s, F full screen, Ctrl/Cmd+T new tab,
Ctrl/Cmd+W close tab, Ctrl+Tab next tab, Esc leaves full screen.
