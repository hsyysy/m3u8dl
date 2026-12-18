// 工具模块

/// 十六进制工具
pub mod hex_util {
    // pub use hex::*;
}

/// 时间工具
pub mod time_util {
    /// 格式化时间
    #[allow(dead_code)]
    pub fn format_time(seconds: u64) -> String {
        let hours = seconds / 3600;
        let minutes = (seconds % 3600) / 60;
        let secs = seconds % 60;

        if hours > 0 {
            format!("{:02}:{:02}:{:02}", hours, minutes, secs)
        } else {
            format!("{:02}:{:02}", minutes, secs)
        }
    }

    /// 解析时间字符串 (HH:mm:ss 或 mm:ss)
    #[allow(dead_code)]
    pub fn parse_time(s: &str) -> Option<u64> {
        let parts: Vec<&str> = s.split(':').collect();

        match parts.len() {
            2 => {
                let minutes: u64 = parts[0].parse().ok()?;
                let seconds: u64 = parts[1].parse().ok()?;
                Some(minutes * 60 + seconds)
            }
            3 => {
                let hours: u64 = parts[0].parse().ok()?;
                let minutes: u64 = parts[1].parse().ok()?;
                let seconds: u64 = parts[2].parse().ok()?;
                Some(hours * 3600 + minutes * 60 + seconds)
            }
            _ => None,
        }
    }

    /// 格式化字节大小
    #[allow(dead_code)]
    pub fn format_bytes(bytes: u64) -> String {
        const KB: u64 = 1024;
        const MB: u64 = KB * 1024;
        const GB: u64 = MB * 1024;

        if bytes >= GB {
            format!("{:.2} GB", bytes as f64 / GB as f64)
        } else if bytes >= MB {
            format!("{:.2} MB", bytes as f64 / MB as f64)
        } else if bytes >= KB {
            format!("{:.2} KB", bytes as f64 / KB as f64)
        } else {
            format!("{} B", bytes)
        }
    }
}

/// 文件工具
pub mod file_util {
    use anyhow::Result;
    use std::path::Path;

    /// 获取文件扩展名
    #[allow(dead_code)]
    pub fn get_extension(path: &Path) -> Option<String> {
        path.extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_lowercase())
    }

    /// 获取不带扩展名的文件名
    #[allow(dead_code)]
    pub fn get_stem(path: &Path) -> Option<String> {
        path.file_stem()
            .and_then(|s| s.to_str())
            .map(|s| s.to_string())
    }

    /// 安全创建文件名
    #[allow(dead_code)]
    pub fn sanitize_filename(name: &str) -> String {
        name.chars()
            .map(|c| match c {
                '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
                _ => c,
            })
            .collect()
    }

    /// 确保目录存在
    #[allow(dead_code)]
    pub async fn ensure_dir(path: &Path) -> Result<()> {
        tokio::fs::create_dir_all(path)
            .await
            .map_err(|e| anyhow::anyhow!("创建目录失败: {}", e))
    }
}

/// URL工具
pub mod url_util {
    use anyhow::Result;
    use url::Url;

    /// 合并URL
    #[allow(dead_code)]
    pub fn merge_url(base: &str, relative: &str) -> Result<String> {
        let base_url = Url::parse(base)?;
        let merged = base_url.join(relative)?;
        Ok(merged.to_string())
    }

    /// 获取基础URL
    #[allow(dead_code)]
    pub fn get_base_url(url: &str) -> Option<String> {
        let parsed = Url::parse(url).ok()?;
        let scheme = parsed.scheme();
        let host = parsed.host_str()?;
        let port = parsed.port().map(|p| format!(":{}", p)).unwrap_or_default();
        Some(format!("{}://{}{}", scheme, host, port))
    }

    /// 获取路径
    #[allow(dead_code)]
    pub fn get_path(url: &str) -> Option<String> {
        Url::parse(url).ok().map(|u| u.path().to_string())
    }
}
/// 资源定位工具（同时支持远程 URL、file:// URL 与本地路径）
pub mod source_util {
    use std::path::{Path, PathBuf};

    /// 是否为 http(s) 远程地址
    pub fn is_remote(url: &str) -> bool {
        let lower = url.to_ascii_lowercase();
        lower.starts_with("http://") || lower.starts_with("https://")
    }

    /// 将 file:// URL 或本地路径转换为本地文件系统路径
    pub fn local_path(url: &str) -> Option<PathBuf> {
        if url.starts_with("file://") {
            return url::Url::parse(url)
                .ok()
                .and_then(|u| u.to_file_path().ok());
        }
        if is_remote(url) {
            return None;
        }
        // 其他 scheme（如 data:）不是本地文件
        if let Some(pos) = url.find("://") {
            if pos > 1 {
                return None;
            }
        }
        Some(PathBuf::from(url))
    }

    /// 将本地清单路径转换为以其所在目录为基准的 base_url
    pub fn local_base_url(manifest_path: &Path) -> String {
        let absolute = if manifest_path.is_absolute() {
            manifest_path.to_path_buf()
        } else {
            std::env::current_dir()
                .unwrap_or_default()
                .join(manifest_path)
        };
        let dir = absolute.parent().map(Path::to_path_buf).unwrap_or_default();
        let mut s = dir.to_string_lossy().replace('\\', "/");
        if !s.ends_with('/') {
            s.push('/');
        }
        s
    }
}
