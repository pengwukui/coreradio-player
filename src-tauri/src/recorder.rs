use crate::config::Config;
use crate::library::{now_ms, Song};
use crate::logging;
use crate::mp3::{find_clean_mp3_region, parse_frame_header, parse_icy_title};
use crate::state::{AppState, ConnStatus, RecorderStatus};
use futures::StreamExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

/// 头部对齐缓冲上限:超过此长度仍找不到合法 MP3 帧头则放弃对齐(防无限累积)。
/// 正常垃圾 ≤417 字节(128kbps 一帧),1MB ≈ 64 秒无帧头,属异常。
const ALIGN_CAP: usize = 1024 * 1024;

/// ICY 解析相位
#[derive(PartialEq, Clone, Copy)]
enum Phase {
    Audio,
    MetaLength,
    Metadata,
}

/// 每连接的解析状态(每次新建连接时重置;metaint 对齐从新流头开始)
struct ParseState {
    audio_accum: usize,
    phase: Phase,
    meta_remaining: usize,
    meta_buf: Vec<u8>,
}

impl ParseState {
    fn new() -> Self {
        Self {
            audio_accum: 0,
            phase: Phase::Audio,
            meta_remaining: 0,
            meta_buf: Vec::new(),
        }
    }
}

/// 当前曲目缓冲。**仅 Manager 持有**:跨断连/连接切换保留(续接录制,不结算半截造成碎片)
struct SongBuf {
    chunks: Vec<u8>,
    len: usize,
    title: Option<String>,
    song_start: u64,
}

impl SongBuf {
    fn new() -> Self {
        Self {
            chunks: Vec::new(),
            len: 0,
            title: None,
            song_start: now_ms(),
        }
    }
}

/// ICY 分帧输出:干净音频块 / 一条完整元数据原文
enum FrameOut {
    Audio(Vec<u8>),
    Meta(String),
}

/// ICY 数据状态机(移植自原 process_chunk,改为输出到 out 队列,不直接入库)。
/// 每个连接任务各自持有一份 ParseState,分帧互不干扰。
fn frame_slice(bytes: &[u8], metaint: u32, parse: &mut ParseState, out: &mut Vec<FrameOut>) {
    if metaint == 0 {
        // 服务器未提供元数据间隔:全部当作音频
        out.push(FrameOut::Audio(bytes.to_vec()));
        return;
    }

    let metaint = metaint as usize;
    let mut buf: &[u8] = bytes;

    while !buf.is_empty() {
        match parse.phase {
            Phase::Audio => {
                let need = metaint.saturating_sub(parse.audio_accum);
                let take = std::cmp::min(buf.len(), need);
                if take > 0 {
                    out.push(FrameOut::Audio(buf[..take].to_vec()));
                }
                parse.audio_accum += take;
                buf = &buf[take..];
                if parse.audio_accum >= metaint {
                    parse.phase = Phase::MetaLength;
                }
            }
            Phase::MetaLength => {
                let n = buf[0];
                buf = &buf[1..];
                if n == 0 {
                    // 本周期无元数据
                    parse.audio_accum = 0;
                    parse.phase = Phase::Audio;
                } else {
                    parse.meta_remaining = (n as usize) * 16;
                    parse.meta_buf.clear();
                    parse.phase = Phase::Metadata;
                }
            }
            Phase::Metadata => {
                let take = std::cmp::min(buf.len(), parse.meta_remaining);
                parse.meta_buf.extend_from_slice(&buf[..take]);
                parse.meta_remaining -= take;
                buf = &buf[take..];
                if parse.meta_remaining == 0 {
                    let meta_str = String::from_utf8_lossy(&parse.meta_buf).to_string();
                    out.push(FrameOut::Meta(meta_str));
                    parse.audio_accum = 0;
                    parse.phase = Phase::Audio;
                    parse.meta_buf.clear();
                }
            }
        }
    }
}

/// 连接任务 → Manager 的事件
enum ConnEvent {
    /// 连接建立成功(含 metaint 与是否使用备用地址)
    Connected {
        id: usize,
        url: String,
        metaint: u32,
        using_fallback: bool,
    },
    /// 一段干净音频(仅活跃连接的数据入库,热备连接的数据被 Manager 丢弃以保活)
    Audio { id: usize, data: Vec<u8> },
    /// 一条已解析的曲目标题
    Title { id: usize, title: String },
    /// 连接断开(流结束/出错/看门狗),任务随后自行退避重连
    Dead { id: usize, reason: String },
    /// 任务退出(仅在应用停止时)
    Gone { id: usize },
}

