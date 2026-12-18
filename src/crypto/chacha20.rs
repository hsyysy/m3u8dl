use anyhow::{anyhow, Result};
use bytes::Bytes;
use chacha20::cipher::{KeyIvInit, StreamCipher};
use chacha20::ChaCha20;
use cipher::generic_array::GenericArray;

/// ChaCha20解密
pub fn decrypt(data: &Bytes, key: &[u8], nonce: &[u8]) -> Result<Bytes> {
    if key.len() != 32 {
        return Err(anyhow!("ChaCha20需要32字节密钥，实际{}字节", key.len()));
    }
    if nonce.len() != 12 {
        return Err(anyhow!("ChaCha20需要12字节nonce，实际{}字节", nonce.len()));
    }

    let key_arr = GenericArray::from_slice(key);
    let nonce_arr = GenericArray::from_slice(nonce);
    let mut cipher = ChaCha20::new(key_arr, nonce_arr);

    let mut buffer = data.to_vec();
    cipher.apply_keystream(&mut buffer);

    Ok(Bytes::from(buffer))
}

/// ChaCha20-Poly1305解密 (带认证)
#[allow(dead_code)]
pub fn decrypt_poly1305(
    data: &Bytes,
    key: &[u8],
    nonce: &[u8],
    aad: Option<&[u8]>,
) -> Result<Bytes> {
    use chacha20poly1305::{
        aead::{Aead, KeyInit, Payload},
        ChaCha20Poly1305, Nonce,
    };

    if key.len() != 32 {
        return Err(anyhow!("ChaCha20-Poly1305需要32字节密钥"));
    }
    if nonce.len() != 12 {
        return Err(anyhow!("ChaCha20-Poly1305需要12字节nonce"));
    }

    let cipher = ChaCha20Poly1305::new(GenericArray::from_slice(key));

    let nonce_arr = Nonce::from_slice(nonce);

    let payload = if let Some(aad) = aad {
        Payload { msg: data, aad }
    } else {
        Payload {
            msg: data,
            aad: b"",
        }
    };

    let plaintext = cipher
        .decrypt(nonce_arr, payload)
        .map_err(|e| anyhow!("解密失败: {:?}", e))?;

    Ok(Bytes::from(plaintext))
}

/// 生成标准ChaCha20 nonce
#[allow(dead_code)]
pub fn generate_nonce(iv: &[u8]) -> Vec<u8> {
    if iv.len() >= 12 {
        iv[..12].to_vec()
    } else {
        let mut nonce = vec![0u8; 12];
        nonce[..iv.len()].copy_from_slice(iv);
        nonce
    }
}

/// 从分片索引生成nonce
#[allow(dead_code)]
pub fn nonce_from_index(index: u64) -> Vec<u8> {
    let mut nonce = vec![0u8; 12];
    let bytes = index.to_be_bytes();
    // 将索引放在nonce的后8字节
    nonce[4..].copy_from_slice(&bytes);
    nonce
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_chacha20_roundtrip() {
        let key = [0x42u8; 32];
        let nonce = [0x24u8; 12];
        let data = Bytes::from_static(b"chacha20 stream payload with tail");
        let encrypted = decrypt(&data, &key, &nonce).unwrap();
        assert_ne!(encrypted.as_ref(), data.as_ref());
        let decrypted = decrypt(&encrypted, &key, &nonce).unwrap();
        assert_eq!(decrypted.as_ref(), data.as_ref());
    }

    #[test]
    fn test_chacha20_invalid_key_nonce() {
        let data = Bytes::from_static(b"abc");
        assert!(decrypt(&data, &[0u8; 16], &[0u8; 12]).is_err());
        assert!(decrypt(&data, &[0u8; 32], &[0u8; 8]).is_err());
    }
}
