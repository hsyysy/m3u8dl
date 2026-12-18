pub mod aes;
pub mod chacha20;
pub mod decrypt;

// Re-export decrypt_segment for external use
#[allow(unused_imports)]
pub use decrypt::decrypt_segment;

use crate::enums::EncryptMethod;
use anyhow::{anyhow, Result};

/// 加密工具
#[allow(dead_code)]
pub struct CryptoUtil;

impl CryptoUtil {
    /// 检测加密方法
    #[allow(dead_code)]
    pub fn detect_method(content: &[u8]) -> EncryptMethod {
        // 检测是否可能是AES加密的特征
        if content.len() >= 16 && Self::is_common_iv(&content[..16]) {
            return EncryptMethod::Aes128;
        }
        EncryptMethod::None
    }

    /// 检测是否是常见的IV模式
    #[allow(dead_code)]
    fn is_common_iv(data: &[u8]) -> bool {
        // 常见的IV模式检测
        data.iter().take(8).all(|&b| b == 0)
    }

    /// 解析HEX密钥
    #[allow(dead_code)]
    pub fn parse_hex_key(hex_str: &str) -> Result<Vec<u8>> {
        hex::decode(hex_str.trim_start_matches("0x")).map_err(|e| anyhow!("解析HEX密钥失败: {}", e))
    }

    /// 解析Base64密钥
    #[allow(dead_code)]
    pub fn parse_base64_key(base64_str: &str) -> Result<Vec<u8>> {
        use base64::Engine;
        base64::engine::general_purpose::STANDARD
            .decode(base64_str)
            .map_err(|e| anyhow!("解析Base64密钥失败: {}", e))
    }

    /// 解析密钥文件（支持原始二进制、HEX 文本、Base64 文本）
    #[allow(dead_code)]
    pub async fn parse_key_file(path: &std::path::Path) -> Result<Vec<u8>> {
        let raw = tokio::fs::read(path)
            .await
            .map_err(|e| anyhow!("读取密钥文件失败: {}", e))?;

        if raw.len() == 16 || raw.len() == 24 || raw.len() == 32 {
            return Ok(raw);
        }

        let content = String::from_utf8_lossy(&raw);
        Self::parse_key_material(content.trim())
    }

    /// 解析密钥来源：可以是文件路径、HEX 字符串或 Base64 字符串
    #[allow(dead_code)]
    pub fn parse_key_material(input: &str) -> Result<Vec<u8>> {
        let trimmed = input.trim();
        let path = std::path::Path::new(trimmed);
        if path.exists() && path.is_file() {
            let raw = std::fs::read(path).map_err(|e| anyhow!("读取密钥文件失败: {}", e))?;
            if raw.len() == 16 || raw.len() == 24 || raw.len() == 32 {
                return Ok(raw);
            }
            let text = String::from_utf8_lossy(&raw);
            return Self::parse_key_string(text.trim());
        }
        Self::parse_key_string(trimmed)
    }

    fn parse_key_string(input: &str) -> Result<Vec<u8>> {
        let hex_part = input
            .strip_prefix("0x")
            .or_else(|| input.strip_prefix("0X"))
            .unwrap_or(input);
        if !hex_part.is_empty()
            && hex_part.len().is_multiple_of(2)
            && (hex_part.len() == 32 || hex_part.len() == 48 || hex_part.len() == 64)
            && hex_part.chars().all(|c| c.is_ascii_hexdigit())
        {
            return Self::parse_hex_key(hex_part);
        }
        if let Ok(decoded) = Self::parse_base64_key(input) {
            if matches!(decoded.len(), 16 | 32 | 64) {
                return Ok(decoded);
            }
        }
        Err(anyhow!("无法解析密钥: {}", input))
    }

    /// 解析 IV 来源：文件、HEX（可带 0x，不足 16 字节左侧补零）或 Base64
    #[allow(dead_code)]
    pub fn parse_iv_material(input: &str) -> Result<Vec<u8>> {
        let trimmed = input.trim();
        let path = std::path::Path::new(trimmed);
        let raw = if path.exists() && path.is_file() {
            std::fs::read(path).map_err(|e| anyhow!("读取IV文件失败: {}", e))?
        } else {
            let hex_part = trimmed
                .strip_prefix("0x")
                .or_else(|| trimmed.strip_prefix("0X"))
                .unwrap_or(trimmed);
            if !hex_part.is_empty()
                && hex_part.len() <= 32
                && hex_part.chars().all(|c| c.is_ascii_hexdigit())
            {
                let padded = format!("{:0>32}", hex_part);
                hex::decode(padded).map_err(|e| anyhow!("解析HEX IV失败: {}", e))?
            } else {
                Self::parse_base64_key(trimmed).map_err(|_| anyhow!("无法解析IV: {}", input))?
            }
        };
        if raw.len() == 16 {
            Ok(raw)
        } else if raw.len() < 16 {
            let mut iv = vec![0u8; 16];
            iv[16 - raw.len()..].copy_from_slice(&raw);
            Ok(iv)
        } else {
            Ok(raw[..16].to_vec())
        }
    }

    /// 生成IV
    #[allow(dead_code)]
    pub fn generate_iv(method: EncryptMethod, index: u64) -> Option<Vec<u8>> {
        match method {
            EncryptMethod::Aes128 | EncryptMethod::Aes128Ecb => {
                // 使用索引作为IV的一部分
                let mut iv = vec![0u8; 16];
                let bytes = index.to_be_bytes();
                iv[8..].copy_from_slice(&bytes);
                Some(iv)
            }
            _ => None,
        }
    }
}
