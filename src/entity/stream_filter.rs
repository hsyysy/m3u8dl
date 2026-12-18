use serde::{Deserialize, Serialize};

/// 流过滤器
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[allow(dead_code)]
pub struct StreamFilter {
    /// ID正则
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// 语言正则
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lang: Option<String>,
    /// 名称正则
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// 编解码器正则
    #[serde(skip_serializing_if = "Option::is_none")]
    pub codecs: Option<String>,
    /// 分辨率正则
    #[serde(skip_serializing_if = "Option::is_none")]
    pub res: Option<String>,
    /// 帧率正则
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frame: Option<String>,
    /// 最小分片数
    #[serde(skip_serializing_if = "Option::is_none")]
    pub segs_min: Option<usize>,
    /// 最大分片数
    #[serde(skip_serializing_if = "Option::is_none")]
    pub segs_max: Option<usize>,
    /// 声道正则
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ch: Option<String>,
    /// 范围正则
    #[serde(skip_serializing_if = "Option::is_none")]
    pub range: Option<String>,
    /// URL正则
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// 最小播放列表时长
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plist_dur_min: Option<String>,
    /// 最大播放列表时长
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plist_dur_max: Option<String>,
    /// 选择方式
    pub for_selection: String,
}

impl StreamFilter {
    #[allow(dead_code)]
    pub fn new(for_selection: impl Into<String>) -> Self {
        Self {
            id: None,
            lang: None,
            name: None,
            codecs: None,
            res: None,
            frame: None,
            segs_min: None,
            segs_max: None,
            ch: None,
            range: None,
            url: None,
            plist_dur_min: None,
            plist_dur_max: None,
            for_selection: for_selection.into(),
        }
    }
}
