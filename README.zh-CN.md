# CoreRadio Player

> 一个桌面播放器：在本地滚动缓存 CORE RADIO 直播流，并让你像拖动时间轴一样回看最近一小时。

[English docs](README.md)

## ⬇️ 下载

**[CoreRadioPlayer-1.0.0-win-x64-portable.zip](https://github.com/pengwukui/coreradio-player/releases/download/v1.0.0/CoreRadioPlayer-1.0.0-win-x64-portable.zip)** —— Windows x64 免安装版（约 3.5 MB），解压即用。

解压后直接运行 `coreradio-player.exe`。全部版本见 [Releases 页面](https://github.com/pengwukui/coreradio-player/releases/tag/v1.0.0)。

## 为什么做这个

我经常在睡午觉的时候听 CORE RADIO，但网页版经常断连，导致我睡觉中提早清醒（公司有点吵，必须听歌才能睡着）。所以才做了这么个“不会断连”的听歌工具。

## 功能简介

CoreRadio Player 在后台连接 CORE RADIO 直播流并进行录制，自动把音频切分成一首首独立的歌曲，并在本地保留约 **一小时** 的滚动缓存。于是你可以：

- 收听直播流
- 在交互式时间轴上**向前回拖**，回看缓存的一小时内容
- 在播放列表中点击任意歌曲，跳转到它被录制的时刻
- 直播中断时自动重连，继续收听

全部在本地运行——应用内嵌了自己的 Web 服务并直接提供播放器页面，运行时不依赖任何外部服务。

## 特性

- 🎧 **自动连接与自动重连**：指数退避，断流后自动恢复
- ✂️ **按帧精确切歌**：在 MP3 帧边界上把数据流切分成干净的歌曲文件
- 💾 **约 1 小时滚动缓存**：按总大小自动清理旧内容
- ⏪ **回看时间轴**：向前回拖最多一小时，从任意位置开始收听
- 📜 **播放列表**：新→旧排列，点击某行即跳转到对应时间点
- 🔁 **并行冗余连接**：1 个活跃 + N-1 个热备，切换无感
- 🖥️ **系统托盘**：关闭窗口即最小化到托盘
- 🌐 **本地 Web 服务**：播放器在 `http://127.0.0.1:<端口>/` 提供
- 🗣️ **中英双语界面**：中文 / English，跟随系统语言或手动设置

## 技术栈

- **桌面壳：** [Tauri 2](https://tauri.app) + Rust
- **后端：** 内嵌 [axum](https://github.com/tokio-rs/axum) HTTP 服务（流录制、缓存、播放列表、配置、歌曲与直播流代理）
- **前端：** 单个自包含的 HTML/CSS/JS 文件，无需构建
- **MP3：** 用 Rust 手写的帧解析器 + ICY 元数据解析器

## 环境要求

- [Node.js](https://nodejs.org) >= 18
- [pnpm](https://pnpm.io)
- [Rust](https://rustup.rs)（stable；Windows 上使用 MSVC 工具链）
- Tauri CLI（`pnpm install` 时自动安装）

## 快速开始

```bash
# 安装依赖
pnpm install

# 开发模式运行
pnpm dev

# 构建 Windows 安装包（NSIS）
pnpm build

# 构建免安装版（单 exe + zip，无安装器）
pnpm build:portable
```

免安装版会在 `dist-portable/` 下生成 zip。解压后直接运行 `coreradio-player.exe`，其数据存放在可执行文件旁的 `app-data/` 目录。

## 配置

点击右上角 **设置**（⚙ 按钮）可调整：

| 配置项 | 说明 |
|---|---|
| 缓存目录 | 录制歌曲的存放位置（留空为默认） |
| 缓存上限 (MB) | 滚动缓存的总大小上限 |
| 主数据流地址 | 主音频流 |
| 备用地址 | 主地址持续失败时使用 |
| 本地端口 | 内嵌 Web 服务的端口 |
| 单曲最小时长 (秒) | 低于此时长的碎片会被丢弃 |
| 并行连接数 (1-8) | 1 个活跃 + N-1 个热备 |
| 输出详细日志 | 写入详细日志 |
| 界面语言 | 界面语言（跟随系统 / 中文 / English） |

大部分配置在重启应用后生效。配置文件为应用数据目录下的 `config.json`。

## 数据目录

- **安装版 / 开发版：** `%APPDATA%\com.coreradio.player\`
- **免安装版：** 可执行文件旁的 `app-data\`

其中包含 `cache\`（歌曲 + `playlist.json`）、`logs\player.log` 和 `config.json`。

## 项目结构

```
public/                  # 播放器界面（单个 HTML 文件）
src-tauri/               # Rust 后端（Tauri 应用 + axum 服务）
  src/
    lib.rs               # 应用入口：配置、Web 服务、录制器、窗口、托盘
    recorder.rs          # 流录制器（含自动重连）
    mp3.rs               # MP3 帧 + ICY 元数据解析
    library.rs           # 缓存库 + 播放列表持久化
    web.rs               # HTTP 路由与直播流代理
    config.rs            # 配置
    logging.rs           # 滚动日志文件
scripts/
  pack-portable.js       # 将 release 产物打包为免安装 zip
```

## 许可

[MIT](LICENSE) © pengwukui