/// Manager 侧的连接档案(状态/统计/断连分析用)
struct ConnInfo {
    id: usize,
    /// idle | connecting | connected | reconnecting | stopped
    state: String,
    url: String,
    active: bool,
    using_fallback: bool,
    metaint: u32,
    attempt: u32,
    /// 该连接最近看到的标题(晋升时与当前曲目比对:同题静默续接,异题结算旧曲)
    known_title: Option<String>,
    last_audio_ms: u64,
    last_drop_ms: u64,
    drops: u32,
    last_error: Option<String>,
}

/// 多连接录制器:Manager 持有曲目缓冲与共享状态,N 个连接任务并行拉流。
/// 1 条活跃连接入库,其余热备(保持连接、跟踪标题、丢弃音频);
/// 活跃连接断开时立即提拔最近收到音频的热备连接,间隙毫秒级。
/// 每次断连输出原始事件与断连分析(同时断连 → 服务器/本机网络;不同时 → 连接级)。
pub struct Recorder {
    state: AppState,
    stopped: Arc<AtomicBool>,
    client: reqwest::Client,
    song: SongBuf,
    conns: Vec<ConnInfo>,
    active: Option<usize>,
    tx: mpsc::Sender<ConnEvent>,
    rx: mpsc::Receiver<ConnEvent>,
}

impl Recorder {
    pub fn new(state: AppState, stopped: Arc<AtomicBool>) -> Self {
        let client = reqwest::Client::builder()
            .user_agent(state.config.user_agent.clone())
            .connect_timeout(Duration::from_secs(15))
            .build()
            .expect("构建 reqwest 客户端失败");
        let n = state.config.parallel_connections.clamp(1, 8);
        let (tx, rx) = mpsc::channel::<ConnEvent>(512);
        let conns = (0..n)
            .map(|id| ConnInfo {
                id,
                state: "idle".to_string(),
                url: state.config.stream_url.clone(),
                active: false,
                using_fallback: false,
                metaint: 0,
                attempt: 0,
                known_title: None,
                last_audio_ms: 0,
                last_drop_ms: 0,
                drops: 0,
                last_error: None,
            })
            .collect();
        Self {
            state,
            stopped,
            client,
            song: SongBuf::new(),
            conns,
            active: None,
            tx,
            rx,
        }
    }

    /// Manager 主循环:派生 N 个连接任务,事件驱动处理直到 stopped
    pub async fn run(mut self) {
        let n = self.conns.len();
        logging::info(&format!("[录] 录制器启动:并行连接数 = {}", n));
        self.set_status(|s| s.state = "connecting".to_string());
        self.push_status();

        for id in 0..n {
            let st = self.state.clone();
            let stop = self.stopped.clone();
            let client = self.client.clone();
            let tx = self.tx.clone();
            tokio::spawn(async move {
                conn_task(id, st, stop, client, tx).await;
            });
        }

        loop {
            if self.stopped.load(Ordering::Relaxed) {
                break;
            }
            // 200ms 超时唤醒:无事件时仅检查停止标志
            match tokio::time::timeout(Duration::from_millis(200), self.rx.recv()).await {
                Err(_elapsed) => continue,
                Ok(None) => break, // 所有任务已退出
                Ok(Some(ev)) => self.handle_event(ev),
            }
        }

        for c in self.conns.iter_mut() {
            c.state = "stopped".to_string();
            c.active = false;
        }
        self.active = None;
        self.set_status(|s| s.state = "stopped".to_string());
        self.push_status();
        logging::info("[录] 录制器已停止");
    }

