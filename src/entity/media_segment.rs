use crate::entity::EncryptInfo;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MediaSegment {
    /// 分片索引
    pub index: usize,
    /// 时长
    pub duration: f64,
    /// 标题
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// 日期时间
    #[serde(skip_serializing_if = "Option::is_none")]
    pub date_time: Option<chrono::DateTime<chrono::Utc>>,
    /// 开始范围 (用于字节范围请求)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_range: Option<u64>,
    /// 预期长度
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expect_length: Option<u64>,
    /// 加密信息
    #[serde(flatten)]
    pub encrypt_info: EncryptInfo,
    /// URL
    pub url: String,
    /// MPD分片文件名
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name_from_var: Option<String>,
    /// 清单声明的真实分片起始时间（秒），如 MSS 的 c@t 时间戳
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_time: Option<f64>,
    /// HLS 当前不连续段内的分片起始时间（秒），用于字幕时间轴映射
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hls_time: Option<f64>,
}

impl MediaSegment {
    pub fn new(index: usize, url: impl Into<String>) -> Self {
        Self {
            index,
            duration: 0.0,
            title: None,
            date_time: None,
            start_range: None,
            expect_length: None,
            encrypt_info: EncryptInfo::new(),
            url: url.into(),
            name_from_var: None,
            source_time: None,
            hls_time: None,
        }
    }

    pub fn with_duration(mut self, duration: f64) -> Self {
        self.duration = duration;
        self
    }

    pub fn with_range(mut self, start: u64, length: u64) -> Self {
        self.start_range = Some(start);
        self.expect_length = Some(length);
        self
    }

    /// 获取结束范围
    pub fn stop_range(&self) -> Option<u64> {
        match (self.start_range, self.expect_length) {
            (Some(start), Some(length)) => Some(start + length - 1),
            _ => None,
        }
    }

    /// 判断是否是加密分片
    pub fn is_encrypted(&self) -> bool {
        self.encrypt_info.is_encrypted()
    }
}

impl PartialEq for MediaSegment {
    fn eq(&self, other: &Self) -> bool {
        self.index == other.index
            && (self.duration - other.duration).abs() < 0.001
            && self.title == other.title
            && self.start_range == other.start_range
            && self.stop_range() == other.stop_range()
            && self.expect_length == other.expect_length
            && self.url == other.url
    }
}

impl Eq for MediaSegment {}

impl std::hash::Hash for MediaSegment {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.index.hash(state);
        self.duration.to_bits().hash(state);
        self.title.hash(state);
        self.start_range.hash(state);
        self.expect_length.hash(state);
        self.url.hash(state);
    }
}
