# CoreRadio Player

> A desktop player that keeps a rolling local cache of the CORE RADIO stream and lets you replay the last hour like a timeline.

[中文文档 / Chinese docs](README.zh-CN.md)

## ⬇️ Download

**[CoreRadioPlayer-1.0.0-win-x64-portable.zip](https://github.com/pengwukui/coreradio-player/releases/download/v1.0.0/CoreRadioPlayer-1.0.0-win-x64-portable.zip)** — Windows x64 portable build, no installation required (~3.5 MB).

Extract the zip and run `coreradio-player.exe`. All versions: [Releases](https://github.com/pengwukui/coreradio-player/releases/tag/v1.0.0).

## Why I built this

I usually listen to CORE RADIO during my afternoon nap, but the web version keeps disconnecting and ends up waking me up way too early. The office is a bit noisy, so I need something playing to fall asleep — that's why I made this tool: a player that simply never drops the connection.

## What it does

CoreRadio Player connects to the CORE RADIO live stream in the background, records it, and automatically splits the audio into individual songs. It keeps about **one hour** of audio in a rolling local cache, so you can:

- Listen to the live stream
- **Scrub back** through the cached hour on an interactive timeline
- Jump to any song in the playlist at its exact recording time
- Keep listening even when the stream drops (auto-reconnect)

Everything runs locally — the app embeds its own web server and serves the player UI, so there are no external runtime dependencies.

## Features

- 🎧 **Auto-connect & auto-reconnect** to the live stream with exponential backoff
- ✂️ **Frame-accurate song splitting** — the stream is cut into clean MP3 files on frame boundaries
- 💾 **Rolling ~1 hour cache** with automatic size-based cleanup
- ⏪ **Replay timeline** — drag back up to an hour and listen from any point
- 📜 **Playlist** — newest first; click a row to jump to that moment
- 🔁 **Parallel redundant connections** — 1 active + N-1 hot standby, instant failover
- 🖥️ **System tray** — closing the window minimizes to tray
- 🌐 **Local web server** — the player is served at `http://127.0.0.1:<port>/`
- 🗣️ **Bilingual UI** — 中文 / English; follows the system language or set manually

## Tech stack

- **Desktop shell:** [Tauri 2](https://tauri.app) + Rust
- **Backend:** embedded [axum](https://github.com/tokio-rs/axum) HTTP server (stream recorder, cache, playlist, config, song & live-stream endpoints)
- **Frontend:** a single self-contained HTML/CSS/JS file, no build step
- **MP3:** custom frame parser + ICY metadata parser written in Rust

## Requirements

- [Node.js](https://nodejs.org) >= 18
- [pnpm](https://pnpm.io)
- [Rust](https://rustup.rs) (stable; on Windows use the MSVC toolchain)
- Tauri CLI (installed automatically via `pnpm install`)

## Getting started

```bash
# install dependencies
pnpm install

# run in development mode
pnpm dev

# build the Windows installer (NSIS)
pnpm build

# build a portable build (single exe + zip, no installer)
pnpm build:portable
```

The portable build outputs a zip under `dist-portable/`. Extract it and run `coreradio-player.exe` directly; its data is stored in an `app-data/` folder next to the executable.

## Configuration

Open **Settings** (the ⚙ button) to adjust:

| Setting | Description |
|---|---|
| Cache directory | Where recorded songs are stored (empty = default) |
| Cache limit (MB) | Rolling cache size cap |
| Primary stream URL | Main audio stream |
| Fallback URL | Used when the primary keeps failing |
| Local port | Port of the embedded web server |
| Min track length (sec) | Fragments shorter than this are discarded |
| Parallel connections (1-8) | 1 active + N-1 hot standby |
| Verbose logging | Write detailed logs |
| Language | UI language (auto / 中文 / English) |

Most settings take effect after restarting the app. The config file is `config.json` in the app data directory.

## Data directory

- **Installed / dev:** `%APPDATA%\com.coreradio.player\`
- **Portable:** `app-data\` next to the executable

Inside you'll find `cache\` (songs + `playlist.json`), `logs\player.log`, and `config.json`.

## Project layout

```
public/                  # player UI (single HTML file)
src-tauri/               # Rust backend (Tauri app + axum server)
  src/
    lib.rs               # app entry: config, web server, recorder, window, tray
    recorder.rs          # stream recorder with reconnection
    mp3.rs               # MP3 frame + ICY metadata parser
    library.rs           # cache library + playlist persistence
    web.rs               # HTTP routes & live-stream proxy
    config.rs            # configuration
    logging.rs           # rolling log file
scripts/
  pack-portable.js       # packs the release exe into a portable zip
```

## License

[MIT](LICENSE) © pengwukui