    fn handle_event(&mut self, ev: ConnEvent) {
        match ev {
            ConnEvent::Connected {
                id,
                url,
                metaint,
                using_fallback,
            } => {
                let c = &mut self.conns[id];
                c.state = "connected".to_string();
                c.url = url.clone();
                c.metaint = metaint;
                c.using_fallback = using_fallback;
                c.last_error = None;
                c.attempt = 0;
                logging::info(&format!(
                    "[连接#{}] 已连接 {}(icy-metaint={})",
                    id,
                    url,
                    metaint
                ));
                if self.active.is_none() {
                    // 无活跃连接:直接提拔(首条连上的,或全灭后唯一恢复的)
                    self.promote(id);
                } else {
                    self.sync_top_level();
                    self.push_status();
                }
            }
            ConnEvent::Audio { id, data } => {
                self.conns[id].last_audio_ms = now_ms();
                if self.active == Some(id) {
                    if !data.is_empty() {
                        self.song.chunks.extend_from_slice(&data);
                        self.song.len += data.len();
                    }
                    self.check_max_song();
                }
                // 非活跃连接的音频:丢弃(热备保活,不重复入库)
                self.push_status();
            }
            ConnEvent::Title { id, title } => {
                self.conns[id].known_title = Some(title.clone());
                if self.active == Some(id) {
                    self.handle_title(&title);
                } else {
                    logging::debug(&format!("[连接#{}] 热备收到标题: {}", id, title));
                }
                self.push_status();
            }
            ConnEvent::Dead { id, reason } => {
                self.handle_dead(id, reason);
            }
            ConnEvent::Gone { id } => {
                self.conns[id].state = "stopped".to_string();
                self.conns[id].active = false;
                if self.active == Some(id) {
                    self.active = None;
                }
                self.sync_top_level();
                self.push_status();
            }
        }
    }

    /// 连接断开:记录、输出原始事件、断连分析;若为活跃连接则提拔热备
    fn handle_dead(&mut self, id: usize, reason: String) {
        let now = now_ms();
        {
            let c = &mut self.conns[id];
            c.state = "reconnecting".to_string();
            c.drops += 1;
            c.last_error = Some(reason.clone());
            c.last_drop_ms = now;
            c.active = false;
        }
        logging::warn(&format!(
            "[连接#{}] 断开: {}(累计 {} 次)",
            id,
            reason,
            self.conns[id].drops
        ));
        let verdict = self.analyze_disconnect(id, now);
        logging::warn(&format!("[断连分析] {}", verdict));

        if self.active == Some(id) {
            self.active = None;
            // 提拔最近收到音频的热备连接(平手取小 id)
            let best_id = self
                .conns
                .iter()
                .filter(|c| c.id != id && c.state == "connected")
                .max_by_key(|c| (c.last_audio_ms, std::cmp::Reverse(c.id)))
                .map(|c| c.id);
            match best_id {
                Some(bid) => {
                    self.promote(bid);
                    return;
                }
                None => {
                    logging::warn("[录] 无可用热备连接,等待任意连接恢复");
                }
            }
        }
        self.sync_top_level();
        self.push_status();
    }

    /// 断连分析:以死掉的连接为基准,看其余连接在 ±5s 窗口内的状态,
    /// 判断是全局断连(服务器/本机网络)还是连接级/错峰断连。
    fn analyze_disconnect(&self, dead_id: usize, now: u64) -> String {
        const WINDOW: u64 = 5_000;
        let others: Vec<&ConnInfo> = self
            .conns
            .iter()
            .filter(|c| c.id != dead_id && c.state != "stopped")
            .collect();
        if others.is_empty() {
            return "单连接,无对比对象".to_string();
        }
        let mut alive = 0usize;
        let mut dropped = 0usize;
        let mut unknown = 0usize;
        for c in &others {
            let audio_ok = c.last_audio_ms != 0 && now.saturating_sub(c.last_audio_ms) <= WINDOW;
            let drop_ok = c.last_drop_ms != 0 && now.saturating_sub(c.last_drop_ms) <= WINDOW;
            if audio_ok {
                alive += 1;
            } else if drop_ok {
                dropped += 1;
            } else {
                unknown += 1;
            }
        }
        let n = others.len();
        if alive == n {
            format!(
                "非同时断连:其余 {} 条连接均仍在正常收音频,疑似单连接问题(服务器踢流/本地 socket 异常)",
                n
            )
        } else if alive == 0 && dropped == n {
            format!(
                "全局断连:其余 {} 条连接也在 5 秒窗口内断开,疑似服务器端或本机网络问题",
                n
            )
        } else if alive > 0 {
            format!(
                "错峰断连:存活 {} / 断开 {} / 未知 {},连接分批断开",
                alive, dropped, unknown
            )
        } else {
            format!("均无数据:断开 {} / 未知 {}", dropped, unknown)
        }
    }

