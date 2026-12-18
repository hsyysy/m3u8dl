use anyhow::{anyhow, Result};
use reqwest::Client;
use url::Url;

/// 清单类型
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub enum ManifestType {
    Hls,
    Dash,
    Mss,
    Unknown,
}

impl std::fmt::Display for ManifestType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ManifestType::Hls => write!(f, "HLS"),
            ManifestType::Dash => write!(f, "DASH"),
            ManifestType::Mss => write!(f, "MSS"),
            ManifestType::Unknown => write!(f, "Unknown"),
        }
    }
}

/// 清单检测器
#[allow(dead_code)]
pub struct ManifestDetector {
    client: Client,
}

impl ManifestDetector {
    #[allow(dead_code)]
    pub fn new(client: Client) -> Self {
        Self { client }
    }

    /// 检测内容类型
    #[allow(dead_code)]
    pub fn detect_content_type(content: &str) -> ManifestType {
        let trimmed = content.trim_start_matches('\u{feff}').trim_start();
        let lower = trimmed.to_lowercase();

        // HLS检测
        if trimmed.starts_with("#EXTM3U")
            || (trimmed.contains("#EXT-X-VERSION")
                || trimmed.contains("#EXT-X-STREAM-INF")
                || trimmed.contains("#EXT-X-TARGETDURATION"))
        {
            return ManifestType::Hls;
        }

        // MSS检测（需优先于 DASH，避免泛化的 manifest 关键字误判）
        if lower.contains("<smoothstreamingmedia")
            || lower.contains("schemas.microsoft.com/2008/10/smoothstreaming")
        {
            return ManifestType::Mss;
        }

        // DASH检测 (MPD)
        if lower.contains("<mpd") {
            return ManifestType::Dash;
        }

        ManifestType::Unknown
    }

    /// 检测URL类型
    #[allow(dead_code)]
    pub fn detect_url_type(url: &str) -> ManifestType {
        let url_lower = url.to_lowercase();

        if url_lower.ends_with(".m3u8") || url_lower.contains(".m3u8?") {
            ManifestType::Hls
        } else if url_lower.ends_with(".mpd") || url_lower.contains(".mpd?") {
            ManifestType::Dash
        } else if url_lower.ends_with(".ism")
            || url_lower.contains(".ism/manifest")
            || url_lower.contains("/manifest")
        {
            ManifestType::Mss
        } else {
            ManifestType::Unknown
        }
    }

    /// 从Content-Type头检测
    #[allow(dead_code)]
    pub fn detect_content_type_header(content_type: &str) -> ManifestType {
        let ct = content_type.to_lowercase();

        if ct.contains("mpegurl") || ct.contains("m3u8") || ct.contains("vnd.apple.mpegurl") {
            ManifestType::Hls
        } else if ct.contains("dash") || ct.contains("mpd") || ct.contains("application/dash+xml") {
            ManifestType::Dash
        } else if ct.contains("smooth") || ct.contains("ism") {
            ManifestType::Mss
        } else {
            ManifestType::Unknown
        }
    }

    /// 异步检测远程URL
    #[allow(dead_code)]
    pub async fn detect_remote(&self, url: &str) -> Result<ManifestType> {
        // 首先尝试从URL判断
        let url_type = Self::detect_url_type(url);
        if url_type != ManifestType::Unknown {
            return Ok(url_type);
        }

        // 发送HEAD请求获取Content-Type
        let response = self
            .client
            .head(url)
            .send()
            .await
            .map_err(|e| anyhow!("Failed to send HEAD request: {}", e))?;

        if let Some(ct) = response.headers().get("content-type") {
            if let Ok(ct_str) = ct.to_str() {
                let ct_type = Self::detect_content_type_header(ct_str);
                if ct_type != ManifestType::Unknown {
                    return Ok(ct_type);
                }
            }
        }

        // 如果HEAD请求无法判断，下载部分内容检测
        let response = self
            .client
            .get(url)
            .send()
            .await
            .map_err(|e| anyhow!("Failed to fetch content: {}", e))?;

        // 只读取前4KB
        let bytes = response
            .bytes()
            .await
            .map_err(|e| anyhow!("Failed to read response body: {}", e))?;

        let preview = String::from_utf8_lossy(&bytes[..bytes.len().min(4096)]);

        Ok(Self::detect_content_type(&preview))
    }

    /// 从文件扩展名检测
    #[allow(dead_code)]
    pub fn detect_by_extension(path: &str) -> ManifestType {
        let path_lower = path.to_lowercase();

        if path_lower.ends_with(".m3u8") {
            ManifestType::Hls
        } else if path_lower.ends_with(".mpd") {
            ManifestType::Dash
        } else if path_lower.ends_with(".ism") {
            ManifestType::Mss
        } else {
            ManifestType::Unknown
        }
    }
}

/// 合并基础URL
pub fn merge_base_url(base: &str, relative: &str) -> String {
    if relative.starts_with("http://") || relative.starts_with("https://") {
        return relative.to_string();
    }

    if let Ok(base_url) = Url::parse(base) {
        if let Ok(merged) = base_url.join(relative) {
            return merged.to_string();
        }
    }

    // 简单合并
    if relative.starts_with('/') {
        if let Ok(base_url) = Url::parse(base) {
            let scheme = base_url.scheme();
            let host = base_url.host_str().unwrap_or("");
            let port = base_url
                .port()
                .map(|p| format!(":{}", p))
                .unwrap_or_default();
            return format!("{}://{}{}{}", scheme, host, port, relative);
        }
    }

    // 相对路径合并
    let base_path = if base.ends_with('/') {
        base.to_string()
    } else {
        let pos = base.rfind('/').unwrap_or(0);
        base[..pos + 1].to_string()
    };

    format!("{}{}", base_path, relative)
}

/// 获取URL路径
#[allow(dead_code)]
pub fn get_url_path(url: &str) -> Option<String> {
    Url::parse(url).ok().map(|u| u.path().to_string())
}

/// 获取URL基础路径
#[allow(dead_code)]
pub fn get_url_base(url: &str) -> Option<String> {
    Url::parse(url).ok().and_then(|u| {
        let scheme = u.scheme();
        let host = u.host_str()?;
        let port = u.port().map(|p| format!(":{}", p)).unwrap_or_default();
        Some(format!("{}://{}{}", scheme, host, port))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_detect_content_type() {
        let hls_content = "#EXTM3U\n#EXT-X-VERSION:3";
        assert_eq!(
            ManifestDetector::detect_content_type(hls_content),
            ManifestType::Hls
        );

        let dash_content = "<?xml version=\"1.0\"?>\n<MPD xmlns=\"...\"";
        assert_eq!(
            ManifestDetector::detect_content_type(dash_content),
            ManifestType::Dash
        );
        let mss_content = "<SmoothStreamingMedia></SmoothStreamingMedia>";
        assert_eq!(
            ManifestDetector::detect_content_type(mss_content),
            ManifestType::Mss
        );
    }

    #[test]
    fn test_merge_base_url() {
        assert_eq!(
            merge_base_url("https://example.com/path/", "file.ts"),
            "https://example.com/path/file.ts"
        );
        assert_eq!(
            merge_base_url("https://example.com/path/manifest.m3u8", "../file.ts"),
            "https://example.com/file.ts"
        );
        assert_eq!(
            merge_base_url("https://example.com/", "https://other.com/file.ts"),
            "https://other.com/file.ts"
        );
    }
}
