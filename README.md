# ReplayRack

A fast library for game clips, with a built-in replay recorder. Browse clips by game, trim them, and save the last minutes of play with a hotkey.

![ReplayRack: browsing, searching and trimming clips](docs/demo.gif)

## Features

- **Library**: folders grouped by game, thumbnails, fuzzy search, stars, hover preview.
- **Editor**: trim without re-encoding, or frame-exact.
- **Export for Discord**: fits a clip to 10, 50 or 500 MB.
- **Replay recorder**: game-only sound, mic on its own track, bookmarks, same average FPS as without it in tests ([details](docs/recorder.md)).
- **Light**: under 15 MB, about 11 MB of memory, no CPU use when idle.

Windows and Linux (X11 and Wayland).

## Install

Download the latest [release](https://github.com/mscli/replayrack/releases) (a portable `.exe` or an AppImage). It needs [mpv](https://mpv.io) for playback and [ffmpeg](https://ffmpeg.org) for cutting, previews and recording. The app updates itself from the version button.

## Keys

| Key | Action |
|---|---|
| Enter | Edit |
| Ctrl+Enter | Open in mpv |
| `/` | Search |
| F2 / Del | Rename / Recycle Bin |
| Ctrl+C | Copy clip files |
| Alt+F10 | Save replay |
| Alt+F8 | Bookmark |

In the editor: Space play, I/O set in/out, `,`/`.` step a frame, M next bookmark, Enter save.

## Configuration

`%APPDATA%\ReplayRack\config.toml` (Windows) or `~/.config/replayrack/config.toml` (Linux). See [the recorder docs](docs/recorder.md#configuration) for all settings.

## Building

```
cargo run --release
```

Releases are built by GitHub Actions when a `v*` tag is pushed.

## License

[MIT](LICENSE)