    /// 提拔 id 连接为活跃:与当前曲目比对标题,同题静默续接,异题结算旧曲
    fn promote(&mut self, id: usize) {
        if let Some(old) = self.active {
            if old != id {
                self.conns[old].active = false;
            }
        }
        self.active = Some(id);
        self.conns[id].active = true;
        let known = self.conns[id].known_title.clone();
        let url = self.conns[id].url.clone();
        let using_fallback = self.conns[id].using_fallback;
        logging::info(&format!("[录] 提拔连接#{} 为活跃连接({})", id, url));

        match known {
            None => {
                // 热备未见元数据:保持当前曲目,待其首个标题事件自然处理
            }
            Some(t) => {
                let cur = self.song.title.clone();
                match cur {
                    None => {
                        self.song.title = Some(t.clone());
                        self.set_status(|s| s.current_title = Some(t.clone()));
                    }
                    Some(c) if c == t => {
                        logging::info(&format!("[录] 晋升标题一致《{}》,静默续接", c));
                    }
                    Some(c) => {
                        logging::warn(&format!(
                            "[录] 晋升标题不同:当前《{}》→ 热备《{}》,结算旧曲",
                            c, t
                        ));
                        self.finalize_song("promotion-title-change");
                        self.song.title = Some(t.clone());
                        self.song.song_start = now_ms();
                        self.set_status(|s| s.current_title = Some(t.clone()));
                    }
                }
            }
        }

        self.set_status({
            let metaint = self.conns[id].metaint;
            move |s| {
                s.state = "connected".to_string();
                s.url = url.clone();
                s.using_fallback = using_fallback;
                s.metaint = metaint;
                s.connected_at = Some(now_ms());
                s.attempt = 0;
                s.last_error = None;
            }
        });
        self.push_status();
    }

    /// 处理一条活跃连接的标题(移植自原 handle_metadata)
    fn handle_title(&mut self, new_title: &str) {
        if new_title.is_empty() {
            return;
        }
        let current = self.song.title.clone();
        if current.is_none() {
            // 首个元数据:确立标题,不切分(开头音频属于这首歌)
            self.song.title = Some(new_title.to_string());
            self.set_status(|s| s.current_title = Some(new_title.to_string()));
            logging::debug(&format!("[录] 首个标题: {}", new_title));
        } else if current.as_deref() != Some(new_title) {
            // 曲目变化:结算上一首,开始新一首
            self.finalize_song("title-change");
            self.song.title = Some(new_title.to_string());
            self.song.song_start = now_ms();
            self.set_status(|s| s.current_title = Some(new_title.to_string()));
            logging::debug(&format!("[录] 新标题: {}", new_title));
        }
        // 同一首歌:不切分
    }

    fn check_max_song(&mut self) {
        let elapsed = now_ms().saturating_sub(self.song.song_start);
        if elapsed > self.state.config.max_song_ms {
            logging::debug("[录] 达到单曲最大时长,强制切分");
            self.finalize_song("max-duration");
        }
    }

    /// 结算当前曲目:按帧边界切出干净数据,过短则丢弃,否则入库(移植自原 finalize_song)
    fn finalize_song(&mut self, reason: &str) {
        if self.song.len == 0 {
            self.song.chunks.clear();
            self.song.len = 0;
            self.song.song_start = now_ms();
            return;
        }

        let started_at = self.song.song_start;
        let full = std::mem::take(&mut self.song.chunks);
        let (start, end) = find_clean_mp3_region(&full);
        let data = full[start..end].to_vec();

        self.song.len = 0;
        self.song.song_start = now_ms();

        if data.is_empty() {
            return;
        }

        // 低于最小时长的片段(断流残留/元数据抖动)不落盘
        let min_bytes = self.state.config.min_song_bytes();
        if (data.len() as u64) < min_bytes {
            logging::debug(&format!(
                "[录] 丢弃短片段: {} 字节 < {} ({})",
                data.len(),
                min_bytes,
                reason
            ));
            return;
        }

        let title = self
            .song
            .title
            .clone()
            .unwrap_or_else(|| "未知曲目".to_string());
        let song = Song {
            title,
            data,
            started_at,
            reason: reason.to_string(),
        };
        logging::info(&format!("[录] 结算歌曲({} 字节, {})", song.data.len(), reason));

        let mut lib = self
            .state
            .library
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        match lib.add_song(song) {
            Ok(entry) => logging::info(&format!(
                "[录] #{} 《{}》 {} KB · 约{}s",
                entry.id, entry.title, entry.size / 1024, entry.duration_sec
            )),
            Err(e) => logging::error(&format!("[录] 保存失败: {}", e)),
        }
    }

