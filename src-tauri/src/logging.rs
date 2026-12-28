//! 极简日志模块:写入 <app_data>/logs/player.log,同时镜像到 stderr。
//! - 格式:`[YYYY-MM-DD HH:MM:SS.mmm] [LEVEL] 消息`
//! - 超过 5MB 滚动为 player.log.1(只保留一份旧日志)
//! - info/warn/error 始终写;debug 受配置 verbose 门控
//! - init 之前或 init 失败时,各函数仍镜像 stderr(启动早期日志不丢)
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

const MAX_LOG_BYTES: u64 = 5 * 1024 * 1024;

struct Logger {
    file: Mutex<Option<File>>,
    path: PathBuf,
    verbose: bool,
}

static LOGGER: Mutex<Option<Logger>> = Mutex::new(None);

/// 初始化日志。log_dir 不存在时自动创建;失败时打印错误并降级为仅 stderr。
pub fn init(log_dir: &Path, verbose: bool) {
    if let Err(e) = fs::create_dir_all(log_dir) {
        eprintln!("[日志] 创建日志目录失败: {}", e);
        return;
    }
    let path = log_dir.join("player.log");
    let file = OpenOptions::new().create(true).append(true).open(&path).ok();
    if file.is_none() {
        eprintln!("[日志] 打开日志文件失败: {}", path.display());
        return;
    }
    let mut slot = LOGGER.lock().unwrap_or_else(|p| p.into_inner());
    *slot = Some(Logger {
        file: Mutex::new(file),
        path,
        verbose,
    });
    // 注意:必须先释放 LOGGER 锁再写日志——std Mutex 不可重入,
    // 持锁调用 info() 会在 write_line 的第二次 lock 上死锁。
    drop(slot);
    info(&format!("日志已初始化: {}", log_dir.join("player.log").display()));
}

fn timestamp() -> String {
    chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f").to_string()
}

fn write_line(level: &str, msg: &str) {
    let guard = LOGGER.lock().unwrap_or_else(|p| p.into_inner());
    let Some(logger) = guard.as_ref() else {
        eprintln!("[{}] {}", level, msg);
        return;
    };
    let line = format!("[{}] [{}] {}\n", timestamp(), level, msg);
    // 镜像 stderr(GUI 模式下无控制台时无害)
    eprint!("{}", line);
    let mut fslot = logger.file.lock().unwrap_or_else(|p| p.into_inner());
    // 滚动:超过上限 → player.log.1(覆盖旧档),重开新文件。
    // 先 take 关闭旧句柄,避免 Windows 下重命名打开中的文件产生共享冲突。
    let needs_rotate = fslot
        .as_ref()
        .and_then(|f| f.metadata().ok())
        .map(|m| m.len() >= MAX_LOG_BYTES)
        .unwrap_or(false);
    if needs_rotate {
        drop(fslot.take());
        let archived = PathBuf::from(format!("{}.1", logger.path.display()));
        let _ = fs::rename(&logger.path, &archived);
        if let Ok(nf) = OpenOptions::new().create(true).append(true).open(&logger.path) {
            *fslot = Some(nf);
        }
    }
    if let Some(file) = fslot.as_mut() {
        let _ = file.write_all(line.as_bytes());
        let _ = file.flush();
    }
}

pub fn info(msg: &str) {
    write_line("INFO", msg);
}

pub fn warn(msg: &str) {
    write_line("WARN", msg);
}

pub fn error(msg: &str) {
    write_line("ERROR", msg);
}

/// debug 级别:仅 verbose 开启时写入。先查门控再取锁,避免无谓开销。
pub fn debug(msg: &str) {
    let verbose = LOGGER
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
        .map(|l| l.verbose)
        .unwrap_or(false);
    if verbose {
        write_line("DEBUG", msg);
    }
}