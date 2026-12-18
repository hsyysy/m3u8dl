use crate::downloader::http_client::HttpClient;
use crate::entity::MediaSegment;
use anyhow::{anyhow, Result};
use std::path::PathBuf;
use tokio::io::AsyncWriteExt;
use tracing::{debug, trace, warn};

/// 下载任务
#[derive(Debug, Clone)]
pub struct DownloadTask {
    /// 任务ID
    pub id: usize,
    /// 分片信息
    pub segment: MediaSegment,
    /// 输出路径
    pub output_path: PathBuf,
    /// 重试次数
    pub retry_count: u32,
    /// 当前重试
    pub current_retry: u32,
}

/// 下载结果
#[derive(Debug)]
pub struct DownloadResult {
    pub task_id: usize,
    pub success: bool,
    pub bytes_downloaded: u64,
    pub error: Option<String>,
}

impl DownloadTask {
    /// 创建新任务
    pub fn new(
        id: usize,
        segment: MediaSegment,
        output_path: impl Into<PathBuf>,
        retry_count: u32,
    ) -> Self {
        Self {
            id,
            segment,
            output_path: output_path.into(),
            retry_count,
            current_retry: 0,
        }
    }

    /// 执行任务（首次尝试 + retry_count 次重试）
    pub async fn execute(&mut self, client: &HttpClient) -> Result<DownloadResult> {
        for attempt in 0..=self.retry_count {
            self.current_retry = attempt;
            match self.try_download(client).await {
                Ok(size) => {
                    return Ok(DownloadResult {
                        task_id: self.id,
                        success: true,
                        bytes_downloaded: size,
                        error: None,
                    });
                }
                Err(e) => {
                    if attempt == self.retry_count {
                        return Ok(DownloadResult {
                            task_id: self.id,
                            success: false,
                            bytes_downloaded: 0,
                            error: Some(e.to_string()),
                        });
                    }

                    warn!(
                        "任务 {} 下载失败 (重试 {}/{}): {}",
                        self.id,
                        attempt + 1,
                        self.retry_count,
                        e
                    );

                    // 指数退避
                    let delay =
                        std::time::Duration::from_secs(2u64.pow((attempt + 1).min(6)).min(60));
                    tokio::time::sleep(delay).await;
                }
            }
        }

        Ok(DownloadResult {
            task_id: self.id,
            success: false,
            bytes_downloaded: 0,
            error: Some("重试次数耗尽".to_string()),
        })
    }

    /// 尝试下载
    async fn try_download(&self, client: &HttpClient) -> Result<u64> {
        debug!("开始下载分片 {}: {}", self.id, self.segment.url);
        trace!("输出路径: {}", self.output_path.display());

        // 确保目录存在
        if let Some(parent) = self.output_path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| anyhow!("创建目录失败: {}", e))?;
        }

        // 下载数据（自动支持本地文件、file:// 与远程限速）
        let data = if let Some((start, end)) = self.get_byte_range() {
            client
                .fetch_range(&self.segment.url, start, Some(end))
                .await?
        } else {
            client.fetch_bytes(&self.segment.url).await?
        };

        // 空响应视为下载失败（会进入重试机制）
        if data.is_empty() {
            return Err(anyhow!("分片 {} 下载内容为空", self.id));
        }

        // 校验实际下载长度（例如 Range 请求或服务器截断响应）
        if let Some(expected) = self.segment.expect_length {
            if data.len() as u64 != expected {
                return Err(anyhow!(
                    "分片 {} 长度校验失败: 预期 {} 字节，实际 {} 字节",
                    self.id,
                    expected,
                    data.len()
                ));
            }
        }

        // 如果有加密，解密数据
        let data = if self.segment.is_encrypted() {
            self.decrypt_data(&data).await?
        } else {
            data
        };
        if data.is_empty() {
            return Err(anyhow!("分片 {} 解密后数据为空", self.id));
        }

        // 写入文件
        let mut file = tokio::fs::File::create(&self.output_path)
            .await
            .map_err(|e| anyhow!("创建文件失败: {}", e))?;

        file.write_all(&data)
            .await
            .map_err(|e| anyhow!("写入文件失败: {}", e))?;

        let size = data.len() as u64;

        debug!("分片 {} 下载完成: {} 字节", self.id, size);

        Ok(size)
    }

    /// 获取字节范围
    fn get_byte_range(&self) -> Option<(u64, u64)> {
        if let Some(start) = self.segment.start_range {
            let stop = self.segment.stop_range()?;
            Some((start, stop))
        } else {
            None
        }
    }

    /// 解密数据
    async fn decrypt_data(&self, data: &bytes::Bytes) -> Result<bytes::Bytes> {
        use crate::crypto::decrypt::decrypt_segment;
        use crate::enums::EncryptMethod;

        // HLS 规范：AES-128 无 IV 时，使用分片序号作为 128-bit 大端整数 IV
        let encrypt_info = if self.segment.encrypt_info.method == EncryptMethod::Aes128
            && self.segment.encrypt_info.iv.is_none()
        {
            use crate::crypto::aes::iv_from_index;
            let mut info = self.segment.encrypt_info.clone();
            info.iv = Some(iv_from_index(self.segment.index as u64));
            info
        } else {
            self.segment.encrypt_info.clone()
        };

        decrypt_segment(data, &encrypt_info).await
    }
}

/// 批量下载任务
#[allow(dead_code)]
pub struct BatchDownloadTask {
    tasks: Vec<DownloadTask>,
    completed: usize,
    failed: usize,
}

impl BatchDownloadTask {
    #[allow(dead_code)]
    pub fn new(tasks: Vec<DownloadTask>) -> Self {
        Self {
            tasks,
            completed: 0,
            failed: 0,
        }
    }

    /// 获取总任务数
    #[allow(dead_code)]
    pub fn total(&self) -> usize {
        self.tasks.len()
    }

    /// 获取已完成数
    #[allow(dead_code)]
    pub fn completed(&self) -> usize {
        self.completed
    }

    /// 获取失败数
    #[allow(dead_code)]
    pub fn failed(&self) -> usize {
        self.failed
    }

    /// 更新进度
    #[allow(dead_code)]
    pub fn update_progress(&mut self, result: &DownloadResult) {
        if result.success {
            self.completed += 1;
        } else {
            self.failed += 1;
        }
    }

    /// 是否完成
    #[allow(dead_code)]
    pub fn is_complete(&self) -> bool {
        self.completed + self.failed == self.total()
    }

    /// 获取成功率
    #[allow(dead_code)]
    pub fn success_rate(&self) -> f64 {
        if self.total() == 0 {
            return 0.0;
        }
        self.completed as f64 / self.total() as f64
    }
}