    /// 顶层状态同步:state 由是否有连接存活决定,url/metaint 等镜像活跃连接
    fn sync_top_level(&mut self) {
        let any_connected = self.conns.iter().any(|c| c.state == "connected");
        let top_state = if any_connected {
            "connected"
        } else {
            "reconnecting"
        };
        let active = self.active;
        if let Ok(mut s) = self.state.status.write() {
            s.state = top_state.to_string();
            if let Some(id) = active {
                let c = &self.conns[id];
                s.url = c.url.clone();
                s.using_fallback = c.using_fallback;
                s.metaint = c.metaint;
                s.attempt = c.attempt;
                s.last_error = c.last_error.clone();
            }
        }
    }

    fn set_status<F: FnOnce(&mut RecorderStatus)>(&self, f: F) {
        if let Ok(mut s) = self.state.status.write() {
            f(&mut s);
        }
    }

    fn push_status(&self) {
        let conns: Vec<ConnStatus> = self
            .conns
            .iter()
            .map(|c| ConnStatus {
                id: c.id,
                state: c.state.clone(),
                url: c.url.clone(),
                active: c.active,
                last_audio_ms: c.last_audio_ms,
                drops: c.drops,
                last_error: c.last_error.clone(),
            })
            .collect();
        if let Ok(mut s) = self.state.status.write() {
            s.connections = conns;
        }
    }
}

