use aes::cipher::{BlockDecrypt, BlockEncrypt, KeyInit};
use aes::Aes128;
use anyhow::{anyhow, Result};
use bytes::Bytes;
use cipher::generic_array::GenericArray;

/// AES-128 CBC解密
pub fn decrypt_cbc(data: &Bytes, key: &[u8], iv: &[u8]) -> Result<Bytes> {
    if key.len() != 16 {
        return Err(anyhow!("AES-128需要16字节密钥，实际{}字节", key.len()));
    }
    if iv.len() != 16 {
        return Err(anyhow!("AES-128需要16字节IV，实际{}字节", iv.len()));
    }

    if !data.len().is_multiple_of(16) {
        return Err(anyhow!(
            "AES-128 CBC密文长度必须是16的倍数，实际{}字节",
            data.len()
        ));
    }

    let cipher = Aes128::new_from_slice(key).map_err(|e| anyhow!("创建AES密钥失败: {:?}", e))?;

    let iv_arr = GenericArray::from_slice(iv);
    let mut buffer = data.to_vec();

    // CBC模式解密
    let mut prev_block = *iv_arr;
    for chunk in buffer.as_chunks_mut::<16>().0 {
        let block = GenericArray::from_mut_slice(&mut chunk[..]);
        let temp = *block;
        cipher.decrypt_block(block);
        // XOR with previous ciphertext block (or IV for first block)
        for (b, p) in block.iter_mut().zip(prev_block.iter()) {
            *b ^= p;
        }
        prev_block = temp;
    }

    // 如果需要PKCS7解填充
    let unpadded = unpad_pkcs7(&buffer).map_err(|e| anyhow!("解填充失败: {}", e))?;

    Ok(Bytes::from(unpadded.to_vec()))
}

/// AES-128 ECB解密
pub fn decrypt_ecb(data: &Bytes, key: &[u8]) -> Result<Bytes> {
    if key.len() != 16 {
        return Err(anyhow!("AES-128需要16字节密钥，实际{}字节", key.len()));
    }

    if !data.len().is_multiple_of(16) {
        return Err(anyhow!(
            "AES-128 ECB密文长度必须是16的倍数，实际{}字节",
            data.len()
        ));
    }

    let cipher = Aes128::new_from_slice(key).map_err(|e| anyhow!("创建AES密钥失败: {:?}", e))?;

    let mut buffer = data.to_vec();

    // 解密每个块
    for chunk in buffer.as_chunks_mut::<16>().0 {
        let block = GenericArray::from_mut_slice(&mut chunk[..]);
        cipher.decrypt_block(block);
    }

    // 解填充
    let unpadded = unpad_pkcs7(&buffer).map_err(|e| anyhow!("解填充失败: {}", e))?;

    Ok(Bytes::from(unpadded.to_vec()))
}

/// AES-128 CTR解密
#[allow(dead_code)]
pub fn decrypt_ctr(data: &Bytes, key: &[u8], iv: &[u8]) -> Result<Bytes> {
    if key.len() != 16 {
        return Err(anyhow!("AES-128需要16字节密钥"));
    }
    if iv.len() != 16 {
        return Err(anyhow!("CTR需要16字节IV/nonce"));
    }

    // 手动CTR模式实现
    let cipher = Aes128::new_from_slice(key).map_err(|e| anyhow!("创建AES密钥失败: {:?}", e))?;
    let mut counter = GenericArray::clone_from_slice(iv);
    let mut buffer = data.to_vec();

    for chunk in buffer.chunks_mut(16) {
        let mut keystream = counter;
        cipher.encrypt_block(&mut keystream);

        for (b, k) in chunk.iter_mut().zip(keystream.iter()) {
            *b ^= k;
        }

        // 增加计数器
        for b in counter.iter_mut().rev() {
            *b = b.wrapping_add(1);
            if *b != 0 {
                break;
            }
        }
    }

    Ok(Bytes::from(buffer))
}

/// PKCS7解填充
fn unpad_pkcs7(data: &[u8]) -> Result<&[u8]> {
    if data.is_empty() {
        return Ok(data);
    }

    let pad_len = data[data.len() - 1] as usize;

    if pad_len == 0 || pad_len > 16 {
        return Ok(data);
    }

    if data.len() < pad_len {
        return Ok(data);
    }

    // 验证填充
    for i in 1..=pad_len {
        if data[data.len() - i] != pad_len as u8 {
            return Ok(data);
        }
    }

    Ok(&data[..data.len() - pad_len])
}

/// 将字节数组转换为16字节的IV
#[allow(dead_code)]
pub fn iv_from_bytes(data: &[u8]) -> Vec<u8> {
    if data.len() >= 16 {
        data[..16].to_vec()
    } else {
        let mut iv = vec![0u8; 16];
        iv[..data.len()].copy_from_slice(data);
        iv
    }
}

/// 从分片索引生成IV
pub fn iv_from_index(index: u64) -> Vec<u8> {
    let mut iv = vec![0u8; 16];
    let bytes = index.to_be_bytes();
    // 将索引放在IV的后8字节
    iv[8..].copy_from_slice(&bytes);
    iv
}

#[cfg(test)]
mod tests {
    use super::*;
    use aes::cipher::{BlockEncrypt, KeyInit};
    use aes::Aes128;

    fn encrypt_cbc_pkcs7(plain: &[u8], key: &[u8], iv: &[u8]) -> Vec<u8> {
        let cipher = Aes128::new_from_slice(key).unwrap();
        let pad = 16 - (plain.len() % 16);
        let mut data = plain.to_vec();
        data.extend(std::iter::repeat_n(pad as u8, pad));
        let mut prev = GenericArray::clone_from_slice(iv);
        for chunk in data.as_chunks_mut::<16>().0 {
            let block = GenericArray::from_mut_slice(&mut chunk[..]);
            for (b, p) in block.iter_mut().zip(prev.iter()) {
                *b ^= p;
            }
            cipher.encrypt_block(block);
            prev = *block;
        }
        data
    }

    #[test]
    fn test_aes_cbc_roundtrip_and_padding() {
        let key = [0x11u8; 16];
        let iv = [0x22u8; 16];
        let plain = b"hello hls aes-128 segment payload";
        let cipher = encrypt_cbc_pkcs7(plain, &key, &iv);
        assert_eq!(cipher.len() % 16, 0);
        let decrypted = decrypt_cbc(&Bytes::from(cipher), &key, &iv).unwrap();
        assert_eq!(decrypted.as_ref(), plain);
    }

    #[test]
    fn test_aes_cbc_rejects_invalid_length() {
        let key = [0u8; 16];
        let iv = [0u8; 16];
        assert!(decrypt_cbc(&Bytes::from_static(b"short"), &key, &iv).is_err());
    }

    #[test]
    fn test_aes_ctr_partial_last_block() {
        let key = [0x33u8; 16];
        let iv = [0x44u8; 16];
        let data = Bytes::from_static(b"1234567890abcdefXYZ");
        let enc = decrypt_ctr(&data, &key, &iv).unwrap();
        assert_ne!(enc.as_ref(), data.as_ref());
        let dec = decrypt_ctr(&enc, &key, &iv).unwrap();
        assert_eq!(dec.as_ref(), data.as_ref());
    }

    #[test]
    fn test_iv_from_index() {
        let iv = iv_from_index(1);
        assert_eq!(&iv[..15], &[0u8; 15]);
        assert_eq!(iv[15], 1);
        let iv = iv_from_index(0x0102030405060708);
        assert_eq!(&iv[8..], &[1, 2, 3, 4, 5, 6, 7, 8]);
    }
}
