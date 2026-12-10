# Replay recorder

Turn it on from the replay button in the toolbar. It records the game in the foreground and saves the last minutes into `<library>/<game>/` with a hotkey (Alt+F10 by default; NVIDIA's overlay also uses it, so another key may be needed).

- **Games.** A game is a window covering its monitor, or a program listed under `games`. Recording follows the game in the foreground and continues while another window is in front. Each game's footage is kept when switching, and a save joins it.
- **Capture.** Fullscreen games are recorded from their monitor (DXGI Desktop Duplication), which leaves the game's own path to the display untouched, so there is no added input latency; recording pauses while the game is not in front. Games in a window use window capture. Nothing is loaded into the game. Encoded on the GPU (NVENC, AMF or Quick Sync; libx264 otherwise) as H.264, or HEVC where the GPU supports it.
- **Sound.** The game's process only, as loud as it plays (`full_volume` ignores the volume mixer). The microphone can be mixed in, or recorded on a second track that the editor can leave out.
- **Bookmarks.** Alt+F8 marks the moment. Saved replays get a chapter at each mark; the editor shows them on its track and M jumps to the next one.
- **Saving.** Segments are joined without re-encoding, usually within a second. A crashed or closed game can still be saved until another is recorded.
- **Buffer in memory.** Optional: the buffer stays in memory instead of being written to disk (13–40 Mbit/s while recording), using up to about 1.6 GB per game being recorded for 5 minutes. On Linux it goes to `/dev/shm`.
- **Tray.** With the recorder on, closing the window keeps ReplayRack recording in the notification area, which shows a notification when a replay is saved in the background. Click the icon to reopen the window; choose Exit there to quit. "Start with Windows" in the replay menu starts it in the notification area at sign-in.

## Linux

The recorder works in X11 (Xorg) and Wayland sessions.

| | Linux (X11) | Linux (Wayland) |
|---|---|---|
| Games | As on Windows: the active window when it covers its monitor, or a program listed under `games` (`game.exe` works for Wine and Proton games) | No foreground-window API: the granted screen is recorded while the recorder is on. Footage is named after the running game (a listed program, or one Steam launched), else "Desktop" |
| Capture | ffmpeg `x11grab`: the monitor for fullscreen games, the window otherwise | ScreenCast portal: the monitor (or window) picked once and remembered; its PipeWire stream is read by GStreamer and piped into ffmpeg |
| Encoding | NVENC or VA-API where available, libx264 otherwise | Same |
| Sound | With PipeWire, the game's own streams (found by its process tree or program name), the desktop's sound until they appear; without PipeWire, the desktop's sound. Microphone from the default input, mixed or on its own track | Same |
| Hotkeys | X key grabs | GlobalShortcuts portal (KDE Plasma, GNOME 48+); elsewhere the recorder says so, and saving works from the app and the tray |
| Bookmarks, saving | As on Windows | As on Windows |
| Needs | ffmpeg | ffmpeg, `gst-launch-1.0` with the PipeWire plugin (`gstreamer1.0-tools gstreamer1.0-pipewire` on Debian and Ubuntu), xdg-desktop-portal with the desktop's backend |
| Not yet | Tray, autostart | Tray, autostart; zero-copy GPU encoding (frames pass through system memory) |

Measured in a 4-core virtual machine without a GPU, 60 fps, libx264 (percent of one core):

| Session | Screen | Reader | ffmpeg | Recorder |
|---|---|---|---|---|
| X11 (`x11grab`) | 1280x720 | - | 32 % | 0.1 % |
| Wayland (PipeWire, GStreamer reader) | 1280x720 | 12 % | 25 % | 0.1 % |
| X11 (`x11grab`) | 1024x768 | - | 23 % | - |
| Wayland (PipeWire, GStreamer reader) | 1024x768 | 11 % | 21 % | - |

For comparison, an all-GStreamer pipeline (`pipewiresrc` to `x264enc`) took 25 % at 1024x768; the reader-plus-ffmpeg path costs about a third more and keeps one encoder command line, ring format and audio path for every platform.

## Cost

Measured with PresentMon on an RTX 5090, Overwatch at 2560x1440 during gameplay at its frame cap of about 225 fps, ReplayRack 0.6 recording at 120 fps (two sessions). Nothing runs while the recorder is off.

| | Without recording | ReplayRack |
|---|---|---|
| Average frame rate | 224.8 fps | 224.8 fps |
| 1 % low | 209 fps | 212 fps |
| Frames shown directly (Independent Flip) | 100 % | 100 % |
| Input to display | 1.8 ms | 2.6 ms |
| Game GPU time per frame | 1.5 ms | 1.7 ms |

Window capture, used before 0.5.2 for all games, made the compositor present the game and added visible mouse lag in fullscreen; it is now used only for games in a window.

ffmpeg uses 5–7 % of one CPU core and about 290 MB of memory; the buffer writes 13–40 Mbit/s depending on the scene (490 MB to 1.5 GB for 5 minutes). Saving a 30-second replay takes about 0.4 s, a 5-minute replay about 1.8 s. In the tray, ReplayRack uses about 30 MB and under 0.2 % of one core.

## Compared with NVIDIA Instant Replay and Medal

From the vendors' documentation.

| | ReplayRack | NVIDIA Instant Replay | Medal |
|---|---|---|---|
| Captures | The game's monitor while the game is in front (a window for windowed games) | The display | The game (own capture method; window capture optional) |
| Other windows | Not recorded | Recorded | Not recorded |
| Game sound | Game process only | All system sound | Game process |
| Microphone | Mixed in, or a separate track | Separate track available | Separate track available |
| GPUs | NVIDIA, AMD, Intel, or CPU | NVIDIA | NVIDIA, AMD, Intel, or CPU |
| Codecs | H.264, HEVC | H.264, HEVC, AV1 | H.264, HEVC, AV1 |
| Frame rate | 30, 60 or 120 fps (up to 240 in the config) | Up to 120 fps | Configurable |
| Replay length | 30 s to 20 min | Configurable | 15 s to 10 min, or custom |
| Account | None | None | Required |
| Source | Open | Closed | Closed |

## Configuration

`%APPDATA%\ReplayRack\config.toml` on Windows, `~/.config/replayrack/config.toml` on Linux. With `REPLAYRACK_HOME` set, the configuration and cache live in that folder instead (portable use, tests).

```toml
roots = ['D:\Videos\Clips']
mpv_path = "mpv"
sort = "date_desc"
hover_preview = true
save_mode = "fast"   # or "precise"

[recorder]           # Windows, Linux
enabled = false
seconds = 300
fps = 60
codec = "h264"       # or "hevc"
game_audio = true    # Linux without PipeWire: the desktop's sound
microphone = false
separate_microphone = false  # microphone on a second audio track
full_volume = false  # ignore the volume mixer
hotkey = "Alt+F10"
bookmark_hotkey = "Alt+F8"  # empty: off
save_sound = true
run_in_tray = true   # closing the window keeps recording
memory_buffer = false  # keep the buffer in memory instead of on disk
games = []           # programs that count as games in a window, such as "game.exe"
```
