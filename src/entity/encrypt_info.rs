use crate::enums::EncryptMethod;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct EncryptInfo {
    /// 加密方式，默认无加密
    #[serde(default)]
    pub method: EncryptMethod,
    /// 密钥（禁止写入 meta.json 等序列化输出，避免明文泄露）
    #[serde(skip_serializing)]
    pub key: Option<Vec<u8>>,
    /// 初始化向量
    #[serde(skip_serializing_if = "Option::is_none")]
    pub iv: Option<Vec<u8>>,
    /// KID (Key ID)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kid: Option<String>,
}

impl EncryptInfo {
    pub fn new() -> Self {
        Self {
            method: EncryptMethod::None,
            key: None,
            iv: None,
            kid: None,
        }
    }

    #[allow(dead_code)]
    pub fn from_method(method: &str) -> Self {
        Self {
            method: EncryptMethod::from_str(method),
            key: None,
            iv: None,
            kid: None,
        }
    }

    #[allow(dead_code)]
    pub fn with_key(mut self, key: Vec<u8>) -> Self {
        self.key = Some(key);
        self
    }

    #[allow(dead_code)]
    pub fn with_iv(mut self, iv: Vec<u8>) -> Self {
        self.iv = Some(iv);
        self
    }

    #[allow(dead_code)]
    pub fn with_kid(mut self, kid: String) -> Self {
        self.kid = Some(kid);
        self
    }

    /// 判断是否已加密
    pub fn is_encrypted(&self) -> bool {
        self.method != EncryptMethod::None
    }
}
