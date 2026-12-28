use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

/// 全局配置。启动时从 <app_data_dir>/config.json 加载;缺失则用默认值。
/// 设置面板通过 PUT /api/config 写回该文件,改动在应用重启后生效。
/// 字段用 camelCase 序列化,与前端 JS 保持一致。
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase", default)]
pub struct Config {
    /// 本地 Web 服务端口
    pub port: u16,
    /// 主音频流地址(已验证可透传 ICY 元数据)
    pub stream_url: String,
    /// 备用直连地址(主地址连续失败多次后自动切换)
    pub fallback_stream_url: String,
    pub user_agent: String,
    /// 缓存根目录(mp3 与 playlist.json 都放这里)。为空时由装配层解析为 <app_data_dir>/cache
    pub cache_dir: String,
    /// 缓存上限(MB)。约 60MB ≈ 1 小时 @128kbps
    pub max_cache_mb: u64,
    /// 128kbps MP3 每秒字节数,用于估算时长 / 碎片判定
    pub bytes_per_second: u64,
    /// 断线重连:最小退避(毫秒)
    pub reconnect_min_delay_ms: u64,
    /// 断线重连:最大退避(毫秒)
    pub reconnect_max_delay_ms: u64,
    /// 单曲最大时长(毫秒),到达后强制切分,防止元数据异常时缓冲无限增长
    pub max_song_ms: u64,
    /// 单曲最小时长(秒):低于此值的片段视为断流碎片/元数据抖动,不落盘
    pub min_song_seconds: u64,
    /// socket 不活跃超时(毫秒):超过则判定假死并重连
    pub socket_timeout_ms: u64,
    /// 并行连接数(1~8):1 活跃 + N-1 热备;活跃连接断开时立即切换到热备连接
    pub parallel_connections: usize,
    /// 是否输出详细日志
    pub verbose: bool,
    /// 界面语言:auto=跟随系统,zh=简体中文,en=English。
    /// 前端即时生效并记住;此字段用于重启后保持窗口标题与托盘菜单语言一致。
    pub language: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            port: 8420,
            stream_url: "https://coreradio.online/radio".to_string(),
            fallback_stream_url: "http://serv.coreradio.online:8000/coreradio".to_string(),
            user_agent: "CoreRadioLocalPlayer/1.0".to_string(),
            cache_dir: String::new(),
            max_cache_mb: 60,
            bytes_per_second: 16000,
            reconnect_min_delay_ms: 1000,
            reconnect_max_delay_ms: 30000,
            max_song_ms: 30 * 60 * 1000,
            min_song_seconds: 15,
            socket_timeout_ms: 30000,
            parallel_connections: 2,
            verbose: false,
            language: "auto".to_string(),
        }
    }
}

impl Config {
    /// 从 path 读取配置;文件不存在或解析失败时返回默认值。
    pub fn load(path: &Path) -> Config {
        fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str::<Config>(&s).ok())
            .unwrap_or_default()
    }

    /// 原子写入(先写 .tmp 再 rename),并确保父目录存在。
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(self).unwrap_or_else(|_| "{}".to_string());
        let tmp = PathBuf::from(format!("{}.tmp", path.display()));
        fs::write(&tmp, json)?;
        fs::rename(&tmp, path)?;
        Ok(())
    }

    /// 缓存根目录(songs 直接存放于此)
    pub fn songs_dir(&self) -> PathBuf {
        Path::new(&self.cache_dir).to_path_buf()
    }

    /// 播放列表文件
    pub fn playlist_file(&self) -> PathBuf {
        Path::new(&self.cache_dir).join("playlist.json")
    }

    /// 缓存上限(字节)
    pub fn max_cache_bytes(&self) -> u64 {
        self.max_cache_mb.saturating_mul(1024 * 1024)
    }

    /// 碎片判定阈值(字节):低于 bytes_per_second * min_song_seconds 的片段不落盘
    pub fn min_song_bytes(&self) -> u64 {
        self.bytes_per_second.saturating_mul(self.min_song_seconds)
    }
}