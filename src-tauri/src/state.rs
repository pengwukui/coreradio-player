use crate::config::Config;
use crate::library::Library;
use serde::Serialize;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};

/// 单条连接的状态(/api/status 的 connections 字段,camelCase 与前端一致)
#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ConnStatus {
    pub id: usize,
    /// idle | connecting | connected | reconnecting | stopped
    pub state: String,
    pub url: String,
    /// 是否当前活跃连接(音频入库);false 且 connected 时为热备
    pub active: bool,
    /// 最近一次收到音频的挂钟毫秒(0 = 从未收到)
    pub last_audio_ms: u64,
    /// 累计断连次数
    pub drops: u32,
    pub last_error: Option<String>,
}

/// 录制器连接状态(/api/status 的 connection 字段,camelCase 与前端一致)
#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct RecorderStatus {
    /// idle | connecting | connected | reconnecting | stopped
    pub state: String,
    pub current_title: Option<String>,
    pub metaint: u32,
    pub attempt: u32,
    pub last_error: Option<String>,
    pub connected_at: Option<u64>,
    pub url: String,
    pub using_fallback: bool,
    /// 各并行连接的状态(1 活跃 + N-1 热备)
    pub connections: Vec<ConnStatus>,
}

impl RecorderStatus {
    pub fn new(url: String) -> Self {
        Self {
            state: "idle".to_string(),
            current_title: None,
            metaint: 0,
            attempt: 0,
            last_error: None,
            connected_at: None,
            url,
            using_fallback: false,
            connections: Vec::new(),
        }
    }
}

/// 共享应用状态:配置 + 缓存库 + 录制器状态。在 axum handler 与录制器任务间克隆共享。
#[derive(Clone)]
pub struct AppState {
    pub config: Arc<Config>,
    pub config_path: PathBuf,
    pub library: Arc<Mutex<Library>>,
    pub status: Arc<RwLock<RecorderStatus>>,
}

impl AppState {
    pub fn new(
        config: Arc<Config>,
        config_path: PathBuf,
        library: Arc<Mutex<Library>>,
        status: Arc<RwLock<RecorderStatus>>,
    ) -> Self {
        Self {
            config,
            config_path,
            library,
            status,
        }
    }
}