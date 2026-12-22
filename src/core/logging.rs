use anyhow::{Context, Result};
use chrono::Local;
use std::{
    collections::{HashMap, VecDeque},
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, Instant, SystemTime},
};

/// UI 快照窗口限制。
///
/// Slint 软件渲染器用 i16 存储物理像素坐标（上限 32767）。日志若全量塞进
/// TextEdit，文档高度轻易超过该上限，滚动或选中文字时渲染器会把滚动后的
/// item 偏移 cast 成 i16 而触发 panic（2026-09-02 崩溃的根因）。因此 UI
/// 快照只输出尾部窗口：限制行数与总字节数，并给每行设置显示上限，保证
/// word-wrap 折行后（含 200% HiDPI 与最小窗口宽度）文档高度仍留足余量；
/// 更早的历史通过日志文件查看（管理器已有"打开日志"入口）。
const SNAPSHOT_MAX_LINES: usize = 400;
const SNAPSHOT_MAX_BYTES: usize = 32 * 1024;
const SNAPSHOT_LINE_MAX_BYTES: usize = 2 * 1024;
const ROTATE_RETRY_COOLDOWN: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Eq, PartialEq)]
struct ExternalFileFingerprint {
    len: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
}

impl ExternalFileFingerprint {
    fn from_metadata(metadata: &fs::Metadata) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Self {
                len: metadata.len(),
                modified: metadata.modified().ok(),
                dev: metadata.dev(),
                ino: metadata.ino(),
            }
        }
        #[cfg(not(unix))]
        {
            Self {
                len: metadata.len(),
                modified: metadata.modified().ok(),
            }
        }
    }
}

pub struct ToolLog {
    path: PathBuf,
    line_capacity: usize,
    byte_capacity: usize,
    max_file_bytes: u64,
    max_line_bytes: usize,
    inner: Mutex<LogInner>,
}

struct LogInner {
    file: Option<File>,
    file_bytes: u64,
    lines: VecDeque<String>,
    buffered_bytes: usize,
    revision: u64,
    external_fingerprint: Option<ExternalFileFingerprint>,
    rotate_retry_after: Option<Instant>,
    write_failure_reported: bool,
}

