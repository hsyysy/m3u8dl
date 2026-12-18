use crate::entity::{MediaPart, MediaSegment};
use serde::{Deserialize, Serialize};

/// 播放列表
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Playlist {
    /// URL
    pub url: String,
    /// 是否直播
    #[serde(default)]
    pub is_live: bool,
    /// 直播刷新间隔毫秒（默认15秒）
    #[serde(default = "default_refresh_interval")]
    pub refresh_interval_ms: f64,
    /// 最长分片时长
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_duration: Option<f64>,
    /// INIT信息 (MP4初始化分片)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub media_init: Option<MediaSegment>,
    /// 分片部分列表
    #[serde(default)]
    pub media_parts: Vec<MediaPart>,
}

fn default_refresh_interval() -> f64 {
    15000.0
}

impl Playlist {
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            is_live: false,
            refresh_interval_ms: 15000.0,
            target_duration: None,
            media_init: None,
            media_parts: Vec::new(),
        }
    }

    #[allow(dead_code)]
    pub fn set_live(mut self, is_live: bool) -> Self {
        self.is_live = is_live;
        self
    }

    #[allow(dead_code)]
    pub fn set_refresh_interval(mut self, interval_ms: f64) -> Self {
        self.refresh_interval_ms = interval_ms;
        self
    }

    /// 添加媒体部分
    pub fn add_media_part(&mut self, part: MediaPart) {
        self.media_parts.push(part);
    }

    /// 获取所有分片
    #[allow(dead_code)]
    pub fn all_segments(&self) -> Vec<&MediaSegment> {
        self.media_parts
            .iter()
            .flat_map(|p| &p.media_segments)
            .collect()
    }

    /// 获取所有分片数量
    #[allow(dead_code)]
    pub fn segment_count(&self) -> usize {
        self.media_parts.iter().map(|p| p.segment_count()).sum()
    }

    /// 获取总时长
    #[allow(dead_code)]
    pub fn total_duration(&self) -> f64 {
        self.media_parts.iter().map(|p| p.total_duration()).sum()
    }

    /// 设置媒体初始化分片
    pub fn set_init_segment(&mut self, segment: MediaSegment) {
        self.media_init = Some(segment);
    }
}
