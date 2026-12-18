pub mod dash_parser;
pub mod hls_parser;
pub mod manifest_detector;
pub mod mss_moov;
pub mod mss_parser;

use crate::entity::StreamSpec;
use anyhow::Result;
use async_trait::async_trait;

/// 提取器特征
#[async_trait]
pub trait Extractor: Send + Sync {
    /// 提取流规格
    async fn extract(&self, content: &str, base_url: &str) -> Result<Vec<StreamSpec>>;

    /// 检测是否支持此内容
    fn can_parse(&self, content: &str) -> bool;
}

/// 提取器工厂
pub struct ExtractorFactory;

impl ExtractorFactory {
    /// 创建带HTTP客户端的提取器（用于下载远程KEY等）
    pub fn create_with_client(
        content: &str,
        client: reqwest::Client,
    ) -> Option<Box<dyn Extractor>> {
        let hls = hls_parser::HlsExtractor::with_http_client(client);
        if hls.can_parse(content) {
            return Some(Box::new(hls));
        }
        let dash = dash_parser::DashExtractor::new();
        if dash.can_parse(content) {
            return Some(Box::new(dash));
        }
        let mss = mss_parser::MssExtractor::new();
        if mss.can_parse(content) {
            return Some(Box::new(mss));
        }
        None
    }
}

/// 解析主函数（带HTTP客户端）
pub async fn parse_manifest_with_client(
    content: &str,
    base_url: &str,
    client: reqwest::Client,
) -> Result<Vec<StreamSpec>> {
    let extractor = ExtractorFactory::create_with_client(content, client)
        .ok_or_else(|| anyhow::anyhow!("无法识别清单格式"))?;

    extractor.extract(content, base_url).await
}