impl ToolLog {
    pub fn migrate_legacy_logs<'a>(
        directory: &Path,
        tool_names: impl IntoIterator<Item = &'a str>,
    ) -> Result<()> {
        fs::create_dir_all(directory).context("failed to create log directory")?;
        let mut by_legacy_name: HashMap<String, Vec<&str>> = HashMap::new();
        by_legacy_name
            .entry("win-keeper-manager.log".into())
            .or_default()
            .push("<manager>");
        for name in tool_names {
            by_legacy_name
                .entry(legacy_tool_log_file_name(name))
                .or_default()
                .push(name);
        }
        for (legacy_name, names) in by_legacy_name {
            let [name] = names.as_slice() else {
                continue;
            };
            if *name == "<manager>" {
                continue;
            }
            let current_name = tool_log_file_name(name);
            if current_name == legacy_name {
                continue;
            }
            let legacy = directory.join(legacy_name);
            let current = directory.join(current_name);
            if legacy.exists()
                && !current.exists()
                && let Err(error) = fs::rename(&legacy, &current)
                && legacy.exists()
                && !current.exists()
            {
                eprintln!(
                    "WinKeeper could not migrate legacy tool log {} to {}: {error}",
                    legacy.display(),
                    current.display()
                );
            }
        }
        Ok(())
    }

    pub fn new(
        directory: &Path,
        name: &str,
        line_capacity: usize,
        byte_capacity: usize,
        max_file_bytes: u64,
        max_line_bytes: usize,
    ) -> Result<Self> {
        Self::open(
            directory,
            &tool_log_file_name(name),
            line_capacity,
            byte_capacity,
            max_file_bytes,
            max_line_bytes,
        )
    }

    pub fn new_manager(
        directory: &Path,
        line_capacity: usize,
        byte_capacity: usize,
        max_file_bytes: u64,
        max_line_bytes: usize,
    ) -> Result<Self> {
        Self::open(
            directory,
            "win-keeper-manager.log",
            line_capacity,
            byte_capacity,
            max_file_bytes,
            max_line_bytes,
        )
    }

    fn open(
        directory: &Path,
        file_name: &str,
        line_capacity: usize,
        byte_capacity: usize,
        max_file_bytes: u64,
        max_line_bytes: usize,
    ) -> Result<Self> {
        fs::create_dir_all(directory).context("failed to create log directory")?;
        secure_directory(directory)?;
        let path = directory.join(file_name);
        let file = open_private_log(&path)?;
        let file_bytes = file.metadata().map(|metadata| metadata.len()).unwrap_or(0);
        Ok(Self {
            path,
            line_capacity,
            byte_capacity,
            max_file_bytes,
            max_line_bytes,
            inner: Mutex::new(LogInner {
                file: Some(file),
                file_bytes,
                lines: VecDeque::new(),
                buffered_bytes: 0,
                revision: 0,
                external_fingerprint: None,
                rotate_retry_after: None,
                write_failure_reported: false,
            }),
        })
    }

    pub fn write(&self, channel: &str, message: &str) {
        let Ok(mut inner) = self.inner.lock() else {
            return;
        };
        for source_line in message.lines() {
            let (line, truncated) = truncate_utf8(source_line, self.max_line_bytes);
            let formatted = format!(
                "{} [{channel}] {line}{}",
                Local::now().format("%Y-%m-%d %H:%M:%S%.3f"),
                if truncated { " …[truncated]" } else { "" }
            );
            if let Err(error) = self.write_formatted(&mut inner, &formatted)
                && !inner.write_failure_reported
            {
                eprintln!(
                    "WinKeeper failed to write {}: {error:#}",
                    self.path.display()
                );
                inner.write_failure_reported = true;
            }
            push_bounded(
                &mut inner,
                formatted,
                self.line_capacity,
                self.byte_capacity,
            );
            inner.revision = inner.revision.wrapping_add(1);
        }
        if let Some(file) = inner.file.as_mut()
            && let Err(error) = file.flush()
            && !inner.write_failure_reported
        {
            eprintln!("WinKeeper failed to flush {}: {error}", self.path.display());
            inner.write_failure_reported = true;
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn snapshot(&self) -> String {
        self.inner
            .lock()
            .map(|inner| format_snapshot(&inner.lines, false))
            .unwrap_or_default()
    }

    pub fn snapshot_if_changed(
        &self,
        last_revision: Option<u64>,
        chinese: bool,
    ) -> Option<(u64, String)> {
        let Ok(inner) = self.inner.lock() else {
            return Some((0, String::new()));
        };
        if last_revision == Some(inner.revision) {
            return None;
        }
        Some((inner.revision, format_snapshot(&inner.lines, chinese)))
    }

    pub fn snapshot_external_if_changed(
        &self,
        last_revision: Option<u64>,
        chinese: bool,
    ) -> Option<(u64, String)> {
        let metadata = match fs::metadata(&self.path) {
            Ok(metadata) => metadata,
            Err(_) => {
                // 外部日志在轮转瞬间可能短暂不可见；若已有缓存则保留上一帧避免界面闪白
                let Ok(inner) = self.inner.lock() else {
                    return Some((0, String::new()));
                };
                if last_revision == Some(inner.revision) {
                    return None;
                }
                return Some((inner.revision, format_snapshot(&inner.lines, chinese)));
            }
        };
        let fingerprint = ExternalFileFingerprint::from_metadata(&metadata);
        let Ok(mut inner) = self.inner.lock() else {
            return Some((0, String::new()));
        };
        if inner.external_fingerprint != Some(fingerprint) {
            const MAX_TAIL_BYTES: u64 = 2 * 1024 * 1024;
            let length = fingerprint.len;
            let start = length.saturating_sub(MAX_TAIL_BYTES);
            if let Ok(mut file) = File::open(&self.path) {
                let _ = file.seek(SeekFrom::Start(start));
                let mut bytes = Vec::with_capacity((length - start).min(MAX_TAIL_BYTES) as usize);
                // 硬上限读取，防止外部进程高频写盘时 read_to_end 无界增长
                if file.take(MAX_TAIL_BYTES).read_to_end(&mut bytes).is_ok() {
                    let text = String::from_utf8_lossy(&bytes);
                    let text = if start > 0 {
                        text.split_once('\n').map_or("", |(_, tail)| tail)
                    } else {
                        text.as_ref()
                    };
                    inner.lines = text
                        .lines()
                        .rev()
                        .take(self.line_capacity)
                        .map(str::to_owned)
                        .collect::<VecDeque<_>>()
                        .into_iter()
                        .rev()
                        .collect();
                    inner.buffered_bytes = inner.lines.iter().map(|line| line.len()).sum();
                    while inner.buffered_bytes > self.byte_capacity {
                        let Some(line) = inner.lines.pop_front() else {
                            break;
                        };
                        inner.buffered_bytes = inner.buffered_bytes.saturating_sub(line.len());
                    }
                    inner.external_fingerprint = Some(fingerprint);
                    inner.revision = inner.revision.wrapping_add(1);
                }
            }
        }
        if last_revision == Some(inner.revision) {
            return None;
        }
        Some((inner.revision, format_snapshot(&inner.lines, chinese)))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn max_line_bytes(&self) -> usize {
        self.max_line_bytes
    }

    fn write_formatted(&self, inner: &mut LogInner, formatted: &str) -> Result<()> {
        if inner.file.is_none() {
            let file = open_private_log(&self.path)?;
            inner.file_bytes = file.metadata().map(|metadata| metadata.len()).unwrap_or(0);
            inner.file = Some(file);
        }
        let bytes = u64::try_from(formatted.len().saturating_add(1)).unwrap_or(u64::MAX);
        if inner.file_bytes > 0
            && inner.file_bytes.saturating_add(bytes) > self.max_file_bytes
            && inner
                .rotate_retry_after
                .is_none_or(|retry_at| Instant::now() >= retry_at)
            && let Err(error) = self.rotate(inner)
        {
            // 文件被外部编辑器临时锁定时冷却退避，避免每写一行都重复触发 remove/rename
            inner.rotate_retry_after = Some(Instant::now() + ROTATE_RETRY_COOLDOWN);
            if !inner.write_failure_reported {
                eprintln!(
                    "WinKeeper failed to rotate {}: {error:#}",
                    self.path.display()
                );
                inner.write_failure_reported = true;
            }
        }
        let file = inner.file.as_mut().context("tool log is closed")?;
        writeln!(file, "{formatted}")?;
        inner.file_bytes = inner.file_bytes.saturating_add(bytes);
        if inner.rotate_retry_after.is_none() {
            inner.write_failure_reported = false;
        }
        Ok(())
    }

    fn rotate(&self, inner: &mut LogInner) -> Result<()> {
        if let Some(mut file) = inner.file.take() {
            file.flush()?;
        }
        let backup = self.path.with_extension("log.1");
        let result = (|| {
            match fs::remove_file(&backup) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error).context("failed to remove previous rotated log"),
            }
            match fs::rename(&self.path, &backup) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error).context("failed to rotate tool log"),
            }
            Ok(())
        })();
        let file = open_private_log(&self.path)?;
        inner.file_bytes = file.metadata().map(|metadata| metadata.len()).unwrap_or(0);
        inner.file = Some(file);
        if result.is_ok() {
            inner.external_fingerprint = None;
            inner.rotate_retry_after = None;
        }
        result
    }
}

