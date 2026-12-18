use indicatif::{MultiProgress, ProgressBar, ProgressStyle};
use std::sync::Arc;
use tokio::sync::Mutex;

/// 进度报告器
pub struct ProgressReporter {
    multi: Option<MultiProgress>,
    main_bar: Option<ProgressBar>,
    /// 已下载字节数
    downloaded: u64,
    /// 已完成分片数
    completed: u64,
    /// 总分片数
    total: u64,
}

impl ProgressReporter {
    /// 创建新的进度报告器
    pub fn new() -> Self {
        Self {
            multi: None,
            main_bar: None,
            downloaded: 0,
            completed: 0,
            total: 0,
        }
    }

    /// 初始化进度条
    pub fn init(&mut self, total: u64) {
        self.total = total;
        self.completed = 0;
        self.downloaded = 0;

        let multi = MultiProgress::new();
        let main_bar = multi.add(ProgressBar::new(total));

        let style = ProgressStyle::default_bar()
            .template("{spinner:.green} [{elapsed_precise}] [{bar:40.cyan/blue}] {pos}/{len} ({eta}) {msg}")
            .expect("无效的进度条模板")
            .progress_chars("#>-");

        main_bar.set_style(style);

        self.multi = Some(multi);
        self.main_bar = Some(main_bar);
    }

    /// 更新进度
    pub fn update(&mut self, success: bool, bytes: u64) {
        self.downloaded += bytes;
        self.completed += 1;

        if let Some(ref bar) = self.main_bar {
            bar.inc(1);

            if success {
                bar.set_message(format!("已下载 {}", bytesize::ByteSize(self.downloaded)));
            } else {
                bar.set_message(format!(
                    "已下载 {}（最近分片失败）",
                    bytesize::ByteSize(self.downloaded)
                ));
            }
        }
    }

    /// 设置消息
    #[allow(dead_code)]
    pub fn set_message(&mut self, msg: impl Into<String>) {
        if let Some(ref bar) = self.main_bar {
            bar.set_message(msg.into());
        }
    }

    /// 完成
    pub fn finish(&mut self) {
        if let Some(ref bar) = self.main_bar {
            bar.finish_with_message("完成");
        }
        self.multi = None;
        self.main_bar = None;
    }

    /// 获取下载进度
    #[allow(dead_code)]
    pub fn progress(&self) -> f64 {
        if self.total == 0 {
            0.0
        } else {
            (self.completed as f64 / self.total as f64).min(1.0)
        }
    }

    /// 获取已下载字节数
    #[allow(dead_code)]
    pub fn downloaded(&self) -> u64 {
        self.downloaded
    }

    /// 获取总字节数
    #[allow(dead_code)]
    pub fn total(&self) -> u64 {
        self.total
    }
}

impl Default for ProgressReporter {
    fn default() -> Self {
        Self::new()
    }
}

/// 多流进度报告器
#[allow(dead_code)]
pub struct MultiStreamProgress {
    streams: Vec<Arc<Mutex<ProgressReporter>>>,
}

impl MultiStreamProgress {
    #[allow(dead_code)]
    pub fn new() -> Self {
        Self {
            streams: Vec::new(),
        }
    }

    #[allow(dead_code)]
    pub fn add_stream(&mut self, _total: u64) -> Arc<Mutex<ProgressReporter>> {
        let reporter = ProgressReporter::new();
        let arc = Arc::new(Mutex::new(reporter));
        self.streams.push(arc.clone());
        arc
    }

    #[allow(dead_code)]
    pub fn all_complete(&self) -> bool {
        self.streams.iter().all(|s| {
            if let Ok(guard) = s.try_lock() {
                guard.progress() >= 1.0
            } else {
                false
            }
        })
    }
}

impl Default for MultiStreamProgress {
    fn default() -> Self {
        Self::new()
    }
}

/// 格式化速度
#[allow(dead_code)]
pub fn format_speed(bytes_per_sec: f64) -> String {
    if bytes_per_sec >= 1024.0 * 1024.0 {
        format!("{:.2} MB/s", bytes_per_sec / (1024.0 * 1024.0))
    } else if bytes_per_sec >= 1024.0 {
        format!("{:.2} KB/s", bytes_per_sec / 1024.0)
    } else {
        format!("{:.2} B/s", bytes_per_sec)
    }
}

/// 格式化时间
#[allow(dead_code)]
pub fn format_duration(seconds: u64) -> String {
    let hours = seconds / 3600;
    let minutes = (seconds % 3600) / 60;
    let secs = seconds % 60;

    if hours > 0 {
        format!("{:02}:{:02}:{:02}", hours, minutes, secs)
    } else {
        format!("{:02}:{:02}", minutes, secs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_progress_uses_segment_count() {
        let mut reporter = ProgressReporter::new();
        reporter.init(4);
        assert_eq!(reporter.progress(), 0.0);
        reporter.update(true, 1000);
        reporter.update(false, 0);
        assert_eq!(reporter.progress(), 0.5);
        assert_eq!(reporter.downloaded(), 1000);
        reporter.update(true, 500);
        reporter.update(true, 500);
        assert_eq!(reporter.progress(), 1.0);
    }
}
