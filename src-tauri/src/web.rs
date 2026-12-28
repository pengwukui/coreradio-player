//! 本地 Web 服务(axum):内嵌播放器页面 + 状态/播放列表/配置 API +
//! 缓存歌曲文件服务(支持 Range)+ 直播流代理。
//!
//! 路由:
//!   GET /             -> 内嵌播放器页面
//!   GET /api/status   -> 连接状态 + 缓存统计
//!   GET /api/playlist -> 播放列表(新→旧)+ 统计
//!   GET /api/config   -> 当前配置
//!   PUT /api/config   -> 保存配置(重启后生效)
//!   GET /song/:file   -> 缓存歌曲(支持 Range/206)
//!   GET /live         -> 直播流代理(独立连接、不带 ICY、断线自动续接)

use crate::config::Config;
use crate::library::{now_ms, SongEntry, Stats};
use crate::logging;
use crate::state::{AppState, RecorderStatus};
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use futures::stream::unfold;
use futures::StreamExt;
use serde::Serialize;
use std::path::Path as StdPath;
use std::time::Duration;

/// 内嵌播放器页面(构建时打包进二进制,便携版无外部文件依赖)
const INDEX_HTML: &str = include_str!("../../public/index.html");

/// 构建路由。端口绑定与后台任务启动在装配层(lib.rs)完成。
pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/", get(index_handler))
        .route("/index.html", get(index_handler))
        .route("/api/status", get(api_status))
        .route("/api/playlist", get(api_playlist))
        .route("/api/config", get(api_get_config).put(api_put_config))
        .route("/song/:file", get(serve_song))
        .route("/live", get(live_handler))
        .fallback(fallback_handler)
        .with_state(state)
}

// ---------- 响应工具 ----------

fn json_headers() -> HeaderMap {
    let mut h = HeaderMap::new();
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    h
}

fn not_found() -> Response {
    Response::builder()
        .status(StatusCode::NOT_FOUND)
        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .body(Body::from("Not Found"))
        .unwrap()
}

async fn fallback_handler() -> Response {
    not_found()
}

async fn index_handler() -> Response {
    Response::builder()
        .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from(INDEX_HTML))
        .unwrap()
}