fn push_bounded(inner: &mut LogInner, line: String, line_capacity: usize, byte_capacity: usize) {
    inner.buffered_bytes = inner.buffered_bytes.saturating_add(line.len());
    inner.lines.push_back(line);
    while inner.lines.len() > line_capacity || inner.buffered_bytes > byte_capacity {
        let Some(line) = inner.lines.pop_front() else {
            break;
        };
        inner.buffered_bytes = inner.buffered_bytes.saturating_sub(line.len());
    }
}

/// 按尾部窗口拼接缓冲行，供 UI 展示。行数或字节超限时丢弃最早的行，并在
/// 开头输出省略提示；单行超过显示上限时截断并标记。约束推导见
/// SNAPSHOT_MAX_* 常量注释。
fn format_snapshot(lines: &VecDeque<String>, chinese: bool) -> String {
    let total = lines.len();
    let mut start = total;
    let mut kept_bytes = 0usize;
    while start > 0 {
        let line_len = lines[start - 1].len().min(SNAPSHOT_LINE_MAX_BYTES);
        // 字节超限时至少保留最新一行，避免极端情况下输出为空
        if start < total && kept_bytes + line_len > SNAPSHOT_MAX_BYTES {
            break;
        }
        if total - start >= SNAPSHOT_MAX_LINES {
            break;
        }
        start -= 1;
        kept_bytes += line_len;
    }
    let mut output = String::new();
    if start > 0 {
        if chinese {
            output.push_str(&format!(
                "… 已省略更早的 {start} 行；请打开日志文件查看完整历史\n"
            ));
        } else {
            output.push_str(&format!(
                "… {start} earlier lines omitted; open the log file for full history\n"
            ));
        }
    }
    for (index, line) in lines.iter().skip(start).enumerate() {
        if index > 0 {
            output.push('\n');
        }
        let (text, truncated) = truncate_utf8(line, SNAPSHOT_LINE_MAX_BYTES);
        output.push_str(text);
        if truncated {
            output.push_str(" …[truncated]");
        }
    }
    output
}

