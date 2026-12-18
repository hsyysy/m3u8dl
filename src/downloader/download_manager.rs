use crate::downloader::{DownloadTask, HttpClient, ProgressReporter};
use crate::entity::Playlist;
use anyhow::{anyhow, Result};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::{Mutex, Semaphore};
use tracing::{debug, error, info, warn};

/// 下载管理器
#[derive(Clone)]
pub struct DownloadManager {
    client: HttpClient,
    thread_count: usize,
    retry_count: u32,
    temp_dir: PathBuf,
    progress: Arc<Mutex<ProgressReporter>>,
    check_segments_count: bool,
}

impl DownloadManager {
    /// 创建新的下载管理器
    pub fn new(
        client: HttpClient,
        thread_count: usize,
        retry_count: u32,
        temp_dir: PathBuf,
    ) -> Self {
        Self {
            client,
            thread_count,
            retry_count,
            temp_dir,
            progress: Arc::new(Mutex::new(ProgressReporter::new())),
            check_segments_count: true,
        }
    }

    /// 是否在下载后严格校验分片数量
    pub fn with_segment_count_check(mut self, enabled: bool) -> Self {
        self.check_segments_count = enabled;
        self
    }

    /// 下载播放列表
    pub async fn download_playlist(&self, playlist: &Playlist, filename: &str) -> Result<()> {
        info!("开始下载播放列表: {}", filename);

        let stream_dir = self.temp_dir.join(filename);
        tokio::fs::create_dir_all(&stream_dir)
            .await
            .map_err(|e| anyhow!("创建流目录失败: {}", e))?;

        // 收集所有分片任务，并为每个 MediaPart 下载其对应的初始化段
        let mut tasks = Vec::new();
        let mut segment_index = 0;

        for (part_idx, part) in playlist.media_parts.iter().enumerate() {
            // 统一以 MediaPart 的初始化段为准（HLS 按部分归属，DASH 已在解析阶段规范化）
            if let Some(init) = part.media_init.as_ref() {
                let part_dir = stream_dir.join(format!("part_{}", part_idx));
                tokio::fs::create_dir_all(&part_dir)
                    .await
                    .map_err(|e| anyhow!("创建分片目录失败: {}", e))?;
                let init_path = part_dir.join("init.mp4");
                let mut task = DownloadTask::new(0, init.clone(), init_path, self.retry_count);
                let result = task.execute(&self.client).await?;
                if !result.success {
                    return Err(anyhow!(
                        "下载部分 {} 初始化段失败: {:?}",
                        part_idx,
                        result.error
                    ));
                }
                debug!("部分 {} 初始化段下载完成", part_idx);
            }

            for segment in &part.media_segments {
                let segment_path = stream_dir
                    .join(format!("part_{}", part_idx))
                    .join(format!("segment_{:05}.ts", segment.index));

                // 确保目录存在
                if let Some(parent) = segment_path.parent() {
                    tokio::fs::create_dir_all(parent).await.ok();
                }

                let task = DownloadTask::new(
                    segment_index,
                    segment.clone(),
                    segment_path,
                    self.retry_count,
                );

                tasks.push(task);
                segment_index += 1;
            }
        }

        info!("共 {} 个分片需要下载", tasks.len());

        // 初始化进度条
        {
            let mut progress = self.progress.lock().await;
            progress.init(tasks.len() as u64);
        }

        // 并发下载
        let semaphore = Arc::new(Semaphore::new(self.thread_count.max(1)));
        let mut handles = Vec::new();

        for mut task in tasks {
            let permit = semaphore
                .clone()
                .acquire_owned()
                .await
                .map_err(|e| anyhow!("获取信号量失败: {}", e))?;
            let client = self.client.clone();
            let progress = self.progress.clone();

            let handle = tokio::spawn(async move {
                let result = task.execute(&client).await;
                drop(permit);

                // 更新进度
                let mut prog = progress.lock().await;
                if let Ok(ref r) = result {
                    prog.update(r.success, r.bytes_downloaded);
                }

                result
            });

            handles.push(handle);
        }

        // 等待所有任务完成
        let mut total_downloaded = 0u64;
        let mut success_count = 0usize;
        let mut failed_count = 0usize;

        for handle in handles {
            match handle.await {
                Ok(Ok(result)) => {
                    total_downloaded += result.bytes_downloaded;
                    if result.success {
                        success_count += 1;
                    } else {
                        failed_count += 1;
                        if let Some(ref err) = result.error {
                            error!("分片 {} 下载失败: {}", result.task_id, err);
                        }
                    }
                }
                Ok(Err(e)) => {
                    error!("任务执行失败: {}", e);
                    failed_count += 1;
                }
                Err(e) => {
                    error!("任务异常: {}", e);
                    failed_count += 1;
                }
            }
        }

        // 完成进度条
        {
            let mut progress = self.progress.lock().await;
            progress.finish();
        }

        info!(
            "播放列表下载完成: 成功 {} / 失败 {} / 总计 {}, 共下载 {} 字节",
            success_count,
            failed_count,
            success_count + failed_count,
            total_downloaded
        );

        let total_count = success_count + failed_count;
        if total_count > 0 && failed_count == total_count {
            return Err(anyhow!("所有分片下载失败"));
        }
        if failed_count > 0 {
            if self.check_segments_count {
                return Err(anyhow!(
                    "分片数量校验未通过: 预期 {} 个，成功 {} 个，失败 {} 个",
                    total_count,
                    success_count,
                    failed_count
                ));
            }
            warn!(
                "有 {} 个分片下载失败（已禁用分片数量校验，继续合并剩余分片）",
                failed_count
            );
        }

        Ok(())
    }

    /// 下载单个分片
    #[allow(dead_code)]
    pub async fn download_segment(
        &self,
        segment: &crate::entity::MediaSegment,
        output_path: impl Into<PathBuf>,
    ) -> Result<u64> {
        let mut task = DownloadTask::new(0, segment.clone(), output_path, self.retry_count);

        let result = task.execute(&self.client).await?;

        if result.success {
            Ok(result.bytes_downloaded)
        } else {
            Err(anyhow!("下载失败: {:?}", result.error))
        }
    }

    /// 顺序下载（用于直播）
    #[allow(dead_code)]
    pub async fn download_sequential(&self, tasks: Vec<DownloadTask>) -> Result<Vec<DownloadTask>> {
        let mut failed_tasks = Vec::new();

        for mut task in tasks {
            match task.execute(&self.client).await {
                Ok(result) => {
                    if !result.success {
                        failed_tasks.push(task);
                    }
                }
                Err(e) => {
                    error!("任务执行失败: {}", e);
                    failed_tasks.push(task);
                }
            }
        }

        Ok(failed_tasks)
    }
}
