use crate::crypto::{aes, chacha20};
use crate::entity::EncryptInfo;
use crate::enums::EncryptMethod;
use anyhow::{anyhow, Result};
use bytes::Bytes;

/// 解密分片
pub async fn decrypt_segment(data: &Bytes, encrypt_info: &EncryptInfo) -> Result<Bytes> {
    if !encrypt_info.is_encrypted() {
        return Ok(data.clone());
    }

    let key = encrypt_info
        .key
        .as_ref()
        .ok_or_else(|| anyhow!("缺少解密密钥"))?;

    let result = match encrypt_info.method {
        EncryptMethod::Aes128 => {
            let iv = encrypt_info
                .iv
                .as_ref()
                .ok_or_else(|| anyhow!("缺少AES-128 IV"))?;
            aes::decrypt_cbc(data, key, iv)?
        }
        EncryptMethod::Aes128Ecb => aes::decrypt_ecb(data, key)?,
        EncryptMethod::ChaCha20 => {
            let iv = encrypt_info
                .iv
                .as_ref()
                .ok_or_else(|| anyhow!("缺少ChaCha20 IV/nonce"))?;
            chacha20::decrypt(data, key, iv)?
        }
        EncryptMethod::Cenc => {
            // CENC解密需要额外处理
            decrypt_cenc(data, key, encrypt_info.iv.as_ref())?
        }
        _ => {
            return Err(anyhow!("不支持的加密方法: {:?}", encrypt_info.method));
        }
    };

    Ok(result)
}

/// CENC解密 (Common Encryption)
fn decrypt_cenc(data: &Bytes, key: &[u8], iv: Option<&Vec<u8>>) -> Result<Bytes> {
    // CENC格式: [样本大小][样本数据]...
    // 每个样本可能有子样本

    // 简化实现，实际CENC需要解析ISO BMFF盒子结构
    // 这里使用全样本解密
    let iv = iv.ok_or_else(|| anyhow!("CENC需要IV"))?;
    aes::decrypt_cbc(data, key, iv)
}

/// SAMPLE-AES解密
#[allow(dead_code)]
pub fn decrypt_sample_aes(data: &Bytes, key: &[u8], iv: &[u8]) -> Result<Bytes> {
    // SAMPLE-AES只加密每个样本的一部分
    // 具体取决于编解码器类型

    // 对于H.264，通常是加密NAL unit的payload
    // 简化实现，实际实现需要解析NAL unit
    aes::decrypt_cbc(data, key, iv)
}

/// 尝试解密（带密钥ID匹配）
#[allow(dead_code)]
pub async fn try_decrypt_with_kid(
    data: &Bytes,
    encrypt_info: &EncryptInfo,
    keys: &[(String, Vec<u8>)],
) -> Result<Bytes> {
    // 如果有KID，尝试匹配
    if let Some(ref kid) = encrypt_info.kid {
        for (k_id, key) in keys {
            if k_id.eq_ignore_ascii_case(kid) {
                let mut info = encrypt_info.clone();
                info.key = Some(key.clone());
                return decrypt_segment(data, &info).await;
            }
        }
    }

    // 尝试所有密钥
    for (_, key) in keys {
        let mut info = encrypt_info.clone();
        info.key = Some(key.clone());
        match decrypt_segment(data, &info).await {
            Ok(result) => return Ok(result),
            Err(_) => continue,
        }
    }

    Err(anyhow!("没有匹配的密钥"))
}