fn truncate_utf8(value: &str, max_bytes: usize) -> (&str, bool) {
    if value.len() <= max_bytes {
        return (value, false);
    }
    let mut end = max_bytes;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    (&value[..end], true)
}

fn tool_log_file_name(name: &str) -> String {
    if !name.is_empty()
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_'))
        && !name.eq_ignore_ascii_case("win-keeper-manager")
    {
        return format!("{name}.log");
    }
    let mut safe = name
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_') {
                ch.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .take(64)
        .collect::<String>();
    if safe.is_empty() {
        safe.push_str("tool");
    }
    let hash = name
        .as_bytes()
        .iter()
        .fold(0xcbf29ce484222325_u64, |hash, byte| {
            (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
        });
    format!("{safe}-{hash:016x}.log")
}

fn legacy_tool_log_file_name(name: &str) -> String {
    let safe_name = name
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_') {
                ch
            } else {
                '_'
            }
        })
        .collect::<String>();
    format!("{safe_name}.log")
}

fn open_private_log(path: &Path) -> Result<File> {
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

        options.mode(0o600);
        let file = options.open(path).context("failed to open tool log")?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        Ok(file)
    }
    #[cfg(not(unix))]
    options.open(path).context("failed to open tool log")
}

fn secure_directory(_path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        fs::set_permissions(_path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_directory(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "winkeeper-log-{name}-{}-{}",
            std::process::id(),
            Local::now().timestamp_nanos_opt().unwrap_or_default()
        ))
    }

    #[test]
    fn distinct_names_cannot_share_a_log_file() {
        assert_ne!(tool_log_file_name("中文"), tool_log_file_name("??"));
        assert_ne!(
            tool_log_file_name("win-keeper-manager"),
            "win-keeper-manager.log"
        );
    }

    #[test]
    fn migrates_only_unambiguous_legacy_log_names() {
        let directory = test_directory("migration");
        fs::create_dir_all(&directory).unwrap();
        fs::write(directory.join("Unique_Name.log"), "unique").unwrap();
        fs::write(directory.join("a_.log"), "ambiguous").unwrap();

        ToolLog::migrate_legacy_logs(&directory, ["Unique Name", "a?", "a!"]).unwrap();

        assert!(!directory.join("Unique_Name.log").exists());
        assert!(directory.join(tool_log_file_name("Unique Name")).exists());
        assert!(directory.join("a_.log").exists());
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn bounds_memory_lines_and_rotates_disk_log() {
        let directory = test_directory("bounds");
        let log = ToolLog::new(&directory, "worker", 10, 48, 120, 16).unwrap();
        log.write("stdout", "abcdefghijklmnopqrstuvwxyz");
        for index in 0..8 {
            log.write("stdout", &format!("message-{index}"));
        }

        assert!(log.snapshot().len() <= 48);
        assert!(log.path().metadata().unwrap().len() <= 120);
        assert!(log.path().with_extension("log.1").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            assert_eq!(
                directory.metadata().unwrap().permissions().mode() & 0o777,
                0o700
            );
            assert_eq!(
                log.path().metadata().unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn snapshot_limits_display_window_and_marks_omission() {
        let directory = test_directory("snapshot-window");
        // 缓冲容量给足（1000 行 / 4MB），只考察 UI 窗口截断
        let log = ToolLog::new(
            &directory,
            "windowed",
            1000,
            4 * 1024 * 1024,
            10 * 1024 * 1024,
            64 * 1024,
        )
        .unwrap();
        let written = SNAPSHOT_MAX_LINES + 50;
        for index in 0..written {
            log.write("stdout", &format!("line-{index:04}"));
        }

        let snapshot = log.snapshot();
        let lines: Vec<&str> = snapshot.lines().collect();
        // 省略提示行 + 至多 SNAPSHOT_MAX_LINES 行内容
        assert_eq!(lines.len(), SNAPSHOT_MAX_LINES + 1);
        assert!(lines[0].contains("earlier lines omitted"));
        // 窗口从被省略行的下一行开始，最新一行必须保留
        assert!(snapshot.contains(&format!("line-{:04}", written - SNAPSHOT_MAX_LINES)));
        assert!(!snapshot.contains("line-0049\n"));
        assert!(snapshot.contains(&format!("line-{:04}", written - 1)));
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn snapshot_truncates_overlong_lines() {
        let directory = test_directory("snapshot-line-cap");
        let log = ToolLog::new(
            &directory,
            "longline",
            10,
            4 * 1024 * 1024,
            10 * 1024 * 1024,
            64 * 1024,
        )
        .unwrap();
        log.write("stdout", &"x".repeat(SNAPSHOT_LINE_MAX_BYTES + 4096));

        let snapshot = log.snapshot();
        assert!(snapshot.contains("…[truncated]"));
        // 单行输出（时间戳前缀 + 截断后缀）仍受限，防止折行撑爆文档高度
        for line in snapshot.lines() {
            assert!(line.len() < SNAPSHOT_LINE_MAX_BYTES + 128);
        }
        assert!(!snapshot.contains("earlier lines omitted"));
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn snapshot_if_changed_skips_unchanged_and_localizes_omission() {
        let directory = test_directory("snapshot-rev");
        let log = ToolLog::new(
            &directory,
            "rev",
            1000,
            4 * 1024 * 1024,
            10 * 1024 * 1024,
            64 * 1024,
        )
        .unwrap();
        for index in 0..(SNAPSHOT_MAX_LINES + 5) {
            log.write("stdout", &format!("entry-{index}"));
        }
        let (rev1, zh_text) = log.snapshot_if_changed(None, true).unwrap();
        assert!(zh_text.contains("已省略更早的 5 行"));
        assert!(log.snapshot_if_changed(Some(rev1), true).is_none());

        log.write("stdout", "new-line");
        let (rev2, updated) = log.snapshot_if_changed(Some(rev1), false).unwrap();
        assert_ne!(rev1, rev2);
        assert!(updated.contains("new-line"));
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn snapshot_external_preserves_cache_during_transient_missing_file() {
        let directory = test_directory("external-cache");
        let log = ToolLog::new(&directory, "ext", 100, 64 * 1024, 1024 * 1024, 4096).unwrap();
        fs::write(log.path(), "2026-01-01 00:00:00.000 [stdout] hello\n").unwrap();

        let (rev, first) = log.snapshot_external_if_changed(None, false).unwrap();
        assert!(first.contains("hello"));
        assert!(log.snapshot_external_if_changed(Some(rev), false).is_none());

        // 模拟轮转瞬间文件短暂不可见，缓存内容不应被清空闪白
        fs::remove_file(log.path()).unwrap();
        let (_, cached) = log.snapshot_external_if_changed(None, false).unwrap();
        assert!(cached.contains("hello"));
        fs::remove_dir_all(directory).unwrap();
    }
}