// ---------- API ----------

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct StatusResponse {
    connection: RecorderStatus,
    library: Stats,
    server_time: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PlaylistResponse {
    songs: Vec<SongEntry>,
    stats: Stats,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ConfigSaveResponse {
    ok: bool,
    restart_required: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

async fn api_status(State(state): State<AppState>) -> impl IntoResponse {
    let connection = state
        .status
        .read()
        .map(|g| g.clone())
        .unwrap_or_else(|p| p.into_inner().clone());
    let library = {
        let lib = state.library.lock().unwrap_or_else(|p| p.into_inner());
        lib.stats()
    };
    (
        json_headers(),
        Json(StatusResponse {
            connection,
            library,
            server_time: now_ms(),
        }),
    )
}

async fn api_playlist(State(state): State<AppState>) -> impl IntoResponse {
    let lib = state.library.lock().unwrap_or_else(|p| p.into_inner());
    let songs = lib.list();
    let stats = lib.stats();
    (json_headers(), Json(PlaylistResponse { songs, stats }))
}

async fn api_get_config(State(state): State<AppState>) -> impl IntoResponse {
    (json_headers(), Json(state.config.clone()))
}

async fn api_put_config(
    State(state): State<AppState>,
    Json(new_config): Json<Config>,
) -> impl IntoResponse {
    // 基本校验:端口与码率估算参数不能为 0,否则重启后服务不可用
    // 返回稳定错误码,由前端按当前语言翻译(避免界面出现中英混杂)
    let error = if new_config.port == 0 {
        Some("port_zero".to_string())
    } else if new_config.bytes_per_second == 0 {
        Some("bps_zero".to_string())
    } else {
        None
    };
    if let Some(err) = error {
        return (
            StatusCode::BAD_REQUEST,
            json_headers(),
            Json(ConfigSaveResponse {
                ok: false,
                restart_required: false,
                error: Some(err),
            }),
        );
    }
    match new_config.save(&state.config_path) {
        Ok(()) => (
            StatusCode::OK,
            json_headers(),
            Json(ConfigSaveResponse {
                ok: true,
                restart_required: true,
                error: None,
            }),
        ),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            json_headers(),
            Json(ConfigSaveResponse {
                ok: false,
                restart_required: false,
                error: Some(e.to_string()),
            }),
        ),
    }
}

// ---------- 缓存歌曲 ----------

/// Range 解析结果(与 Node 版 serveFile 逻辑对齐)
enum RangeSpec {
    /// 无 Range 或 Range 非法:返回完整文件
    Full,
    /// 有效区间 [start, end](闭区间)
    Partial(u64, u64),
    /// 区间不可满足:416
    Unsatisfiable,
}

/// 移植 Node 版正则 /bytes=(\d*)-(\d*)/ 的解析语义:
/// 找 "bytes=" 子串,取 '-' 前的数字为 start、其后的数字为 end;
/// 两段皆空视为无 Range;越界 end 截断到 total-1;start>=total 或 start>end 判 416。
fn parse_range_header(range: &str, total: u64) -> RangeSpec {
    let rest = match range.find("bytes=") {
        Some(i) => &range[i + 6..],
        None => return RangeSpec::Full,
    };
    let dash = match rest.find('-') {
        Some(d) => d,
        None => return RangeSpec::Full,
    };
    let start_s = &rest[..dash];
    if !start_s.chars().all(|c| c.is_ascii_digit()) {
        return RangeSpec::Full;
    }
    let end_s: String = rest[dash + 1..]
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    if start_s.is_empty() && end_s.is_empty() {
        return RangeSpec::Full;
    }

    let start: u64 = if start_s.is_empty() {
        0
    } else {
        start_s.parse().unwrap_or(u64::MAX)
    };
    let mut end: u64 = if end_s.is_empty() {
        total.saturating_sub(1)
    } else {
        end_s.parse().unwrap_or(u64::MAX)
    };
    if start >= total {
        return RangeSpec::Unsatisfiable;
    }
    if end >= total {
        end = total - 1;
    }
    if start > end {
        return RangeSpec::Unsatisfiable;
    }
    RangeSpec::Partial(start, end)
}

/// 读取文件 [start, start+len) 区间到内存(歌曲最大约 30MB,可接受)
async fn read_file_range(path: &StdPath, start: u64, len: u64) -> std::io::Result<Vec<u8>> {
    use tokio::io::{AsyncReadExt, AsyncSeekExt, SeekFrom};
    let mut file = tokio::fs::File::open(path).await?;
    if start > 0 {
        file.seek(SeekFrom::Start(start)).await?;
    }
    let mut buf = vec![0u8; len as usize];
    file.read_exact(&mut buf).await?;
    Ok(buf)
}

async fn serve_song(
    State(state): State<AppState>,
    Path(file): Path<String>,
    headers: HeaderMap,
) -> Response {
    // Path 提取器已自动做百分号解码,此处直接使用
    let path = {
        let lib = state.library.lock().unwrap_or_else(|p| p.into_inner());
        lib.resolve_song_path(&file)
    };
    let path = match path {
        Some(p) => p,
        None => return not_found(),
    };
    let total = match tokio::fs::metadata(&path).await {
        Ok(m) if m.is_file() => m.len(),
        _ => return not_found(),
    };

    let range_spec = match headers.get(header::RANGE).and_then(|v| v.to_str().ok()) {
        Some(range) => parse_range_header(range, total),
        None => RangeSpec::Full,
    };

    match range_spec {
        RangeSpec::Full => match read_file_range(&path, 0, total).await {
            Ok(data) => Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "audio/mpeg")
                .header(header::ACCEPT_RANGES, "bytes")
                .header(header::CACHE_CONTROL, "no-store")
                .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
                .body(Body::from(data))
                .unwrap(),
            Err(_) => not_found(),
        },
        RangeSpec::Partial(start, end) => {
            let len = end - start + 1;
            match read_file_range(&path, start, len).await {
                Ok(data) => Response::builder()
                    .status(StatusCode::PARTIAL_CONTENT)
                    .header(header::CONTENT_TYPE, "audio/mpeg")
                    .header(header::ACCEPT_RANGES, "bytes")
                    .header(header::CACHE_CONTROL, "no-store")
                    .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
                    .header(
                        header::CONTENT_RANGE,
                        format!("bytes {}-{}/{}", start, end, total),
                    )
                    .body(Body::from(data))
                    .unwrap(),
                Err(_) => not_found(),
            }
        }
        RangeSpec::Unsatisfiable => Response::builder()
            .status(StatusCode::RANGE_NOT_SATISFIABLE)
            .header(header::CONTENT_RANGE, format!("bytes */{}", total))
            .body(Body::empty())
            .unwrap(),
    }
}

// ---------- 直播流代理 ----------

/// 直播流代理:单独开一条到上游的连接(不带 Icy-MetaData,纯 MP3),
/// 上游断开时自动重连并继续向客户端推送,客户端音频元素尽量无感续接。
///
/// 实现:后台任务把上游字节推进 mpsc 通道;响应体用 unfold 把通道转成流,
/// 经 Body::from_stream 交给 hyper。客户端断开 → 通道关闭 → 任务退出。
async fn live_handler(State(state): State<AppState>) -> Response {
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Vec<u8>, std::io::Error>>(64);
    let url = state.config.stream_url.clone();
    let user_agent = state.config.user_agent.clone();

    tokio::spawn(async move {
        let client = match reqwest::Client::builder()
            .user_agent(user_agent)
            .connect_timeout(Duration::from_secs(15))
            .build()
        {
            Ok(c) => c,
            Err(e) => {
                logging::error(&format!("[live] 构建客户端失败: {}", e));
                return;
            }
        };

        loop {
            if tx.is_closed() {
                return;
            }
            let resp = match client.get(&url).send().await {
                Ok(r) => r,
                Err(e) => {
                    logging::debug(&format!("[live] 连接失败: {}", e));
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    continue;
                }
            };
            if !resp.status().is_success() {
                logging::warn(&format!("[live] 上游返回 {}", resp.status()));
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            }

            let mut stream = resp.bytes_stream();
            // 直播流从任意字节偏移接入(非帧对齐),<audio> 解码器会被开头的不完整帧卡死。
            // 先定位第一个合法 MP3 帧头、丢弃 preceding 垃圾,再从该处转发连续帧对齐流;
            // 每条连接重置(重连后新流仍非对齐)。开头垃圾通常仅几十字节,缓冲成本可忽略。
            let mut aligned = false;
            let mut pending: Vec<u8> = Vec::new();
            loop {
                if tx.is_closed() {
                    return;
                }
                // 看门狗:30 秒无数据判定假死,断开重连(与 Node 版 timeout 对齐)
                match tokio::time::timeout(Duration::from_secs(30), stream.next()).await {
                    Err(_) => break,
                    Ok(None) => break,
                    Ok(Some(Err(e))) => {
                        logging::debug(&format!("[live] 流错误: {}", e));
                        break;
                    }
                    Ok(Some(Ok(chunk))) => {
                        if aligned {
                            if tx.send(Ok(chunk.to_vec())).await.is_err() {
                                return; // 客户端已断开
                            }
                        } else {
                            pending.extend_from_slice(&chunk);
                            // 扫描第一个合法 MP3 帧头
                            let mut start = usize::MAX;
                            let mut i = 0;
                            while i + 4 <= pending.len() {
                                if crate::mp3::parse_frame_header(&pending, i).is_some() {
                                    start = i;
                                    break;
                                }
                                i += 1;
                            }
                            if start != usize::MAX {
                                let out = pending[start..].to_vec();
                                pending.clear();
                                aligned = true;
                                if tx.send(Ok(out)).await.is_err() {
                                    return;
                                }
                            } else if pending.len() > 4 * 1024 * 1024 {
                                // 异常:长时间无合法帧头,清空缓冲重新对齐
                                logging::warn("[live] 长时间未找到合法 MP3 帧头,清空缓冲重新对齐");
                                pending.clear();
                            }
                        }
                    }
                }
            }
            if tx.is_closed() {
                return;
            }
            // 上游断开:短暂等待后续接,避免风暴(与 Node 版 800ms 对齐)
            tokio::time::sleep(Duration::from_millis(800)).await;
        }
    });

    let body_stream = unfold(rx, |mut rx| async move {
        match rx.recv().await {
            Some(Ok(bytes)) => Some((Ok::<Vec<u8>, std::io::Error>(bytes), rx)),
            _ => None,
        }
    });

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "audio/mpeg")
        .header(header::CACHE_CONTROL, "no-cache, no-store")
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .header("ice-name", "CORE RADIO")
        .header("ice-genre", "CORE")
        .body(Body::from_stream(body_stream))
        .unwrap()
}