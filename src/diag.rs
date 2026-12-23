//! 轻量异步滚动诊断日志（写入 `%LOCALAPPDATA%\VeilLock\diag.log` 与 `diag.prev.log`）：
//! - 通过后台单线程无锁通道落盘，不在 `WH_KEYBOARD_LL` 或 UI 回调中做阻塞 IO；
//! - 单文件上限 512 KB，达上限时自动轮转为 `diag.prev.log`（保留跨边界现场上下文，不直接抹空）；
//! - 严格仅记录显示拓扑、窗口几何、DPI、耗时与修饰键配对标记，绝不记录任何密码字符或输入长度。

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::mpsc::{self, SyncSender};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::SYSTEMTIME;
use windows_sys::Win32::System::SystemInformation::GetLocalTime;
use windows_sys::Win32::System::Threading::GetCurrentThreadId;

const MAX_LOG_BYTES: u64 = 512 * 1024;
const MAX_QUEUED_LINES: usize = 2048;
const LOG_FILE_NAME: &str = "diag.log";
const PREV_LOG_FILE_NAME: &str = "diag.prev.log";

enum DiagMsg {
    Line(String),
    Flush(SyncSender<()>),
}

static START: OnceLock<Instant> = OnceLock::new();
static TX: OnceLock<SyncSender<DiagMsg>> = OnceLock::new();

pub fn log_path() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let dir = base.join("VeilLock");
    let _ = fs::create_dir_all(&dir);
    dir.join(LOG_FILE_NAME)
}

fn prev_log_path_for(path: &Path) -> PathBuf {
    path.with_file_name(PREV_LOG_FILE_NAME)
}

fn rotate_if_needed_and_open(path: &Path, max_bytes: u64) -> Option<(fs::File, u64)> {
    let current_len = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    if current_len >= max_bytes {
        let prev = prev_log_path_for(path);
        let _ = fs::remove_file(&prev);
        let _ = fs::rename(path, &prev);
    }
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .ok()?;
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    Some((file, len))
}

fn sender() -> &'static SyncSender<DiagMsg> {
    TX.get_or_init(|| {
        let _ = START.get_or_init(Instant::now);
        let (tx, rx) = mpsc::sync_channel::<DiagMsg>(MAX_QUEUED_LINES);
        let path = log_path();
        let _ = std::thread::Builder::new()
            .name("veillock-diag-writer".to_string())
            .spawn(move || {
                let mut state = rotate_if_needed_and_open(&path, MAX_LOG_BYTES);
                while let Ok(msg) = rx.recv() {
                    match msg {
                        DiagMsg::Line(line) => {
                            let need_rotate = state
                                .as_ref()
                                .map(|(_, written)| *written >= MAX_LOG_BYTES)
                                .unwrap_or(true);
                            if need_rotate {
                                drop(state.take());
                                state = rotate_if_needed_and_open(&path, MAX_LOG_BYTES);
                            }
                            if let Some((f, written)) = state.as_mut() {
                                let bytes = line.as_bytes();
                                if f.write_all(bytes).is_ok() {
                                    *written = written.saturating_add(bytes.len() as u64);
                                    let _ = f.flush();
                                }
                            }
                        }
                        DiagMsg::Flush(ack_tx) => {
                            if let Some((f, _)) = state.as_mut() {
                                let _ = f.flush();
                            }
                            let _ = ack_tx.try_send(());
                        }
                    }
                }
            });
        tx
    })
}

pub fn init() {
    let _ = sender();
    log(&format!(
        "=== VeilLock v{} diag started (pid={}) ===",
        env!("CARGO_PKG_VERSION"),
        std::process::id()
    ));
}

pub fn log(msg: &str) {
    let elapsed_ms = START.get_or_init(Instant::now).elapsed().as_millis();
    let mut st: SYSTEMTIME = unsafe { std::mem::zeroed() };
    unsafe {
        GetLocalTime(&mut st);
    }
    let tid = unsafe { GetCurrentThreadId() };
    let line = format!(
        "{:02}:{:02}:{:02}.{:03} [+{}ms] [t={}] {}\n",
        st.wHour, st.wMinute, st.wSecond, st.wMilliseconds, elapsed_ms, tid, msg
    );
    let _ = sender().try_send(DiagMsg::Line(line));
}

/// 进程退出前等待后台日志队列刷盘（上限 200ms），防止遗失收尾恢复记录。
pub fn flush() {
    if let Some(tx) = TX.get() {
        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
        if tx.try_send(DiagMsg::Flush(ack_tx)).is_ok() {
            let _ = ack_rx.recv_timeout(Duration::from_millis(200));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_path_points_under_veillock_dir_and_rotates_cleanly() {
        let p = log_path();
        assert_eq!(p.file_name().and_then(|n| n.to_str()), Some(LOG_FILE_NAME));
        assert_eq!(
            p.parent()
                .and_then(|d| d.file_name())
                .and_then(|n| n.to_str()),
            Some("VeilLock")
        );

        let dir = std::env::temp_dir().join(format!("veillock_diag_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let test_log = dir.join(LOG_FILE_NAME);
        fs::write(&test_log, vec![b'x'; 128]).unwrap();

        let (mut f, len) = rotate_if_needed_and_open(&test_log, 64).unwrap();
        assert_eq!(len, 0);
        f.write_all(b"fresh\n").unwrap();
        drop(f);

        assert!(prev_log_path_for(&test_log).exists());
        assert_eq!(
            fs::metadata(prev_log_path_for(&test_log)).unwrap().len(),
            128
        );
        assert_eq!(fs::read_to_string(&test_log).unwrap(), "fresh\n");
        let _ = fs::remove_dir_all(&dir);
    }
}