/// 单条连接任务:独立连接/分帧/看门狗/退避重连,事件上报给 Manager。
/// 任务不感知自己是否活跃——音频一律上报,由 Manager 决定入库或丢弃。
async fn conn_task(
    id: usize,
    state: AppState,
    stopped: Arc<AtomicBool>,
    client: reqwest::Client,
    tx: mpsc::Sender<ConnEvent>,
) {
    let main_url = state.config.stream_url.clone();
    let fb_url = state.config.fallback_stream_url.clone();
    let socket_timeout = Duration::from_millis(state.config.socket_timeout_ms);
    let mut attempt: u32 = 0;
    let mut use_fallback = false;

    loop {
        if stopped.load(Ordering::Relaxed) {
            let _ = tx.send(ConnEvent::Gone { id }).await;
            return;
        }
        let url = if use_fallback && !fb_url.is_empty() {
            fb_url.clone()
        } else {
            main_url.clone()
        };
        logging::debug(&format!(
            "[连接#{}] 连接中 -> {}{}",
            id,
            url,
            if use_fallback { " (备用)" } else { "" }
        ));

        let mut parse = ParseState::new();
        // 新连接从任意字节偏移接入(非帧对齐),开头有半截帧垃圾(≤约417字节)。
        // 垃圾若进入歌曲缓冲区,结算时会在垃圾处截断、丢失重连后的全部音频。
        // 因此每条新连接先对齐到第一个合法帧头再上报音频,开头垃圾丢弃。
        let mut align_buf: Vec<u8> = Vec::new();
        let mut aligned = false;

        // 连接(带超时);失败则直接进入退避
        let send_fut = client
            .get(&url)
            .header("Icy-MetaData", "1")
            .header("Connection", "keep-alive")
            .header("Accept", "*/*")
            .send();
        let resp = match tokio::time::timeout(socket_timeout, send_fut).await {
            Err(_elapsed) => Err("connect timeout".to_string()),
            Ok(Err(e)) => Err(e.to_string()),
            Ok(Ok(resp)) => Ok(resp),
        };

        let reason = match resp {
            Ok(resp) => {
                // 连接成功:重置重试计数
                attempt = 0;
                let metaint = resp
                    .headers()
                    .get("icy-metaint")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| s.trim().parse::<u32>().ok())
                    .unwrap_or(0);
                let _ = tx
                    .send(ConnEvent::Connected {
                        id,
                        url: url.clone(),
                        metaint,
                        using_fallback: use_fallback,
                    })
                    .await;

                let mut stream = resp.bytes_stream();
                let mut out: Vec<FrameOut> = Vec::new();
                let reason = loop {
                    if stopped.load(Ordering::Relaxed) {
                        break "stopped".to_string();
                    }
                    // 看门狗:超过 socket_timeout 无任何数据 → 判定假死,断开重连
                    match tokio::time::timeout(socket_timeout, stream.next()).await {
                        Err(_elapsed) => break "watchdog: no data".to_string(),
                        Ok(None) => break "stream ended".to_string(),
                        Ok(Some(Err(e))) => break e.to_string(),
                        Ok(Some(Ok(bytes))) => {
                            out.clear();
                            frame_slice(&bytes, metaint, &mut parse, &mut out);
                            for item in out.drain(..) {
                                match item {
                                    FrameOut::Audio(data) => {
                                        if aligned {
                                            if tx.send(ConnEvent::Audio { id, data }).await.is_err()
                                            {
                                                return; // Manager 已退出
                                            }
                                        } else {
                                            // 头部对齐:累积到找到第一个合法帧头,丢弃之前垃圾
                                            align_buf.extend_from_slice(&data);
                                            let mut start = usize::MAX;
                                            for i in 0..align_buf.len().saturating_sub(3) {
                                                if parse_frame_header(&align_buf, i).is_some() {
                                                    start = i;
                                                    break;
                                                }
                                            }
                                            if start != usize::MAX {
                                                let out = align_buf[start..].to_vec();
                                                align_buf.clear();
                                                aligned = true;
                                                if tx
                                                    .send(ConnEvent::Audio { id, data: out })
                                                    .await
                                                    .is_err()
                                                {
                                                    return;
                                                }
                                            } else if align_buf.len() > ALIGN_CAP {
                                                // 异常:长时间无合法帧头,放弃对齐全量上报(防缓冲无限增长)
                                                logging::warn(&format!(
                                                    "[连接#{}] {} 字节内无合法 MP3 帧头,放弃头部对齐",
                                                    id,
                                                    align_buf.len()
                                                ));
                                                let out = std::mem::take(&mut align_buf);
                                                aligned = true;
                                                if !out.is_empty()
                                                    && tx.send(ConnEvent::Audio { id, data: out })
                                                        .await
                                                        .is_err()
                                                {
                                                    return;
                                                }
                                            }
                                            // 未找到帧头且未达上限:继续累积,暂不上报
                                        }
                                    }
                                    FrameOut::Meta(s) => {
                                        if let Some(t) = parse_icy_title(&s) {
                                            let t = t.trim().to_string();
                                            if !t.is_empty()
                                                && tx.send(ConnEvent::Title { id, title: t })
                                                    .await
                                                    .is_err()
                                            {
                                                return;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                };
                reason
            }
            Err(e) => e,
        };

        if stopped.load(Ordering::Relaxed) {
            let _ = tx.send(ConnEvent::Gone { id }).await;
            return;
        }

        // 断开:上报 Manager(分析 + 可能提拔热备),然后自行退避重连补位
        let _ = tx.send(ConnEvent::Dead { id, reason: reason.clone() }).await;
        attempt += 1;
        if attempt >= 3 && !use_fallback && !fb_url.is_empty() {
            use_fallback = true;
            logging::info(&format!(
                "[连接#{}] 连续失败 {} 次,切换备用地址",
                id, attempt
            ));
        }
        let delay = backoff_delay(&state.config, attempt);
        logging::debug(&format!(
            "[连接#{}] 重连 #{} 于 {}ms 后({})",
            id,
            attempt,
            delay.as_millis(),
            reason
        ));
        tokio::time::sleep(delay).await;
    }
}

/// 指数退避 + 抖动:min * 2^(attempt-1),上限 max,乘 0.5~1.0 随机
fn backoff_delay(cfg: &Config, attempt: u32) -> Duration {
    let exp = 2u64.saturating_pow(attempt.saturating_sub(1));
    let base = cfg
        .reconnect_min_delay_ms
        .saturating_mul(exp)
        .min(cfg.reconnect_max_delay_ms);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    let jitter = 0.5 + ((nanos % 1000) as f64 / 1000.0) * 0.5;
    let ms = ((base as f64) * jitter).round() as u64;
    Duration::from_millis(ms.max(1))
}