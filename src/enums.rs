/// 媒体类型
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum MediaType {
    Audio,
    Video,
    Subtitles,
    ClosedCaptions,
}

impl std::fmt::Display for MediaType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MediaType::Audio => write!(f, "AUDIO"),
            MediaType::Video => write!(f, "VIDEO"),
            MediaType::Subtitles => write!(f, "SUBTITLES"),
            MediaType::ClosedCaptions => write!(f, "CLOSED-CAPTIONS"),
        }
    }
}

/// 加密方法
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, Default, serde::Serialize, serde::Deserialize,
)]
pub enum EncryptMethod {
    #[default]
    None,
    Aes128,
    Aes128Ecb,
    SampleAes,
    SampleAesCtr,
    Cenc,
    ChaCha20,
    Unknown,
}

impl std::fmt::Display for EncryptMethod {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EncryptMethod::None => write!(f, "NONE"),
            EncryptMethod::Aes128 => write!(f, "AES-128"),
            EncryptMethod::Aes128Ecb => write!(f, "AES-128-ECB"),
            EncryptMethod::SampleAes => write!(f, "SAMPLE-AES"),
            EncryptMethod::SampleAesCtr => write!(f, "SAMPLE-AES-CTR"),
            EncryptMethod::Cenc => write!(f, "CENC"),
            EncryptMethod::ChaCha20 => write!(f, "CHACHA20"),
            EncryptMethod::Unknown => write!(f, "UNKNOWN"),
        }
    }
}

impl EncryptMethod {
    pub fn from_str(s: &str) -> Self {
        match s.to_uppercase().replace("-", "_").as_str() {
            "NONE" => EncryptMethod::None,
            "AES_128" | "AES128" => EncryptMethod::Aes128,
            "AES_128_ECB" | "AES128ECB" => EncryptMethod::Aes128Ecb,
            "SAMPLE_AES" | "SAMPLEAES" => EncryptMethod::SampleAes,
            "SAMPLE_AES_CTR" | "SAMPLEAESCTR" => EncryptMethod::SampleAesCtr,
            "CENC" => EncryptMethod::Cenc,
            "CHACHA20" | "CHACHA_20" => EncryptMethod::ChaCha20,
            _ => EncryptMethod::Unknown,
        }
    }
}

/// 角色类型 (DASH)
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, Default, serde::Serialize, serde::Deserialize,
)]
pub enum RoleType {
    #[default]
    Main,
    Alternate,
    Supplementary,
    Commentary,
    Dub,
    Emergency,
    Caption,
    Subtitle,
    Sign,
    Description,
}

impl std::fmt::Display for RoleType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RoleType::Main => write!(f, "main"),
            RoleType::Alternate => write!(f, "alternate"),
            RoleType::Supplementary => write!(f, "supplementary"),
            RoleType::Commentary => write!(f, "commentary"),
            RoleType::Dub => write!(f, "dub"),
            RoleType::Emergency => write!(f, "emergency"),
            RoleType::Caption => write!(f, "caption"),
            RoleType::Subtitle => write!(f, "subtitle"),
            RoleType::Sign => write!(f, "sign"),
            RoleType::Description => write!(f, "description"),
        }
    }
}

/// 提取器类型
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[allow(dead_code)]
pub enum ExtractorType {
    Hls,
    Dash,
    Mss,
    LiveTs,
}

impl std::fmt::Display for ExtractorType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ExtractorType::Hls => write!(f, "HLS"),
            ExtractorType::Dash => write!(f, "DASH"),
            ExtractorType::Mss => write!(f, "MSS"),
            ExtractorType::LiveTs => write!(f, "LiveTS"),
        }
    }
}

/// 选择方式
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[allow(dead_code)]
pub enum ChoiceType {
    Yes,
    No,
}

/// 下载状态
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[allow(dead_code)]
pub enum DownloadStatus {
    Pending,
    Downloading,
    Completed,
    Failed,
    Skipped,
}

impl std::fmt::Display for DownloadStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DownloadStatus::Pending => write!(f, "Pending"),
            DownloadStatus::Downloading => write!(f, "Downloading"),
            DownloadStatus::Completed => write!(f, "Completed"),
            DownloadStatus::Failed => write!(f, "Failed"),
            DownloadStatus::Skipped => write!(f, "Skipped"),
        }
    }
}
