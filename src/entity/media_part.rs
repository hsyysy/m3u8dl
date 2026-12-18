use crate::entity::MediaSegment;
use serde::{Deserialize, Serialize};

/// 媒体部分 (主要处理 EXT-X-DISCONTINUITY)
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct MediaPart {
    /// 本部分对应的媒体初始化段（如 HLS EXT-X-MAP / DASH Initialization）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_init: Option<MediaSegment>,
    /// DASH Period 顺序索引（HLS 为 None）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub period_index: Option<usize>,
    /// DASH Period 起始秒数
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub period_start: Option<f64>,
    /// DASH Period 时长（秒）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub period_duration: Option<f64>,
    /// 因过滤中间分片导致时间轴不连续，合并时必须独立组装并规范化
    #[serde(skip)]
    pub force_separate: bool,
    /// 这些分片索引之前存在不连续断点（直播展平时保留 EXT-X-DISCONTINUITY 信息）
    #[serde(skip)]
    pub split_before_segment_indices: Vec<usize>,
    /// 分片列表
    #[serde(default)]
    pub media_segments: Vec<MediaSegment>,
}

impl MediaPart {
    pub fn new() -> Self {
        Self {
            media_init: None,
            period_index: None,
            period_start: None,
            period_duration: None,
            force_separate: false,
            split_before_segment_indices: Vec::new(),
            media_segments: Vec::new(),
        }
    }

    pub fn with_segments(mut self, segments: Vec<MediaSegment>) -> Self {
        self.media_segments = segments;
        self
    }

    /// 添加分片
    pub fn add_segment(&mut self, segment: MediaSegment) {
        self.media_segments.push(segment);
    }

    /// 获取分片数量
    #[allow(dead_code)]
    pub fn segment_count(&self) -> usize {
        self.media_segments.len()
    }

    /// 获取总时长
    #[allow(dead_code)]
    pub fn total_duration(&self) -> f64 {
        self.media_segments.iter().map(|s| s.duration).sum()
    }
}
