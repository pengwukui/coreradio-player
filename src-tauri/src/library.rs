use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

/// 当前 epoch 毫秒
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 录制器上交、待落盘的一首歌
pub struct Song {
    pub title: String,
    pub data: Vec<u8>,
    pub started_at: u64,
    pub reason: String,
}

/// 播放列表中的一条歌曲条目(序列化为 playlist.json,camelCase 与前端一致)
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct SongEntry {
    pub id: u64,
    pub title: String,
    pub file: String,
    pub size: u64,
    pub started_at: u64,
    pub duration_sec: u64,
    /// Windows 下文件被占用导致删除失败时标记,后续重试
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending_delete: Option<bool>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct Playlist {
    pub songs: Vec<SongEntry>,
    pub next_id: u64,
}

impl Playlist {
    fn fresh() -> Self {
        Self {
            songs: Vec::new(),
            next_id: 1,
        }
    }
}

#[derive(Serialize, Clone, Copy, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Stats {
    pub count: usize,
    pub total_bytes: u64,
    pub total_seconds: u64,
}

/// 缓存库:把歌曲写入 cache_dir,维护 playlist.json,按总字节滚动保留。
pub struct Library {
    songs_dir: PathBuf,
    playlist_file: PathBuf,
    max_cache_bytes: u64,
    bytes_per_second: u64,
    playlist: Playlist,
}

impl Library {
    pub fn new(
        songs_dir: PathBuf,
        playlist_file: PathBuf,
        max_cache_bytes: u64,
        bytes_per_second: u64,
    ) -> Self {
        let _ = fs::create_dir_all(&songs_dir);
        let mut lib = Self {
            songs_dir,
            playlist_file,
            max_cache_bytes,
            bytes_per_second: bytes_per_second.max(1),
            playlist: Playlist::fresh(),
        };
        lib.playlist = lib.load_playlist();
        lib.retry_pending_deletes();
        lib
    }

    fn load_playlist(&self) -> Playlist {
        fs::read_to_string(&self.playlist_file)
            .ok()
            .and_then(|s| serde_json::from_str::<Playlist>(&s).ok())
            .unwrap_or_else(Playlist::fresh)
    }

    fn save_playlist(&self) -> std::io::Result<()> {
        if let Some(parent) = self.playlist_file.parent() {
            fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(&self.playlist).unwrap_or_else(|_| "{}".into());
        let tmp = PathBuf::from(format!("{}.tmp", self.playlist_file.display()));
        fs::write(&tmp, json)?;
        fs::rename(&tmp, &self.playlist_file)?;
        Ok(())
    }

    /// 清洗标题为安全文件名:非法字符→_、空白折叠、去首尾、截断 80、空则 Unknown
    fn sanitize(title: &str) -> String {
        let replaced: String = title
            .chars()
            .map(|c| {
                if matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || (c as u32) < 0x20
                {
                    '_'
                } else {
                    c
                }
            })
            .collect();
        let mut collapsed = String::with_capacity(replaced.len());
        let mut prev_space = false;
        for c in replaced.chars() {
            if c.is_whitespace() {
                if !prev_space {
                    collapsed.push(' ');
                    prev_space = true;
                }
            } else {
                collapsed.push(c);
                prev_space = false;
            }
        }
        let s = collapsed.trim();
        let truncated: String = if s.chars().count() > 80 {
            s.chars().take(80).collect()
        } else {
            s.to_string()
        };
        if truncated.is_empty() {
            "Unknown".to_string()
        } else {
            truncated
        }
    }

    /// 新增一首歌:落盘 + 更新 playlist + 滚动保留。返回写入的条目。
    pub fn add_song(&mut self, song: Song) -> std::io::Result<SongEntry> {
        let id = self.playlist.next_id;
        self.playlist.next_id += 1;
        let safe = Self::sanitize(&song.title);
        let filename = format!("{:04} - {}.mp3", id, safe);
        let filepath = self.songs_dir.join(&filename);

        fs::create_dir_all(&self.songs_dir)?;
        fs::write(&filepath, &song.data)?;

        // 无标题时存空字符串(中立值),由前端按当前语言显示占位文案
        let title = if song.title.trim().is_empty() {
            String::new()
        } else {
            song.title.clone()
        };
        let size = song.data.len() as u64;
        let entry = SongEntry {
            id,
            title,
            file: filename,
            size,
            started_at: if song.started_at == 0 { now_ms() } else { song.started_at },
            duration_sec: (size + self.bytes_per_second / 2) / self.bytes_per_second,
            pending_delete: None,
        };

        self.playlist.songs.push(entry.clone());
        self.save_playlist()?;
        self.enforce_retention();
        Ok(entry)
    }

    /// 滚动保留:总字节超过上限时删除最旧歌曲;被占用则标记待删并停止
    fn enforce_retention(&mut self) {
        let mut total: i64 = self.playlist.songs.iter().map(|s| s.size as i64).sum();
        let max = self.max_cache_bytes as i64;
        let mut changed = false;
        while !self.playlist.songs.is_empty() && total > max {
            let file = self.playlist.songs[0].file.clone();
            let size = self.playlist.songs[0].size;
            if self.unlink_file(&file) {
                self.playlist.songs.remove(0);
                total -= size as i64;
                changed = true;
            } else {
                self.playlist.songs[0].pending_delete = Some(true);
                break;
            }
        }
        if changed {
            let _ = self.save_playlist();
        }
    }

    /// 删除文件;不存在视为成功;被占用/其他错误返回 false
    fn unlink_file(&self, file: &str) -> bool {
        match fs::remove_file(self.songs_dir.join(file)) {
            Ok(_) => true,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
            Err(_) => false,
        }
    }

    /// 启动时重试上一轮被占用而未删除的条目(倒序,与 Node 一致)
    fn retry_pending_deletes(&mut self) {
        let mut changed = false;
        let mut i = self.playlist.songs.len();
        while i > 0 {
            i -= 1;
            if self.playlist.songs[i].pending_delete == Some(true) {
                let file = self.playlist.songs[i].file.clone();
                if self.unlink_file(&file) {
                    self.playlist.songs.remove(i);
                    changed = true;
                }
            }
        }
        if changed {
            let _ = self.save_playlist();
        }
    }

    /// 播放列表(新→旧)
    pub fn list(&self) -> Vec<SongEntry> {
        self.playlist.songs.iter().rev().cloned().collect()
    }

    pub fn stats(&self) -> Stats {
        let total_bytes: u64 = self.playlist.songs.iter().map(|s| s.size).sum();
        Stats {
            count: self.playlist.songs.len(),
            total_bytes,
            total_seconds: (total_bytes + self.bytes_per_second / 2) / self.bytes_per_second,
        }
    }

    /// 安全解析歌曲文件路径(取 basename,防目录穿越)
    pub fn resolve_song_path(&self, file: &str) -> Option<PathBuf> {
        let name = Path::new(file).file_name()?;
        let name = name.to_str()?;
        if name.is_empty() || name == "." || name == ".." {
            return None;
        }
        Some(self.songs_dir.join(name))
    }
}