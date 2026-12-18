use crate::entity::Playlist;
use crate::enums::{MediaType, RoleType};
use serde::{Deserialize, Serialize};

/// MSS 数据 (Smooth Streaming)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MSSData {
    pub four_cc: String,
    pub stream_index: u32,
    pub quality_levels: Vec<MSSQualityLevel>,
    pub chunks: Vec<MSSChunk>,
    #[serde(default)]
    pub stream_type: String,
    #[serde(default)]
    pub timescale: u32,
    #[serde(default)]
    pub duration: u64,
    #[serde(default)]
    pub bandwidth: u32,
    #[serde(default)]
    pub width: u32,
    #[serde(default)]
    pub height: u32,
    #[serde(default)]
    pub channels: u32,
    #[serde(default)]
    pub sampling_rate: u32,
    #[serde(default)]
    pub bits_per_sample: u32,
    #[serde(default)]
    pub nal_unit_length_field: u32,
    #[serde(default)]
    pub codec_private_data: String,
    #[serde(default)]
    pub language: Option<String>,
    #[serde(default)]
    pub handler_name: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MSSQualityLevel {
    pub index: u32,
    pub bitrate: u32,
    pub four_cc: String,
    pub max_width: Option<u32>,
    pub max_height: Option<u32>,
    pub audio_tag: Option<String>,
    pub nal_unit_length_field: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channels: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sampling_rate: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bits_per_sample: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codec_private_data: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MSSChunk {
    pub index: u32,
    pub duration: f64,
    pub url: String,
    /// 分片起始时间（100纳秒刻度）
    pub timestamp: u64,
}

/// 流规格
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamSpec {
    /// 媒体类型
    #[serde(rename = "type")]
    pub media_type: Option<MediaType>,
    /// 组ID
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group_id: Option<String>,
    /// 语言
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    /// 名称
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// 默认选择
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<bool>,
    /// 被跳过的分片总时长
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skipped_duration: Option<f64>,
    /// 合并音频需要按顺序裁剪并拼接的输出时间区间（秒）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_trim_ranges: Option<Vec<(f64, f64)>>,
    /// MSS信息
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mss_data: Option<MSSData>,
    /// 带宽
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bandwidth: Option<u32>,
    /// 编解码器
    #[serde(skip_serializing_if = "Option::is_none")]
    pub codecs: Option<String>,
    /// 分辨率
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolution: Option<String>,
    /// 帧率
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frame_rate: Option<f64>,
    /// 声道
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channels: Option<String>,
    /// 扩展名
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extension: Option<String>,
    /// 角色类型 (DASH)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<RoleType>,
    /// 色域信息
    #[serde(skip_serializing_if = "Option::is_none")]
    pub video_range: Option<String>,
    /// 特征
    #[serde(skip_serializing_if = "Option::is_none")]
    pub characteristics: Option<String>,
    /// 发布时间
    #[serde(skip_serializing_if = "Option::is_none")]
    pub publish_time: Option<chrono::DateTime<chrono::Utc>>,
    /// 外部轨道GroupId
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub video_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subtitle_id: Option<String>,
    /// Period ID (DASH)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub period_id: Option<String>,
    /// Period 顺序索引（DASH，用于多 Period 分组与合并）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub period_index: Option<usize>,
    /// URL
    pub url: String,
    /// 原始URL
    #[serde(skip_serializing_if = "Option::is_none")]
    pub original_url: Option<String>,
    /// 播放列表
    #[serde(skip_serializing_if = "Option::is_none")]
    pub playlist: Option<Playlist>,
}

impl StreamSpec {
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            media_type: None,
            group_id: None,
            language: None,
            name: None,
            default: None,
            skipped_duration: None,
            audio_trim_ranges: None,
            mss_data: None,
            bandwidth: None,
            codecs: None,
            resolution: None,
            frame_rate: None,
            channels: None,
            extension: None,
            role: None,
            video_range: None,
            characteristics: None,
            publish_time: None,
            audio_id: None,
            video_id: None,
            subtitle_id: None,
            period_id: None,
            period_index: None,
            url: url.into(),
            original_url: None,
            playlist: None,
        }
    }

    /// 获取分片数量
    #[allow(dead_code)]
    pub fn segments_count(&self) -> usize {
        self.playlist.as_ref().map_or(0, |p| p.segment_count())
    }

    /// 转换为简短字符串表示
    pub fn to_short_string(&self) -> String {
        let prefix = match self.media_type {
            Some(MediaType::Audio) => "Aud",
            Some(MediaType::Subtitles) => "Sub",
            Some(MediaType::Video) => "Vid",
            _ => "Unk",
        };

        match self.media_type {
            Some(MediaType::Audio) => {
                format!(
                    "{} {} | {} | {} | {} | {}CH | {:?}",
                    prefix,
                    self.group_id.as_deref().unwrap_or("-"),
                    self.bandwidth
                        .map(|b| format!("{} Kbps", b / 1000))
                        .unwrap_or_default(),
                    self.name.as_deref().unwrap_or("-"),
                    self.codecs.as_deref().unwrap_or("-"),
                    self.channels.as_deref().unwrap_or("-"),
                    self.role.unwrap_or(RoleType::Main)
                )
            }
            Some(MediaType::Subtitles) => {
                format!(
                    "{} {} | {} | {} | {:?}",
                    prefix,
                    self.language.as_deref().unwrap_or("-"),
                    self.name.as_deref().unwrap_or("-"),
                    self.codecs.as_deref().unwrap_or("-"),
                    self.role.unwrap_or(RoleType::Subtitle)
                )
            }
            _ => {
                format!(
                    "{} {} | {} Kbps | {} | {} | {:?}",
                    prefix,
                    self.resolution.as_deref().unwrap_or("-"),
                    self.bandwidth.unwrap_or(0) / 1000,
                    self.group_id.as_deref().unwrap_or("-"),
                    self.codecs.as_deref().unwrap_or("-"),
                    self.role.unwrap_or(RoleType::Main)
                )
            }
        }
    }

    /// 获取总时长
    #[allow(dead_code)]
    pub fn total_duration(&self) -> f64 {
        self.playlist.as_ref().map_or(0.0, |p| p.total_duration())
    }
}
