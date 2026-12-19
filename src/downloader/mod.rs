pub mod download_manager;
pub mod download_task;
pub mod http_client;
pub mod progress;

pub use download_manager::DownloadManager;
pub use download_task::DownloadTask;
pub use http_client::HttpClient;
pub use progress::ProgressReporter;

use crate::cli::{Args, ContainerFormat, HlsEncryptMethod, SubtitleFormat};
use crate::crypto::CryptoUtil;
use crate::downloader::download_task::DownloadResult;
use crate::entity::{MediaPart, MediaSegment, StreamSpec};
use crate::enums::{EncryptMethod, MediaType};
use crate::parser;
use crate::util::source_util;
use anyhow::{anyhow, Result};
use regex::Regex;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tracing::{debug, info, warn};

/// 下载器主结构
pub struct Downloader {
    args: Args,
    http_client: HttpClient,
    streams: Vec<StreamSpec>,
    output_dir: PathBuf,
    temp_dir: PathBuf,
    save_name: String,
    is_hls_source: bool,
    /// 已在直播录制阶段边刷新边下载的流索引（后续 download_streams 不再重复下载）
    live_recorded_streams: HashSet<usize>,
}

impl Downloader {
    /// 创建新的下载器
    pub async fn new(mut args: Args) -> Result<Self> {
        // 尽早校验自定义范围参数，避免非法值静默退化为完整下载
        let _ = args.parse_custom_range()?;
        let http_client = HttpClient::new(&args).await?;

        // 确定输出目录
        let output_dir = args
            .save_dir
            .clone()
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());

        // 确定临时目录 - 为每次运行生成唯一子目录，避免多实例/并发任务冲突
        let unique = format!(
            "{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        );
        let temp_dir = args
            .tmp_dir
            .clone()
            .unwrap_or_else(|| std::env::temp_dir().join("m3u8dl"))
            .join(unique);

        // 确保目录存在
        tokio::fs::create_dir_all(&output_dir)
            .await
            .map_err(|e| anyhow!("创建输出目录失败 {}: {}", output_dir.display(), e))?;
        tokio::fs::create_dir_all(&temp_dir)
            .await
            .map_err(|e| anyhow!("创建临时目录失败 {}: {}", temp_dir.display(), e))?;

        // 默认保存名从输入文件名/URL 推断
        let save_name = match args.save_name.clone() {
            Some(name) if !name.trim().is_empty() => name,
            _ => derive_save_name(&args.input),
        };
        args.save_name = Some(save_name.clone());

        Ok(Self {
            args,
            http_client,
            streams: Vec::new(),
            output_dir,
            temp_dir,
            save_name,
            is_hls_source: false,
            live_recorded_streams: HashSet::new(),
        })
    }

    /// 运行下载
    pub async fn run(mut self) -> Result<()> {
        // 1. 获取并解析清单
        self.fetch_and_parse_manifest().await?;

        // 2. 选择流
        self.select_streams()?;

        // 3. 获取媒体播放列表（HLS主播放列表的各流还没有playlist）
        self.fetch_media_playlists().await?;

        // 跳过下载时直接结束，绝不执行合并、混流或清理已有文件
        if self.args.skip_download {
            info!("跳过下载步骤");
            self.cleanup_temp_if_empty().await;
            return Ok(());
        }

        // 3.5 直播录制：持续刷新清单并追加新分片
        self.record_live_if_needed().await?;

        // 4. 后处理：自定义HLS密钥、URL参数、广告过滤、自定义范围
        self.apply_custom_hls_options()?;
        self.apply_append_url_params();
        self.apply_ad_filter()?;
        self.apply_custom_range()?;
        self.prune_empty_filtered_streams()?;

        // 5. 下载流
        self.download_streams().await?;

        // 5.5 对 MSS 流从首个真实分片解析 tfhd track_ID，并重新生成正确的初始化段
        self.finalize_mss_init_for_streams().await?;

        // 6. 合并流
        if !self.args.skip_merge {
            self.merge_streams().await?;
        }

        // 7. 清理临时文件（仅在合并成功且非跳过合并时执行）
        if self.args.del_after_done && !self.args.skip_merge {
            self.cleanup().await?;
        }

        info!("所有任务完成！");
        Ok(())
    }

    /// 获取并解析清单
    async fn fetch_and_parse_manifest(&mut self) -> Result<()> {
        info!("正在获取清单...");

        let input = self.args.input.clone();
        let content: String;
        let base_url: String;

        if let Some(local_path) = source_util::local_path(&input) {
            // 从本地文件读取
            content = tokio::fs::read_to_string(&local_path)
                .await
                .map_err(|e| anyhow!("读取文件失败 {}: {}", local_path.display(), e))?;
            base_url = self
                .args
                .base_url
                .clone()
                .unwrap_or_else(|| source_util::local_base_url(&local_path));
        } else {
            // 从URL获取
            content = self.http_client.fetch_text(&input).await?;
            base_url = self.args.base_url.clone().unwrap_or_else(|| {
                if let Ok(url) = url::Url::parse(&input) {
                    let scheme = url.scheme();
                    let host = url.host_str().unwrap_or("");
                    let port = url.port().map(|p| format!(":{}", p)).unwrap_or_default();
                    let path = url.path();
                    if let Some(pos) = path.rfind('/') {
                        format!("{}://{}{}{}", scheme, host, port, &path[..pos + 1])
                    } else {
                        format!("{}://{}{}/", scheme, host, port)
                    }
                } else {
                    input.clone()
                }
            });
        }

        let preview: String = content.chars().take(500).collect();
        debug!("清单内容前500字符: {}", preview);

        self.is_hls_source = parser::hls_parser::HlsExtractor::is_hls(&content);

        // 解析清单
        self.streams = parser::parse_manifest_with_client(
            &content,
            &base_url,
            self.http_client.inner().clone(),
        )
        .await?;

        // 直接传入媒体播放列表时，解析器只知道目录作为 base_url；
        // 这里补上真实清单地址，供直播刷新等后续流程使用
        if self.args.base_url.is_none() {
            for stream in &mut self.streams {
                if stream.playlist.is_some() && stream.url == base_url {
                    stream.url = input.clone();
                }
            }
        }

        info!("成功解析 {} 个流", self.streams.len());

        // 如果需要，写入元数据JSON（不覆盖历史任务生成的 meta.json）
        if self.args.write_meta_json {
            let meta_path = reserve_unique_output_path(
                &self.output_dir.join("meta.json"),
                &mut HashSet::new(),
            )?;
            let meta_json = serde_json::to_string_pretty(&self.streams)
                .map_err(|e| anyhow!("序列化元数据失败: {}", e))?;
            tokio::fs::write(&meta_path, meta_json)
                .await
                .map_err(|e| anyhow!("写入元数据失败: {}", e))?;
            info!("元数据已保存到: {}", meta_path.display());
        }

        Ok(())
    }

    /// 获取媒体播放列表（用于HLS主播放列表中各流还没有playlist的情况）
    async fn fetch_media_playlists(&mut self) -> Result<()> {
        // 收集需要获取的流（playlist 为 None 但有 url 的流）
        let indices: Vec<usize> = self
            .streams
            .iter()
            .enumerate()
            .filter(|(_, s)| s.playlist.is_none() && !s.url.is_empty())
            .map(|(i, _)| i)
            .collect();

        if indices.is_empty() {
            return Ok(());
        }

        info!("获取 {} 个媒体播放列表...", indices.len());
        let mut failures: Vec<String> = Vec::new();

        for idx in indices {
            let url = self.streams[idx].url.clone();
            info!("正在获取媒体播放列表: {}", url);

            let content = match self.http_client.fetch_text(&url).await {
                Ok(t) => t,
                Err(e) => {
                    warn!("获取媒体播放列表失败 {}: {}", url, e);
                    failures.push(format!("{}: {}", url, e));
                    continue;
                }
            };

            match parser::parse_manifest_with_client(
                &content,
                &url,
                self.http_client.inner().clone(),
            )
            .await
            {
                Ok(sub_streams) => {
                    if let Some(first) = sub_streams.into_iter().next() {
                        if let Some(playlist) = first.playlist {
                            self.streams[idx].playlist = Some(playlist);
                        }
                        if first.extension.is_some() {
                            self.streams[idx].extension = first.extension;
                        }
                    }
                    if self.streams[idx].playlist.is_none() {
                        failures.push(format!("{}: 解析后没有媒体分片", url));
                    }
                }
                Err(e) => {
                    warn!("解析媒体播放列表失败 {}: {}", url, e);
                    failures.push(format!("{}: {}", url, e));
                }
            }
        }

        // 检查所有选中流都拥有播放列表
        for (idx, stream) in self.streams.iter().enumerate() {
            if stream.playlist.is_none() {
                let reason = if stream.url.is_empty() {
                    "URL为空".to_string()
                } else {
                    "缺少媒体播放列表".to_string()
                };
                let msg = format!("流 {} ({}) {}", idx + 1, stream.url, reason);
                if !failures.iter().any(|f| f.contains(&stream.url)) {
                    failures.push(msg);
                }
            }
        }

        if !failures.is_empty() {
            return Err(anyhow!("获取媒体播放列表失败:\n{}", failures.join("\n")));
        }

        Ok(())
    }

    /// 选择流
    fn select_streams(&mut self) -> Result<()> {
        if self.streams.is_empty() {
            return Err(anyhow!("没有找到可用的流"));
        }

        // 先应用正则过滤（select/drop）
        self.apply_stream_filters()?;

        if self.streams.is_empty() {
            return Err(anyhow!("过滤后没有剩余的流"));
        }

        // 只选取字幕时，无论是否开启 --auto-select，都先统一过滤非字幕流
        if self.args.sub_only {
            self.streams
                .retain(|s| s.media_type == Some(MediaType::Subtitles));
            if self.streams.is_empty() {
                return Err(anyhow!("没有找到可用的字幕流"));
            }
        }

        if self.args.auto_select {
            // 自动选择最佳流
            info!("自动选择最佳流...");
            if self.streams.iter().any(|s| s.period_index.is_some()) {
                self.streams = self.auto_select_multi_period_streams();
            } else {
                self.streams = self.auto_select_streams();
            }
        } else {
            // 显示流列表让用户选择
            self.interactive_select_streams()?;
            if self.streams.iter().any(|s| s.period_index.is_some()) {
                self.streams = combine_period_streams(std::mem::take(&mut self.streams));
            }
        }

        if self.streams.is_empty() {
            if self.args.sub_only {
                return Err(anyhow!("没有找到可用的字幕流"));
            }
            return Err(anyhow!("没有可用的流进行下载"));
        }

        info!("选择了 {} 个流进行下载", self.streams.len());
        Ok(())
    }

    /// 应用正则过滤器
    fn apply_stream_filters(&mut self) -> Result<()> {
        // select 过滤：明确指定某类型轨道时，必须至少匹配到一条该类型流，否则报错
        let select_video = self.args.select_video.clone();
        if let Some(pattern) = select_video {
            self.apply_select_filter(MediaType::Video, &pattern, "video", "--select-video")?;
        }
        let select_audio = self.args.select_audio.clone();
        if let Some(pattern) = select_audio {
            self.apply_select_filter(MediaType::Audio, &pattern, "audio", "--select-audio")?;
        }
        let select_subtitle = self.args.select_subtitle.clone();
        if let Some(pattern) = select_subtitle {
            self.apply_select_filter(
                MediaType::Subtitles,
                &pattern,
                "subtitle",
                "--select-subtitle",
            )?;
        }

        // drop 过滤：移除匹配的流
        if let Some(ref pattern) = self.args.drop_video {
            Self::validate_regex(pattern)?;
            self.streams.retain(|s| {
                if s.media_type != Some(MediaType::Video) {
                    return true;
                }
                !Self::stream_matches(s, pattern)
            });
        }
        if let Some(ref pattern) = self.args.drop_audio {
            Self::validate_regex(pattern)?;
            self.streams.retain(|s| {
                if s.media_type != Some(MediaType::Audio) {
                    return true;
                }
                !Self::stream_matches(s, pattern)
            });
        }
        if let Some(ref pattern) = self.args.drop_subtitle {
            Self::validate_regex(pattern)?;
            self.streams.retain(|s| {
                if s.media_type != Some(MediaType::Subtitles) {
                    return true;
                }
                !Self::stream_matches(s, pattern)
            });
        }

        Ok(())
    }

    fn apply_select_filter(
        &mut self,
        media_type: MediaType,
        pattern: &str,
        label: &str,
        option_name: &str,
    ) -> Result<()> {
        Self::validate_regex(pattern)?;
        let type_count = self
            .streams
            .iter()
            .filter(|s| s.media_type == Some(media_type))
            .count();
        if type_count == 0 {
            return Err(anyhow!(
                "{} 未匹配到任何{}流（清单中不存在该类型轨道）: {}",
                option_name,
                label,
                pattern
            ));
        }
        let matched = self
            .streams
            .iter()
            .filter(|s| s.media_type == Some(media_type))
            .filter(|s| Self::stream_matches(s, pattern))
            .count();
        if matched == 0 {
            return Err(anyhow!(
                "{} 未匹配到任何{}流: {}",
                option_name,
                label,
                pattern
            ));
        }
        self.streams.retain(|s| {
            if s.media_type != Some(media_type) {
                return true;
            }
            Self::stream_matches(s, pattern)
        });
        Ok(())
    }

    fn validate_regex(pattern: &str) -> Result<Regex> {
        Regex::new(pattern).map_err(|e| anyhow!("无效的正则表达式 '{}': {}", pattern, e))
    }

    /// 检查流是否匹配正则表达式
    fn stream_matches(stream: &StreamSpec, pattern: &str) -> bool {
        if pattern.trim().eq_ignore_ascii_case("all") {
            return true;
        }
        let re = match Regex::new(pattern) {
            Ok(r) => r,
            Err(e) => {
                warn!("无效的正则表达式 '{}': {}", pattern, e);
                return false;
            }
        };

        // 在多个字段上尝试匹配
        let fields = [
            stream.name.as_deref().unwrap_or(""),
            stream.language.as_deref().unwrap_or(""),
            stream.codecs.as_deref().unwrap_or(""),
            stream.resolution.as_deref().unwrap_or(""),
            stream.group_id.as_deref().unwrap_or(""),
            stream.channels.as_deref().unwrap_or(""),
            stream.video_range.as_deref().unwrap_or(""),
            &stream.bandwidth.map(|b| b.to_string()).unwrap_or_default(),
        ];

        fields.iter().any(|f| re.is_match(f))
    }

    /// 交互式流选择
    fn interactive_select_streams(&mut self) -> Result<()> {
        use console::style;
        use console::Term;

        let term = Term::stdout();

        // 显示可用流
        term.write_line(&format!("\n{} 可用的流:", style("==>").cyan()))?;
        for (i, stream) in self.streams.iter().enumerate() {
            term.write_line(&format!(
                "  {} [{}] {}",
                style("->").cyan(),
                style(i).green(),
                stream.to_short_string()
            ))?;
        }

        term.write_line(&format!(
            "\n{} 输入要下载的流编号(逗号分隔), 或按回车下载全部: ",
            style("==>").cyan()
        ))?;

        let input = term.read_line()?;
        let input = input.trim();

        if input.is_empty() {
            // 下载全部
            return Ok(());
        }

        // 解析用户输入
        let mut selected_indices = Vec::new();
        for part in input.split(',') {
            if let Ok(idx) = part.trim().parse::<usize>() {
                if idx < self.streams.len() {
                    selected_indices.push(idx);
                } else {
                    warn!("流编号 {} 超出范围, 已忽略", idx);
                }
            }
        }

        if selected_indices.is_empty() {
            // 没有有效选择, 下载全部
            return Ok(());
        }

        // 按索引提取选中的流
        selected_indices.sort();
        selected_indices.dedup();
        self.streams = selected_indices
            .into_iter()
            .filter_map(|i| self.streams.get(i).cloned())
            .collect();

        Ok(())
    }

    /// 在给定候选流集合内执行自动选择（单个 Period 或普通点播）
    fn select_best_in_group(&self, streams: &[StreamSpec]) -> Vec<StreamSpec> {
        let mut selected = Vec::new();

        // 按媒体类型分组
        let videos: Vec<_> = streams
            .iter()
            .filter(|s| s.media_type == Some(MediaType::Video))
            .collect();
        let audios: Vec<_> = streams
            .iter()
            .filter(|s| s.media_type == Some(MediaType::Audio))
            .collect();
        let subtitles: Vec<_> = streams
            .iter()
            .filter(|s| s.media_type == Some(MediaType::Subtitles))
            .collect();

        // 如果只需要字幕
        if self.args.sub_only {
            return subtitles.into_iter().cloned().collect();
        }

        // 选择最佳视频（最高带宽）
        let best_video = videos.iter().max_by_key(|s| s.bandwidth.unwrap_or(0));
        if let Some(video) = best_video {
            selected.push((*video).clone());

            // 优先选择与选中视频的 AUDIO 组关联的音轨
            let linked_audio = video.audio_id.as_deref().and_then(|audio_id| {
                audios
                    .iter()
                    .filter(|a| a.group_id.as_deref() == Some(audio_id))
                    .max_by_key(|s| s.bandwidth.unwrap_or(0))
            });
            if let Some(audio) = linked_audio {
                selected.push((*audio).clone());
            } else if let Some(best_audio) = audios.iter().max_by_key(|s| s.bandwidth.unwrap_or(0))
            {
                selected.push((*best_audio).clone());
            }

            // 字幕：若有与视频关联的字幕组则优先选择该组，否则选择全部
            let linked_subs: Vec<_> = video
                .subtitle_id
                .as_deref()
                .map(|sub_id| {
                    subtitles
                        .iter()
                        .filter(|s| s.group_id.as_deref() == Some(sub_id))
                        .map(|s| (*s).clone())
                        .collect()
                })
                .unwrap_or_default();
            if !linked_subs.is_empty() {
                selected.extend(linked_subs);
            } else {
                selected.extend(subtitles.iter().map(|s| (*s).clone()));
            }
        } else {
            // 无视频流（纯音频等）
            if let Some(best_audio) = audios.iter().max_by_key(|s| s.bandwidth.unwrap_or(0)) {
                selected.push((*best_audio).clone());
            }
            selected.extend(subtitles.iter().map(|s| (*s).clone()));
        }

        // 如果没有匹配到任何类型，保留所有流
        if selected.is_empty() {
            return streams.to_vec();
        }

        selected
    }

    /// 自动选择流
    fn auto_select_streams(&self) -> Vec<StreamSpec> {
        self.select_best_in_group(&self.streams)
    }

    /// 多 Period 自动选择：先按 Period 分组选出各 Period 的最佳轨道，
    /// 再把跨 Period 兼容的同一轨道合并为一个流，避免把不同时间段误当作不同清晰度。
    fn auto_select_multi_period_streams(&self) -> Vec<StreamSpec> {
        let mut periods: Vec<(usize, Vec<StreamSpec>)> = Vec::new();
        for stream in &self.streams {
            let period_idx = stream.period_index.unwrap_or(usize::MAX);
            if let Some((_, group)) = periods.iter_mut().find(|(idx, _)| *idx == period_idx) {
                group.push(stream.clone());
            } else {
                periods.push((period_idx, vec![stream.clone()]));
            }
        }
        periods.sort_by_key(|(idx, _)| *idx);

        let mut selected_all = Vec::new();
        for (_, group) in periods {
            let chosen = self.select_best_in_group(&group);
            selected_all.extend(chosen);
        }

        combine_period_streams(selected_all)
    }

    /// 直播录制：刷新清单与分片下载并行，新分片立即提交下载
    async fn record_live_if_needed(&mut self) -> Result<()> {
        if self.streams.is_empty() {
            return Ok(());
        }
        if self.args.live_perform_as_vod {
            for stream in &mut self.streams {
                if let Some(pl) = stream.playlist.as_mut() {
                    pl.is_live = false;
                }
            }
            return Ok(());
        }

        let live_indices: Vec<usize> = self
            .streams
            .iter()
            .enumerate()
            .filter(|(_, s)| s.playlist.as_ref().map(|p| p.is_live).unwrap_or(false))
            .map(|(i, _)| i)
            .collect();
        if live_indices.is_empty() {
            return Ok(());
        }

        if !self.is_hls_source {
            warn!("当前版本仅支持 HLS 直播刷新录制，将按当前清单窗口下载");
            for stream in &mut self.streams {
                if let Some(pl) = stream.playlist.as_mut() {
                    pl.is_live = false;
                }
            }
            return Ok(());
        }

        let limit = parse_live_record_limit(self.args.live_record_limit.as_deref())?;
        let deadline = limit.map(|secs| Instant::now() + Duration::from_secs_f64(secs));
        if let Some(secs) = limit {
            info!("检测到直播流，开始录制（时长限制 {} 秒）...", secs);
        } else {
            info!("检测到直播流，开始录制（按 Ctrl+C 结束）...");
        }

        let thread_count = self.args.thread_count.unwrap_or_else(num_cpus::get).max(1);
        let retry_count = self.args.download_retry_count;
        let semaphore = Arc::new(Semaphore::new(thread_count));
        let mut download_tasks: JoinSet<(usize, Result<DownloadResult>)> = JoinSet::new();
        let mut download_failures: Vec<String> = Vec::new();
        let mut seen: Vec<HashSet<String>> = vec![HashSet::new(); self.streams.len()];
        let mut live_dirs: Vec<Option<PathBuf>> = vec![None; self.streams.len()];

        // 统一预处理配置，初始分片和刷新新增分片都在提交下载前应用
        let custom_options = self.hls_custom_options()?;
        let query = self.input_url_query();
        let ad_regexes = self.compile_ad_regexes();
        let range_filter = self.build_range_filter()?;
        let mut live_elapsed = vec![0.0f64; self.streams.len()];
        let mut max_observed_index: Vec<Option<usize>> = vec![None; self.streams.len()];
        let mut live_gaps: Vec<String> = Vec::new();
        let mut live_init_identities: Vec<Option<String>> = vec![None; self.streams.len()];

        // 展平直播清单之前先校验初始化段兼容性，避免多个不同 EXT-X-MAP 被静默丢成一个
        for &idx in &live_indices {
            let playlist = self.streams[idx].playlist.as_ref().unwrap();
            let identity = playlist_single_init_identity(playlist)
                .map_err(|msg| anyhow!("直播流 {} 初始化段不兼容: {}", idx + 1, msg))?;
            live_init_identities[idx] = identity;
        }

        // 立即提交已存在分片的下载任务，后续即使清单窗口滑走也不会丢片
        for &idx in &live_indices {
            let temp_name = self.get_stream_temp_name(&self.streams[idx], idx);
            let stream_dir = self.temp_dir.join(temp_name);
            tokio::fs::create_dir_all(&stream_dir).await.ok();
            live_dirs[idx] = Some(stream_dir.clone());
            self.live_recorded_streams.insert(idx);

            // 预处理初始分片：合并为 part_0、应用自定义参数/URL参数/广告过滤/范围过滤
            let (init_opt, initial_candidates, force_part_groups) = {
                let pl = self.streams[idx].playlist.as_mut().unwrap();
                let raw_indices: Vec<usize> = pl
                    .media_parts
                    .iter()
                    .flat_map(|p| p.media_segments.iter().map(|s| s.index))
                    .collect();
                observe_live_sequence_indices(
                    idx + 1,
                    &raw_indices,
                    &mut max_observed_index[idx],
                    &mut live_gaps,
                );
                // 展平前按部分记录断点分组，合并时只在该部分首个有效分片前切分，
                // 同一断点后的连续分片仍应作为一个整体规范化，避免破坏长 GOP 参考帧
                let force_part_groups: Vec<Vec<usize>> = pl
                    .media_parts
                    .iter()
                    .filter(|p| p.force_separate)
                    .map(|p| p.media_segments.iter().map(|s| s.index).collect::<Vec<_>>())
                    .filter(|group| !group.is_empty())
                    .collect();

                // 已通过兼容性校验：所有部分共享同一个初始化段（或都没有）
                let carried_init = pl.media_parts.iter().find_map(|p| p.media_init.clone());
                if pl.media_parts.len() > 1 {
                    let mut all = Vec::new();
                    for part in pl.media_parts.drain(..) {
                        all.extend(part.media_segments);
                    }
                    let mut part = MediaPart::new();
                    part.media_segments = all;
                    part.media_init = carried_init.clone();
                    pl.media_parts.push(part);
                } else if pl.media_parts.is_empty() {
                    let mut part = MediaPart::new();
                    part.media_init = carried_init.clone();
                    pl.media_parts.push(part);
                } else if let Some(part) = pl.media_parts.first_mut() {
                    if part.media_init.is_none() && carried_init.is_some() {
                        part.media_init = carried_init.clone();
                    }
                }

                // 初始化段与媒体分片统一走相同预处理，并写回 MediaPart
                let mut init_opt = pl.media_parts.first().and_then(|p| p.media_init.clone());
                let mut init_is_ad = false;
                if let Some(init) = init_opt.as_mut() {
                    if !preprocess_live_segment(
                        init,
                        custom_options.as_ref(),
                        query.as_deref(),
                        &ad_regexes,
                    ) {
                        init_is_ad = true;
                        init_opt = None;
                    }
                }
                if init_is_ad {
                    warn!("初始化分片命中广告关键字，已移除整个播放列表的分片");
                    pl.media_init = None;
                    pl.media_parts.clear();
                } else if let Some(init) = init_opt.clone() {
                    if let Some(part) = pl.media_parts.first_mut() {
                        part.media_init = Some(init.clone());
                    }
                    pl.media_init = Some(init);
                } else {
                    pl.media_init = None;
                }

                let mut removed = 0usize;
                let mut candidates = Vec::new();
                for part in &mut pl.media_parts {
                    for mut seg in std::mem::take(&mut part.media_segments) {
                        if let Some(options) = custom_options.as_ref() {
                            apply_hls_options_to_segment(&mut seg, options);
                        }
                        if let Some(query) = query.as_deref() {
                            append_query_to_url(&mut seg.url, query);
                        }
                        if segment_matches_ad(&seg, &ad_regexes) {
                            removed += 1;
                            continue;
                        }
                        candidates.push(seg);
                    }
                }
                if removed > 0 {
                    info!("广告过滤移除了 {} 个分片", removed);
                }

                (init_opt, candidates, force_part_groups)
            };

            if let Some(init) = init_opt.clone() {
                spawn_live_download(
                    &mut download_tasks,
                    self.http_client.clone(),
                    semaphore.clone(),
                    init,
                    stream_dir.join("part_0").join("init.mp4"),
                    retry_count,
                );
            }

            // 按媒体序列号去重并应用自定义范围，再决定是否提交下载
            let mut kept_segments = Vec::new();
            for seg in initial_candidates {
                let key = segment_key(&seg);
                if !seen[idx].insert(key) {
                    continue;
                }
                let start = live_elapsed[idx];
                live_elapsed[idx] += seg.duration;
                if let Some(filter) = range_filter {
                    if !filter.matches(seg.index, start) {
                        continue;
                    }
                }
                kept_segments.push(seg);
            }

            let kept_index_set: HashSet<usize> =
                kept_segments.iter().map(|seg| seg.index).collect();
            let mut break_markers: Vec<usize> = force_part_groups
                .iter()
                .filter_map(|group| {
                    group
                        .iter()
                        .copied()
                        .find(|index| kept_index_set.contains(index))
                })
                .collect();
            break_markers.sort_unstable();
            break_markers.dedup();
            {
                let pl = self.streams[idx].playlist.as_mut().unwrap();
                pl.media_parts.clear();
                let mut part = MediaPart::new();
                part.media_init = init_opt.clone();
                part.force_separate = !break_markers.is_empty();
                part.split_before_segment_indices = break_markers;
                part.media_segments = kept_segments.clone();
                pl.media_parts.push(part);
            }

            for seg in kept_segments {
                let path = stream_dir
                    .join("part_0")
                    .join(format!("segment_{:05}.ts", seg.index));
                spawn_live_download(
                    &mut download_tasks,
                    self.http_client.clone(),
                    semaphore.clone(),
                    seg,
                    path,
                    retry_count,
                );
            }
        }

        let mut interrupted = false;
        let mut fatal_gap = false;
        let mut fatal_map = false;
        let mut live_map_errors: Vec<String> = Vec::new();
        let mut consecutive_failures = vec![0usize; self.streams.len()];
        let ctrl_c = tokio::signal::ctrl_c();
        tokio::pin!(ctrl_c);

        loop {
            reap_live_downloads(&mut download_tasks, &mut download_failures);

            if let Some(dl) = deadline {
                if Instant::now() >= dl {
                    break;
                }
            }

            let wait_secs = match self.args.live_wait_time {
                Some(secs) if secs > 0 => secs as f64,
                _ => {
                    let min_ms = live_indices
                        .iter()
                        .filter_map(|&i| {
                            self.streams[i]
                                .playlist
                                .as_ref()
                                .map(|p| p.refresh_interval_ms)
                        })
                        .fold(None, |acc: Option<f64>, v| {
                            Some(acc.map(|a| a.min(v)).unwrap_or(v))
                        })
                        .unwrap_or(15000.0);
                    (min_ms / 1000.0).max(0.05)
                }
            };

            let mut sleep_dur = Duration::from_secs_f64(wait_secs);
            if let Some(dl) = deadline {
                let remaining = dl.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                sleep_dur = sleep_dur.min(remaining);
            }

            tokio::select! {
                _ = tokio::time::sleep(sleep_dur) => {}
                _ = &mut ctrl_c => {
                    interrupted = true;
                    info!("收到中断信号，停止刷新直播清单，等待已提交分片下载完成...");
                    break;
                }
            }

            if let Some(dl) = deadline {
                if Instant::now() >= dl {
                    break;
                }
            }

            let mut fatal_refresh = false;
            for &idx in &live_indices {
                let url = {
                    let stream = &self.streams[idx];
                    match stream.playlist.as_ref() {
                        Some(p) if p.is_live => stream.url.clone(),
                        _ => continue,
                    }
                };
                if url.is_empty() {
                    warn!("直播流 {} 缺少清单地址，无法刷新", idx + 1);
                    consecutive_failures[idx] += 1;
                    if consecutive_failures[idx] >= 5 {
                        fatal_refresh = true;
                        break;
                    }
                    continue;
                }

                let content = match self.http_client.fetch_text(&url).await {
                    Ok(c) => c,
                    Err(e) => {
                        warn!("刷新直播清单失败 {}: {}", url, e);
                        consecutive_failures[idx] += 1;
                        if consecutive_failures[idx] >= 5 {
                            fatal_refresh = true;
                            break;
                        }
                        continue;
                    }
                };

                let sub_streams = match parser::parse_manifest_with_client(
                    &content,
                    &url,
                    self.http_client.inner().clone(),
                )
                .await
                {
                    Ok(s) => s,
                    Err(e) => {
                        warn!("解析直播清单失败 {}: {}", url, e);
                        consecutive_failures[idx] += 1;
                        if consecutive_failures[idx] >= 5 {
                            fatal_refresh = true;
                            break;
                        }
                        continue;
                    }
                };

                let Some(first) = sub_streams.into_iter().next() else {
                    consecutive_failures[idx] += 1;
                    if consecutive_failures[idx] >= 5 {
                        fatal_refresh = true;
                        break;
                    }
                    continue;
                };
                let Some(new_pl) = first.playlist else {
                    consecutive_failures[idx] += 1;
                    if consecutive_failures[idx] >= 5 {
                        fatal_refresh = true;
                        break;
                    }
                    continue;
                };
                consecutive_failures[idx] = 0;

                let raw_indices: Vec<usize> = new_pl
                    .media_parts
                    .iter()
                    .flat_map(|p| p.media_segments.iter().map(|s| s.index))
                    .collect();
                let new_force_part_groups: Vec<Vec<usize>> = new_pl
                    .media_parts
                    .iter()
                    .filter(|p| p.force_separate)
                    .map(|p| p.media_segments.iter().map(|s| s.index).collect::<Vec<_>>())
                    .filter(|group| !group.is_empty())
                    .collect();
                let gap_found = observe_live_sequence_indices(
                    idx + 1,
                    &raw_indices,
                    &mut max_observed_index[idx],
                    &mut live_gaps,
                );
                if gap_found && self.args.check_segments_count {
                    fatal_gap = true;
                    break;
                }

                let new_is_live = new_pl.is_live;

                // 仅当刷新清单包含媒体分片时检查初始化段兼容性/是否发生切换
                let has_new_segments = new_pl
                    .media_parts
                    .iter()
                    .any(|p| !p.media_segments.is_empty());
                let mut init_is_ad = false;
                if has_new_segments {
                    match playlist_single_init_identity(&new_pl) {
                        Ok(new_identity) => {
                            if new_identity != live_init_identities[idx] {
                                let describe = |id: &Option<String>| match id {
                                    Some(v) => v.clone(),
                                    None => "无初始化段".to_string(),
                                };
                                let msg = format!(
                                    "流 {} 的 EXT-X-MAP 初始化段在直播中发生变化（{} -> {}）",
                                    idx + 1,
                                    describe(&live_init_identities[idx]),
                                    describe(&new_identity)
                                );
                                live_map_errors.push(msg);
                                fatal_map = true;
                                break;
                            }
                        }
                        Err(msg) => {
                            live_map_errors.push(format!(
                                "流 {} 刷新清单初始化段不兼容: {}",
                                idx + 1,
                                msg
                            ));
                            fatal_map = true;
                            break;
                        }
                    }

                    // 初始化段命中广告时，忽略本次刷新的所有媒体分片（与初始清单策略一致）
                    let effective_new_init =
                        new_pl.media_parts.iter().find_map(|p| p.media_init.clone());
                    if let Some(mut init) = effective_new_init {
                        if !preprocess_live_segment(
                            &mut init,
                            custom_options.as_ref(),
                            query.as_deref(),
                            &ad_regexes,
                        ) {
                            init_is_ad = true;
                        }
                    }
                }

                let mut added = Vec::new();
                let mut removed_ads = 0usize;
                if init_is_ad {
                    let count: usize = new_pl.media_parts.iter().map(|p| p.segment_count()).sum();
                    if count > 0 {
                        warn!(
                            "初始化分片命中广告关键字，已忽略本次刷新的 {} 个分片",
                            count
                        );
                    }
                } else {
                    for part in &new_pl.media_parts {
                        for raw_seg in &part.media_segments {
                            let mut seg = raw_seg.clone();
                            // 与点播一致的预处理顺序：解密参数 -> URL参数 -> 广告过滤
                            if !preprocess_live_segment(
                                &mut seg,
                                custom_options.as_ref(),
                                query.as_deref(),
                                &ad_regexes,
                            ) {
                                removed_ads += 1;
                                continue;
                            }
                            // 以媒体序列号去重；已处理的分片（即使被范围过滤）也计入时间轴
                            let key = segment_key(&seg);
                            if !seen[idx].insert(key) {
                                continue;
                            }
                            let start = live_elapsed[idx];
                            live_elapsed[idx] += seg.duration;
                            if let Some(filter) = range_filter {
                                if !filter.matches(seg.index, start) {
                                    continue;
                                }
                            }
                            added.push(seg);
                        }
                    }
                }
                if removed_ads > 0 {
                    info!("广告过滤移除了 {} 个分片", removed_ads);
                }

                let stream_dir = live_dirs[idx].clone().unwrap_or_else(|| {
                    self.temp_dir
                        .join(self.get_stream_temp_name(&self.streams[idx], idx))
                });

                if !new_force_part_groups.is_empty() {
                    let mut available_indices: HashSet<usize> = self.streams[idx]
                        .playlist
                        .as_ref()
                        .unwrap()
                        .media_parts
                        .iter()
                        .flat_map(|p| p.media_segments.iter().map(|s| s.index))
                        .collect();
                    available_indices.extend(added.iter().map(|s| s.index));
                    let markers: Vec<usize> = new_force_part_groups
                        .iter()
                        .filter_map(|group| {
                            group
                                .iter()
                                .copied()
                                .find(|index| available_indices.contains(index))
                        })
                        .collect();
                    if !markers.is_empty() {
                        let pl_mut = self.streams[idx].playlist.as_mut().unwrap();
                        if pl_mut.media_parts.is_empty() {
                            pl_mut.add_media_part(MediaPart::new());
                        }
                        let part0 = &mut pl_mut.media_parts[0];
                        for marker in markers {
                            if !part0.split_before_segment_indices.contains(&marker) {
                                part0.split_before_segment_indices.push(marker);
                            }
                        }
                        part0.split_before_segment_indices.sort_unstable();
                        part0.split_before_segment_indices.dedup();
                        part0.force_separate = true;
                    }
                }

                if !added.is_empty() {
                    info!("直播新增 {} 个分片", added.len());
                    {
                        let pl_mut = self.streams[idx].playlist.as_mut().unwrap();
                        if pl_mut.media_parts.is_empty() {
                            pl_mut.add_media_part(MediaPart::new());
                        }
                        pl_mut.media_parts[0]
                            .media_segments
                            .extend(added.iter().cloned());
                    }
                    for seg in added {
                        let path = stream_dir
                            .join("part_0")
                            .join(format!("segment_{:05}.ts", seg.index));
                        spawn_live_download(
                            &mut download_tasks,
                            self.http_client.clone(),
                            semaphore.clone(),
                            seg,
                            path,
                            retry_count,
                        );
                    }
                }

                let pl_mut = self.streams[idx].playlist.as_mut().unwrap();
                pl_mut.is_live = new_is_live;
                pl_mut.refresh_interval_ms = new_pl.refresh_interval_ms;
                pl_mut.target_duration = new_pl.target_duration;
            }

            if fatal_map {
                warn!(
                    "直播初始化段发生变化或不兼容，停止录制并保留已下载的分片: {}",
                    live_map_errors.join("; ")
                );
                break;
            }
            if fatal_gap {
                warn!(
                    "直播清单媒体序列号不连续，停止录制并保存已下载的分片: {}",
                    live_gaps.join("; ")
                );
                break;
            }
            if fatal_refresh {
                warn!(
                    "直播清单连续刷新失败，停止录制所有流并保存已下载的分片，避免音视频时长不一致"
                );
                break;
            }

            let any_still_live = live_indices.iter().any(|&i| {
                self.streams[i]
                    .playlist
                    .as_ref()
                    .map(|p| p.is_live)
                    .unwrap_or(false)
            });
            if !any_still_live {
                break;
            }
        }

        // 停止刷新后等待所有已提交的下载任务完成
        while let Some(joined) = download_tasks.join_next().await {
            handle_live_download_result(joined, &mut download_failures);
        }

        let recorded_segments: usize = live_indices
            .iter()
            .map(|&i| {
                self.streams[i]
                    .playlist
                    .as_ref()
                    .map(|p| p.segment_count())
                    .unwrap_or(0)
            })
            .sum();

        for stream in &mut self.streams {
            if let Some(pl) = stream.playlist.as_mut() {
                pl.is_live = false;
            }
        }

        if !live_map_errors.is_empty() {
            return Err(anyhow!(
                "直播初始化段不兼容: {}",
                live_map_errors.join("; ")
            ));
        }

        if !live_gaps.is_empty() {
            if self.args.check_segments_count {
                return Err(anyhow!(
                    "直播分片媒体序列号不连续: {}",
                    live_gaps.join("; ")
                ));
            }
            warn!(
                "直播分片媒体序列号不连续（已禁用分片数量校验）: {}",
                live_gaps.join("; ")
            );
        }

        if !download_failures.is_empty() {
            if self.args.check_segments_count {
                return Err(anyhow!(
                    "直播分片下载失败:\n{}",
                    download_failures.join("\n")
                ));
            }
            warn!(
                "直播录制中有 {} 个分片下载失败（已禁用分片数量校验）",
                download_failures.len()
            );
        }

        if interrupted {
            info!("直播录制已中断，已保存 {} 个分片", recorded_segments);
        } else {
            info!("直播录制结束，共 {} 个分片", recorded_segments);
        }
        Ok(())
    }

    /// 解析并校验自定义 HLS 解密参数
    fn hls_custom_options(&self) -> Result<Option<HlsCustomOptions>> {
        let method = self.args.custom_hls_method.map(|m| match m {
            HlsEncryptMethod::None => EncryptMethod::None,
            HlsEncryptMethod::Aes128 => EncryptMethod::Aes128,
            HlsEncryptMethod::Aes128Ecb => EncryptMethod::Aes128Ecb,
            HlsEncryptMethod::Cenc => EncryptMethod::Cenc,
            HlsEncryptMethod::ChaCha20 => EncryptMethod::ChaCha20,
            HlsEncryptMethod::SampleAes => EncryptMethod::SampleAes,
            HlsEncryptMethod::SampleAesCtr => EncryptMethod::SampleAesCtr,
            HlsEncryptMethod::Unknown => EncryptMethod::Unknown,
        });
        let key = match &self.args.custom_hls_key {
            Some(value) => Some(CryptoUtil::parse_key_material(value)?),
            None => None,
        };
        let iv = match &self.args.custom_hls_iv {
            Some(value) => Some(CryptoUtil::parse_iv_material(value)?),
            None => None,
        };
        if method.is_none() && key.is_none() && iv.is_none() {
            return Ok(None);
        }
        if let (Some(method), Some(key)) = (method, key.as_ref()) {
            if matches!(
                method,
                EncryptMethod::Aes128 | EncryptMethod::Aes128Ecb | EncryptMethod::SampleAes
            ) && key.len() != 16
            {
                return Err(anyhow!(
                    "自定义HLS密钥长度必须为16字节，实际{}字节",
                    key.len()
                ));
            }
        }
        Ok(Some(HlsCustomOptions { method, key, iv }))
    }

    /// 获取需要附加到分片的输入 URL 查询参数
    fn input_url_query(&self) -> Option<String> {
        if !self.args.append_url_params || source_util::local_path(&self.args.input).is_some() {
            return None;
        }
        url::Url::parse(&self.args.input)
            .ok()
            .and_then(|u| u.query().map(|q| q.to_string()))
            .filter(|q| !q.is_empty())
    }

    /// 编译广告过滤正则
    fn compile_ad_regexes(&self) -> Vec<Regex> {
        let mut patterns: Vec<&String> = Vec::new();
        if let Some(ref p) = self.args.ad_keyword {
            if !p.trim().is_empty() {
                patterns.push(p);
            }
        }
        for p in &self.args.ad_keywords {
            if !p.trim().is_empty() {
                patterns.push(p);
            }
        }
        let mut regexes = Vec::new();
        for pattern in patterns {
            match Regex::new(pattern) {
                Ok(re) => {
                    info!("启用广告过滤关键字: {}", pattern);
                    regexes.push(re);
                }
                Err(e) => warn!("无效的广告过滤正则 '{}': {}", pattern, e),
            }
        }
        regexes
    }

    /// 应用用户指定的自定义 HLS 解密参数（直播流已在录制阶段预处理）
    fn apply_custom_hls_options(&mut self) -> Result<()> {
        let Some(options) = self.hls_custom_options()? else {
            return Ok(());
        };
        let live_recorded = self.live_recorded_streams.clone();
        let mut applied = 0usize;
        for (idx, stream) in self.streams.iter_mut().enumerate() {
            if live_recorded.contains(&idx) {
                continue;
            }
            let Some(playlist) = stream.playlist.as_mut() else {
                continue;
            };
            if let Some(init) = playlist.media_init.as_mut() {
                if apply_hls_options_to_segment(init, &options) {
                    applied += 1;
                }
            }
            for part in &mut playlist.media_parts {
                if let Some(init) = part.media_init.as_mut() {
                    if apply_hls_options_to_segment(init, &options) {
                        applied += 1;
                    }
                }
                for segment in &mut part.media_segments {
                    if apply_hls_options_to_segment(segment, &options) {
                        applied += 1;
                    }
                }
            }
        }
        if applied > 0 {
            info!("已对 {} 个分片应用自定义HLS解密参数", applied);
        }
        Ok(())
    }

    /// 将输入 URL 的查询参数附加到各分片 URL（直播流已在录制阶段预处理）
    fn apply_append_url_params(&mut self) {
        let Some(query) = self.input_url_query() else {
            return;
        };
        let live_recorded = self.live_recorded_streams.clone();
        for (idx, stream) in self.streams.iter_mut().enumerate() {
            if live_recorded.contains(&idx) {
                continue;
            }
            if let Some(ref mut playlist) = stream.playlist {
                if let Some(ref mut init) = playlist.media_init {
                    append_query_to_url(&mut init.url, &query);
                }
                for part in &mut playlist.media_parts {
                    if let Some(ref mut init) = part.media_init {
                        append_query_to_url(&mut init.url, &query);
                    }
                    for segment in &mut part.media_segments {
                        append_query_to_url(&mut segment.url, &query);
                    }
                }
            }
        }
    }

    /// 移除被广告过滤/范围裁剪筛空的轨道，保留其他有效流；
    /// 所有轨道都被筛空时返回错误
    fn prune_empty_filtered_streams(&mut self) -> Result<()> {
        let before = self.streams.len();
        self.streams.retain(|stream| {
            stream
                .playlist
                .as_ref()
                .map(|playlist| playlist.segment_count() > 0)
                .unwrap_or(true)
        });
        if self.streams.is_empty() {
            return Err(anyhow!("过滤后没有可合并的媒体分片"));
        }
        if self.streams.len() < before {
            info!(
                "过滤后移除 {} 个无有效分片的轨道",
                before - self.streams.len()
            );
        }
        Ok(())
    }

    /// 过滤广告分片（直播流已在直播录制阶段预处理）
    fn apply_ad_filter(&mut self) -> Result<()> {
        let regexes = self.compile_ad_regexes();
        if regexes.is_empty() {
            return Ok(());
        }
        let live_recorded = self.live_recorded_streams.clone();
        let stream_count = self.streams.len();
        let mut original_starts: Vec<HashMap<usize, f64>> =
            (0..stream_count).map(|_| HashMap::new()).collect();
        let mut removed_counts = vec![0usize; stream_count];

        for (idx, stream) in self.streams.iter_mut().enumerate() {
            if live_recorded.contains(&idx) {
                continue;
            }
            let Some(playlist) = stream.playlist.as_mut() else {
                continue;
            };
            let mut removed = 0usize;
            // 兼容旧数据：没有任何 MediaPart 携带初始化段时，才将 playlist.media_init 视为全局初始化段
            let has_part_init = playlist.media_parts.iter().any(|p| p.media_init.is_some());
            if !has_part_init {
                let legacy_init_is_ad = playlist
                    .media_init
                    .as_ref()
                    .map(|init| segment_matches_ad_url(&init.url, regexes.as_slice()))
                    .unwrap_or(false);
                if legacy_init_is_ad {
                    let count: usize = playlist.media_parts.iter().map(|p| p.segment_count()).sum();
                    warn!(
                        "初始化分片命中广告关键字，已移除整个播放列表的 {} 个分片",
                        count
                    );
                    removed_counts[idx] = count;
                    playlist.media_parts.clear();
                    playlist.media_init = None;
                    continue;
                }
            }

            // 先冻结过滤前的分片时间，供字幕与视频广告过滤区间同步
            let starts_before_filter = compute_playlist_segment_starts(playlist);
            let mut start_by_index: HashMap<usize, f64> = HashMap::new();
            for (part_idx, part) in playlist.media_parts.iter().enumerate() {
                if let Some(starts) = starts_before_filter.get(part_idx) {
                    for (seg, start) in part.media_segments.iter().zip(starts.iter()) {
                        start_by_index.insert(seg.index, *start);
                    }
                }
            }
            original_starts[idx] = start_by_index.clone();
            let mut first_kept_start: Option<f64> = None;

            // 按 MediaPart 独立过滤：初始化段命中广告只移除该部分。
            // 若同一部分中间的分片被移除，则按连续段拆分成多个 MediaPart，
            // 并标记 force_separate，后续分别规范化时间戳后再拼接。
            let mut kept_parts = Vec::new();
            for mut part in playlist.media_parts.drain(..) {
                let part_init_is_ad = part
                    .media_init
                    .as_ref()
                    .map(|init| segment_matches_ad_url(&init.url, regexes.as_slice()))
                    .unwrap_or(false);
                if part_init_is_ad {
                    removed += part.media_segments.len();
                    continue;
                }
                let mut runs: Vec<Vec<MediaSegment>> = Vec::new();
                let mut current_run: Vec<MediaSegment> = Vec::new();
                for seg in std::mem::take(&mut part.media_segments) {
                    if segment_matches_ad(&seg, &regexes) {
                        removed += 1;
                        if !current_run.is_empty() {
                            runs.push(std::mem::take(&mut current_run));
                        }
                    } else {
                        current_run.push(seg);
                    }
                }
                if !current_run.is_empty() {
                    runs.push(current_run);
                }
                let split = runs.len() > 1;
                for run in runs {
                    if first_kept_start.is_none() {
                        if let Some(first_seg) = run.first() {
                            first_kept_start =
                                Some(start_by_index.get(&first_seg.index).copied().unwrap_or(0.0));
                        }
                    }
                    let mut new_part = MediaPart::new();
                    new_part.media_init = part.media_init.clone();
                    new_part.period_index = part.period_index;
                    new_part.period_start = part.period_start;
                    new_part.period_duration = part.period_duration;
                    new_part.force_separate = part.force_separate || split;
                    new_part.media_segments = run;
                    kept_parts.push(new_part);
                }
            }
            playlist.media_parts = kept_parts;
            // 同步兼容字段为第一个保留部分的初始化段
            playlist.media_init = playlist
                .media_parts
                .iter()
                .find_map(|p| p.media_init.clone());
            removed_counts[idx] = removed;
            if removed > 0 {
                if !playlist.media_parts.is_empty() && stream.skipped_duration.is_none() {
                    stream.skipped_duration = Some(first_kept_start.unwrap_or(0.0));
                }
                info!("广告过滤移除了 {} 个分片", removed);
            }
        }

        // 若视频通过自身 URL 过滤移除了广告，汇总所有剩余有效视频流的保留区间，
        // 同步裁剪音频与字幕分片（保留非连续区间并更新有效 Period 覆盖范围）
        let any_video_removed = self
            .streams
            .iter()
            .enumerate()
            .any(|(idx, s)| s.media_type == Some(MediaType::Video) && removed_counts[idx] > 0);
        let reference_intervals = if any_video_removed {
            let mut intervals = Vec::new();
            for (idx, stream) in self.streams.iter().enumerate() {
                if stream.media_type != Some(MediaType::Video) {
                    continue;
                }
                let Some(playlist) = stream.playlist.as_ref() else {
                    continue;
                };
                let starts = &original_starts[idx];
                for part in &playlist.media_parts {
                    for seg in &part.media_segments {
                        let start = seg
                            .source_time
                            .or(seg.hls_time)
                            .or_else(|| starts.get(&seg.index).copied());
                        if let Some(start) = start {
                            intervals.push((start, start + seg.duration));
                        }
                    }
                }
            }
            let merged = coalesce_trim_ranges(intervals);
            if merged.is_empty() {
                None
            } else {
                Some(merged)
            }
        } else {
            None
        };

        if let Some(reference) = reference_intervals.as_ref() {
            for (idx, stream) in self.streams.iter_mut().enumerate() {
                if !matches!(
                    stream.media_type,
                    Some(MediaType::Audio) | Some(MediaType::Subtitles)
                ) {
                    continue;
                }
                let Some(playlist) = stream.playlist.as_mut() else {
                    continue;
                };
                let starts = &original_starts[idx];
                let before: usize = playlist.media_parts.iter().map(|p| p.segment_count()).sum();
                for part in &mut playlist.media_parts {
                    part.media_segments.retain(|seg| {
                        let Some(start) = seg
                            .source_time
                            .or(seg.hls_time)
                            .or_else(|| starts.get(&seg.index).copied())
                        else {
                            return true;
                        };
                        let end = start + seg.duration;
                        reference.iter().any(|(keep_start, keep_end)| {
                            (end.min(*keep_end) - start.max(*keep_start)) > 1e-6
                        })
                    });
                }
                playlist
                    .media_parts
                    .retain(|p| !p.media_segments.is_empty());
                playlist.media_init = playlist
                    .media_parts
                    .iter()
                    .find_map(|p| p.media_init.clone());
                let after: usize = playlist.media_parts.iter().map(|p| p.segment_count()).sum();
                if after < before {
                    let label = if stream.media_type == Some(MediaType::Audio) {
                        "音频"
                    } else {
                        "字幕"
                    };
                    info!(
                        "{}流 {} 按视频广告过滤区间同步移除 {} 个分片",
                        label,
                        idx + 1,
                        before - after
                    );
                }
            }
        }

        Ok(())
    }

    /// 解析自定义分片/时间范围过滤条件
    fn build_range_filter(&self) -> Result<Option<RangeFilter>> {
        let range = match self.args.parse_custom_range()? {
            Some(r) => r,
            None => return Ok(None),
        };

        let index_range = if range.start.is_some() || range.end.is_some() {
            Some((range.start.unwrap_or(0), range.end.unwrap_or(usize::MAX)))
        } else {
            None
        };
        let time_range = if range.start_time.is_some() || range.end_time.is_some() {
            let start = match &range.start_time {
                Some(s) => parse_time_seconds(s).ok_or_else(|| anyhow!("无效的开始时间: {}", s))?,
                None => 0.0,
            };
            let end = match &range.end_time {
                Some(s) => parse_time_seconds(s).ok_or_else(|| anyhow!("无效的结束时间: {}", s))?,
                None => f64::INFINITY,
            };
            if end < start {
                return Err(anyhow!("无效的自定义范围: 结束时间早于开始时间"));
            }
            Some((start, end))
        } else {
            None
        };

        if index_range.is_none() && time_range.is_none() {
            Ok(None)
        } else {
            Ok(Some(RangeFilter {
                index_range,
                time_range,
            }))
        }
    }

    /// 应用自定义分片/时间范围（直播流已在录制阶段预处理）
    fn apply_custom_range(&mut self) -> Result<()> {
        let Some(filter) = self.build_range_filter()? else {
            return Ok(());
        };

        info!(
            "应用自定义范围: {}",
            self.args.custom_range.as_deref().unwrap_or("")
        );
        let live_recorded = self.live_recorded_streams.clone();
        // 直播流已在录制阶段完成范围过滤，这里仅统计其已保留分片数
        let mut total_selected: usize = self
            .streams
            .iter()
            .enumerate()
            .filter(|(idx, _)| live_recorded.contains(idx))
            .filter_map(|(_, stream)| stream.playlist.as_ref().map(|p| p.segment_count()))
            .sum();

        // 预计算每个分片的起始时间，避免后续修改播放列表影响时间轴
        let all_starts: Vec<Option<Vec<Vec<f64>>>> = self
            .streams
            .iter()
            .enumerate()
            .map(|(idx, stream)| {
                if live_recorded.contains(&idx) {
                    return None;
                }
                stream
                    .playlist
                    .as_ref()
                    .map(compute_playlist_segment_starts)
            })
            .collect();

        // 范围选择时，以主媒体轨（优先视频，其次音频）实际选中的播放区间
        // 作为时间轴参考；音轨/字幕据此匹配，避免不同分片长度导致误删
        let has_video = self
            .streams
            .iter()
            .any(|s| s.media_type == Some(MediaType::Video));
        let reference_media_type = if has_video {
            Some(MediaType::Video)
        } else if self
            .streams
            .iter()
            .any(|s| s.media_type == Some(MediaType::Audio))
        {
            Some(MediaType::Audio)
        } else {
            None
        };
        let mut video_coverage: Option<(f64, f64)> = None;
        if let Some(reference_type) = reference_media_type {
            let mut cov_start = f64::INFINITY;
            let mut cov_end = f64::NEG_INFINITY;
            for (idx, stream) in self.streams.iter().enumerate() {
                if live_recorded.contains(&idx) || stream.media_type != Some(reference_type) {
                    continue;
                }
                let (Some(playlist), Some(starts_per_part)) =
                    (stream.playlist.as_ref(), all_starts[idx].as_ref())
                else {
                    continue;
                };
                for (pi, part) in playlist.media_parts.iter().enumerate() {
                    for (si, seg) in part.media_segments.iter().enumerate() {
                        let seg_start = starts_per_part
                            .get(pi)
                            .and_then(|v| v.get(si))
                            .copied()
                            .unwrap_or(0.0);
                        if filter.matches(seg.index, seg_start) {
                            cov_start = cov_start.min(seg_start);
                            cov_end = cov_end.max(seg_start + seg.duration);
                        }
                    }
                }
            }
            if cov_start.is_finite() && cov_end > cov_start {
                video_coverage = Some((cov_start, cov_end));
            }
        }

        for (idx, stream) in self.streams.iter_mut().enumerate() {
            if live_recorded.contains(&idx) {
                continue;
            }
            let Some(playlist) = stream.playlist.as_mut() else {
                continue;
            };
            let Some(starts_per_part) = all_starts[idx].as_ref() else {
                continue;
            };

            let is_subtitle = stream.media_type == Some(MediaType::Subtitles);
            let is_audio = stream.media_type == Some(MediaType::Audio);
            let use_video_coverage =
                reference_media_type != stream.media_type && video_coverage.is_some();
            let mut skipped_duration: Option<f64> = None;
            for (pi, part) in playlist.media_parts.iter_mut().enumerate() {
                let mut kept = Vec::new();
                for (si, seg) in std::mem::take(&mut part.media_segments)
                    .into_iter()
                    .enumerate()
                {
                    let seg_start = starts_per_part
                        .get(pi)
                        .and_then(|v| v.get(si))
                        .copied()
                        .unwrap_or(0.0);
                    let selected = if use_video_coverage {
                        let (cov_start, cov_end) = video_coverage.unwrap();
                        let overlap_start = seg_start.max(cov_start);
                        let overlap_end = (seg_start + seg.duration).min(cov_end);
                        let overlap = (overlap_end - overlap_start).max(0.0);
                        if is_subtitle || is_audio {
                            // 字幕/音频分片只要与保留媒体区间存在有效重叠就保留；
                            // 字幕交由 cue 级裁剪，音频在合并后按保留区间裁剪
                            overlap > 1e-6
                        } else {
                            let min_overlap = (seg.duration * 0.25).min(0.25);
                            overlap >= min_overlap
                        }
                    } else {
                        filter.matches(seg.index, seg_start)
                    };
                    if selected {
                        if skipped_duration.is_none() {
                            skipped_duration = Some(seg_start);
                        }
                        kept.push(seg);
                    }
                }
                part.media_segments = kept;
            }
            playlist
                .media_parts
                .retain(|p| !p.media_segments.is_empty());
            total_selected += playlist.segment_count();
            if let Some(skipped) = skipped_duration {
                stream.skipped_duration = Some(skipped);
            } else {
                stream.skipped_duration = Some(0.0);
            }
        }

        if total_selected == 0 {
            return Err(anyhow!("自定义范围未选中任何分片"));
        }
        info!("自定义范围共选中 {} 个分片", total_selected);
        Ok(())
    }

    /// 下载流
    async fn download_streams(&self) -> Result<()> {
        if self.streams.is_empty() {
            return Err(anyhow!("没有可下载的流"));
        }
        for (idx, stream) in self.streams.iter().enumerate() {
            if stream.playlist.is_none() {
                return Err(anyhow!("流 {} 缺少可用的播放列表", idx + 1));
            }
        }

        let thread_count = self.args.thread_count.unwrap_or_else(num_cpus::get).max(1);
        let retry_count = self.args.download_retry_count;
        let check_count = self.args.check_segments_count;
        let temp_dir = self.temp_dir.clone();

        if self.args.concurrent_download && self.streams.len() > 1 {
            let mut futures = Vec::new();
            for (idx, stream) in self.streams.iter().enumerate() {
                if self.live_recorded_streams.contains(&idx) {
                    continue;
                }
                let Some(playlist) = stream.playlist.clone() else {
                    continue;
                };
                let filename = self.get_stream_temp_name(stream, idx);
                let desc = stream.to_short_string();
                let client = self.http_client.clone();
                let temp_dir = temp_dir.clone();
                futures.push(async move {
                    info!("正在下载流 {}: {}", idx + 1, desc);
                    let manager = DownloadManager::new(client, thread_count, retry_count, temp_dir)
                        .with_segment_count_check(check_count);
                    manager.download_playlist(&playlist, &filename).await
                });
            }
            futures::future::try_join_all(futures).await?;
        } else {
            let manager = DownloadManager::new(
                self.http_client.clone(),
                thread_count,
                retry_count,
                temp_dir,
            )
            .with_segment_count_check(check_count);

            for (idx, stream) in self.streams.iter().enumerate() {
                if self.live_recorded_streams.contains(&idx) {
                    info!("流 {} 已在直播录制阶段下载完成", idx + 1);
                    continue;
                }
                info!("正在下载流 {}: {}", idx + 1, stream.to_short_string());
                if let Some(ref playlist) = stream.playlist {
                    manager
                        .download_playlist(playlist, &self.get_stream_temp_name(stream, idx))
                        .await?;
                }
            }
        }

        Ok(())
    }

    /// MSS 初始化段默认 Track ID 可能与真实分片不一致：
    /// 下载完成后从首个分片解析 moof/traf/tfhd 的实际 track_ID，重新生成所有 part 的 init.mp4
    async fn finalize_mss_init_for_streams(&self) -> Result<()> {
        for (idx, stream) in self.streams.iter().enumerate() {
            if self.live_recorded_streams.contains(&idx) {
                continue;
            }
            let Some(ref mss) = stream.mss_data else {
                continue;
            };
            let Some(ref playlist) = stream.playlist else {
                continue;
            };
            let stream_temp_name = self.get_stream_temp_name(stream, idx);
            let stream_dir = self.temp_dir.join(&stream_temp_name);

            let mut init_paths = Vec::new();
            let mut first_fragment_path: Option<PathBuf> = None;
            for (part_idx, part) in playlist.media_parts.iter().enumerate() {
                let part_dir = stream_dir.join(format!("part_{}", part_idx));
                if part.media_init.is_some() || playlist.media_init.is_some() {
                    init_paths.push(part_dir.join("init.mp4"));
                }
                if first_fragment_path.is_none() {
                    for segment in &part.media_segments {
                        let path = part_dir.join(format!("segment_{:05}.ts", segment.index));
                        if path.exists() {
                            first_fragment_path = Some(path);
                            break;
                        }
                    }
                }
            }
            if init_paths.is_empty() {
                continue;
            }
            let Some(first_path) = first_fragment_path else {
                continue;
            };
            let fragment = tokio::fs::read(&first_path)
                .await
                .map_err(|e| anyhow!("读取 MSS 首个分片失败 {}: {}", first_path.display(), e))?;
            let Some(track_id) = crate::parser::mss_moov::extract_mss_track_id(&fragment) else {
                return Err(anyhow!(
                    "MSS 流 {} 无法从首个分片解析 tfhd track_ID: {}",
                    idx + 1,
                    first_path.display()
                ));
            };
            // 根据过滤后实际保留的分片重新计算初始化段媒体时长
            let retained_duration: f64 = playlist
                .media_parts
                .iter()
                .flat_map(|part| part.media_segments.iter())
                .map(|segment| segment.duration)
                .sum();
            let duration_ticks = if retained_duration > 0.0 && mss.timescale > 0 {
                (retained_duration * mss.timescale as f64).round() as u64
            } else {
                mss.duration
            };
            let init_bytes = crate::parser::mss_moov::generate_mss_init(
                &crate::parser::mss_parser::MssMoovParams {
                    four_cc: &mss.four_cc,
                    codec_private_data: &mss.codec_private_data,
                    stream_type: &mss.stream_type,
                    timescale: mss.timescale,
                    duration: duration_ticks,
                    bandwidth: mss.bandwidth,
                    width: mss.width,
                    height: mss.height,
                    channels: mss.channels,
                    sampling_rate: mss.sampling_rate,
                    bits_per_sample: mss.bits_per_sample,
                    nal_unit_length_field: mss.nal_unit_length_field,
                    track_id,
                    language: mss.language.as_deref(),
                    handler_name: mss.handler_name.as_deref(),
                },
            )
            .map_err(|e| {
                anyhow!(
                    "MSS 流 {} 使用实际 track_ID {} 重新生成初始化段失败: {}",
                    idx + 1,
                    track_id,
                    e
                )
            })?;
            for init_path in &init_paths {
                if let Some(parent) = init_path.parent() {
                    tokio::fs::create_dir_all(parent).await.ok();
                }
                tokio::fs::write(init_path, &init_bytes)
                    .await
                    .map_err(|e| anyhow!("写入 MSS 初始化段失败 {}: {}", init_path.display(), e))?;
            }
            debug!(
                "MSS 流 {} 已按实际 tfhd track_ID={} 重建初始化段",
                idx + 1,
                track_id
            );
        }
        Ok(())
    }

    /// 探测 HLS 媒体流的源起始 PTS，结合首个分片 HlsTime 得到媒体时间轴原点
    async fn probe_hls_media_origin(&self) -> Option<f64> {
        for (idx, stream) in self.streams.iter().enumerate() {
            if stream.media_type == Some(MediaType::Subtitles) {
                continue;
            }
            let Some(playlist) = stream.playlist.as_ref() else {
                continue;
            };
            let Some((part_idx, part)) = playlist
                .media_parts
                .iter()
                .enumerate()
                .find(|(_, p)| !p.media_segments.is_empty())
            else {
                continue;
            };
            let Some(first_segment) = part.media_segments.first() else {
                continue;
            };
            let stream_dir = self.temp_dir.join(self.get_stream_temp_name(stream, idx));
            let part_dir = stream_dir.join(format!("part_{}", part_idx));
            let segment_path = part_dir.join(format!("segment_{:05}.ts", first_segment.index));
            if !segment_path.exists() {
                continue;
            }
            let mut combined_probe: Option<PathBuf> = None;
            let input_path = if part.media_init.is_some() {
                let init_path = part_dir.join("init.mp4");
                if init_path.exists() {
                    let combined = self.temp_dir.join(format!("_hls_clock_probe_{}.mp4", idx));
                    let init_bytes = match tokio::fs::read(&init_path).await {
                        Ok(v) => v,
                        Err(_) => continue,
                    };
                    let seg_bytes = match tokio::fs::read(&segment_path).await {
                        Ok(v) => v,
                        Err(_) => continue,
                    };
                    if tokio::fs::write(&combined, [init_bytes, seg_bytes].concat())
                        .await
                        .is_err()
                    {
                        continue;
                    }
                    combined_probe = Some(combined.clone());
                    combined
                } else {
                    segment_path.clone()
                }
            } else {
                segment_path.clone()
            };
            let start_time = probe_media_start_time(&self.args, &input_path).await;
            if let Some(path) = combined_probe {
                tokio::fs::remove_file(path).await.ok();
            }
            if let Some(pts) = start_time {
                let origin = pts - first_segment.hls_time.unwrap_or(0.0);
                debug!(
                    "HLS 字幕媒体时间轴原点: {:.6} (首 PTS {:.6}, HlsTime {:.6})",
                    origin,
                    pts,
                    first_segment.hls_time.unwrap_or(0.0)
                );
                return Some(origin);
            }
        }
        None
    }

    /// 合并并转换单个字幕流
    async fn merge_subtitle_stream(
        &self,
        stream: &StreamSpec,
        stream_dir: &Path,
        output_path: &Path,
        media_intervals: Option<&[SubtitleMediaInterval]>,
    ) -> Result<()> {
        use crate::subtitle::{mp4, timeline, ttml, WebVttSub};

        let playlist = stream
            .playlist
            .as_ref()
            .ok_or_else(|| anyhow!("字幕流缺少播放列表"))?;
        let subtitle_only = self
            .streams
            .iter()
            .all(|s| s.media_type == Some(MediaType::Subtitles));

        // 收集保留的字幕分片，同时记录原始源时间起点
        let mut part_files: Vec<(usize, Option<Vec<u8>>, Vec<SubtitleSegmentFile>)> = Vec::new();
        let mut any_hls_timeline = false;
        let mut fallback_source = 0.0f64;
        for (part_idx, part) in playlist.media_parts.iter().enumerate() {
            let mut files = Vec::new();
            for segment in &part.media_segments {
                if segment.hls_time.is_some() {
                    any_hls_timeline = true;
                }
                let source_start = segment
                    .source_time
                    .or(segment.hls_time)
                    .unwrap_or(fallback_source);
                fallback_source = source_start + segment.duration;
                let path = stream_dir
                    .join(format!("part_{}", part_idx))
                    .join(format!("segment_{:05}.ts", segment.index));
                if path.exists() {
                    files.push(SubtitleSegmentFile {
                        path,
                        duration: segment.duration,
                        hls_time: segment.hls_time,
                        source_time: Some(source_start),
                    });
                } else {
                    warn!("字幕分片文件不存在: {}", path.display());
                }
            }
            if files.is_empty() {
                continue;
            }
            let init_bytes = if part.media_init.is_some() {
                let init_path = stream_dir
                    .join(format!("part_{}", part_idx))
                    .join("init.mp4");
                if init_path.exists() {
                    Some(tokio::fs::read(&init_path).await.map_err(|e| {
                        anyhow!("读取字幕初始化段失败 {}: {}", init_path.display(), e)
                    })?)
                } else {
                    None
                }
            } else {
                None
            };
            part_files.push((part_idx, init_bytes, files));
        }
        if part_files.is_empty() {
            return Err(anyhow!("字幕流没有可合并的分片"));
        }

        let hls_origin = if self.is_hls_source && !subtitle_only && any_hls_timeline {
            self.probe_hls_media_origin().await
        } else {
            None
        };

        let mut final_sub = WebVttSub::default();
        let mut has_any = false;
        // 字幕统一转换为合并后媒体文件的播放时间轴：每个保留分片依次占 duration
        let mut output_elapsed = 0.0f64;

        for (_, init_bytes, files) in &part_files {
            let first_bytes = tokio::fs::read(&files[0].path)
                .await
                .map_err(|e| anyhow!("读取字幕分片失败 {}: {}", files[0].path.display(), e))?;
            let mode = detect_subtitle_mode(
                init_bytes.as_deref(),
                stream.extension.as_deref(),
                stream.codecs.as_deref(),
                &first_bytes,
            );

            match mode {
                SubtitleSourceMode::RawVtt => {
                    for seg in files {
                        let bytes = tokio::fs::read(&seg.path).await.map_err(|e| {
                            anyhow!("读取字幕分片失败 {}: {}", seg.path.display(), e)
                        })?;
                        let text = decode_text(&bytes);
                        let mut vtt = WebVttSub::parse(&text, 0)?;
                        let has_map = timeline::has_timestamp_map(&text);
                        if let Some(hls_time) = seg.hls_time.filter(|_| has_map) {
                            if subtitle_only || hls_origin.is_none() {
                                timeline::normalize_subtitle_only(
                                    &mut vtt,
                                    &text,
                                    Some(hls_time),
                                    seg.source_time,
                                    seg.duration,
                                )?;
                            } else if let Some(origin) = hls_origin {
                                timeline::normalize(&mut vtt, &text, origin, hls_time)?;
                            }
                        }
                        rebase_subtitle_segment(
                            &mut vtt,
                            seg.source_time,
                            seg.duration,
                            output_elapsed,
                            media_intervals,
                        );
                        append_subtitle_segment(&mut final_sub, vtt, &mut has_any);
                        output_elapsed += seg.duration;
                    }
                }
                SubtitleSourceMode::RawSrt => {
                    for seg in files {
                        let bytes = tokio::fs::read(&seg.path).await.map_err(|e| {
                            anyhow!("读取字幕分片失败 {}: {}", seg.path.display(), e)
                        })?;
                        let text = decode_text(&bytes);
                        let mut sub = WebVttSub::parse_srt(&text, 0)?;
                        rebase_subtitle_segment(
                            &mut sub,
                            seg.source_time,
                            seg.duration,
                            output_elapsed,
                            media_intervals,
                        );
                        append_subtitle_segment(&mut final_sub, sub, &mut has_any);
                        output_elapsed += seg.duration;
                    }
                }
                SubtitleSourceMode::RawTtml => {
                    for seg in files {
                        let bytes = tokio::fs::read(&seg.path).await.map_err(|e| {
                            anyhow!("读取字幕分片失败 {}: {}", seg.path.display(), e)
                        })?;
                        let text = decode_text(&bytes);
                        let mut sub = ttml::extract_from_ttml(&text, 0)?;
                        rebase_subtitle_segment(
                            &mut sub,
                            seg.source_time,
                            seg.duration,
                            output_elapsed,
                            media_intervals,
                        );
                        append_subtitle_segment(&mut final_sub, sub, &mut has_any);
                        output_elapsed += seg.duration;
                    }
                }
                SubtitleSourceMode::Mp4Wvtt(timescale) => {
                    for seg in files {
                        let bytes = tokio::fs::read(&seg.path).await.map_err(|e| {
                            anyhow!("读取字幕分片失败 {}: {}", seg.path.display(), e)
                        })?;
                        let mut sub = WebVttSub::default();
                        mp4::extract_wvtt_segment(&bytes, timescale, &mut sub.cues)?;
                        if let Some(origin) = hls_origin {
                            for cue in &mut sub.cues {
                                cue.start -= origin;
                                cue.end -= origin;
                            }
                        }
                        rebase_subtitle_segment(
                            &mut sub,
                            seg.source_time,
                            seg.duration,
                            output_elapsed,
                            media_intervals,
                        );
                        append_subtitle_segment(&mut final_sub, sub, &mut has_any);
                        output_elapsed += seg.duration;
                    }
                }
                SubtitleSourceMode::Mp4Ttml => {
                    for seg in files {
                        let bytes = tokio::fs::read(&seg.path).await.map_err(|e| {
                            anyhow!("读取字幕分片失败 {}: {}", seg.path.display(), e)
                        })?;
                        let docs = mp4::extract_ttml_from_mp4(&bytes)?;
                        let mut sub = WebVttSub::default();
                        if !docs.is_empty() {
                            sub = ttml::extract_from_ttml(&docs.join("\n"), 0)?;
                        }
                        rebase_subtitle_segment(
                            &mut sub,
                            seg.source_time,
                            seg.duration,
                            output_elapsed,
                            media_intervals,
                        );
                        append_subtitle_segment(&mut final_sub, sub, &mut has_any);
                        output_elapsed += seg.duration;
                    }
                }
            }
        }

        // 按实际保留媒体/字幕范围裁剪字幕起止时间
        let output_duration = media_intervals
            .map(|intervals| {
                intervals
                    .iter()
                    .map(SubtitleMediaInterval::output_end)
                    .fold(0.0f64, f64::max)
            })
            .unwrap_or(output_elapsed);
        if output_duration > 0.0 {
            crate::subtitle::clamp_cues_to_range(&mut final_sub, output_duration);
        }
        // 统一清理：裁剪起点前字幕、移除零时长及空字幕
        for cue in &mut final_sub.cues {
            if cue.start < 0.0 && cue.end > 0.0 {
                cue.start = 0.0;
            }
        }
        final_sub.cues.retain(|cue| {
            !cue.payload.trim().is_empty() && cue.end > 0.0 && cue.end - cue.start > 1e-6
        });

        let content = match self.args.sub_format {
            SubtitleFormat::Srt => final_sub.to_srt(),
            SubtitleFormat::Vtt => final_sub.to_vtt(),
        };
        tokio::fs::write(output_path, content)
            .await
            .map_err(|e| anyhow!("写入字幕输出失败 {}: {}", output_path.display(), e))?;
        info!(
            "字幕合并完成: {} 条字幕 -> {}",
            final_sub.cues.len(),
            output_path.display()
        );
        Ok(())
    }

    /// 合并流
    async fn merge_streams(&mut self) -> Result<()> {
        use crate::merger::StreamMerger;

        info!("开始合并流...");

        // 显式参数模式：demuxer / protocol 互斥；默认采用安全顺序合并策略
        let explicit_demuxer = self.args.use_ffmpeg_concat_demuxer;
        let explicit_protocol = self.args.use_ffmpeg_concat_protocol;
        let use_smart_default = !explicit_demuxer && !explicit_protocol && !self.args.binary_merge;
        let merger = StreamMerger::new(
            self.args.ffmpeg_binary_path.clone(),
            explicit_demuxer,
            self.args.binary_merge,
        );

        // 防御性清理过滤后已无分片的轨道
        self.prune_empty_filtered_streams()?;

        // 预先原子预留最终输出路径：同时覆盖磁盘已有文件、本次任务内部重名
        // 以及多进程并发竞争三种情况
        let mut reserved_paths = HashSet::new();
        let mut output_paths = Vec::with_capacity(self.streams.len());
        for (idx, stream) in self.streams.iter().enumerate() {
            let desired = self.stream_output_path(stream, idx);
            let path = reserve_unique_output_path(&desired, &mut reserved_paths)?;
            output_paths.push(path);
        }

        for (idx, stream) in self.streams.iter().enumerate() {
            // 临时目录始终包含流编号，避免自定义命名模板导致多流共用目录
            let stream_temp_name = self.get_stream_temp_name(stream, idx);
            let stream_dir = self.temp_dir.join(&stream_temp_name);

            // 字幕启用自动修复时进入专用解析/合并/格式转换流程
            if stream.media_type == Some(MediaType::Subtitles) && self.args.auto_subtitle_fix {
                info!("合并字幕流 {} -> {}", idx + 1, output_paths[idx].display());
                let subtitle_periods = stream_period_coverage(stream);
                let subtitle_media_intervals =
                    compute_subtitle_media_intervals(&self.streams, subtitle_periods.as_deref());
                if let Err(e) = self
                    .merge_subtitle_stream(
                        stream,
                        &stream_dir,
                        &output_paths[idx],
                        subtitle_media_intervals.as_deref(),
                    )
                    .await
                {
                    cleanup_pending_placeholders(&output_paths, idx).await;
                    return Err(e);
                }
                continue;
            }
            // 关闭自动修复时，字幕按原始分片字节顺序拼接
            if stream.media_type == Some(MediaType::Subtitles) {
                let mut files = Vec::new();
                if let Some(playlist) = stream.playlist.as_ref() {
                    for (part_idx, part) in playlist.media_parts.iter().enumerate() {
                        let part_dir = stream_dir.join(format!("part_{}", part_idx));
                        if part.media_init.is_some() {
                            let init_path = part_dir.join("init.mp4");
                            if init_path.exists() {
                                files.push(init_path);
                            }
                        }
                        for segment in &part.media_segments {
                            let path = part_dir.join(format!("segment_{:05}.ts", segment.index));
                            if path.exists() {
                                files.push(path);
                            }
                        }
                    }
                }
                if files.is_empty() {
                    cleanup_pending_placeholders(&output_paths, idx).await;
                    return Err(anyhow!("流 {} 没有可合并的字幕分片", idx + 1));
                }
                let binary_merger =
                    StreamMerger::new(self.args.ffmpeg_binary_path.clone(), false, true);
                if let Err(e) = binary_merger.merge_ts(&files, &output_paths[idx]).await {
                    cleanup_pending_placeholders(&output_paths, idx).await;
                    return Err(e);
                }
                continue;
            }

            // 收集所有已下载的分片文件（初始化段不能单独作为有效媒体输出）
            let mut segment_files: Vec<PathBuf> = Vec::new();
            let mut media_file_count = 0usize;
            let mut multi_init_parts: Option<Vec<PathBuf>> = None;
            let mut expected_duration: f64 = 0.0;
            let mut single_init_stream = false;

            if let Some(ref playlist) = stream.playlist {
                expected_duration = expected_stream_duration(playlist);

                // 统一连续性检查：处理同部分内部空洞（如直播/点播广告过滤）、
                // 整个部分被移除后的跨部分空洞，以及已标记 force_separate 的部分
                let mut effective_parts: Vec<(usize, MediaPart)> = Vec::new();
                let mut continuity_gap = false;
                let mut previous_timeline: Option<(Option<usize>, usize)> = None;
                for (source_part_idx, part) in playlist.media_parts.iter().enumerate() {
                    if part.media_segments.is_empty() {
                        continue;
                    }
                    let mut runs: Vec<Vec<MediaSegment>> = Vec::new();
                    let mut current_run: Vec<MediaSegment> = Vec::new();
                    let mut last_index: Option<usize> = None;
                    for segment in &part.media_segments {
                        let forced_break = !current_run.is_empty()
                            && part.split_before_segment_indices.contains(&segment.index);
                        let index_gap = last_index
                            .map(|prev| segment.index != prev + 1)
                            .unwrap_or(false);
                        if !current_run.is_empty() && (forced_break || index_gap) {
                            runs.push(std::mem::take(&mut current_run));
                        }
                        current_run.push(segment.clone());
                        last_index = Some(segment.index);
                    }
                    if !current_run.is_empty() {
                        runs.push(current_run);
                    }
                    let split_inside_part = runs.len() > 1;
                    if split_inside_part {
                        continuity_gap = true;
                    }
                    for run in runs {
                        let first_index = run.first().map(|s| s.index).unwrap_or(0);
                        let last = run.last().map(|s| s.index).unwrap_or(first_index);
                        let mut sub_part = MediaPart::new();
                        sub_part.media_init = part.media_init.clone();
                        sub_part.period_index = part.period_index;
                        sub_part.period_start = part.period_start;
                        sub_part.period_duration = part.period_duration;
                        sub_part.force_separate = part.force_separate || split_inside_part;
                        sub_part.media_segments = run;
                        if let Some((prev_period, prev_last)) = previous_timeline {
                            if prev_period == sub_part.period_index && first_index != prev_last + 1
                            {
                                continuity_gap = true;
                            }
                        }
                        previous_timeline = Some((sub_part.period_index, last));
                        effective_parts.push((source_part_idx, sub_part));
                    }
                }

                let mut unique_inits: Vec<String> = Vec::new();
                let mut init_flags: Vec<bool> = Vec::with_capacity(effective_parts.len());
                for (_, part) in &effective_parts {
                    let effective_init = part.media_init.as_ref();
                    init_flags.push(effective_init.is_some());
                    if let Some(init) = effective_init {
                        let ident = init_identity(init);
                        if !unique_inits.contains(&ident) {
                            unique_inits.push(ident);
                        }
                    }
                }

                if init_flags.iter().any(|v| *v) && init_flags.iter().any(|v| !*v) {
                    cleanup_pending_placeholders(&output_paths, idx).await;
                    return Err(anyhow!(
                        "流 {} 的部分分片缺少初始化段，无法安全合并为单个文件",
                        idx + 1
                    ));
                }

                let distinct_periods: usize = effective_parts
                    .iter()
                    .filter_map(|(_, p)| p.period_index)
                    .collect::<HashSet<_>>()
                    .len();
                let has_inits = !unique_inits.is_empty();
                let has_forced_split = effective_parts.iter().any(|(_, p)| p.force_separate);
                let needs_part_rebuild = unique_inits.len() > 1
                    || distinct_periods > 1
                    || has_forced_split
                    || continuity_gap;

                if needs_part_rebuild {
                    // 先把每个连续部分组装为独立的可播放文件，再用 concat demuxer 无损拼接
                    let ext = output_paths[idx]
                        .extension()
                        .and_then(|e| e.to_str())
                        .unwrap_or("mp4")
                        .to_string();
                    let binary_merger =
                        StreamMerger::new(self.args.ffmpeg_binary_path.clone(), false, true);
                    let mut standalone_parts = Vec::new();
                    for (part_pos, (source_part_idx, part)) in effective_parts.iter().enumerate() {
                        let part_dir = stream_dir.join(format!("part_{}", source_part_idx));
                        let mut inputs = Vec::new();
                        if has_inits {
                            let init_path = part_dir.join("init.mp4");
                            if !init_path.exists() {
                                cleanup_pending_placeholders(&output_paths, idx).await;
                                return Err(anyhow!(
                                    "流 {} 部分 {} 的初始化段文件不存在: {}",
                                    idx + 1,
                                    source_part_idx,
                                    init_path.display()
                                ));
                            }
                            inputs.push(init_path);
                        }
                        for segment in &part.media_segments {
                            let segment_path =
                                part_dir.join(format!("segment_{:05}.ts", segment.index));
                            if segment_path.exists() {
                                inputs.push(segment_path);
                                media_file_count += 1;
                            } else {
                                warn!("分片文件不存在: {}", segment_path.display());
                            }
                        }
                        if inputs.is_empty() {
                            continue;
                        }
                        let standalone_path =
                            stream_dir.join(format!("merged_input_{}.{}", part_pos, ext));
                        if inputs.len() == 1 && !has_inits {
                            standalone_parts.push(inputs.remove(0));
                            continue;
                        }
                        if let Err(e) = binary_merger.merge_ts(&inputs, &standalone_path).await {
                            cleanup_pending_placeholders(&output_paths, idx).await;
                            return Err(anyhow!(
                                "流 {} 部分 {} 媒体组装失败: {}",
                                idx + 1,
                                source_part_idx,
                                e
                            ));
                        }
                        standalone_parts.push(standalone_path);
                    }
                    if standalone_parts.is_empty() {
                        cleanup_pending_placeholders(&output_paths, idx).await;
                        return Err(anyhow!("流 {} 没有可合并的媒体分片", idx + 1));
                    }

                    // 跨 Period / 多初始化段拼接必须通过 ffprobe 校验，缺少 ffprobe 时拒绝拼接
                    let probe_merger =
                        StreamMerger::new(self.args.ffmpeg_binary_path.clone(), false, false);
                    let mut probes: Vec<crate::merger::MediaProbeInfo> = Vec::new();
                    for part_file in &standalone_parts {
                        match probe_merger.probe_media_info(part_file).await {
                            Ok(Some(info)) => probes.push(info),
                            Ok(None) => {
                                cleanup_pending_placeholders(&output_paths, idx).await;
                                return Err(anyhow!(
                                    "缺少ffprobe，无法验证多 Period/多初始化段(EXT-X-MAP)拼接的兼容性"
                                ));
                            }
                            Err(e) => {
                                cleanup_pending_placeholders(&output_paths, idx).await;
                                return Err(anyhow!(
                                    "多 Period/多初始化段(EXT-X-MAP)兼容性校验失败: {}",
                                    e
                                ));
                            }
                        }
                    }
                    let original_first = probes[0].clone();
                    let stream_maps = match plan_part_track_mappings(
                        &probes,
                        "多 Period/多初始化段(EXT-X-MAP)",
                    ) {
                        Ok(maps) => maps,
                        Err(e) => {
                            cleanup_pending_placeholders(&output_paths, idx).await;
                            return Err(anyhow!(
                                "多 Period/多初始化段(EXT-X-MAP)各部分不兼容，无法安全拼接为单个文件: {}",
                                e
                            ));
                        }
                    };

                    let target_timescale = original_first.video_timescale();
                    // 无论 time_base 是否一致，都无损重新封装每个部分：
                    // 统一轨道排列顺序、起始时间戳归零、统一视频 timescale
                    let mut normalized_parts = Vec::new();
                    let mut normalized_probe: Option<crate::merger::MediaProbeInfo> = None;
                    let mut assembled_parts_duration = 0.0;
                    for (i, part_file) in standalone_parts.iter().enumerate() {
                        let normalized = stream_dir.join(format!("normalized_part_{}.{}", i, ext));
                        if let Err(e) = probe_merger
                            .normalize_media_part_with_map(
                                part_file,
                                &normalized,
                                target_timescale,
                                Some(&stream_maps[i]),
                            )
                            .await
                        {
                            cleanup_pending_placeholders(&output_paths, idx).await;
                            return Err(anyhow!(
                                "规范化媒体部分失败（无法统一时间基/起始时间轴）: {}",
                                e
                            ));
                        }
                        let info = match probe_merger.probe_media_info(&normalized).await {
                            Ok(Some(info)) => info,
                            Ok(None) => {
                                cleanup_pending_placeholders(&output_paths, idx).await;
                                return Err(anyhow!("缺少ffprobe，无法验证规范化后的媒体部分"));
                            }
                            Err(e) => {
                                cleanup_pending_placeholders(&output_paths, idx).await;
                                return Err(anyhow!("规范化后ffprobe校验失败: {}", e));
                            }
                        };
                        if !original_first.content_matches(&info) {
                            cleanup_pending_placeholders(&output_paths, idx).await;
                            return Err(anyhow!("规范化后媒体轨道参数发生变化，拒绝合并"));
                        }
                        if let Some(ref expected) = normalized_probe {
                            if !expected.content_matches(&info) || !expected.time_bases_match(&info)
                            {
                                cleanup_pending_placeholders(&output_paths, idx).await;
                                return Err(anyhow!(
                                    "各部分 time_base 不一致且无法无损统一，拒绝合并以免时间轴错误"
                                ));
                            }
                        } else {
                            normalized_probe = Some(info);
                        }
                        // 累加规范化后各部分的实际有效时长
                        match probe_merger.probe_duration(&normalized).await {
                            Ok(Some(duration)) => {
                                assembled_parts_duration += duration;
                            }
                            Ok(None) => {
                                cleanup_pending_placeholders(&output_paths, idx).await;
                                return Err(anyhow!("缺少ffprobe，无法读取规范化部分的时长"));
                            }
                            Err(e) => {
                                cleanup_pending_placeholders(&output_paths, idx).await;
                                return Err(anyhow!("读取规范化部分时长失败: {}", e));
                            }
                        }
                        normalized_parts.push(normalized);
                    }
                    if expected_duration <= 0.0 {
                        // 清单分片时长缺失（如 SegmentBase 完整文件）时使用实际部分时长
                        expected_duration = assembled_parts_duration;
                    }
                    standalone_parts = normalized_parts;
                    multi_init_parts = Some(standalone_parts);
                } else {
                    // 所有分片共用同一个初始化段时只需写入一次
                    if unique_inits.len() == 1 {
                        let first_part_idx =
                            effective_parts.first().map(|(idx, _)| *idx).unwrap_or(0);
                        let init_path = stream_dir
                            .join(format!("part_{}", first_part_idx))
                            .join("init.mp4");
                        if init_path.exists() {
                            single_init_stream = true;
                            segment_files.push(init_path);
                        } else {
                            cleanup_pending_placeholders(&output_paths, idx).await;
                            return Err(anyhow!(
                                "流 {} 的初始化段文件不存在: {}",
                                idx + 1,
                                init_path.display()
                            ));
                        }
                    }

                    // 按分片顺序收集文件
                    for (source_part_idx, part) in &effective_parts {
                        for segment in &part.media_segments {
                            let segment_path = stream_dir
                                .join(format!("part_{}", source_part_idx))
                                .join(format!("segment_{:05}.ts", segment.index));
                            if segment_path.exists() {
                                segment_files.push(segment_path);
                                media_file_count += 1;
                            } else {
                                warn!("分片文件不存在: {}", segment_path.display());
                            }
                        }
                    }
                }
            }

            if media_file_count == 0 {
                cleanup_pending_placeholders(&output_paths, idx).await;
                return Err(anyhow!("流 {} 没有可合并的媒体分片", idx + 1));
            }

            let independent_mp4_containers = if !self.args.binary_merge && !single_init_stream {
                files_are_independent_mp4_containers(&segment_files).await
            } else {
                false
            };

            let output_path = output_paths[idx].clone();

            info!("合并流 {} -> {}", idx + 1, output_path.display());

            if let Some(parts) = multi_init_parts {
                info!(
                    "检测到多 Period/多初始化段，先分别组装 {} 个部分文件再拼接",
                    parts.len()
                );
                let concat_merger =
                    StreamMerger::new(self.args.ffmpeg_binary_path.clone(), true, false);
                if let Err(e) = concat_merger.merge_ts(&parts, &output_path).await {
                    cleanup_pending_placeholders(&output_paths, idx).await;
                    return Err(anyhow!(
                        "多 Period/多初始化段(EXT-X-MAP)合并失败（轨道或初始化段可能不兼容）: {}",
                        e
                    ));
                }
                // 合并后校验输出实际时长，防止时间轴异常仍报告成功
                if expected_duration > 0.0 {
                    let probe_merger =
                        StreamMerger::new(self.args.ffmpeg_binary_path.clone(), false, false);
                    match probe_merger.probe_duration(&output_path).await {
                        Ok(Some(actual)) => {
                            let tolerance = (expected_duration * 0.15).max(0.5);
                            if (actual - expected_duration).abs() > tolerance {
                                cleanup_pending_placeholders(&output_paths, idx).await;
                                return Err(anyhow!(
                                    "合并输出时长异常: 预期 {:.3} 秒，实际 {:.3} 秒，已拒绝该输出",
                                    expected_duration,
                                    actual
                                ));
                            }
                        }
                        Ok(None) => {
                            cleanup_pending_placeholders(&output_paths, idx).await;
                            return Err(anyhow!("缺少ffprobe，无法验证合并输出时长"));
                        }
                        Err(e) => {
                            cleanup_pending_placeholders(&output_paths, idx).await;
                            return Err(anyhow!("合并输出时长校验失败: {}", e));
                        }
                    }
                }
                continue;
            }

            let merge_result: Result<()> = async {
                // 多个独立完整 MP4/M4A 容器需要先探测轨道兼容性并统一时间基，
                // 再使用 concat demuxer 拼接，最后校验实际输出时长
                if !self.args.binary_merge && independent_mp4_containers {
                    let probe_merger =
                        StreamMerger::new(self.args.ffmpeg_binary_path.clone(), false, false);
                    let mut probes = Vec::with_capacity(segment_files.len());
                    for part_file in &segment_files {
                        match probe_merger.probe_media_info(part_file).await {
                            Ok(Some(info)) => probes.push(info),
                            Ok(None) => {
                                return Err(anyhow!(
                                    "缺少ffprobe，无法验证完整 MP4/M4A 分片拼接的兼容性"
                                ));
                            }
                            Err(e) => {
                                return Err(anyhow!(
                                    "完整 MP4/M4A 分片兼容性校验失败: {}",
                                    e
                                ));
                            }
                        }
                    }
                    let original_first = probes[0].clone();
                    let stream_maps =
                        plan_part_track_mappings(&probes, "完整 MP4/M4A 分片")?;

                    let ext = output_path
                        .extension()
                        .and_then(|e| e.to_str())
                        .unwrap_or("mp4")
                        .to_string();
                    let target_timescale = original_first.video_timescale();
                    let mut normalized_parts = Vec::with_capacity(segment_files.len());
                    let mut normalized_probe: Option<crate::merger::MediaProbeInfo> = None;
                    let mut assembled_duration = 0.0f64;
                    for (i, part_file) in segment_files.iter().enumerate() {
                        let normalized =
                            stream_dir.join(format!("normalized_part_{}.{}", i, ext));
                        if let Err(e) = probe_merger
                            .normalize_media_part_with_map(
                                part_file,
                                &normalized,
                                target_timescale,
                                Some(&stream_maps[i]),
                            )
                            .await
                        {
                            return Err(anyhow!(
                                "规范化完整 MP4/M4A 分片失败（无法统一时间基/起始时间轴）: {}",
                                e
                            ));
                        }
                        let info = match probe_merger.probe_media_info(&normalized).await {
                            Ok(Some(info)) => info,
                            Ok(None) => {
                                return Err(anyhow!("缺少ffprobe，无法验证规范化后的媒体分片"));
                            }
                            Err(e) => {
                                return Err(anyhow!("规范化后ffprobe校验失败: {}", e));
                            }
                        };
                        if !original_first.content_matches(&info) {
                            return Err(anyhow!("规范化后媒体轨道参数发生变化，拒绝合并"));
                        }
                        if let Some(ref expected) = normalized_probe {
                            if !expected.content_matches(&info) || !expected.time_bases_match(&info)
                            {
                                return Err(anyhow!(
                                    "完整 MP4/M4A 分片 time_base 不一致且无法无损统一，拒绝合并以免时间轴错误"
                                ));
                            }
                        } else {
                            normalized_probe = Some(info);
                        }
                        match probe_merger.probe_duration(&normalized).await {
                            Ok(Some(duration)) => assembled_duration += duration,
                            Ok(None) => {
                                return Err(anyhow!("缺少ffprobe，无法读取规范化分片时长"));
                            }
                            Err(e) => {
                                return Err(anyhow!("读取规范化分片时长失败: {}", e));
                            }
                        }
                        normalized_parts.push(normalized);
                    }
                    let effective_expected = if expected_duration > 0.0 {
                        expected_duration
                    } else {
                        assembled_duration
                    };

                    let demuxer_merger =
                        StreamMerger::new(self.args.ffmpeg_binary_path.clone(), true, false);
                    demuxer_merger
                        .merge_ts(&normalized_parts, &output_path)
                        .await?;
                    if effective_expected > 0.0 {
                        match probe_merger.probe_duration(&output_path).await {
                            Ok(Some(actual)) => {
                                let tolerance = (effective_expected * 0.15).max(0.5);
                                if (actual - effective_expected).abs() > tolerance {
                                    return Err(anyhow!(
                                        "完整 MP4/M4A 分片合并输出时长异常: 预期 {:.3} 秒，实际 {:.3} 秒，已拒绝该输出",
                                        effective_expected,
                                        actual
                                    ));
                                }
                            }
                            Ok(None) => {
                                return Err(anyhow!(
                                    "缺少ffprobe，无法验证完整 MP4/M4A 分片合并输出时长"
                                ));
                            }
                            Err(e) => {
                                return Err(anyhow!(
                                    "完整 MP4/M4A 分片合并输出时长校验失败: {}",
                                    e
                                ));
                            }
                        }
                    }
                    return Ok(());
                }
                if !self.args.binary_merge && single_init_stream {
                    // 单初始化段 fMP4 强制走顺序重封装：先字节组装，再由 FFmpeg
                    // 无损重封装并重置时间戳；显式 demuxer/protocol 也不使用
                    // 无法处理 init+moof 分离输入的路径
                    return merger
                        .merge_sequential_remux(&segment_files, &output_path)
                        .await;
                }
                if use_smart_default {
                    // 连续 TS：字节顺序拼接后交给 FFmpeg 重封装
                    return merger
                        .merge_sequential_remux(&segment_files, &output_path)
                        .await;
                }
                if let Err(e) = merger.merge_ts(&segment_files, &output_path).await {
                    if self.args.binary_merge {
                        return Err(e);
                    }
                    warn!("FFmpeg合并失败: {}, 回退到二进制合并", e);
                    let binary_merger =
                        StreamMerger::new(self.args.ffmpeg_binary_path.clone(), false, true);
                    binary_merger.merge_ts(&segment_files, &output_path).await?;
                }
                Ok(())
            }
            .await;

            if let Err(e) = merge_result {
                // 仅清理当前及后续尚未完成的占位/半成品，保留之前已成功合并的流
                cleanup_pending_placeholders(&output_paths, idx).await;
                return Err(e);
            }
        }

        // 根据最终保留的视频时间区间统一重算音频裁剪计划，
        // 按音频轨的 Period 覆盖范围汇总相关视频流，避免多 Period 分辨率变化时
        // 第一条视频流截断其他 Period 的音频
        for idx in 0..self.streams.len() {
            if self.streams[idx].media_type != Some(MediaType::Audio) {
                continue;
            }
            let audio_periods = stream_period_coverage(&self.streams[idx]);
            let video_keep_intervals =
                compute_video_keep_intervals(&self.streams, audio_periods.as_deref());
            let plan = compute_audio_trim_plan_for_video(&self.streams[idx], &video_keep_intervals);
            self.streams[idx].audio_trim_ranges = plan;
        }

        // 独立音频轨若跨越视频选择/广告过滤边界，按保留媒体区间裁剪并拼接
        for (idx, stream) in self.streams.iter().enumerate() {
            if stream.media_type != Some(MediaType::Audio) {
                continue;
            }
            let Some(ranges) = stream.audio_trim_ranges.as_deref() else {
                continue;
            };
            if ranges.is_empty() {
                continue;
            }
            let output_path = &output_paths[idx];
            if !output_path.exists() {
                continue;
            }
            info!(
                "裁剪音频流 {} 为 {} 个保留区间: {}",
                idx + 1,
                ranges.len(),
                output_path.display()
            );
            if let Err(e) = merger.trim_audio_in_place(output_path, ranges).await {
                cleanup_pending_placeholders(&output_paths, idx).await;
                return Err(anyhow!("流 {} 音频范围裁剪失败: {}", idx + 1, e));
            }
        }

        // 混流音视频（如果有多个流需要混流）
        if self.args.mux_after_done && self.streams.len() > 1 {
            self.mux_streams(&merger, &output_paths, &mut reserved_paths)
                .await?;
        }

        info!("合并完成！");
        Ok(())
    }

    /// 准备待混入的字幕输入，必要时修复时间轴并生成修正后的临时文件
    #[allow(clippy::too_many_arguments)]
    async fn prepare_mux_subtitle_inputs(
        &self,
        output_paths: &[PathBuf],
        video_file: &Path,
        video_index: usize,
        merger: &crate::merger::StreamMerger,
        subtitle_indices: &[usize],
        subtitle_coverage: &[Option<Vec<usize>>],
        video_coverage: Option<&Vec<usize>>,
        used_subtitles: &mut HashSet<usize>,
    ) -> (
        Vec<crate::merger::SubtitleMuxInput>,
        Vec<PathBuf>,
        Vec<PathBuf>,
    ) {
        let mut subtitle_inputs = Vec::new();
        let mut matched_subtitle_files = Vec::new();
        let mut repaired_temp_files = Vec::new();
        if !self.args.auto_subtitle_fix || subtitle_indices.is_empty() {
            return (subtitle_inputs, matched_subtitle_files, repaired_temp_files);
        }

        let origin = probe_media_start_time(&self.args, video_file)
            .await
            .unwrap_or(0.0);
        let duration = merger
            .probe_duration(video_file)
            .await
            .ok()
            .flatten()
            .unwrap_or(0.0);

        for (spos, &si) in subtitle_indices.iter().enumerate() {
            if used_subtitles.contains(&si) {
                continue;
            }
            let coverage_matches = video_coverage.is_none()
                || subtitle_coverage[spos].is_none()
                || video_coverage == subtitle_coverage[spos].as_ref();
            if !coverage_matches {
                continue;
            }
            let sub_file = output_paths
                .get(si)
                .cloned()
                .unwrap_or_else(|| self.stream_output_path(&self.streams[si], si));
            if !sub_file.exists() {
                warn!("字幕输入文件不存在，跳过混流: {}", sub_file.display());
                continue;
            }
            let mut input_path = sub_file.clone();
            let sub_ext = sub_file
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if matches!(sub_ext.as_str(), "srt" | "vtt") && duration > 0.0 {
                if let Ok(text) = tokio::fs::read_to_string(&sub_file).await {
                    let repaired = crate::subtitle::timeline::repair(&text, origin, duration, None);
                    if repaired.unresolved {
                        warn!("字幕时间轴无法确定，将按原时间混流: {}", sub_file.display());
                    } else if repaired.changed {
                        let temp_path = self
                            .temp_dir
                            .join(format!("sub_mux_fix_{}_{}.{}", video_index, si, sub_ext));
                        if tokio::fs::write(&temp_path, &repaired.text).await.is_ok() {
                            info!(
                                "混流前修正字幕时间轴偏移 {:.6} 秒: {}",
                                repaired.offset,
                                sub_file.display()
                            );
                            input_path = temp_path.clone();
                            repaired_temp_files.push(temp_path);
                        }
                    }
                }
            }
            used_subtitles.insert(si);
            matched_subtitle_files.push(sub_file);
            subtitle_inputs.push(crate::merger::SubtitleMuxInput {
                path: input_path,
                language: self.streams[si].language.clone(),
                name: self.streams[si].name.clone(),
            });
        }
        (subtitle_inputs, matched_subtitle_files, repaired_temp_files)
    }

    /// 混流音视频及字幕：按 Period 覆盖范围匹配轨道，无法对应时保留独立文件
    async fn mux_streams(
        &self,
        merger: &crate::merger::StreamMerger,
        output_paths: &[PathBuf],
        reserved_paths: &mut HashSet<PathBuf>,
    ) -> Result<()> {
        let mux_options = self.args.parse_mux_options();
        let ext = match mux_options.format {
            ContainerFormat::Mkv => "mkv".to_string(),
            ContainerFormat::Mp4 => "mp4".to_string(),
        };
        let skip_sub = mux_options.skip_sub;

        let video_indices: Vec<usize> = self
            .streams
            .iter()
            .enumerate()
            .filter(|(_, s)| s.media_type == Some(MediaType::Video))
            .map(|(i, _)| i)
            .collect();
        if video_indices.is_empty() {
            return Ok(());
        }
        let audio_indices: Vec<usize> = self
            .streams
            .iter()
            .enumerate()
            .filter(|(_, s)| s.media_type == Some(MediaType::Audio))
            .map(|(i, _)| i)
            .collect();
        let subtitle_indices: Vec<usize> = if skip_sub {
            Vec::new()
        } else {
            self.streams
                .iter()
                .enumerate()
                .filter(|(_, s)| s.media_type == Some(MediaType::Subtitles))
                .map(|(i, _)| i)
                .collect()
        };

        let video_coverage: Vec<Option<Vec<usize>>> = video_indices
            .iter()
            .map(|&i| stream_period_coverage(&self.streams[i]))
            .collect();
        let audio_coverage: Vec<Option<Vec<usize>>> = audio_indices
            .iter()
            .map(|&i| stream_period_coverage(&self.streams[i]))
            .collect();
        let subtitle_coverage: Vec<Option<Vec<usize>>> = subtitle_indices
            .iter()
            .map(|&i| stream_period_coverage(&self.streams[i]))
            .collect();

        // 视频文件已内嵌音频、没有独立音频轨时，仍将外挂字幕混入视频
        if audio_indices.is_empty() {
            if subtitle_indices.is_empty() {
                return Ok(());
            }
            let mut used_subtitles = HashSet::new();
            let mut muxed_any = false;
            for (vpos, &vi) in video_indices.iter().enumerate() {
                let video_file = output_paths
                    .get(vi)
                    .cloned()
                    .unwrap_or_else(|| self.stream_output_path(&self.streams[vi], vi));
                if !video_file.exists() {
                    warn!("混流视频输入文件不存在，跳过混流: {}", video_file.display());
                    continue;
                }
                let (subtitle_inputs, matched_subtitle_files, repaired_temp_files) = self
                    .prepare_mux_subtitle_inputs(
                        output_paths,
                        &video_file,
                        vi,
                        merger,
                        &subtitle_indices,
                        &subtitle_coverage,
                        video_coverage[vpos].as_ref(),
                        &mut used_subtitles,
                    )
                    .await;
                if subtitle_inputs.is_empty() {
                    warn!("视频流 {} 未找到可混入的外挂字幕，保留独立文件", vi + 1);
                    continue;
                }
                let output_file = reserve_unique_output_path(
                    &self.output_dir.join(format!("{}.{}", self.save_name, ext)),
                    reserved_paths,
                )?;
                info!(
                    "混流视频(含内嵌音频)及 {} 条字幕: {} -> {}",
                    subtitle_inputs.len(),
                    video_file.display(),
                    output_file.display()
                );
                if let Err(e) = merger
                    .mux_video_with_subtitles(&video_file, &subtitle_inputs, &output_file)
                    .await
                {
                    for temp in repaired_temp_files {
                        tokio::fs::remove_file(temp).await.ok();
                    }
                    let _ = tokio::fs::remove_file(&output_file).await;
                    return Err(e);
                }
                for temp in repaired_temp_files {
                    tokio::fs::remove_file(temp).await.ok();
                }
                tokio::fs::remove_file(&video_file).await.ok();
                for sub_file in matched_subtitle_files {
                    tokio::fs::remove_file(&sub_file).await.ok();
                }
                muxed_any = true;
            }
            if !muxed_any {
                warn!("没有可混流的内嵌音频视频与外挂字幕组合，保留独立文件");
            }
            return Ok(());
        }

        let mut used_audio = HashSet::new();
        let mut pairs: Vec<(usize, usize, usize)> = Vec::new();
        for (vpos, &vi) in video_indices.iter().enumerate() {
            if let Some((_, &ai)) = audio_indices.iter().enumerate().find(|(apos, &ai)| {
                !used_audio.contains(&ai)
                    && (video_coverage[vpos].is_none()
                        || audio_coverage[*apos].is_none()
                        || video_coverage[vpos] == audio_coverage[*apos])
                    && streams_durations_compatible(&self.streams[vi], &self.streams[ai])
            }) {
                used_audio.insert(ai);
                pairs.push((vpos, vi, ai));
            }
        }

        if pairs.is_empty() {
            warn!(
                "没有 Period 覆盖范围匹配的音视频轨道，保留独立文件不进行混流（视频 {} 个，音频 {} 个）",
                video_indices.len(),
                audio_indices.len()
            );
            return Ok(());
        }

        let matched_videos: HashSet<usize> = pairs.iter().map(|(_, vi, _)| *vi).collect();
        let matched_audios: HashSet<usize> = pairs.iter().map(|(_, _, ai)| *ai).collect();
        if matched_videos.len() < video_indices.len() || matched_audios.len() < audio_indices.len()
        {
            warn!("部分音视频轨道 Period 覆盖范围无法对应，未匹配轨道将保留为独立文件");
        }

        let mut used_subtitles = HashSet::new();
        for (vpos, vi, ai) in pairs {
            let video_file = output_paths
                .get(vi)
                .cloned()
                .unwrap_or_else(|| self.stream_output_path(&self.streams[vi], vi));
            let audio_file = output_paths
                .get(ai)
                .cloned()
                .unwrap_or_else(|| self.stream_output_path(&self.streams[ai], ai));
            let output_file = reserve_unique_output_path(
                &self.output_dir.join(format!("{}.{}", self.save_name, ext)),
                reserved_paths,
            )?;

            if video_file.exists() && audio_file.exists() {
                let (subtitle_inputs, matched_subtitle_files, repaired_temp_files) = self
                    .prepare_mux_subtitle_inputs(
                        output_paths,
                        &video_file,
                        vi,
                        merger,
                        &subtitle_indices,
                        &subtitle_coverage,
                        video_coverage[vpos].as_ref(),
                        &mut used_subtitles,
                    )
                    .await;

                if subtitle_inputs.is_empty() {
                    info!(
                        "混流音视频: {} + {} -> {}",
                        video_file.display(),
                        audio_file.display(),
                        output_file.display()
                    );
                } else {
                    info!(
                        "混流音视频及 {} 条字幕: {} + {} -> {}",
                        subtitle_inputs.len(),
                        video_file.display(),
                        audio_file.display(),
                        output_file.display()
                    );
                }
                if let Err(e) = merger
                    .mux_av_with_subtitles(&video_file, &audio_file, &subtitle_inputs, &output_file)
                    .await
                {
                    for temp in repaired_temp_files {
                        tokio::fs::remove_file(temp).await.ok();
                    }
                    // 混流失败：删除空的最终输出占位文件，保留已成功下载/合并的音视频文件
                    let _ = tokio::fs::remove_file(&output_file).await;
                    return Err(e);
                }

                for temp in repaired_temp_files {
                    tokio::fs::remove_file(temp).await.ok();
                }
                // 混流成功后删除分离的音视频及已混入的字幕文件
                tokio::fs::remove_file(&video_file).await.ok();
                tokio::fs::remove_file(&audio_file).await.ok();
                for sub_file in matched_subtitle_files {
                    tokio::fs::remove_file(&sub_file).await.ok();
                }
            } else {
                warn!("混流输入文件不存在，跳过混流");
                let _ = tokio::fs::remove_file(&output_file).await;
            }
        }

        Ok(())
    }

    /// 仅当临时目录为空时清理它（用于 --skip-download 等提前返回场景）
    async fn cleanup_temp_if_empty(&self) {
        let temp_empty = match tokio::fs::read_dir(&self.temp_dir).await {
            Ok(mut entries) => matches!(entries.next_entry().await, Ok(None)),
            Err(_) => true,
        };
        if !temp_empty {
            return;
        }
        let _ = tokio::fs::remove_dir(&self.temp_dir).await;
        if let Some(parent) = self.temp_dir.parent() {
            if parent.file_name().map(|n| n == "m3u8dl").unwrap_or(false) {
                if let Ok(mut entries) = tokio::fs::read_dir(parent).await {
                    if matches!(entries.next_entry().await, Ok(None)) {
                        let _ = tokio::fs::remove_dir(parent).await;
                    }
                }
            }
        }
    }

    /// 清理临时文件
    async fn cleanup(&self) -> Result<()> {
        info!("清理临时文件...");

        if self.temp_dir.exists() {
            tokio::fs::remove_dir_all(&self.temp_dir)
                .await
                .map_err(|e| anyhow!("清理临时目录失败: {}", e))?;
        }

        // 尝试清理父临时目录（如果为空）
        if let Some(parent) = self.temp_dir.parent() {
            if parent.file_name().map(|n| n == "m3u8dl").unwrap_or(false) {
                // 如果父目录是 m3u8dl 且为空，也删除它
                if let Ok(mut entries) = tokio::fs::read_dir(parent).await {
                    if matches!(entries.next_entry().await, Ok(None)) {
                        tokio::fs::remove_dir(parent).await.ok();
                    }
                }
            }
        }

        Ok(())
    }

    /// 输出扩展名（按媒体类型规范化）
    fn stream_extension(&self, stream: &StreamSpec) -> String {
        let raw = stream
            .extension
            .as_deref()
            .unwrap_or("")
            .to_ascii_lowercase();
        let has_media_init = stream
            .playlist
            .as_ref()
            .map(|playlist| {
                playlist.media_init.is_some()
                    || playlist
                        .media_parts
                        .iter()
                        .any(|part| part.media_init.is_some())
            })
            .unwrap_or(false);
        match stream.media_type {
            Some(MediaType::Audio) => match raw.as_str() {
                "mp4" | "m4s" | "m4a" => "m4a".to_string(),
                "ts" | "m2ts" => "ts".to_string(),
                // 空扩展名交由初始化段判断，避免把无扩展名 fMP4 误判为 TS
                "" => {
                    if has_media_init {
                        "m4a".to_string()
                    } else {
                        "ts".to_string()
                    }
                }
                "ac3" => "ac3".to_string(),
                "ec3" | "eac3" => "eac3".to_string(),
                "aac" | "mp3" | "ogg" | "oga" | "opus" | "flac" | "wav" | "webm" | "mkv"
                | "mka" | "mov" | "3gp" => raw,
                // 非标准伪装扩展名（如 .css/.jpg）按实际常见 HLS 容器回退
                _ if has_media_init => "m4a".to_string(),
                _ => "ts".to_string(),
            },
            Some(MediaType::Subtitles) => {
                if self.args.auto_subtitle_fix {
                    match self.args.sub_format {
                        SubtitleFormat::Srt => "srt".to_string(),
                        SubtitleFormat::Vtt => "vtt".to_string(),
                    }
                } else {
                    match raw.as_str() {
                        "srt" => "srt".to_string(),
                        "ttml" | "xml" => raw,
                        "mp4" | "m4s" => "mp4".to_string(),
                        _ => "vtt".to_string(),
                    }
                }
            }
            _ => match raw.as_str() {
                "mp4" | "m4s" | "m4a" | "m4v" => "mp4".to_string(),
                "ts" | "m2ts" => "ts".to_string(),
                // 空扩展名交由初始化段判断，避免把无扩展名 fMP4 误判为 TS
                "" => {
                    if has_media_init {
                        "mp4".to_string()
                    } else {
                        "ts".to_string()
                    }
                }
                "ac3" => "ac3".to_string(),
                "ec3" | "eac3" => "eac3".to_string(),
                "mkv" | "webm" | "flv" | "mov" | "avi" | "3gp" | "aac" | "mp3" | "ogg" | "oga"
                | "opus" | "flac" | "wav" | "mka" => raw,
                // 非标准伪装扩展名（如 .css/.jpg）按实际常见 HLS 容器回退
                _ if has_media_init => "mp4".to_string(),
                _ => "ts".to_string(),
            },
        }
    }

    /// 流的最终输出路径
    fn stream_output_path(&self, stream: &StreamSpec, idx: usize) -> PathBuf {
        let ext = self.stream_extension(stream);
        let name = self.get_stream_filename(stream, idx);
        let suffix = format!(".{}", ext.to_ascii_lowercase());
        let filename = if name.to_ascii_lowercase().ends_with(&suffix) {
            name
        } else {
            format!("{}.{}", name, ext)
        };
        self.output_dir.join(filename)
    }

    /// 获取流的文件名（临时目录名/默认输出基础名）
    fn get_stream_filename(&self, stream: &StreamSpec, idx: usize) -> String {
        // 如果有保存模式，使用模板
        if let Some(ref pattern) = self.args.save_pattern {
            let ext = self.stream_extension(stream);
            return self.apply_save_pattern(pattern, stream, &self.save_name, &ext);
        }

        // 单流直接使用 SaveName，多流附加序号
        if self.streams.len() <= 1 {
            self.save_name.clone()
        } else {
            format!("{}_{}", self.save_name, idx)
        }
    }

    /// 临时目录名：始终带流编号，且不直接受用户自定义输出模板重名影响
    fn get_stream_temp_name(&self, stream: &StreamSpec, idx: usize) -> String {
        let base = self.get_stream_filename(stream, idx);
        format!("{:04}_{}", idx, sanitize_filename_component(&base))
    }

    /// 应用保存模式
    fn apply_save_pattern(
        &self,
        pattern: &str,
        stream: &StreamSpec,
        save_name: &str,
        ext: &str,
    ) -> String {
        let mut result = pattern.to_string();

        // 替换变量
        result = result.replace("<SaveName>", save_name);
        result = result.replace("<Id>", stream.name.as_deref().unwrap_or(""));
        result = result.replace("<Codecs>", stream.codecs.as_deref().unwrap_or(""));
        result = result.replace("<Language>", stream.language.as_deref().unwrap_or(""));
        result = result.replace("<Resolution>", stream.resolution.as_deref().unwrap_or(""));
        result = result.replace(
            "<Bandwidth>",
            &stream.bandwidth.map(|b| b.to_string()).unwrap_or_default(),
        );
        result = result.replace(
            "<MediaType>",
            &stream.media_type.map(|t| t.to_string()).unwrap_or_default(),
        );
        result = result.replace("<Channels>", stream.channels.as_deref().unwrap_or(""));
        result = result.replace(
            "<FrameRate>",
            &stream.frame_rate.map(|f| f.to_string()).unwrap_or_default(),
        );
        result = result.replace("<VideoRange>", stream.video_range.as_deref().unwrap_or(""));
        result = result.replace("<GroupId>", stream.group_id.as_deref().unwrap_or(""));
        result = result.replace("<Ext>", ext);

        // 清理非法字符
        result = result.replace(['<', '>', ':', '"', '/', '\\', '|', '?', '*'], "_");
        if result.trim().is_empty() {
            save_name.to_string()
        } else {
            result
        }
    }
}

/// 清理从 start_idx 开始尚未完成的输出占位文件/半成品
async fn cleanup_pending_placeholders(output_paths: &[PathBuf], start_idx: usize) {
    for path in output_paths.iter().skip(start_idx) {
        let _ = tokio::fs::remove_file(path).await;
    }
}

/// 估算流的预期输出时长：优先使用过滤后保留的有效分片时长之和，
/// 仅当清单没有分片时长信息（如 SegmentBase 完整文件）时回退到声明的 Period 时长。
fn expected_stream_duration(playlist: &crate::entity::Playlist) -> f64 {
    let mut total = 0.0;
    let mut used_period_duration = HashSet::new();
    for part in &playlist.media_parts {
        let segment_duration: f64 = part.media_segments.iter().map(|s| s.duration).sum();
        if segment_duration > 0.0 {
            total += segment_duration;
            if let Some(period_idx) = part.period_index {
                used_period_duration.insert(period_idx);
            }
        } else if let Some(period_idx) = part.period_index {
            if used_period_duration.insert(period_idx) {
                total += part.period_duration.unwrap_or(0.0);
            }
        }
    }
    total
}

/// 混流前检查音视频轨道有效时长是否大致匹配
fn streams_durations_compatible(a: &StreamSpec, b: &StreamSpec) -> bool {
    let duration_of = |stream: &StreamSpec| -> f64 {
        if stream.media_type == Some(MediaType::Audio) {
            if let Some(ranges) = stream.audio_trim_ranges.as_ref().filter(|r| !r.is_empty()) {
                return ranges
                    .iter()
                    .map(|(start, end)| (end - start).max(0.0))
                    .sum();
            }
        }
        stream
            .playlist
            .as_ref()
            .map(expected_stream_duration)
            .unwrap_or(0.0)
    };
    let da = duration_of(a);
    let db = duration_of(b);
    if da <= 0.0 || db <= 0.0 {
        return true;
    }
    let tolerance = (da.max(db) * 0.05).max(0.25);
    (da - db).abs() <= tolerance
}

/// 获取流覆盖的 Period 索引列表（非 Period 流返回 None）
fn stream_period_coverage(stream: &StreamSpec) -> Option<Vec<usize>> {
    let playlist = stream.playlist.as_ref()?;
    let mut periods: Vec<usize> = playlist
        .media_parts
        .iter()
        .filter_map(|p| p.period_index)
        .collect();
    periods.sort_unstable();
    periods.dedup();
    if periods.is_empty() {
        None
    } else {
        Some(periods)
    }
}

/// 判断两个来自不同 Period 的流是否为可合并的同一轨道
fn streams_track_compatible(a: &StreamSpec, b: &StreamSpec) -> bool {
    if a.media_type != b.media_type {
        return false;
    }
    let opt_eq = |x: &Option<String>, y: &Option<String>| match (x, y) {
        (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
        _ => true,
    };
    if !opt_eq(&a.language, &b.language)
        || !opt_eq(&a.group_id, &b.group_id)
        || !opt_eq(&a.channels, &b.channels)
        || !opt_eq(&a.resolution, &b.resolution)
    {
        return false;
    }
    if let (Some(x), Some(y)) = (a.codecs.as_deref(), b.codecs.as_deref()) {
        if !x.eq_ignore_ascii_case(y) {
            return false;
        }
    }
    !(a.role.is_some() && b.role.is_some() && a.role != b.role)
}

/// 将按 Period 选出的同轨道流按顺序合并为一个流（Playlist.media_parts 依次追加）
fn combine_period_streams(selected: Vec<StreamSpec>) -> Vec<StreamSpec> {
    // 同时记录每条合并轨道已经包含的 Period 集合：
    // - 同一 Period 内的不同 Representation 是互斥备选码率，禁止互相追加
    // - 不同 Period 中兼容的轨道才按顺序合并
    let mut combined: Vec<(StreamSpec, HashSet<usize>)> = Vec::new();
    for stream in selected {
        let period = stream.period_index;
        let match_index = combined.iter().position(|(candidate, seen_periods)| {
            if !streams_track_compatible(candidate, &stream) {
                return false;
            }
            match period {
                Some(p) => !seen_periods.contains(&p),
                None => false,
            }
        });
        if let Some(index) = match_index {
            let (existing, seen_periods) = &mut combined[index];
            if let Some(p) = period {
                seen_periods.insert(p);
            }
            let new_parts = stream
                .playlist
                .as_ref()
                .map(|p| p.media_parts.clone())
                .unwrap_or_default();
            if let Some(existing_playlist) = existing.playlist.as_mut() {
                existing_playlist.media_parts.extend(new_parts);
            }
            existing.bandwidth = match (existing.bandwidth, stream.bandwidth) {
                (Some(x), Some(y)) => Some(x.max(y)),
                (None, y) => y,
                (x, None) => x,
            };
        } else {
            let mut seen_periods = HashSet::new();
            if let Some(p) = period {
                seen_periods.insert(p);
            }
            combined.push((stream, seen_periods));
        }
    }
    combined
        .into_iter()
        .map(|(mut stream, _)| {
            stream.period_index = None;
            stream
        })
        .collect()
}

fn init_identity(init: &MediaSegment) -> String {
    format!(
        "{}|{}|{}",
        init.url,
        init.start_range.map(|v| v.to_string()).unwrap_or_default(),
        init.expect_length
            .map(|v| v.to_string())
            .unwrap_or_default()
    )
}

/// 检查清单内所有 MediaPart 是否共享同一个初始化段（或都没有初始化段）。
/// 返回 Ok(Some(identity)) / Ok(None)；存在多个不同初始化段或部分部分缺失时返回错误说明。
fn playlist_single_init_identity(
    playlist: &crate::entity::Playlist,
) -> std::result::Result<Option<String>, String> {
    if playlist.media_parts.is_empty() {
        return Ok(playlist.media_init.as_ref().map(init_identity));
    }
    let mut unique: Vec<String> = Vec::new();
    let mut with_init = 0usize;
    let mut without_init = 0usize;
    for part in &playlist.media_parts {
        if part.media_segments.is_empty() {
            continue;
        }
        match part.media_init.as_ref() {
            Some(init) => {
                with_init += 1;
                let id = init_identity(init);
                if !unique.contains(&id) {
                    unique.push(id);
                }
            }
            None => without_init += 1,
        }
    }
    if with_init > 0 && without_init > 0 {
        return Err("部分分片缺少初始化段".to_string());
    }
    if unique.len() > 1 {
        return Err(format!("包含 {} 个不同的 EXT-X-MAP 初始化段", unique.len()));
    }
    Ok(unique.into_iter().next())
}

/// 观察一版直播清单中的原始媒体序列号，检测序列号空洞（丢片）。
/// 基于原始清单判断，因此主动广告过滤/自定义范围过滤不会误报。
fn observe_live_sequence_indices(
    stream_number: usize,
    raw_indices: &[usize],
    max_observed: &mut Option<usize>,
    gaps: &mut Vec<String>,
) -> bool {
    let mut unique = raw_indices.to_vec();
    unique.sort_unstable();
    unique.dedup();
    if unique.is_empty() {
        return false;
    }
    let mut found_gap = false;
    let mut check_from = match *max_observed {
        Some(max_idx) => max_idx + 1,
        None => unique[0],
    };
    for &idx in &unique {
        if idx < check_from {
            continue;
        }
        if idx > check_from {
            gaps.push(format!(
                "流 {} 缺失媒体序列号 {}",
                stream_number,
                format_missing_sequence_range(check_from, idx - 1)
            ));
            found_gap = true;
        }
        check_from = idx + 1;
    }
    if let Some(&last) = unique.last() {
        if max_observed.map(|m| last > m).unwrap_or(true) {
            *max_observed = Some(last);
        }
    }
    found_gap
}

fn format_missing_sequence_range(start: usize, end: usize) -> String {
    if start == end {
        start.to_string()
    } else {
        format!("{}-{}", start, end)
    }
}

/// 参与字幕时间轴映射的媒体保留区间（原始源时间 + 合并后输出起点）
#[derive(Debug, Clone, Copy)]
struct SubtitleMediaInterval {
    source_start: f64,
    source_end: f64,
    output_start: f64,
}

impl SubtitleMediaInterval {
    fn duration(&self) -> f64 {
        (self.source_end - self.source_start).max(0.0)
    }

    fn output_end(&self) -> f64 {
        self.output_start + self.duration()
    }
}

/// 从最终保留的媒体轨道计算字幕应跟随的源时间区间与输出时间轴。
/// 多 Period 下不同分辨率视频可能拆分为多条流，需要按字幕轨的 Period 覆盖范围
/// 汇总所有相关视频流（无视频时回退音频流）。
fn compute_subtitle_media_intervals(
    streams: &[StreamSpec],
    subtitle_periods: Option<&[usize]>,
) -> Option<Vec<SubtitleMediaInterval>> {
    let mut raw_intervals = Vec::new();
    for media_type in [MediaType::Video, MediaType::Audio] {
        for stream in streams.iter().filter(|s| s.media_type == Some(media_type)) {
            if let Some(subtitle_periods) = subtitle_periods {
                if let Some(stream_periods) = stream_period_coverage(stream) {
                    if !stream_periods
                        .iter()
                        .any(|period| subtitle_periods.contains(period))
                    {
                        continue;
                    }
                }
            }
            let Some(playlist) = stream.playlist.as_ref() else {
                continue;
            };
            let mut source_fallback = 0.0f64;
            for part in &playlist.media_parts {
                for seg in &part.media_segments {
                    if seg.duration <= 0.0 {
                        continue;
                    }
                    let source_start = seg.source_time.or(seg.hls_time).unwrap_or(source_fallback);
                    source_fallback = source_start + seg.duration;
                    raw_intervals.push((source_start, source_start + seg.duration));
                }
            }
        }
        if !raw_intervals.is_empty() {
            break;
        }
    }
    let merged = coalesce_trim_ranges(raw_intervals);
    if merged.is_empty() {
        return None;
    }
    let mut output_cursor = 0.0f64;
    let mut intervals = Vec::with_capacity(merged.len());
    for (source_start, source_end) in merged {
        intervals.push(SubtitleMediaInterval {
            source_start,
            source_end,
            output_start: output_cursor,
        });
        output_cursor += (source_end - source_start).max(0.0);
    }
    Some(intervals)
}

/// 为多个待拼接媒体部分规划显式轨道映射。
///
/// 以第一个部分（或分片）的轨道顺序为基准，优先使用完整轨道身份
/// （类型/编码参数/语言/handler_name/标题）做唯一匹配；辅助标签缺失或相同导致
/// 无法唯一区分时回退为位置顺序并输出警告，避免静默串轨。
fn plan_part_track_mappings(
    probes: &[crate::merger::MediaProbeInfo],
    context: &str,
) -> Result<Vec<Vec<usize>>> {
    let Some(reference) = probes.first() else {
        return Err(anyhow!("{}没有可校验的媒体轨道信息", context));
    };
    let mut mappings = Vec::with_capacity(probes.len());
    mappings.push(
        reference
            .streams
            .iter()
            .map(|stream| stream.index)
            .collect(),
    );

    let base_key = |stream: &crate::merger::MediaStreamProbe| {
        format!(
            "{}|{}|{}",
            stream.codec_type,
            stream.stable_key,
            stream.language.as_deref().unwrap_or("")
        )
    };
    let mut reference_keys: Vec<String> = reference.streams.iter().map(base_key).collect();
    reference_keys.sort();

    for (part_idx, probe) in probes.iter().enumerate().skip(1) {
        if probe.streams.len() != reference.streams.len() {
            return Err(anyhow!(
                "{}第 {} 个部分轨道数量不兼容（{} 条，第 1 个部分为 {} 条），拒绝合并",
                context,
                part_idx + 1,
                probe.streams.len(),
                reference.streams.len()
            ));
        }
        let mut probe_keys: Vec<String> = probe.streams.iter().map(base_key).collect();
        probe_keys.sort();
        if probe_keys != reference_keys {
            return Err(anyhow!(
                "{}第 {} 个部分轨道类型、编码参数或语言不兼容，拒绝合并",
                context,
                part_idx + 1
            ));
        }

        let stream_count = reference.streams.len();
        let mut used = vec![false; probe.streams.len()];
        let mut assigned: Vec<Option<usize>> = vec![None; stream_count];

        // 参考部分自身存在完全相同的轨道身份时，缺少可将它们区分开的标签，
        // 不能依赖候选部分的唯一精确匹配为其分配顺序，否则可能静默串轨。
        let mut ambiguous_reference = vec![false; stream_count];
        for i in 0..stream_count {
            for j in (i + 1)..stream_count {
                if reference.streams[i].same_track_identity(&reference.streams[j]) {
                    ambiguous_reference[i] = true;
                    ambiguous_reference[j] = true;
                }
            }
        }

        // 第一阶段：全局锁定能够唯一精确匹配的轨道（参考与候选均唯一），
        // 避免前面的模糊匹配提前占用后面可以精确匹配的候选轨道。
        loop {
            let mut exact_matches: Vec<Vec<usize>> = vec![Vec::new(); stream_count];
            let mut candidate_targets: Vec<Vec<usize>> = vec![Vec::new(); stream_count];
            for (target_pos, target) in reference.streams.iter().enumerate() {
                if assigned[target_pos].is_some() || ambiguous_reference[target_pos] {
                    continue;
                }
                for (pos, candidate) in probe.streams.iter().enumerate() {
                    if !used[pos] && target.same_track_identity(candidate) {
                        exact_matches[target_pos].push(pos);
                        candidate_targets[pos].push(target_pos);
                    }
                }
            }
            let mut locked_any = false;
            for (target_pos, matches) in exact_matches.iter().enumerate() {
                if matches.len() != 1 {
                    continue;
                }
                let candidate_pos = matches[0];
                if candidate_targets[candidate_pos].len() == 1 {
                    assigned[target_pos] = Some(candidate_pos);
                    used[candidate_pos] = true;
                    locked_any = true;
                }
            }
            if !locked_any {
                break;
            }
        }

        let mut ambiguous_positions = Vec::new();

        // 第二阶段：先处理参考身份唯一的剩余轨道，仍优先精确匹配；仅剩一条兼容
        // 候选时按唯一剩余项匹配，存在多条无法区分的候选时才按位置回退并警告。
        for target_pos in 0..stream_count {
            if ambiguous_reference[target_pos] || assigned[target_pos].is_some() {
                continue;
            }
            let target = &reference.streams[target_pos];
            let exact_matches: Vec<usize> = probe
                .streams
                .iter()
                .enumerate()
                .filter(|(pos, candidate)| !used[*pos] && target.same_track_identity(candidate))
                .map(|(pos, _)| pos)
                .collect();
            let (chosen, ambiguous) = if exact_matches.len() == 1 {
                (exact_matches[0], false)
            } else if exact_matches.len() > 1 {
                (exact_matches[0], true)
            } else {
                let content_matches: Vec<usize> = probe
                    .streams
                    .iter()
                    .enumerate()
                    .filter(|(pos, candidate)| !used[*pos] && target.same_track_content(candidate))
                    .map(|(pos, _)| pos)
                    .collect();
                match content_matches.as_slice() {
                    [] => {
                        return Err(anyhow!(
                            "{}第 {} 个部分第 {} 条轨道不兼容或无法匹配，拒绝合并",
                            context,
                            part_idx + 1,
                            target_pos + 1
                        ));
                    }
                    [only] => (*only, false),
                    _ => (content_matches[0], true),
                }
            };
            if ambiguous {
                ambiguous_positions.push(target_pos + 1);
            }
            assigned[target_pos] = Some(chosen);
            used[chosen] = true;
        }

        // 最后处理参考身份本身重复的轨道：只能按剩余兼容候选的位置顺序匹配并警告。
        for target_pos in 0..stream_count {
            if !ambiguous_reference[target_pos] || assigned[target_pos].is_some() {
                continue;
            }
            let target = &reference.streams[target_pos];
            let Some(chosen) = probe
                .streams
                .iter()
                .enumerate()
                .find(|(pos, candidate)| !used[*pos] && target.same_track_content(candidate))
                .map(|(pos, _)| pos)
            else {
                return Err(anyhow!(
                    "{}第 {} 个部分第 {} 条轨道不兼容或无法匹配，拒绝合并",
                    context,
                    part_idx + 1,
                    target_pos + 1
                ));
            };
            assigned[target_pos] = Some(chosen);
            used[chosen] = true;
            ambiguous_positions.push(target_pos + 1);
        }

        let mut mapping = Vec::with_capacity(stream_count);
        for (target_pos, chosen) in assigned.iter().enumerate() {
            let chosen = chosen.ok_or_else(|| {
                anyhow!(
                    "{}第 {} 个部分第 {} 条轨道未能完成匹配，拒绝合并",
                    context,
                    part_idx + 1,
                    target_pos + 1
                )
            })?;
            mapping.push(probe.streams[chosen].index);
        }
        if !ambiguous_positions.is_empty() {
            warn!(
                "{}第 {} 个部分存在无法唯一区分的轨道（第 {:?} 条轨道在参考/候选部分中的类型、编码、语言、handler_name、标题不足以唯一识别），将按位置顺序匹配，可能无法保证轨道语义顺序",
                context,
                part_idx + 1,
                ambiguous_positions
            );
        }
        mappings.push(mapping);
    }
    Ok(mappings)
}

/// 判断多个输入分片是否均为独立的完整 ISO BMFF (MP4/M4A) 文件
async fn files_are_independent_mp4_containers(files: &[PathBuf]) -> bool {
    use tokio::io::AsyncReadExt;
    if files.len() < 2 {
        return false;
    }
    for path in files {
        let mut file = match tokio::fs::File::open(path).await {
            Ok(file) => file,
            Err(_) => return false,
        };
        let mut header = [0u8; 12];
        if file.read_exact(&mut header).await.is_err() {
            return false;
        }
        // 完整 MP4/M4A 文件以 ftyp box 开头；纯 TS/fMP4 moof 分片不会进入此分支
        if &header[4..8] != b"ftyp" {
            return false;
        }
    }
    true
}

/// 合并相邻或重叠的裁剪区间
fn coalesce_trim_ranges(mut ranges: Vec<(f64, f64)>) -> Vec<(f64, f64)> {
    ranges.retain(|(start, end)| *end > *start + 1e-6);
    ranges.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    let mut merged: Vec<(f64, f64)> = Vec::new();
    for (start, end) in ranges {
        if let Some(last) = merged.last_mut() {
            if start <= last.1 + 1e-6 {
                last.1 = last.1.max(end);
                continue;
            }
        }
        merged.push((start, end));
    }
    merged
}

/// 从最终保留的视频分片计算原始源时间区间（相邻区间合并）。
/// 多 Period 下不同分辨率视频可能是多条独立流，需要汇总所有与音频 Period
/// 覆盖范围相关的视频流，避免只取第一条视频流截断其他 Period 的音频。
fn compute_video_keep_intervals(
    streams: &[StreamSpec],
    audio_periods: Option<&[usize]>,
) -> Vec<(f64, f64)> {
    let mut intervals = Vec::new();
    for stream in streams
        .iter()
        .filter(|s| s.media_type == Some(MediaType::Video))
    {
        if let Some(audio_periods) = audio_periods {
            if let Some(video_periods) = stream_period_coverage(stream) {
                if !video_periods
                    .iter()
                    .any(|period| audio_periods.contains(period))
                {
                    continue;
                }
            }
        }
        let Some(playlist) = stream.playlist.as_ref() else {
            continue;
        };
        let mut fallback = 0.0f64;
        for part in &playlist.media_parts {
            for seg in &part.media_segments {
                let duration = seg.duration;
                if duration <= 0.0 {
                    continue;
                }
                let source_start = seg.source_time.or(seg.hls_time).unwrap_or(fallback);
                fallback = source_start + duration;
                intervals.push((source_start, source_start + duration));
            }
        }
    }
    coalesce_trim_ranges(intervals)
}

/// 将最终视频保留区间映射到实际下载/合并后的音频时间轴，
/// 支持广告过滤产生的多个非连续区间以及自定义范围后的组合裁剪
fn compute_audio_trim_plan_for_video(
    stream: &StreamSpec,
    video_intervals: &[(f64, f64)],
) -> Option<Vec<(f64, f64)>> {
    if video_intervals.is_empty() {
        return None;
    }
    let playlist = stream.playlist.as_ref()?;
    // (源起点, 源终点, 原始音频文件内偏移, 原始时长)
    let mut segments: Vec<(f64, f64, f64, f64)> = Vec::new();
    let mut raw_offset = 0.0f64;
    let mut fallback = 0.0f64;
    for part in &playlist.media_parts {
        for seg in &part.media_segments {
            let duration = seg.duration;
            if duration <= 0.0 {
                continue;
            }
            let source_start = seg.source_time.or(seg.hls_time).unwrap_or(fallback);
            fallback = source_start + duration;
            segments.push((source_start, source_start + duration, raw_offset, duration));
            raw_offset += duration;
        }
    }
    let raw_total = raw_offset;
    if raw_total <= 1e-6 {
        return None;
    }
    let mut clips = Vec::new();
    for &(video_start, video_end) in video_intervals {
        for &(seg_start, seg_end, file_offset, _) in &segments {
            let overlap_start = video_start.max(seg_start);
            let overlap_end = video_end.min(seg_end);
            if overlap_end - overlap_start > 1e-6 {
                clips.push((
                    file_offset + (overlap_start - seg_start),
                    file_offset + (overlap_end - seg_start),
                ));
            }
        }
    }
    let clips = coalesce_trim_ranges(clips);
    if clips.is_empty() {
        return None;
    }
    if clips.len() == 1 && clips[0].0 <= 1e-6 && raw_total - clips[0].1 <= 1e-6 {
        None
    } else {
        Some(clips)
    }
}

/// 将字幕 cue 按媒体保留区间裁剪，并把源时间戳映射到合并后的输出时间轴
fn map_cues_to_media_intervals(
    sub: &mut crate::subtitle::WebVttSub,
    intervals: &[SubtitleMediaInterval],
) {
    let mut mapped: Vec<crate::subtitle::SubCue> = Vec::new();
    for cue in &sub.cues {
        if cue.payload.trim().is_empty() {
            continue;
        }
        for interval in intervals {
            let overlap_start = cue.start.max(interval.source_start);
            let overlap_end = cue.end.min(interval.source_end);
            if overlap_end - overlap_start <= 1e-6 {
                continue;
            }
            let out_start = interval.output_start + (overlap_start - interval.source_start);
            let out_end = interval.output_start + (overlap_end - interval.source_start);
            if let Some(last) = mapped.last_mut() {
                if (last.end - out_start).abs() < 1e-6
                    && last.payload == cue.payload
                    && last.settings == cue.settings
                {
                    last.end = out_end;
                    continue;
                }
            }
            mapped.push(crate::subtitle::SubCue::new(
                out_start,
                out_end,
                cue.payload.clone(),
                cue.settings.clone(),
            ));
        }
    }
    sub.cues = mapped;
    sub.mpegts_timestamp = 0;
}

/// 字幕下载分片及其时间轴信息
struct SubtitleSegmentFile {
    path: PathBuf,
    duration: f64,
    hls_time: Option<f64>,
    source_time: Option<f64>,
}

/// 字幕源格式
#[derive(Debug, Clone, Copy)]
enum SubtitleSourceMode {
    RawVtt,
    RawSrt,
    RawTtml,
    Mp4Wvtt(u32),
    Mp4Ttml,
}

fn decode_text(bytes: &[u8]) -> String {
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    String::from_utf8_lossy(bytes).into_owned()
}

fn detect_subtitle_mode(
    init_bytes: Option<&[u8]>,
    extension: Option<&str>,
    codecs: Option<&str>,
    first_segment: &[u8],
) -> SubtitleSourceMode {
    if let Some(init) = init_bytes {
        match crate::subtitle::mp4::check_wvtt_init(init) {
            Ok(Some(timescale)) => return SubtitleSourceMode::Mp4Wvtt(timescale),
            Ok(None) => {}
            Err(e) => warn!("解析字幕初始化段 wvtt 信息失败: {}", e),
        }
        match crate::subtitle::mp4::check_stpp_init(init) {
            Ok(true) => return SubtitleSourceMode::Mp4Ttml,
            Ok(false) => {}
            Err(e) => warn!("解析字幕初始化段 stpp 信息失败: {}", e),
        }
    }

    let ext = extension.unwrap_or("").to_ascii_lowercase();
    let codec = codecs.unwrap_or("").to_ascii_lowercase();
    if codec.contains("stpp") || ext.contains("ttml") || ext == "xml" {
        return SubtitleSourceMode::RawTtml;
    }
    if codec.contains("wvtt") || codec.contains("vtt") || ext.contains("vtt") {
        if init_bytes.is_some() && looks_like_mp4(first_segment) {
            // 初始化段存在但无法识别 wvtt 时仍按 MP4 字幕处理，避免把二进制当文本
            return SubtitleSourceMode::Mp4Wvtt(1000);
        }
        return SubtitleSourceMode::RawVtt;
    }
    if ext == "srt" {
        return SubtitleSourceMode::RawSrt;
    }

    let text = decode_text(first_segment);
    let trimmed = text.trim_start();
    if trimmed.starts_with("WEBVTT") {
        return SubtitleSourceMode::RawVtt;
    }
    if trimmed.starts_with('<') && trimmed.contains("<tt") {
        return SubtitleSourceMode::RawTtml;
    }
    if looks_like_mp4(first_segment) && init_bytes.is_some() {
        return SubtitleSourceMode::Mp4Wvtt(1000);
    }
    if text.lines().any(|line| line.contains("-->")) {
        return SubtitleSourceMode::RawSrt;
    }
    SubtitleSourceMode::RawVtt
}

fn looks_like_mp4(bytes: &[u8]) -> bool {
    bytes.len() >= 8 && &bytes[4..8] == b"ftyp"
        || bytes.len() >= 8 && &bytes[4..8] == b"styp"
        || bytes.len() >= 8 && &bytes[4..8] == b"moof"
}

/// 计算字幕 cue 与指定时间区间的总重叠时长
fn subtitle_cues_overlap_duration(
    cues: &[crate::subtitle::SubCue],
    start: f64,
    duration: f64,
) -> f64 {
    let end = start + duration;
    cues.iter()
        .map(|cue| (cue.end.min(end) - cue.start.max(start)).max(0.0))
        .sum()
}

/// 将单个分片的字幕时间转换到合并后输出的统一播放时间轴
fn rebase_subtitle_segment(
    sub: &mut crate::subtitle::WebVttSub,
    source_start: Option<f64>,
    duration: f64,
    output_start: f64,
    media_intervals: Option<&[SubtitleMediaInterval]>,
) {
    if sub.cues.is_empty() {
        return;
    }
    let src = source_start.unwrap_or(output_start);
    let source_overlap = subtitle_cues_overlap_duration(&sub.cues, src, duration);
    let local_overlap = subtitle_cues_overlap_duration(&sub.cues, 0.0, duration);
    let is_local = local_overlap > source_overlap + 1e-9;
    if let Some(intervals) = media_intervals {
        // 先统一转换到原始源时间轴（分片内相对时间加上分片源起点），
        // 再按实际保留的媒体区间裁剪并映射到输出时间轴
        if is_local && src.abs() > 1e-12 {
            for cue in &mut sub.cues {
                cue.start += src;
                cue.end += src;
            }
        }
        map_cues_to_media_intervals(sub, intervals);
        return;
    }
    // 无媒体区间时直接映射到字幕合并输出时间轴
    let offset = if is_local {
        output_start
    } else {
        output_start - src
    };
    if offset.abs() > 1e-12 {
        for cue in &mut sub.cues {
            cue.start += offset;
            cue.end += offset;
        }
    }
    // 已转换到统一输出时间轴，清空 MPEGTS 标记避免二次自动平移
    sub.mpegts_timestamp = 0;
}

fn append_subtitle_segment(
    sub: &mut crate::subtitle::WebVttSub,
    next: crate::subtitle::WebVttSub,
    has_any: &mut bool,
) {
    if !*has_any {
        *sub = next;
        *has_any = true;
    } else {
        sub.add_cues_from_one(next);
    }
}

/// 查找 ffprobe 可执行程序（优先使用 FFmpeg 同目录）
fn resolve_ffprobe_binary(args: &Args) -> Option<PathBuf> {
    if let Some(ffmpeg) = &args.ffmpeg_binary_path {
        if let Some(parent) = ffmpeg.parent() {
            let name = if cfg!(windows) {
                "ffprobe.exe"
            } else {
                "ffprobe"
            };
            let candidate = if parent.as_os_str().is_empty() {
                PathBuf::from(name)
            } else {
                parent.join(name)
            };
            if candidate.exists() {
                return Some(candidate);
            }
        }
    }
    which::which("ffprobe").ok()
}

async fn probe_media_start_time(args: &Args, input: &Path) -> Option<f64> {
    let ffprobe = resolve_ffprobe_binary(args)?;
    for entries in ["format=start_time", "stream=start_time"] {
        let output = tokio::process::Command::new(&ffprobe)
            .args([
                "-v",
                "error",
                "-show_entries",
                entries,
                "-of",
                "default=nw=1:nk=1",
            ])
            .arg(input)
            .output()
            .await
            .ok()?;
        if !output.status.success() {
            continue;
        }
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            let trimmed = line.trim();
            if let Ok(value) = trimmed.parse::<f64>() {
                if value.is_finite() {
                    return Some(value);
                }
            }
        }
    }
    None
}

/// 计算播放列表每个分片的起始时间（优先使用清单声明的真实时间戳）
fn compute_playlist_segment_starts(playlist: &crate::entity::Playlist) -> Vec<Vec<f64>> {
    let mut starts_per_part = Vec::with_capacity(playlist.media_parts.len());
    let mut elapsed = 0.0f64;
    for part in &playlist.media_parts {
        let mut starts = Vec::with_capacity(part.media_segments.len());
        for seg in &part.media_segments {
            let seg_start = seg.source_time.unwrap_or(elapsed);
            starts.push(seg_start);
            elapsed = seg_start + seg.duration;
        }
        starts_per_part.push(starts);
    }
    starts_per_part
}

/// 自定义范围过滤条件（序号按媒体序列号/AST index，时间按分片起始秒数）
#[derive(Clone, Copy)]
struct RangeFilter {
    index_range: Option<(usize, usize)>,
    time_range: Option<(f64, f64)>,
}

impl RangeFilter {
    fn matches(&self, index: usize, start_time: f64) -> bool {
        if let Some((start_idx, end_idx)) = self.index_range {
            return index >= start_idx && index <= end_idx;
        }
        if let Some((start_t, end_t)) = self.time_range {
            // 允许音视频分片边界存在少量偏差，避免一轨包含而另一轨被排除
            const TIME_RANGE_TOLERANCE: f64 = 0.1;
            return start_time + TIME_RANGE_TOLERANCE >= start_t
                && start_time <= end_t + TIME_RANGE_TOLERANCE;
        }
        true
    }
}

/// 自定义 HLS 解密参数（预先解析，避免直播刷新时反复读取）
#[derive(Clone)]
struct HlsCustomOptions {
    method: Option<EncryptMethod>,
    key: Option<Vec<u8>>,
    iv: Option<Vec<u8>>,
}

/// 对单个分片应用自定义 HLS 解密参数，返回是否生效
fn apply_hls_options_to_segment(segment: &mut MediaSegment, options: &HlsCustomOptions) -> bool {
    if let Some(method) = options.method {
        segment.encrypt_info.method = method;
    }
    if segment.encrypt_info.method != EncryptMethod::None {
        if let Some(ref key) = options.key {
            segment.encrypt_info.key = Some(key.clone());
        }
        if let Some(ref iv) = options.iv {
            segment.encrypt_info.iv = Some(iv.clone());
        }
        return true;
    }
    false
}

/// 将查询参数附加到 URL（已存在时不重复附加）
fn append_query_to_url(url: &mut String, query: &str) {
    if url.starts_with("data:") || url.is_empty() || query.is_empty() {
        return;
    }
    let (base, fragment) = match url.split_once('#') {
        Some((b, f)) => (b.to_string(), Some(f.to_string())),
        None => (url.clone(), None),
    };
    if base.ends_with(&format!("?{}", query)) || base.ends_with(&format!("&{}", query)) {
        return;
    }
    let sep = if base.contains('?') { '&' } else { '?' };
    let mut result = format!("{}{}{}", base, sep, query);
    if let Some(fragment) = fragment {
        result.push('#');
        result.push_str(&fragment);
    }
    *url = result;
}

fn segment_matches_ad_url(url: &str, regexes: &[Regex]) -> bool {
    regexes.iter().any(|re| re.is_match(url))
}

fn segment_matches_ad(segment: &MediaSegment, regexes: &[Regex]) -> bool {
    if regexes.is_empty() {
        return false;
    }
    if segment_matches_ad_url(&segment.url, regexes) {
        return true;
    }
    segment
        .title
        .as_deref()
        .map(|title| regexes.iter().any(|re| re.is_match(title)))
        .unwrap_or(false)
}

/// 对直播分片执行与点播一致的预处理：
/// 自定义 HLS 解密参数 -> 追加 URL 参数 -> 广告过滤
/// 返回 false 表示该分片应被过滤（广告），不应提交下载
fn preprocess_live_segment(
    segment: &mut MediaSegment,
    custom_options: Option<&HlsCustomOptions>,
    query: Option<&str>,
    ad_regexes: &[Regex],
) -> bool {
    if let Some(options) = custom_options {
        apply_hls_options_to_segment(segment, options);
    }
    if let Some(query) = query {
        append_query_to_url(&mut segment.url, query);
    }
    !segment_matches_ad(segment, ad_regexes)
}

/// 提交一个直播分片下载任务（受并发信号量限制）
fn spawn_live_download(
    join_set: &mut JoinSet<(usize, Result<DownloadResult>)>,
    client: HttpClient,
    semaphore: Arc<Semaphore>,
    segment: MediaSegment,
    path: PathBuf,
    retry_count: u32,
) {
    let id = segment.index;
    join_set.spawn(async move {
        let result = match semaphore.acquire_owned().await {
            Ok(_permit) => {
                let mut task = DownloadTask::new(id, segment, path, retry_count);
                task.execute(&client).await
            }
            Err(e) => Err(anyhow!("获取下载信号量失败: {}", e)),
        };
        (id, result)
    });
}

fn handle_live_download_result(
    joined: std::result::Result<(usize, Result<DownloadResult>), tokio::task::JoinError>,
    failures: &mut Vec<String>,
) {
    match joined {
        Ok((id, Ok(result))) => {
            if !result.success {
                failures.push(format!(
                    "分片 {} 下载失败: {}",
                    id,
                    result.error.unwrap_or_else(|| "未知错误".to_string())
                ));
            }
        }
        Ok((id, Err(e))) => failures.push(format!("分片 {} 下载失败: {}", id, e)),
        Err(e) => failures.push(format!("下载任务异常: {}", e)),
    }
}

fn reap_live_downloads(
    join_set: &mut JoinSet<(usize, Result<DownloadResult>)>,
    failures: &mut Vec<String>,
) {
    while let Some(joined) = join_set.try_join_next() {
        handle_live_download_result(joined, failures);
    }
}

/// 生成用于直播去重的分片唯一键
fn segment_key(seg: &MediaSegment) -> String {
    // 直播以媒体序列号（解析后存放在 index）作为主要身份：
    // - 相同序列号、URL 变化（CDN/签名更新）视为同一分片，避免覆盖和重复合并
    // - 不同序列号、URL 相同仍视为新分片
    // 临时文件名同样使用 index，保证去重、存储、合并身份一致
    seg.index.to_string()
}

/// 解析直播录制时长限制（支持 10 / 10s / 00:00:10 / 0.5）
fn parse_live_record_limit(value: Option<&str>) -> Result<Option<f64>> {
    let Some(raw) = value.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let seconds = if let Some(secs) = parse_time_seconds(raw) {
        Some(secs)
    } else {
        let trimmed = raw
            .strip_suffix('s')
            .or_else(|| raw.strip_suffix('S'))
            .unwrap_or(raw);
        trimmed
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite() && *v > 0.0)
    };
    match seconds {
        Some(secs) if secs > 0.0 => Ok(Some(secs)),
        _ => Err(anyhow!("无效的直播录制时长限制: {}", raw)),
    }
}

/// 清理文件名中的非法路径字符
fn sanitize_filename_component(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    if cleaned.is_empty() {
        "output".to_string()
    } else {
        cleaned
    }
}

/// 原子预留唯一输出路径：
/// - 避开本次任务已分配的路径（`reserved`）
/// - 通过 create_new 原子创建占位文件，避免多进程同时选中同一文件名
fn reserve_unique_output_path(path: &Path, reserved: &mut HashSet<PathBuf>) -> Result<PathBuf> {
    let parent = path.parent().unwrap_or_else(|| Path::new(""));
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("output");
    let ext = path.extension().and_then(|s| s.to_str());

    for index in 0u32.. {
        let name = if index == 0 {
            match ext {
                Some(ext) => format!("{}.{}", stem, ext),
                None => stem.to_string(),
            }
        } else {
            match ext {
                Some(ext) => format!("{}_{}.{}", stem, index, ext),
                None => format!("{}_{}", stem, index),
            }
        };
        let candidate = parent.join(name);
        if reserved.contains(&candidate) {
            continue;
        }
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(_) => {
                reserved.insert(candidate.clone());
                return Ok(candidate);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(anyhow!("无法创建输出文件 {}: {}", candidate.display(), e)),
        }
    }
    unreachable!()
}

/// 根据输入 URL/文件路径推断默认保存名
fn derive_save_name(input: &str) -> String {
    let raw_name = if let Some(path) = source_util::local_path(input) {
        path.file_stem()
            .and_then(|s| s.to_str())
            .map(|s| s.to_string())
    } else {
        url::Url::parse(input).ok().and_then(|u| {
            u.path_segments()
                .and_then(|mut segs| segs.next_back().map(|s| s.to_string()))
                .map(|name| {
                    let name = percent_encoding::percent_decode_str(&name)
                        .decode_utf8_lossy()
                        .into_owned();
                    if let Some(pos) = name.rfind('.') {
                        name[..pos].to_string()
                    } else {
                        name
                    }
                })
        })
    }
    .unwrap_or_default();

    let cleaned: String = raw_name
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    let cleaned = cleaned.trim().to_string();
    if cleaned.is_empty() {
        "output".to_string()
    } else {
        cleaned
    }
}

/// 将 01:02:03(.5) / 02:03(.5) 解析为秒
fn parse_time_seconds(input: &str) -> Option<f64> {
    let input = input.trim();
    if input.is_empty() {
        return None;
    }
    let parts: Vec<&str> = input.split(':').collect();
    let parse = |s: &str| {
        s.trim()
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite() && *v >= 0.0)
    };
    match parts.len() {
        2 => Some(parse(parts[0])? * 60.0 + parse(parts[1])?),
        3 => Some(parse(parts[0])? * 3600.0 + parse(parts[1])? * 60.0 + parse(parts[2])?),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn assert_continuous_media_file(
        file: &std::path::Path,
        expected_frames: usize,
        expected_duration: f64,
    ) {
        let frames_probe = tokio::process::Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-count_frames",
                "-select_streams",
                "v:0",
                "-show_entries",
                "stream=nb_read_frames",
                "-of",
                "csv=p=0",
            ])
            .arg(file)
            .output()
            .await
            .unwrap();
        let frames: usize = String::from_utf8_lossy(&frames_probe.stdout)
            .trim()
            .parse()
            .unwrap();
        assert_eq!(frames, expected_frames, "帧数不匹配: {:?}", file);
        let duration_probe = tokio::process::Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                "format=duration",
                "-of",
                "csv=p=0",
            ])
            .arg(file)
            .output()
            .await
            .unwrap();
        let duration: f64 = String::from_utf8_lossy(&duration_probe.stdout)
            .trim()
            .parse()
            .unwrap();
        assert!(
            (duration - expected_duration).abs() <= 0.15,
            "输出时长不匹配: 预期 {}，实际 {} ({:?})",
            expected_duration,
            duration,
            file
        );
        let packets = tokio::process::Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-select_streams",
                "v:0",
                "-show_entries",
                "packet=pts_time",
                "-of",
                "csv=p=0",
            ])
            .arg(file)
            .output()
            .await
            .unwrap();
        let mut pts: Vec<f64> = String::from_utf8_lossy(&packets.stdout)
            .lines()
            .filter_map(|line| line.trim().parse::<f64>().ok())
            .collect();
        pts.sort_by(|a, b| a.partial_cmp(b).unwrap());
        assert_eq!(pts.len(), expected_frames);
        for pair in pts.windows(2) {
            let gap = pair[1] - pair[0];
            assert!(
                gap <= 0.11,
                "时间戳存在空洞: {} -> {} ({:?})",
                pair[0],
                pair[1],
                file
            );
        }
        let decode = tokio::process::Command::new("ffmpeg")
            .args(["-v", "error", "-i"])
            .arg(file)
            .args(["-f", "null", "-"])
            .output()
            .await
            .unwrap();
        assert!(
            decode.status.success() && decode.stderr.is_empty(),
            "解码失败: {}",
            String::from_utf8_lossy(&decode.stderr)
        );
    }

    #[test]
    fn test_derive_save_name() {
        assert_eq!(derive_save_name("/tmp/a/video.m3u8"), "video");
        assert_eq!(
            derive_save_name("https://example.com/path/My%20Video.mpd?token=1"),
            "My Video"
        );
        assert_eq!(derive_save_name("https://example.com/"), "output");
    }

    #[test]
    fn test_parse_time_seconds() {
        assert_eq!(parse_time_seconds("01:30"), Some(90.0));
        assert_eq!(parse_time_seconds("01:02:03.5"), Some(3723.5));
        assert_eq!(parse_time_seconds("bad"), None);
    }

    #[tokio::test]
    async fn test_local_hls_aes128_encrypted_download_and_merge() {
        use crate::crypto::aes::iv_from_index;
        use aes::cipher::{BlockEncrypt, KeyInit};
        use clap::Parser;

        fn encrypt_cbc(plain: &[u8], key: &[u8], iv: &[u8]) -> Vec<u8> {
            let cipher = aes::Aes128::new_from_slice(key).unwrap();
            let pad = 16 - (plain.len() % 16);
            let mut data = plain.to_vec();
            data.extend(std::iter::repeat_n(pad as u8, pad));
            let mut prev = *aes::cipher::generic_array::GenericArray::from_slice(iv);
            for chunk in data.as_chunks_mut::<16>().0 {
                let block =
                    aes::cipher::generic_array::GenericArray::from_mut_slice(&mut chunk[..]);
                for (b, p) in block.iter_mut().zip(prev.iter()) {
                    *b ^= p;
                }
                cipher.encrypt_block(block);
                prev = *block;
            }
            data
        }

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let key = [0x42u8; 16];
        std::fs::write(root.join("key.bin"), key).unwrap();

        let plain0 = b"AAAA1111BBBB2222";
        let plain1 = b"CCCC3333DDDD4444";
        std::fs::write(
            root.join("seg0.ts"),
            encrypt_cbc(plain0, &key, &iv_from_index(0)),
        )
        .unwrap();
        std::fs::write(
            root.join("seg1.ts"),
            encrypt_cbc(plain1, &key, &iv_from_index(1)),
        )
        .unwrap();
        std::fs::write(
            root.join("index.m3u8"),
            "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n#EXTINF:4,\nseg0.ts\n#EXTINF:4,\nseg1.ts\n#EXT-X-ENDLIST\n",
        )
        .unwrap();

        let out_dir = root.join("out");
        let tmp_dir = root.join("tmp");
        let args = Args::parse_from([
            "m3u8dl",
            root.join("index.m3u8").to_str().unwrap(),
            "--auto-select",
            "--binary-merge",
            "--save-dir",
            out_dir.to_str().unwrap(),
            "--tmp-dir",
            tmp_dir.to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        let downloader = Downloader::new(args).await.unwrap();
        downloader.run().await.unwrap();

        let output = std::fs::read(out_dir.join("index.ts")).unwrap();
        let mut expected = Vec::new();
        expected.extend_from_slice(plain0);
        expected.extend_from_slice(plain1);
        assert_eq!(output, expected);
        // 默认 del_after_done=true，临时分片目录应被清理
        let remaining = std::fs::read_dir(&tmp_dir)
            .map(|it| it.count())
            .unwrap_or(0);
        assert_eq!(remaining, 0);
    }

    #[tokio::test]
    async fn test_local_hls_ad_filter_and_custom_range() {
        use clap::Parser;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for (name, data) in [
            ("ad_intro.ts", "AD".as_bytes()),
            ("seg1.ts", b"S1"),
            ("seg2.ts", b"S2"),
            ("seg3.ts", b"S3"),
            ("ad_outro.ts", b"AD2"),
        ] {
            std::fs::write(root.join(name), data).unwrap();
        }
        std::fs::write(
            root.join("stream.m3u8"),
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\nad_intro.ts\n#EXTINF:2,\nseg1.ts\n#EXTINF:2,\nseg2.ts\n#EXTINF:2,\nseg3.ts\n#EXTINF:2,\nad_outro.ts\n#EXT-X-ENDLIST\n",
        )
        .unwrap();

        let out_dir = root.join("out");
        let args = Args::parse_from([
            "m3u8dl",
            root.join("stream.m3u8").to_str().unwrap(),
            "--auto-select",
            "--binary-merge",
            "--save-dir",
            out_dir.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
            "--ad-keyword",
            "ad_",
            "--custom-range",
            "2-3",
        ]);
        let downloader = Downloader::new(args).await.unwrap();
        downloader.run().await.unwrap();

        // 广告分片先被移除（保留索引 1,2,3），自定义范围 2-3 选中 seg2/seg3
        let output = std::fs::read(out_dir.join("stream.ts")).unwrap();
        assert_eq!(output, b"S2S3");
    }

    #[tokio::test]
    async fn test_local_dash_download_and_merge() {
        use clap::Parser;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("init.mp4"), b"INIT").unwrap();
        for i in 1..=3 {
            std::fs::write(root.join(format!("chunk-{}.m4s", i)), format!("S{}", i)).unwrap();
        }
        std::fs::write(
            root.join("manifest.mpd"),
            r#"<MPD type="static" mediaPresentationDuration="PT6S">
  <Period duration="PT6S">
    <AdaptationSet mimeType="video/mp4">
      <SegmentTemplate timescale="1" duration="2" startNumber="1" initialization="init.mp4" media="chunk-$Number$.m4s"/>
      <Representation id="v" bandwidth="1000000" width="1280" height="720"/>
    </AdaptationSet>
  </Period>
</MPD>"#,
        )
        .unwrap();

        let out_dir = root.join("out");
        let args = Args::parse_from([
            "m3u8dl",
            root.join("manifest.mpd").to_str().unwrap(),
            "--auto-select",
            "--binary-merge",
            "--save-dir",
            out_dir.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        let downloader = Downloader::new(args).await.unwrap();
        downloader.run().await.unwrap();

        let output = std::fs::read(out_dir.join("manifest.mp4")).unwrap();
        assert_eq!(output, b"INITS1S2S3");
    }

    #[tokio::test]
    async fn test_skip_download_does_not_merge_or_delete_existing_files() {
        use clap::Parser;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("v0.ts"), b"V0").unwrap();
        std::fs::write(root.join("a0.ts"), b"A0").unwrap();
        std::fs::write(
            root.join("video.m3u8"),
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\nv0.ts\n#EXT-X-ENDLIST\n",
        )
        .unwrap();
        std::fs::write(
            root.join("audio.m3u8"),
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\na0.ts\n#EXT-X-ENDLIST\n",
        )
        .unwrap();
        std::fs::write(
            root.join("master.m3u8"),
            "#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"Audio\",DEFAULT=YES,URI=\"audio.m3u8\"\n#EXT-X-STREAM-INF:BANDWIDTH=500000,RESOLUTION=320x240,AUDIO=\"aud\"\nvideo.m3u8\n",
        )
        .unwrap();

        let out_dir = root.join("out");
        std::fs::create_dir_all(&out_dir).unwrap();
        std::fs::write(out_dir.join("master_0.ts"), b"KEEP0").unwrap();
        std::fs::write(out_dir.join("master_1.ts"), b"KEEP1").unwrap();

        let args = Args::parse_from([
            "m3u8dl",
            root.join("master.m3u8").to_str().unwrap(),
            "--auto-select",
            "-M",
            "--skip-download",
            "--binary-merge",
            "--save-dir",
            out_dir.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        let downloader = Downloader::new(args).await.unwrap();
        let marker = downloader.temp_dir.join("marker.txt");
        std::fs::write(&marker, b"KEEP").unwrap();

        downloader.run().await.unwrap();

        assert_eq!(
            std::fs::read(out_dir.join("master_0.ts")).unwrap(),
            b"KEEP0"
        );
        assert_eq!(
            std::fs::read(out_dir.join("master_1.ts")).unwrap(),
            b"KEEP1"
        );
        assert!(marker.exists(), "skip-download 不应清理临时目录");
    }

    #[tokio::test]
    async fn test_meta_json_does_not_contain_encryption_key() {
        use clap::Parser;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        // 16 字节 0x42 的 Base64
        let key_b64 = "QkJCQkJCQkJCQkJCQkJCQg==";
        std::fs::write(
            root.join("enc.m3u8"),
            format!(
                "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-KEY:METHOD=AES-128,URI=\"data:;base64,{}\"\n#EXTINF:2,\nseg.ts\n#EXT-X-ENDLIST\n",
                key_b64
            ),
        )
        .unwrap();
        std::fs::write(root.join("seg.ts"), b"0123456789abcdef").unwrap();

        let out_dir = root.join("out");
        let args = Args::parse_from([
            "m3u8dl",
            root.join("enc.m3u8").to_str().unwrap(),
            "--auto-select",
            "--skip-download",
            "--save-dir",
            out_dir.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp").to_str().unwrap(),
            "--no-log",
        ]);
        let downloader = Downloader::new(args).await.unwrap();
        downloader.run().await.unwrap();

        let meta = std::fs::read_to_string(out_dir.join("meta.json")).unwrap();
        assert!(
            !meta.contains("\"key\""),
            "meta.json 不应包含密钥字段: {}",
            meta
        );
        assert!(!meta.contains(key_b64));
        // 允许保留算法/IV 等非敏感元数据
        assert!(meta.contains("Aes128") || meta.contains("AES-128"));
    }

    #[tokio::test]
    async fn test_missing_child_playlist_returns_error() {
        use clap::Parser;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("master.m3u8"),
            "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=500000,RESOLUTION=320x240\nmissing.m3u8\n",
        )
        .unwrap();
        let args = Args::parse_from([
            "m3u8dl",
            root.join("master.m3u8").to_str().unwrap(),
            "--auto-select",
            "--binary-merge",
            "--save-dir",
            root.join("out").to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        let downloader = Downloader::new(args).await.unwrap();
        let err = downloader.run().await.unwrap_err();
        assert!(err.to_string().contains("获取媒体播放列表失败"));
    }

    #[tokio::test]
    async fn test_segment_byte_range_length_mismatch_fails() {
        use clap::Parser;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        // 清单请求 8 字节，但文件只有 3 字节
        std::fs::write(root.join("short.ts"), b"abc").unwrap();
        std::fs::write(
            root.join("range.m3u8"),
            "#EXTM3U\n#EXT-X-VERSION:4\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\n#EXT-X-BYTERANGE:8@0\nshort.ts\n#EXT-X-ENDLIST\n",
        )
        .unwrap();
        let out_dir = root.join("out");
        let args = Args::parse_from([
            "m3u8dl",
            root.join("range.m3u8").to_str().unwrap(),
            "--auto-select",
            "--binary-merge",
            "--download-retry-count",
            "0",
            "--save-dir",
            out_dir.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        let downloader = Downloader::new(args).await.unwrap();
        assert!(downloader.run().await.is_err());
        assert!(!out_dir.join("range.ts").exists());
    }

    #[tokio::test]
    async fn test_sub_only_without_subtitles_returns_error() {
        use clap::Parser;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("seg.ts"), b"SEG").unwrap();
        std::fs::write(
            root.join("video.m3u8"),
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\nseg.ts\n#EXT-X-ENDLIST\n",
        )
        .unwrap();
        let args = Args::parse_from([
            "m3u8dl",
            root.join("video.m3u8").to_str().unwrap(),
            "--auto-select",
            "--sub-only",
            "--save-dir",
            root.join("out").to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        let downloader = Downloader::new(args).await.unwrap();
        let err = downloader.run().await.unwrap_err();
        assert!(err.to_string().contains("字幕"));
    }

    #[tokio::test]
    async fn test_live_hls_recording_refreshes_and_appends_segments() {
        use clap::Parser;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for (name, data) in [
            ("s0.ts", b"S0".as_slice()),
            ("s1.ts", b"S1"),
            ("s2.ts", b"S2"),
        ] {
            std::fs::write(root.join(name), data).unwrap();
        }
        let manifest = root.join("live.m3u8");
        std::fs::write(
            &manifest,
            "#EXTM3U\n#EXT-X-TARGETDURATION:0.2\n#EXTINF:0.2,\ns0.ts\n#EXTINF:0.2,\ns1.ts\n",
        )
        .unwrap();

        let writer_manifest = manifest.clone();
        let writer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(250)).await;
            std::fs::write(
                &writer_manifest,
                "#EXTM3U\n#EXT-X-TARGETDURATION:0.2\n#EXTINF:0.2,\ns0.ts\n#EXTINF:0.2,\ns1.ts\n#EXTINF:0.2,\ns2.ts\n",
            )
            .unwrap();
            tokio::time::sleep(Duration::from_millis(200)).await;
            std::fs::write(
                &writer_manifest,
                "#EXTM3U\n#EXT-X-TARGETDURATION:0.2\n#EXTINF:0.2,\ns0.ts\n#EXTINF:0.2,\ns1.ts\n#EXTINF:0.2,\ns2.ts\n#EXT-X-ENDLIST\n",
            )
            .unwrap();
        });

        let out_dir = root.join("out");
        let args = Args::parse_from([
            "m3u8dl",
            manifest.to_str().unwrap(),
            "--auto-select",
            "--binary-merge",
            "--live-record-limit",
            "3",
            "--save-dir",
            out_dir.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        let downloader = Downloader::new(args).await.unwrap();
        let started = Instant::now();
        downloader.run().await.unwrap();
        let elapsed = started.elapsed();
        writer.await.unwrap();

        assert!(
            elapsed >= Duration::from_millis(250),
            "直播录制应持续等待刷新，实际仅 {:?}",
            elapsed
        );
        assert!(elapsed < Duration::from_secs(2));
        let output = std::fs::read(out_dir.join("live.ts")).unwrap();
        assert_eq!(output, b"S0S1S2");
    }

    #[tokio::test]
    async fn test_existing_output_file_is_not_overwritten() {
        use clap::Parser;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("seg.ts"), b"NEW").unwrap();
        std::fs::write(
            root.join("stream.m3u8"),
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\nseg.ts\n#EXT-X-ENDLIST\n",
        )
        .unwrap();
        let out_dir = root.join("out");
        std::fs::create_dir_all(&out_dir).unwrap();
        std::fs::write(out_dir.join("stream.ts"), b"OLD").unwrap();

        let args = Args::parse_from([
            "m3u8dl",
            root.join("stream.m3u8").to_str().unwrap(),
            "--auto-select",
            "--binary-merge",
            "--save-dir",
            out_dir.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        let downloader = Downloader::new(args).await.unwrap();
        downloader.run().await.unwrap();

        assert_eq!(std::fs::read(out_dir.join("stream.ts")).unwrap(), b"OLD");
        assert_eq!(std::fs::read(out_dir.join("stream_1.ts")).unwrap(), b"NEW");
    }

    #[tokio::test]
    async fn test_save_pattern_same_name_does_not_collide_between_streams() {
        use clap::Parser;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("v0.ts"), b"v").unwrap();
        std::fs::write(root.join("a0.ts"), b"a").unwrap();
        std::fs::write(
            root.join("video.m3u8"),
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\nv0.ts\n#EXT-X-ENDLIST\n",
        )
        .unwrap();
        std::fs::write(
            root.join("audio.m3u8"),
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\na0.ts\n#EXT-X-ENDLIST\n",
        )
        .unwrap();
        std::fs::write(
            root.join("master.m3u8"),
            "#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"Audio\",DEFAULT=YES,URI=\"audio.m3u8\"\n#EXT-X-STREAM-INF:BANDWIDTH=500000,RESOLUTION=320x240,AUDIO=\"aud\"\nvideo.m3u8\n",
        )
        .unwrap();

        let out_dir = root.join("out");
        let args = Args::parse_from([
            "m3u8dl",
            root.join("master.m3u8").to_str().unwrap(),
            "--auto-select",
            "--binary-merge",
            "--save-pattern",
            "<SaveName>",
            "--save-dir",
            out_dir.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        let downloader = Downloader::new(args).await.unwrap();
        downloader.run().await.unwrap();

        // 同名模板下，两个流也不能互相覆盖
        assert_eq!(std::fs::read(out_dir.join("master.ts")).unwrap(), b"v");
        assert_eq!(std::fs::read(out_dir.join("master_1.ts")).unwrap(), b"a");
    }

    #[tokio::test]
    async fn test_live_sliding_window_expires_old_segments_but_all_are_saved() {
        use clap::Parser;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for (name, data) in [
            ("s0.ts", b"S0".as_slice()),
            ("s1.ts", b"S1"),
            ("s2.ts", b"S2"),
            ("s3.ts", b"S3"),
        ] {
            std::fs::write(root.join(name), data).unwrap();
        }
        let manifest = root.join("live.m3u8");
        std::fs::write(
            &manifest,
            "#EXTM3U\n#EXT-X-TARGETDURATION:0.2\n#EXT-X-MEDIA-SEQUENCE:0\n#EXTINF:0.2,\ns0.ts\n#EXTINF:0.2,\ns1.ts\n",
        )
        .unwrap();

        let writer_manifest = manifest.clone();
        let root_owned = root.to_path_buf();
        let writer = tokio::spawn(async move {
            // 模拟滑动窗口：旧分片很快从清单移除并从服务器过期
            tokio::time::sleep(Duration::from_millis(100)).await;
            std::fs::write(
                &writer_manifest,
                "#EXTM3U\n#EXT-X-TARGETDURATION:0.2\n#EXT-X-MEDIA-SEQUENCE:2\n#EXTINF:0.2,\ns2.ts\n#EXTINF:0.2,\ns3.ts\n",
            )
            .unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
            let _ = std::fs::remove_file(root_owned.join("s0.ts"));
            let _ = std::fs::remove_file(root_owned.join("s1.ts"));
            tokio::time::sleep(Duration::from_millis(150)).await;
            std::fs::write(
                &writer_manifest,
                "#EXTM3U\n#EXT-X-TARGETDURATION:0.2\n#EXT-X-MEDIA-SEQUENCE:2\n#EXTINF:0.2,\ns2.ts\n#EXTINF:0.2,\ns3.ts\n#EXT-X-ENDLIST\n",
            )
            .unwrap();
        });

        let out_dir = root.join("out");
        let args = Args::parse_from([
            "m3u8dl",
            manifest.to_str().unwrap(),
            "--auto-select",
            "--binary-merge",
            "--live-record-limit",
            "3",
            "--save-dir",
            out_dir.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        let downloader = Downloader::new(args).await.unwrap();
        downloader.run().await.unwrap();
        writer.await.unwrap();

        let output = std::fs::read(out_dir.join("live.ts")).unwrap();
        assert_eq!(output, b"S0S1S2S3");
    }

    #[tokio::test]
    async fn test_live_same_url_with_new_media_sequence_is_downloaded() {
        use clap::Parser;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let manifest = root.join("live.m3u8");
        std::fs::write(root.join("s.ts"), b"1").unwrap();
        std::fs::write(
            &manifest,
            "#EXTM3U\n#EXT-X-TARGETDURATION:0.2\n#EXT-X-MEDIA-SEQUENCE:1\n#EXTINF:0.2,\ns.ts\n",
        )
        .unwrap();

        let writer_manifest = manifest.clone();
        let writer_seg = root.join("s.ts");
        let writer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            std::fs::write(&writer_seg, b"2").unwrap();
            std::fs::write(
                &writer_manifest,
                "#EXTM3U\n#EXT-X-TARGETDURATION:0.2\n#EXT-X-MEDIA-SEQUENCE:2\n#EXTINF:0.2,\ns.ts\n",
            )
            .unwrap();
            tokio::time::sleep(Duration::from_millis(200)).await;
            std::fs::write(
                &writer_manifest,
                "#EXTM3U\n#EXT-X-TARGETDURATION:0.2\n#EXT-X-MEDIA-SEQUENCE:2\n#EXTINF:0.2,\ns.ts\n#EXT-X-ENDLIST\n",
            )
            .unwrap();
        });

        let out_dir = root.join("out");
        let args = Args::parse_from([
            "m3u8dl",
            manifest.to_str().unwrap(),
            "--auto-select",
            "--binary-merge",
            "--live-record-limit",
            "3",
            "--save-dir",
            out_dir.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        let downloader = Downloader::new(args).await.unwrap();
        downloader.run().await.unwrap();
        writer.await.unwrap();

        let output = std::fs::read(out_dir.join("live.ts")).unwrap();
        assert_eq!(output, b"12");
    }

    #[tokio::test]
    async fn test_sub_only_without_auto_select_rejects_video_only_playlist() {
        use clap::Parser;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("seg.ts"), b"SEG").unwrap();
        std::fs::write(
            root.join("video.m3u8"),
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\nseg.ts\n#EXT-X-ENDLIST\n",
        )
        .unwrap();
        let args = Args::parse_from([
            "m3u8dl",
            root.join("video.m3u8").to_str().unwrap(),
            "--sub-only",
            "--save-dir",
            root.join("out").to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        let downloader = Downloader::new(args).await.unwrap();
        let err = downloader.run().await.unwrap_err();
        assert!(err.to_string().contains("字幕"));
    }

    #[tokio::test]
    async fn test_meta_json_uses_unique_name_across_runs() {
        use clap::Parser;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("seg.ts"), b"SEG").unwrap();
        std::fs::write(
            root.join("video.m3u8"),
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\nseg.ts\n#EXT-X-ENDLIST\n",
        )
        .unwrap();
        let out_dir = root.join("out");

        for _ in 0..2 {
            let args = Args::parse_from([
                "m3u8dl",
                root.join("video.m3u8").to_str().unwrap(),
                "--auto-select",
                "--skip-download",
                "--save-dir",
                out_dir.to_str().unwrap(),
                "--tmp-dir",
                root.join("tmp").to_str().unwrap(),
                "--no-log",
            ]);
            let downloader = Downloader::new(args).await.unwrap();
            downloader.run().await.unwrap();
        }

        assert!(out_dir.join("meta.json").exists());
        assert!(out_dir.join("meta_1.json").exists());
    }

    #[tokio::test]
    async fn test_skip_download_cleans_empty_temp_dir() {
        use clap::Parser;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("seg.ts"), b"SEG").unwrap();
        std::fs::write(
            root.join("video.m3u8"),
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\nseg.ts\n#EXT-X-ENDLIST\n",
        )
        .unwrap();
        let args = Args::parse_from([
            "m3u8dl",
            root.join("video.m3u8").to_str().unwrap(),
            "--auto-select",
            "--skip-download",
            "--save-dir",
            root.join("out").to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        let downloader = Downloader::new(args).await.unwrap();
        let temp_dir = downloader.temp_dir.clone();
        downloader.run().await.unwrap();
        assert!(!temp_dir.exists(), "空的临时目录应被清理");
    }

    #[tokio::test]
    async fn test_live_same_sequence_different_url_is_not_duplicated() {
        use clap::Parser;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("seg_a.ts"), b"v").unwrap();
        std::fs::write(root.join("seg_b.ts"), b"a").unwrap();
        let manifest = root.join("live.m3u8");
        std::fs::write(
            &manifest,
            "#EXTM3U\n#EXT-X-TARGETDURATION:0.2\n#EXT-X-MEDIA-SEQUENCE:1\n#EXTINF:0.2,\nseg_a.ts\n",
        )
        .unwrap();

        let writer_manifest = manifest.clone();
        let writer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            std::fs::write(
                &writer_manifest,
                "#EXTM3U\n#EXT-X-TARGETDURATION:0.2\n#EXT-X-MEDIA-SEQUENCE:1\n#EXTINF:0.2,\nseg_b.ts\n",
            )
            .unwrap();
            tokio::time::sleep(Duration::from_millis(150)).await;
            std::fs::write(
                &writer_manifest,
                "#EXTM3U\n#EXT-X-TARGETDURATION:0.2\n#EXT-X-MEDIA-SEQUENCE:1\n#EXTINF:0.2,\nseg_b.ts\n#EXT-X-ENDLIST\n",
            )
            .unwrap();
        });

        let out_dir = root.join("out");
        let args = Args::parse_from([
            "m3u8dl",
            manifest.to_str().unwrap(),
            "--auto-select",
            "--binary-merge",
            "--live-record-limit",
            "3",
            "--save-dir",
            out_dir.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        let downloader = Downloader::new(args).await.unwrap();
        downloader.run().await.unwrap();
        writer.await.unwrap();

        // 同一媒体序列号、URL 变化应视为同一分片，不能覆盖/重复合并
        let output = std::fs::read(out_dir.join("live.ts")).unwrap();
        assert_eq!(output, b"v");
    }

    #[tokio::test]
    async fn test_live_custom_hls_key_applies_before_download() {
        use aes::cipher::{BlockEncrypt, KeyInit};
        use clap::Parser;

        fn encrypt_cbc(plain: &[u8], key: &[u8], iv: &[u8]) -> Vec<u8> {
            let cipher = aes::Aes128::new_from_slice(key).unwrap();
            let pad = 16 - (plain.len() % 16);
            let mut data = plain.to_vec();
            data.extend(std::iter::repeat_n(pad as u8, pad));
            let mut prev = *aes::cipher::generic_array::GenericArray::from_slice(iv);
            for chunk in data.as_chunks_mut::<16>().0 {
                let block =
                    aes::cipher::generic_array::GenericArray::from_mut_slice(&mut chunk[..]);
                for (b, p) in block.iter_mut().zip(prev.iter()) {
                    *b ^= p;
                }
                cipher.encrypt_block(block);
                prev = *block;
            }
            data
        }

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let key = [0x42u8; 16];
        let iv = [0x11u8; 16];
        std::fs::write(root.join("enc.ts"), encrypt_cbc(b"hello", &key, &iv)).unwrap();
        let manifest = root.join("live.m3u8");
        // 清单故意不提供 URI/IV，只通过 --custom-hls-* 提供
        std::fs::write(
            &manifest,
            "#EXTM3U\n#EXT-X-TARGETDURATION:0.2\n#EXT-X-MEDIA-SEQUENCE:1\n#EXT-X-KEY:METHOD=AES-128\n#EXTINF:0.2,\nenc.ts\n",
        )
        .unwrap();

        let writer_manifest = manifest.clone();
        let writer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            std::fs::write(
                &writer_manifest,
                "#EXTM3U\n#EXT-X-TARGETDURATION:0.2\n#EXT-X-MEDIA-SEQUENCE:1\n#EXT-X-KEY:METHOD=AES-128\n#EXTINF:0.2,\nenc.ts\n#EXT-X-ENDLIST\n",
            )
            .unwrap();
        });

        let out_dir = root.join("out");
        let args = Args::parse_from([
            "m3u8dl",
            manifest.to_str().unwrap(),
            "--auto-select",
            "--binary-merge",
            "--live-record-limit",
            "3",
            "--custom-hls-method",
            "aes128",
            "--custom-hls-key",
            "42424242424242424242424242424242",
            "--custom-hls-iv",
            "11111111111111111111111111111111",
            "--save-dir",
            out_dir.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        let downloader = Downloader::new(args).await.unwrap();
        downloader.run().await.unwrap();
        writer.await.unwrap();

        let output = std::fs::read(out_dir.join("live.ts")).unwrap();
        assert_eq!(output, b"hello");
    }

    #[tokio::test]
    async fn test_live_ad_filter_prevents_ad_download() {
        use clap::Parser;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("good.ts"), b"OK").unwrap();
        // ad.ts 故意不存在：若广告分片被提交下载会导致录制失败
        let manifest = root.join("live.m3u8");
        std::fs::write(
            &manifest,
            "#EXTM3U\n#EXT-X-TARGETDURATION:0.2\n#EXT-X-MEDIA-SEQUENCE:1\n#EXTINF:0.2,\nad.ts\n#EXTINF:0.2,\ngood.ts\n",
        )
        .unwrap();

        let writer_manifest = manifest.clone();
        let writer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            std::fs::write(
                &writer_manifest,
                "#EXTM3U\n#EXT-X-TARGETDURATION:0.2\n#EXT-X-MEDIA-SEQUENCE:1\n#EXTINF:0.2,\nad.ts\n#EXTINF:0.2,\ngood.ts\n#EXT-X-ENDLIST\n",
            )
            .unwrap();
        });

        let out_dir = root.join("out");
        let args = Args::parse_from([
            "m3u8dl",
            manifest.to_str().unwrap(),
            "--auto-select",
            "--binary-merge",
            "--live-record-limit",
            "3",
            "--ad-keyword",
            "ad[.]ts",
            "--download-retry-count",
            "0",
            "--save-dir",
            out_dir.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        let downloader = Downloader::new(args).await.unwrap();
        downloader.run().await.unwrap();
        writer.await.unwrap();

        let output = std::fs::read(out_dir.join("live.ts")).unwrap();
        assert_eq!(output, b"OK");
    }

    #[tokio::test]
    async fn test_live_multi_stream_failure_counter_is_per_stream() {
        use clap::Parser;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for (name, data) in [("v0.ts", b"V".as_slice()), ("a0.ts", b"A")] {
            std::fs::write(root.join(name), data).unwrap();
        }
        let video_manifest = root.join("video.m3u8");
        let audio_manifest = root.join("audio.m3u8");
        std::fs::write(
            &video_manifest,
            "#EXTM3U\n#EXT-X-TARGETDURATION:0.2\n#EXT-X-MEDIA-SEQUENCE:1\n#EXTINF:0.2,\nv0.ts\n",
        )
        .unwrap();
        std::fs::write(
            &audio_manifest,
            "#EXTM3U\n#EXT-X-TARGETDURATION:0.2\n#EXT-X-MEDIA-SEQUENCE:1\n#EXTINF:0.2,\na0.ts\n",
        )
        .unwrap();
        std::fs::write(
            root.join("master.m3u8"),
            "#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"Audio\",DEFAULT=YES,URI=\"audio.m3u8\"\n#EXT-X-STREAM-INF:BANDWIDTH=500000,RESOLUTION=320x240,AUDIO=\"aud\"\nvideo.m3u8\n",
        )
        .unwrap();

        let audio_to_delete = audio_manifest.clone();
        let writer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let _ = std::fs::remove_file(&audio_to_delete);
        });

        let out_dir = root.join("out");
        let args = Args::parse_from([
            "m3u8dl",
            root.join("master.m3u8").to_str().unwrap(),
            "--auto-select",
            "--binary-merge",
            "--live-record-limit",
            "10",
            "--save-dir",
            out_dir.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        let downloader = Downloader::new(args).await.unwrap();
        let started = Instant::now();
        downloader.run().await.unwrap();
        let elapsed = started.elapsed();
        writer.await.unwrap();

        // 音频清单连续失败 5 次后应提前停止，而不是等 10 秒限制
        assert!(
            elapsed < Duration::from_secs(4),
            "连续失败停止机制未生效，耗时 {:?}",
            elapsed
        );
        assert!(out_dir.join("master_0.ts").exists());
        assert!(out_dir.join("master_1.ts").exists());
    }

    #[tokio::test]
    async fn test_mux_failure_removes_empty_output_placeholder() {
        use clap::Parser;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("v.ts"), b"V").unwrap();
        std::fs::write(root.join("a.ts"), b"A").unwrap();
        std::fs::write(
            root.join("video.m3u8"),
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\nv.ts\n#EXT-X-ENDLIST\n",
        )
        .unwrap();
        std::fs::write(
            root.join("audio.m3u8"),
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\na.ts\n#EXT-X-ENDLIST\n",
        )
        .unwrap();
        std::fs::write(
            root.join("master.m3u8"),
            "#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"Audio\",DEFAULT=YES,URI=\"audio.m3u8\"\n#EXT-X-STREAM-INF:BANDWIDTH=500000,RESOLUTION=320x240,AUDIO=\"aud\"\nvideo.m3u8\n",
        )
        .unwrap();

        let out_dir = root.join("out");
        let args = Args::parse_from([
            "m3u8dl",
            root.join("master.m3u8").to_str().unwrap(),
            "--auto-select",
            "-M",
            "--binary-merge",
            "--ffmpeg-binary-path",
            root.join("nonexistent_ffmpeg").to_str().unwrap(),
            "--save-dir",
            out_dir.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        let downloader = Downloader::new(args).await.unwrap();
        assert!(downloader.run().await.is_err());

        // 混流失败时应删除空的最终占位文件，但保留已成功合并的音视频文件
        assert!(!out_dir.join("master.mp4").exists());
        assert_eq!(std::fs::read(out_dir.join("master_0.ts")).unwrap(), b"V");
        assert_eq!(std::fs::read(out_dir.join("master_1.ts")).unwrap(), b"A");
    }

    #[tokio::test]
    async fn test_live_custom_range_filters_before_download() {
        use clap::Parser;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        // absent.ts 不存在：若直播范围过滤没有提前生效会导致下载失败
        std::fs::write(root.join("b.ts"), b"B").unwrap();
        let manifest = root.join("live.m3u8");
        std::fs::write(
            &manifest,
            "#EXTM3U\n#EXT-X-TARGETDURATION:0.2\n#EXT-X-MEDIA-SEQUENCE:1\n#EXTINF:0.2,\nabsent.ts\n#EXTINF:0.2,\nb.ts\n",
        )
        .unwrap();

        let writer_manifest = manifest.clone();
        let writer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            std::fs::write(
                &writer_manifest,
                "#EXTM3U\n#EXT-X-TARGETDURATION:0.2\n#EXT-X-MEDIA-SEQUENCE:1\n#EXTINF:0.2,\nabsent.ts\n#EXTINF:0.2,\nb.ts\n#EXT-X-ENDLIST\n",
            )
            .unwrap();
        });

        let out_dir = root.join("out");
        let args = Args::parse_from([
            "m3u8dl",
            manifest.to_str().unwrap(),
            "--auto-select",
            "--binary-merge",
            "--live-record-limit",
            "3",
            "--custom-range",
            "2-2",
            "--download-retry-count",
            "0",
            "--save-dir",
            out_dir.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        let downloader = Downloader::new(args).await.unwrap();
        downloader.run().await.unwrap();
        writer.await.unwrap();

        let output = std::fs::read(out_dir.join("live.ts")).unwrap();
        assert_eq!(output, b"B");
    }

    #[tokio::test]
    async fn test_init_only_after_ad_filter_is_not_success() {
        use clap::Parser;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("init.mp4"), b"INIT").unwrap();
        std::fs::write(root.join("ad.ts"), b"AD").unwrap();
        std::fs::write(
            root.join("live.m3u8"),
            "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:2\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:2,\nad.ts\n#EXT-X-ENDLIST\n",
        )
        .unwrap();

        let out_dir = root.join("out");
        let args = Args::parse_from([
            "m3u8dl",
            root.join("live.m3u8").to_str().unwrap(),
            "--auto-select",
            "--binary-merge",
            "--ad-keyword",
            "ad[.]ts",
            "--save-dir",
            out_dir.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        let downloader = Downloader::new(args).await.unwrap();
        let err = downloader.run().await.unwrap_err();
        assert!(err.to_string().contains("没有可合并的媒体分片"));
        assert!(!out_dir.join("live.mp4").exists());
    }

    #[tokio::test]
    async fn test_live_init_ad_filter_persists_across_refresh() {
        use clap::Parser;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("init.mp4"), b"INIT").unwrap();
        // 媒体分片不存在：若刷新后被加入下载队列会导致下载失败
        let manifest = root.join("live.m3u8");
        std::fs::write(
            &manifest,
            "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:0.2\n#EXT-X-MEDIA-SEQUENCE:1\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:0.2,\nseg1.ts\n",
        )
        .unwrap();

        let writer_manifest = manifest.clone();
        let writer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            std::fs::write(
                &writer_manifest,
                "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:0.2\n#EXT-X-MEDIA-SEQUENCE:1\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:0.2,\nseg1.ts\n#EXTINF:0.2,\nseg2.ts\n",
            )
            .unwrap();
            tokio::time::sleep(Duration::from_millis(150)).await;
            std::fs::write(
                &writer_manifest,
                "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:0.2\n#EXT-X-MEDIA-SEQUENCE:1\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:0.2,\nseg1.ts\n#EXTINF:0.2,\nseg2.ts\n#EXT-X-ENDLIST\n",
            )
            .unwrap();
        });

        let out_dir = root.join("out");
        let args = Args::parse_from([
            "m3u8dl",
            manifest.to_str().unwrap(),
            "--auto-select",
            "--binary-merge",
            "--live-record-limit",
            "3",
            "--ad-keyword",
            "init[.]mp4",
            "--download-retry-count",
            "0",
            "--save-dir",
            out_dir.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        let downloader = Downloader::new(args).await.unwrap();
        let err = downloader.run().await.unwrap_err();
        writer.await.unwrap();
        assert!(
            err.to_string().contains("没有可合并的媒体分片"),
            "广告初始化段关联的刷新分片不应被下载，实际错误: {}",
            err
        );
        assert!(!out_dir.join("live.mp4").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_mux_fake_success_does_not_delete_sources() {
        use clap::Parser;
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("v.ts"), b"V").unwrap();
        std::fs::write(root.join("a.ts"), b"A").unwrap();
        std::fs::write(
            root.join("video.m3u8"),
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\nv.ts\n#EXT-X-ENDLIST\n",
        )
        .unwrap();
        std::fs::write(
            root.join("audio.m3u8"),
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\na.ts\n#EXT-X-ENDLIST\n",
        )
        .unwrap();
        std::fs::write(
            root.join("master.m3u8"),
            "#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"Audio\",DEFAULT=YES,URI=\"audio.m3u8\"\n#EXT-X-STREAM-INF:BANDWIDTH=500000,RESOLUTION=320x240,AUDIO=\"aud\"\nvideo.m3u8\n",
        )
        .unwrap();
        let fake = root.join("fake_ffmpeg");
        std::fs::write(&fake, "#!/bin/sh\nexit 0\n").unwrap();
        let mut perms = std::fs::metadata(&fake).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&fake, perms).unwrap();

        let out_dir = root.join("out");
        let args = Args::parse_from([
            "m3u8dl",
            root.join("master.m3u8").to_str().unwrap(),
            "--auto-select",
            "-M",
            "--binary-merge",
            "--ffmpeg-binary-path",
            fake.to_str().unwrap(),
            "--save-dir",
            out_dir.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        let downloader = Downloader::new(args).await.unwrap();
        assert!(downloader.run().await.is_err());

        assert!(!out_dir.join("master.mp4").exists());
        assert_eq!(std::fs::read(out_dir.join("master_0.ts")).unwrap(), b"V");
        assert_eq!(std::fs::read(out_dir.join("master_1.ts")).unwrap(), b"A");
    }

    #[tokio::test]
    async fn test_multiple_distinct_ext_x_maps_fails_without_corrupt_output() {
        use clap::Parser;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("init1.mp4"), b"I1").unwrap();
        std::fs::write(root.join("seg1.m4s"), b"S1").unwrap();
        std::fs::write(root.join("init2.mp4"), b"I2").unwrap();
        std::fs::write(root.join("seg2.m4s"), b"S2").unwrap();
        std::fs::write(
            root.join("multi.m3u8"),
            "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:2\n#EXT-X-MAP:URI=\"init1.mp4\"\n#EXTINF:2,\nseg1.m4s\n#EXT-X-DISCONTINUITY\n#EXT-X-MAP:URI=\"init2.mp4\"\n#EXTINF:2,\nseg2.m4s\n#EXT-X-ENDLIST\n",
        )
        .unwrap();

        let out_dir = root.join("out");
        let args = Args::parse_from([
            "m3u8dl",
            root.join("multi.m3u8").to_str().unwrap(),
            "--auto-select",
            "--binary-merge",
            "--save-dir",
            out_dir.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        let downloader = Downloader::new(args).await.unwrap();
        let err = downloader.run().await.unwrap_err();
        assert!(
            err.to_string().contains("EXT-X-MAP"),
            "应明确报告多个不同初始化段，实际错误: {}",
            err
        );
        assert!(!out_dir.join("multi.mp4").exists());
    }

    #[tokio::test]
    async fn test_shared_ext_x_map_across_parts_merges_once() {
        use clap::Parser;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("init.mp4"), b"INIT").unwrap();
        std::fs::write(root.join("seg1.m4s"), b"S1").unwrap();
        std::fs::write(root.join("seg2.m4s"), b"S2").unwrap();
        // 重复同一 EXT-X-MAP 会切分 MediaPart，但共享同一初始化段，合并时只写入一次
        std::fs::write(
            root.join("shared.m3u8"),
            "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:2\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:2,\nseg1.m4s\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:2,\nseg2.m4s\n#EXT-X-ENDLIST\n",
        )
        .unwrap();

        let out_dir = root.join("out");
        let args = Args::parse_from([
            "m3u8dl",
            root.join("shared.m3u8").to_str().unwrap(),
            "--auto-select",
            "--binary-merge",
            "--save-dir",
            out_dir.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        let downloader = Downloader::new(args).await.unwrap();
        downloader.run().await.unwrap();

        let output = std::fs::read(out_dir.join("shared.mp4")).unwrap();
        assert_eq!(output, b"INITS1S2");
    }

    #[tokio::test]
    async fn test_zero_byte_segment_is_treated_as_failure() {
        use clap::Parser;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("empty.ts"), b"").unwrap();
        std::fs::write(
            root.join("empty.m3u8"),
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\nempty.ts\n#EXT-X-ENDLIST\n",
        )
        .unwrap();
        let out_dir = root.join("out");
        let args = Args::parse_from([
            "m3u8dl",
            root.join("empty.m3u8").to_str().unwrap(),
            "--auto-select",
            "--binary-merge",
            "--download-retry-count",
            "0",
            "--save-dir",
            out_dir.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        let downloader = Downloader::new(args).await.unwrap();
        assert!(downloader.run().await.is_err());
        assert!(!out_dir.join("empty.ts").exists());
    }

    #[tokio::test]
    async fn test_live_sequence_gap_is_detected() {
        use clap::Parser;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("seg1.ts"), b"1").unwrap();
        std::fs::write(root.join("seg3.ts"), b"3").unwrap();
        let manifest = root.join("live.m3u8");
        std::fs::write(
            &manifest,
            "#EXTM3U\n#EXT-X-TARGETDURATION:0.2\n#EXT-X-MEDIA-SEQUENCE:1\n#EXTINF:0.2,\nseg1.ts\n",
        )
        .unwrap();

        let writer_manifest = manifest.clone();
        let writer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            std::fs::write(
                &writer_manifest,
                "#EXTM3U\n#EXT-X-TARGETDURATION:0.2\n#EXT-X-MEDIA-SEQUENCE:3\n#EXTINF:0.2,\nseg3.ts\n#EXT-X-ENDLIST\n",
            )
            .unwrap();
        });

        let out_dir = root.join("out");
        let args = Args::parse_from([
            "m3u8dl",
            manifest.to_str().unwrap(),
            "--auto-select",
            "--binary-merge",
            "--live-record-limit",
            "3",
            "--save-dir",
            out_dir.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        let downloader = Downloader::new(args).await.unwrap();
        let err = downloader.run().await.unwrap_err();
        writer.await.unwrap();
        assert!(
            err.to_string().contains("缺失媒体序列号 2"),
            "应报告缺失的媒体序列号 2，实际错误: {}",
            err
        );
        assert!(!out_dir.join("live.ts").exists());
    }

    #[tokio::test]
    async fn test_live_initial_multiple_ext_x_maps_is_rejected() {
        use clap::Parser;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("init1.mp4"), b"I1").unwrap();
        std::fs::write(root.join("seg1.m4s"), b"S1").unwrap();
        std::fs::write(root.join("init2.mp4"), b"I2").unwrap();
        std::fs::write(root.join("seg2.m4s"), b"S2").unwrap();
        let manifest = root.join("live.m3u8");
        std::fs::write(
            &manifest,
            "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:0.2\n#EXT-X-MEDIA-SEQUENCE:1\n#EXT-X-MAP:URI=\"init1.mp4\"\n#EXTINF:0.2,\nseg1.m4s\n#EXT-X-DISCONTINUITY\n#EXT-X-MAP:URI=\"init2.mp4\"\n#EXTINF:0.2,\nseg2.m4s\n",
        )
        .unwrap();

        let out_dir = root.join("out");
        let args = Args::parse_from([
            "m3u8dl",
            manifest.to_str().unwrap(),
            "--auto-select",
            "--binary-merge",
            "--live-record-limit",
            "2",
            "--save-dir",
            out_dir.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        let downloader = Downloader::new(args).await.unwrap();
        let err = downloader.run().await.unwrap_err();
        assert!(
            err.to_string().contains("初始化段") || err.to_string().contains("EXT-X-MAP"),
            "应拒绝不兼容的直播多初始化段，实际错误: {}",
            err
        );
        assert!(!out_dir.join("live.mp4").exists());
    }

    #[tokio::test]
    async fn test_live_refresh_map_change_is_rejected_and_temp_preserved() {
        use clap::Parser;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("init1.mp4"), b"I1").unwrap();
        std::fs::write(root.join("seg1.m4s"), b"S1").unwrap();
        std::fs::write(root.join("init2.mp4"), b"I2").unwrap();
        std::fs::write(root.join("seg2.m4s"), b"S2").unwrap();
        let manifest = root.join("live.m3u8");
        std::fs::write(
            &manifest,
            "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:0.2\n#EXT-X-MEDIA-SEQUENCE:1\n#EXT-X-MAP:URI=\"init1.mp4\"\n#EXTINF:0.2,\nseg1.m4s\n",
        )
        .unwrap();

        let writer_manifest = manifest.clone();
        let writer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            std::fs::write(
                &writer_manifest,
                "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:0.2\n#EXT-X-MEDIA-SEQUENCE:2\n#EXT-X-MAP:URI=\"init2.mp4\"\n#EXTINF:0.2,\nseg2.m4s\n",
            )
            .unwrap();
        });

        let out_dir = root.join("out");
        let args = Args::parse_from([
            "m3u8dl",
            manifest.to_str().unwrap(),
            "--auto-select",
            "--binary-merge",
            "--live-record-limit",
            "3",
            "--save-dir",
            out_dir.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        let downloader = Downloader::new(args).await.unwrap();
        let temp_dir = downloader.temp_dir.clone();
        let err = downloader.run().await.unwrap_err();
        writer.await.unwrap();
        assert!(
            err.to_string().contains("初始化段") || err.to_string().contains("EXT-X-MAP"),
            "应拒绝直播中途切换初始化段，实际错误: {}",
            err
        );
        assert!(!out_dir.join("live.mp4").exists());
        // 已下载的临时分片应保留，供排查/手动恢复
        fn count_files(path: &std::path::Path) -> usize {
            let mut total = 0;
            if let Ok(entries) = std::fs::read_dir(path) {
                for entry in entries.flatten() {
                    let p = entry.path();
                    if p.is_dir() {
                        total += count_files(&p);
                    } else {
                        total += 1;
                    }
                }
            }
            total
        }
        assert!(
            count_files(&temp_dir) > 0,
            "拒绝合并后应保留已下载的临时分片"
        );
    }

    #[tokio::test]
    async fn test_part_without_map_does_not_inherit_later_map() {
        use clap::Parser;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("a.ts"), b"A").unwrap();
        std::fs::write(root.join("b.ts"), b"B").unwrap();
        std::fs::write(root.join("two.mp4"), b"2").unwrap();
        let manifest = root.join("mixed.m3u8");
        std::fs::write(
            &manifest,
            "#EXTM3U\n#EXTINF:1,\na.ts\n#EXT-X-DISCONTINUITY\n#EXT-X-MAP:URI=\"two.mp4\"\n#EXTINF:1,\nb.ts\n#EXT-X-ENDLIST\n",
        )
        .unwrap();

        // 完整合并：部分分片有初始化段、部分没有，应明确拒绝而不是生成 2AB
        let out_dir = root.join("out");
        let args = Args::parse_from([
            "m3u8dl",
            manifest.to_str().unwrap(),
            "--auto-select",
            "--binary-merge",
            "--save-dir",
            out_dir.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        let downloader = Downloader::new(args).await.unwrap();
        let err = downloader.run().await.unwrap_err();
        assert!(
            err.to_string().contains("初始化段"),
            "应拒绝混合有无初始化段的分片，实际错误: {}",
            err
        );
        assert!(!out_dir.join("mixed.mp4").exists());

        // 仅选择第一个分片时应输出 A，不能错误继承 two.mp4
        let out_dir2 = root.join("out2");
        let args2 = Args::parse_from([
            "m3u8dl",
            manifest.to_str().unwrap(),
            "--auto-select",
            "--binary-merge",
            "--custom-range",
            "0-0",
            "--save-dir",
            out_dir2.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp2").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        let downloader2 = Downloader::new(args2).await.unwrap();
        downloader2.run().await.unwrap();
        assert_eq!(std::fs::read(out_dir2.join("mixed.ts")).unwrap(), b"A");
    }

    #[tokio::test]
    async fn test_custom_hls_key_applies_to_part_media_init() {
        use aes::cipher::{BlockEncrypt, KeyInit};
        use clap::Parser;

        fn encrypt_cbc(plain: &[u8], key: &[u8], iv: &[u8]) -> Vec<u8> {
            let cipher = aes::Aes128::new_from_slice(key).unwrap();
            let pad = 16 - (plain.len() % 16);
            let mut data = plain.to_vec();
            data.extend(std::iter::repeat_n(pad as u8, pad));
            let mut prev = *aes::cipher::generic_array::GenericArray::from_slice(iv);
            for chunk in data.as_chunks_mut::<16>().0 {
                let block =
                    aes::cipher::generic_array::GenericArray::from_mut_slice(&mut chunk[..]);
                for (b, p) in block.iter_mut().zip(prev.iter()) {
                    *b ^= p;
                }
                cipher.encrypt_block(block);
                prev = *block;
            }
            data
        }

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let key = [0x42u8; 16];
        let iv = [0x11u8; 16];
        std::fs::write(root.join("init.mp4"), encrypt_cbc(b"INIT", &key, &iv)).unwrap();
        std::fs::write(root.join("seg.m4s"), encrypt_cbc(b"SEG", &key, &iv)).unwrap();
        std::fs::write(
            root.join("enc_map.m3u8"),
            "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:2\n#EXT-X-KEY:METHOD=AES-128\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:2,\nseg.m4s\n#EXT-X-ENDLIST\n",
        )
        .unwrap();

        let out_dir = root.join("out");
        let args = Args::parse_from([
            "m3u8dl",
            root.join("enc_map.m3u8").to_str().unwrap(),
            "--auto-select",
            "--binary-merge",
            "--custom-hls-method",
            "aes128",
            "--custom-hls-key",
            "42424242424242424242424242424242",
            "--custom-hls-iv",
            "11111111111111111111111111111111",
            "--save-dir",
            out_dir.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        let downloader = Downloader::new(args).await.unwrap();
        downloader.run().await.unwrap();
        assert_eq!(
            std::fs::read(out_dir.join("enc_map.mp4")).unwrap(),
            b"INITSEG"
        );
    }

    #[tokio::test]
    async fn test_real_ffmpeg_dash_multi_period_complete_mp4_files_output_full_duration() {
        use clap::Parser;
        if which::which("ffmpeg").is_err() || which::which("ffprobe").is_err() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for (name, color) in [("red.mp4", "red"), ("blue.mp4", "blue")] {
            let status = tokio::process::Command::new("ffmpeg")
                .args([
                    "-v",
                    "error",
                    "-y",
                    "-f",
                    "lavfi",
                    "-i",
                    &format!("color=c={}:s=64x48:r=10", color),
                    "-t",
                    "1",
                    "-c:v",
                    "libx264",
                    "-preset",
                    "ultrafast",
                    "-g",
                    "10",
                    "-pix_fmt",
                    "yuv420p",
                    "-movflags",
                    "+faststart",
                ])
                .arg(root.join(name))
                .status()
                .await
                .unwrap();
            if !status.success() {
                return;
            }
        }
        std::fs::write(
            root.join("multi.mpd"),
            r#"<MPD type="static" mediaPresentationDuration="PT2S">
  <Period id="p0" duration="PT1S">
    <AdaptationSet mimeType="video/mp4" codecs="avc1.42c00a">
      <Representation id="0" bandwidth="14024" width="64" height="48">
        <BaseURL>red.mp4</BaseURL>
      </Representation>
    </AdaptationSet>
  </Period>
  <Period id="p1" duration="PT1S">
    <AdaptationSet mimeType="video/mp4" codecs="avc1.42c00a">
      <Representation id="0" bandwidth="14024" width="64" height="48">
        <BaseURL>blue.mp4</BaseURL>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#,
        )
        .unwrap();

        for (tag, extra) in [("default", None), ("binary", Some("--binary-merge"))] {
            let out_dir = root.join(format!("out_{}", tag));
            let tmp_dir = root.join(format!("tmp_{}", tag));
            let manifest_str = root.join("multi.mpd").to_string_lossy().into_owned();
            let out_str = out_dir.to_string_lossy().into_owned();
            let tmp_str = tmp_dir.to_string_lossy().into_owned();
            let mut argv = vec![
                "m3u8dl",
                manifest_str.as_str(),
                "--auto-select",
                "--save-dir",
                out_str.as_str(),
                "--tmp-dir",
                tmp_str.as_str(),
                "--write-meta-json",
                "false",
                "--no-log",
            ];
            if let Some(extra) = extra {
                argv.push(extra);
            }
            let args = Args::parse_from(argv);
            let downloader = Downloader::new(args).await.unwrap();
            downloader.run().await.unwrap();
            let output = out_dir.join("multi.mp4");
            let probe = tokio::process::Command::new("ffprobe")
                .args([
                    "-v",
                    "error",
                    "-count_frames",
                    "-select_streams",
                    "v:0",
                    "-show_entries",
                    "stream=nb_read_frames",
                    "-of",
                    "csv=p=0",
                ])
                .arg(&output)
                .output()
                .await
                .unwrap();
            let frames: usize = String::from_utf8_lossy(&probe.stdout)
                .trim()
                .parse()
                .unwrap();
            assert_eq!(frames, 20, "{} 模式应保留完整 20 帧", tag);
            let duration_probe = tokio::process::Command::new("ffprobe")
                .args([
                    "-v",
                    "error",
                    "-show_entries",
                    "format=duration",
                    "-of",
                    "csv=p=0",
                ])
                .arg(&output)
                .output()
                .await
                .unwrap();
            let duration: f64 = String::from_utf8_lossy(&duration_probe.stdout)
                .trim()
                .parse()
                .unwrap();
            assert!(
                (1.9..=2.1).contains(&duration),
                "{} 模式输出时长应为 2 秒左右，实际 {}",
                tag,
                duration
            );
        }
    }

    #[tokio::test]
    async fn test_real_ffmpeg_dash_multi_period_different_timebases_normalized() {
        use clap::Parser;
        if which::which("ffmpeg").is_err() || which::which("ffprobe").is_err() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for (file, timescale) in [("a.mp4", "10240"), ("b.mp4", "90000")] {
            let status = tokio::process::Command::new("ffmpeg")
                .args([
                    "-v",
                    "error",
                    "-y",
                    "-f",
                    "lavfi",
                    "-i",
                    "testsrc2=size=64x48:rate=10",
                    "-t",
                    "1",
                    "-c:v",
                    "libx264",
                    "-preset",
                    "ultrafast",
                    "-g",
                    "10",
                    "-pix_fmt",
                    "yuv420p",
                    "-video_track_timescale",
                    timescale,
                    "-movflags",
                    "+faststart",
                ])
                .arg(root.join(file))
                .status()
                .await
                .unwrap();
            if !status.success() {
                return;
            }
        }

        for (tag, first, second) in [("ab", "a.mp4", "b.mp4"), ("ba", "b.mp4", "a.mp4")] {
            let manifest = root.join(format!("multi_{}.mpd", tag));
            std::fs::write(
                &manifest,
                format!(
                    r#"<MPD type="static" mediaPresentationDuration="PT2S">
  <Period id="p0" duration="PT1S">
    <AdaptationSet mimeType="video/mp4" codecs="avc1.42c00a">
      <Representation id="0" bandwidth="14024" width="64" height="48">
        <BaseURL>{}</BaseURL>
      </Representation>
    </AdaptationSet>
  </Period>
  <Period id="p1" duration="PT1S">
    <AdaptationSet mimeType="video/mp4" codecs="avc1.42c00a">
      <Representation id="0" bandwidth="14024" width="64" height="48">
        <BaseURL>{}</BaseURL>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#,
                    first, second
                ),
            )
            .unwrap();
            let out_dir = root.join(format!("out_{}", tag));
            let args = Args::parse_from([
                "m3u8dl",
                manifest.to_str().unwrap(),
                "--auto-select",
                "--save-dir",
                out_dir.to_str().unwrap(),
                "--tmp-dir",
                root.join(format!("tmp_{}", tag)).to_str().unwrap(),
                "--write-meta-json",
                "false",
                "--no-log",
            ]);
            let downloader = Downloader::new(args).await.unwrap();
            downloader.run().await.unwrap();
            let output = out_dir.join(format!("multi_{}.mp4", tag));
            let probe = tokio::process::Command::new("ffprobe")
                .args([
                    "-v",
                    "error",
                    "-count_frames",
                    "-select_streams",
                    "v:0",
                    "-show_entries",
                    "stream=nb_read_frames",
                    "-of",
                    "csv=p=0",
                ])
                .arg(&output)
                .output()
                .await
                .unwrap();
            let frames: usize = String::from_utf8_lossy(&probe.stdout)
                .trim()
                .parse()
                .unwrap();
            assert_eq!(frames, 20, "{} 拼接后应保留 20 帧", tag);
            let duration_probe = tokio::process::Command::new("ffprobe")
                .args([
                    "-v",
                    "error",
                    "-show_entries",
                    "format=duration",
                    "-of",
                    "csv=p=0",
                ])
                .arg(&output)
                .output()
                .await
                .unwrap();
            let duration: f64 = String::from_utf8_lossy(&duration_probe.stdout)
                .trim()
                .parse()
                .unwrap();
            assert!(
                (1.9..=2.1).contains(&duration),
                "{} 模式不同 time_base 拼接后时长应约 2 秒，实际 {}",
                tag,
                duration
            );
            let decode = tokio::process::Command::new("ffmpeg")
                .args(["-v", "error", "-i"])
                .arg(&output)
                .args(["-f", "null", "-"])
                .output()
                .await
                .unwrap();
            assert!(
                decode.status.success() && decode.stderr.is_empty(),
                "{} 模式解码校验失败: {}",
                tag,
                String::from_utf8_lossy(&decode.stderr)
            );
        }
    }

    #[tokio::test]
    async fn test_dash_segment_base_full_file_does_not_duplicate_init() {
        use clap::Parser;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let media_data: Vec<u8> = (0..200u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(root.join("media.mp4"), &media_data).unwrap();
        std::fs::write(
            root.join("segment_base.mpd"),
            r#"<MPD type="static" mediaPresentationDuration="PT2S">
  <Period duration="PT2S">
    <AdaptationSet mimeType="video/mp4" codecs="avc1.64001f">
      <Representation id="v" bandwidth="1000" width="64" height="48">
        <BaseURL>media.mp4</BaseURL>
        <SegmentBase indexRange="100-199">
          <Initialization range="0-99"/>
        </SegmentBase>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#,
        )
        .unwrap();

        let out_dir = root.join("out");
        let args = Args::parse_from([
            "m3u8dl",
            root.join("segment_base.mpd").to_str().unwrap(),
            "--auto-select",
            "--binary-merge",
            "--save-dir",
            out_dir.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        let downloader = Downloader::new(args).await.unwrap();
        downloader.run().await.unwrap();
        let output = std::fs::read(out_dir.join("segment_base.mp4")).unwrap();
        assert_eq!(output, media_data);
    }

    #[tokio::test]
    async fn test_ad_filter_removes_only_matching_media_part_init() {
        use clap::Parser;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("0.mp4"), b"0I").unwrap();
        std::fs::write(root.join("0-0.m4s"), b"0S").unwrap();
        std::fs::write(root.join("1.mp4"), b"1I").unwrap();
        std::fs::write(root.join("1-0.m4s"), b"1S").unwrap();
        std::fs::write(
            root.join("parts.m3u8"),
            "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:1\n#EXT-X-MAP:URI=\"0.mp4\"\n#EXTINF:1,\n0-0.m4s\n#EXT-X-DISCONTINUITY\n#EXT-X-MAP:URI=\"1.mp4\"\n#EXTINF:1,\n1-0.m4s\n#EXT-X-ENDLIST\n",
        )
        .unwrap();

        let out_dir = root.join("out");
        let args = Args::parse_from([
            "m3u8dl",
            root.join("parts.m3u8").to_str().unwrap(),
            "--auto-select",
            "--binary-merge",
            "--ad-keyword",
            "1[.]mp4",
            "--save-dir",
            out_dir.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        let downloader = Downloader::new(args).await.unwrap();
        downloader.run().await.unwrap();
        let output = std::fs::read(out_dir.join("parts.mp4")).unwrap();
        assert_eq!(output, b"0I0S");
    }

    #[tokio::test]
    async fn test_real_ffmpeg_dash_multi_period_outputs_full_duration() {
        use clap::Parser;
        if which::which("ffmpeg").is_err() || which::which("ffprobe").is_err() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for (name, color) in [("red", "red"), ("blue", "blue")] {
            let sub = root.join(name);
            std::fs::create_dir_all(&sub).unwrap();
            let status = tokio::process::Command::new("ffmpeg")
                .args([
                    "-v",
                    "error",
                    "-y",
                    "-f",
                    "lavfi",
                    "-i",
                    &format!("color=c={}:s=64x48:r=10", color),
                    "-t",
                    "1",
                    "-c:v",
                    "libx264",
                    "-preset",
                    "ultrafast",
                    "-g",
                    "10",
                    "-pix_fmt",
                    "yuv420p",
                    "-f",
                    "dash",
                    "-seg_duration",
                    "1",
                    "-use_template",
                    "1",
                    "-use_timeline",
                    "1",
                ])
                .arg(sub.join("manifest.mpd"))
                .status()
                .await
                .unwrap();
            if !status.success() {
                return;
            }
        }
        std::fs::write(
            root.join("multi.mpd"),
            r#"<MPD type="static" mediaPresentationDuration="PT2S">
  <Period id="p0" duration="PT1S">
    <AdaptationSet mimeType="video/mp4" codecs="avc1.42c00a">
      <Representation id="0" bandwidth="14024" width="64" height="48">
        <SegmentList timescale="10240" duration="10240">
          <Initialization sourceURL="red/init-stream0.m4s"/>
          <SegmentURL media="red/chunk-stream0-00001.m4s"/>
        </SegmentList>
      </Representation>
    </AdaptationSet>
  </Period>
  <Period id="p1" duration="PT1S">
    <AdaptationSet mimeType="video/mp4" codecs="avc1.42c00a">
      <Representation id="0" bandwidth="14024" width="64" height="48">
        <SegmentList timescale="10240" duration="10240">
          <Initialization sourceURL="blue/init-stream0.m4s"/>
          <SegmentURL media="blue/chunk-stream0-00001.m4s"/>
        </SegmentList>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#,
        )
        .unwrap();

        let out_dir = root.join("out");
        let args = Args::parse_from([
            "m3u8dl",
            root.join("multi.mpd").to_str().unwrap(),
            "--auto-select",
            "--save-dir",
            out_dir.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        let downloader = Downloader::new(args).await.unwrap();
        downloader.run().await.unwrap();

        let probe = tokio::process::Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                "format=duration",
                "-of",
                "csv=p=0",
            ])
            .arg(out_dir.join("multi.mp4"))
            .output()
            .await
            .unwrap();
        assert!(probe.status.success());
        let duration: f64 = String::from_utf8_lossy(&probe.stdout)
            .trim()
            .parse()
            .unwrap();
        assert!(
            (1.9..=2.1).contains(&duration),
            "多 Period 输出时长应为 2 秒左右，实际 {}",
            duration
        );

        // 共用同一个初始化段 URL 的多 Period 也不能丢失时长
        std::fs::copy(
            root.join("red/init-stream0.m4s"),
            root.join("shared-init.mp4"),
        )
        .unwrap();
        std::fs::write(
            root.join("multi_shared.mpd"),
            r#"<MPD type="static" mediaPresentationDuration="PT2S">
  <Period id="p0" duration="PT1S">
    <AdaptationSet mimeType="video/mp4" codecs="avc1.42c00a">
      <Representation id="0" bandwidth="14024" width="64" height="48">
        <SegmentList timescale="10240" duration="10240">
          <Initialization sourceURL="shared-init.mp4"/>
          <SegmentURL media="red/chunk-stream0-00001.m4s"/>
        </SegmentList>
      </Representation>
    </AdaptationSet>
  </Period>
  <Period id="p1" duration="PT1S">
    <AdaptationSet mimeType="video/mp4" codecs="avc1.42c00a">
      <Representation id="0" bandwidth="14024" width="64" height="48">
        <SegmentList timescale="10240" duration="10240">
          <Initialization sourceURL="shared-init.mp4"/>
          <SegmentURL media="blue/chunk-stream0-00001.m4s"/>
        </SegmentList>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#,
        )
        .unwrap();
        let out_shared = root.join("out_shared");
        let args_shared = Args::parse_from([
            "m3u8dl",
            root.join("multi_shared.mpd").to_str().unwrap(),
            "--auto-select",
            "--save-dir",
            out_shared.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp_shared").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        let downloader_shared = Downloader::new(args_shared).await.unwrap();
        downloader_shared.run().await.unwrap();
        let shared_output = out_shared.join("multi_shared.mp4");
        let probe_dur = tokio::process::Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                "format=duration",
                "-of",
                "csv=p=0",
            ])
            .arg(&shared_output)
            .output()
            .await
            .unwrap();
        let shared_duration: f64 = String::from_utf8_lossy(&probe_dur.stdout)
            .trim()
            .parse()
            .unwrap();
        assert!(
            (1.9..=2.1).contains(&shared_duration),
            "共用初始化段的多 Period 输出时长应为 2 秒左右，实际 {}",
            shared_duration
        );
        let probe_frames = tokio::process::Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-count_frames",
                "-select_streams",
                "v:0",
                "-show_entries",
                "stream=nb_read_frames",
                "-of",
                "csv=p=0",
            ])
            .arg(&shared_output)
            .output()
            .await
            .unwrap();
        let frames: usize = String::from_utf8_lossy(&probe_frames.stdout)
            .trim()
            .parse()
            .unwrap();
        assert_eq!(frames, 20, "共用初始化段时应保留完整 20 帧");
        let decode = tokio::process::Command::new("ffmpeg")
            .args(["-v", "error", "-i"])
            .arg(&shared_output)
            .args(["-f", "null", "-"])
            .output()
            .await
            .unwrap();
        assert!(
            decode.status.success() && decode.stderr.is_empty(),
            "解码校验失败: {}",
            String::from_utf8_lossy(&decode.stderr)
        );
    }

    #[tokio::test]
    async fn test_real_ffmpeg_hls_incompatible_maps_are_rejected() {
        use clap::Parser;
        if which::which("ffmpeg").is_err() || which::which("ffprobe").is_err() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for (name, codec) in [("h264", "libx264"), ("mp4v", "mpeg4")] {
            let sub = root.join(name);
            std::fs::create_dir_all(&sub).unwrap();
            let mut cmd = tokio::process::Command::new("ffmpeg");
            cmd.args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=c=red:s=64x48:r=10",
                "-t",
                "1",
                "-c:v",
                codec,
            ]);
            if codec == "libx264" {
                cmd.args(["-preset", "ultrafast", "-pix_fmt", "yuv420p"]);
            }
            let status = cmd
                .args([
                    "-g",
                    "10",
                    "-f",
                    "dash",
                    "-seg_duration",
                    "1",
                    "-use_template",
                    "1",
                    "-use_timeline",
                    "1",
                ])
                .arg(sub.join("manifest.mpd"))
                .status()
                .await
                .unwrap();
            if !status.success() {
                return;
            }
        }
        std::fs::write(
            root.join("incompat.m3u8"),
            "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-MAP:URI=\"h264/init-stream0.m4s\"\n#EXTINF:1,\nh264/chunk-stream0-00001.m4s\n#EXT-X-DISCONTINUITY\n#EXT-X-MAP:URI=\"mp4v/init-stream0.m4s\"\n#EXTINF:1,\nmp4v/chunk-stream0-00001.m4s\n#EXT-X-ENDLIST\n",
        )
        .unwrap();
        let out_dir = root.join("out");
        let args = Args::parse_from([
            "m3u8dl",
            root.join("incompat.m3u8").to_str().unwrap(),
            "--auto-select",
            "--save-dir",
            out_dir.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        let downloader = Downloader::new(args).await.unwrap();
        let err = downloader.run().await.unwrap_err();
        assert!(
            err.to_string().contains("EXT-X-MAP") || err.to_string().contains("不兼容"),
            "不同编码的多 MAP 必须明确拒绝，实际错误: {}",
            err
        );
        assert!(!out_dir.join("incompat.mp4").exists());
    }

    #[test]
    fn test_combine_period_streams_does_not_merge_same_period_alternatives() {
        use crate::entity::Playlist;
        let make = |period: usize, bandwidth: u32| {
            let mut s = StreamSpec::new("https://example.com/x");
            s.media_type = Some(MediaType::Video);
            s.codecs = Some("avc1.64001f".to_string());
            s.resolution = Some("64x48".to_string());
            s.period_index = Some(period);
            s.bandwidth = Some(bandwidth);
            let mut pl = Playlist::new("https://example.com/x");
            let mut part = MediaPart::new();
            part.period_index = Some(period);
            part.add_segment(MediaSegment::new(0, "seg"));
            pl.add_media_part(part);
            s.playlist = Some(pl);
            s
        };
        // 同一 Period 的两个码率不能串联
        let same_period = combine_period_streams(vec![make(0, 10_000), make(0, 20_000)]);
        assert_eq!(same_period.len(), 2);
        for stream in &same_period {
            assert_eq!(stream.segments_count(), 1);
        }
        // 不同 Period 的兼容轨道应合并
        let cross_period = combine_period_streams(vec![make(0, 10_000), make(1, 20_000)]);
        assert_eq!(cross_period.len(), 1);
        assert_eq!(cross_period[0].segments_count(), 2);
    }

    #[tokio::test]
    async fn test_mux_keeps_files_when_period_coverage_mismatches() {
        use crate::entity::Playlist;
        use clap::Parser;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let args = Args::parse_from([
            "m3u8dl",
            root.join("x.mpd").to_str().unwrap(),
            "--auto-select",
            "-M",
            "--save-dir",
            root.join("out").to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        let mut downloader = Downloader::new(args).await.unwrap();
        let mk = |media_type: MediaType, periods: &[usize]| {
            let mut s = StreamSpec::new("u");
            s.media_type = Some(media_type);
            let mut pl = Playlist::new("u");
            for &p in periods {
                let mut part = MediaPart::new();
                part.period_index = Some(p);
                part.add_segment(MediaSegment::new(0, "seg"));
                pl.add_media_part(part);
            }
            s.playlist = Some(pl);
            s
        };
        // video p0, audio p0+p1, video p1：没有覆盖范围匹配的组合
        downloader.streams = vec![
            mk(MediaType::Video, &[0]),
            mk(MediaType::Audio, &[0, 1]),
            mk(MediaType::Video, &[1]),
        ];
        let out_dir = root.join("out");
        std::fs::create_dir_all(&out_dir).unwrap();
        let output_paths: Vec<PathBuf> = (0..3)
            .map(|i| out_dir.join(format!("file_{}.ts", i)))
            .collect();
        for path in &output_paths {
            std::fs::write(path, b"X").unwrap();
        }
        let merger = crate::merger::StreamMerger::new(None, false, false);
        let mut reserved = HashSet::new();
        downloader
            .mux_streams(&merger, &output_paths, &mut reserved)
            .await
            .unwrap();
        // 不应产生混流输出，也不应删除任何独立文件
        assert!(!out_dir.join("x.mp4").exists());
        for path in &output_paths {
            assert!(path.exists());
        }
    }

    #[tokio::test]
    async fn test_real_ffmpeg_dash_multi_period_filters_and_range_keep_timeline_valid() {
        use clap::Parser;
        if which::which("ffmpeg").is_err() || which::which("ffprobe").is_err() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for (sub, color) in [("red", "red"), ("blue", "blue")] {
            let out_dir = root.join(sub);
            std::fs::create_dir_all(&out_dir).unwrap();
            let status = tokio::process::Command::new("ffmpeg")
                .args([
                    "-v",
                    "error",
                    "-y",
                    "-f",
                    "lavfi",
                    "-i",
                    &format!("color=c={}:s=64x48:r=10", color),
                    "-t",
                    "2",
                    "-c:v",
                    "libx264",
                    "-preset",
                    "ultrafast",
                    "-g",
                    "10",
                    "-pix_fmt",
                    "yuv420p",
                    "-f",
                    "dash",
                    "-seg_duration",
                    "1",
                    "-use_template",
                    "1",
                    "-use_timeline",
                    "1",
                ])
                .arg(out_dir.join("manifest.mpd"))
                .status()
                .await
                .unwrap();
            if !status.success() {
                return;
            }
        }

        let write_mpd = |path: &std::path::Path| {
            std::fs::write(
                path,
                r#"<MPD type="static" mediaPresentationDuration="PT4S">
  <Period id="p0" duration="PT2S">
    <AdaptationSet mimeType="video/mp4" codecs="avc1.42c00a">
      <Representation id="0" bandwidth="14024" width="64" height="48">
        <SegmentList timescale="10240" duration="10240">
          <Initialization sourceURL="red/init-stream0.m4s"/>
          <SegmentURL media="red/chunk-stream0-00001.m4s"/>
          <SegmentURL media="red/chunk-stream0-00002.m4s"/>
        </SegmentList>
      </Representation>
    </AdaptationSet>
  </Period>
  <Period id="p1" duration="PT2S">
    <AdaptationSet mimeType="video/mp4" codecs="avc1.42c00a">
      <Representation id="0" bandwidth="14024" width="64" height="48">
        <SegmentList timescale="10240" duration="10240">
          <Initialization sourceURL="blue/init-stream0.m4s"/>
          <SegmentURL media="blue/chunk-stream0-00001.m4s"/>
          <SegmentURL media="blue/chunk-stream0-00002.m4s"/>
        </SegmentList>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#,
            )
            .unwrap();
        };

        let probe_duration = |file: &std::path::Path| {
            let file = file.to_path_buf();
            async move {
                let probe = tokio::process::Command::new("ffprobe")
                    .args([
                        "-v",
                        "error",
                        "-show_entries",
                        "format=duration",
                        "-of",
                        "csv=p=0",
                    ])
                    .arg(&file)
                    .output()
                    .await
                    .unwrap();
                String::from_utf8_lossy(&probe.stdout)
                    .trim()
                    .parse::<f64>()
                    .unwrap()
            }
        };

        let probe_frames = |file: &std::path::Path| {
            let file = file.to_path_buf();
            async move {
                let probe = tokio::process::Command::new("ffprobe")
                    .args([
                        "-v",
                        "error",
                        "-count_frames",
                        "-select_streams",
                        "v:0",
                        "-show_entries",
                        "stream=nb_read_frames",
                        "-of",
                        "csv=p=0",
                    ])
                    .arg(&file)
                    .output()
                    .await
                    .unwrap();
                String::from_utf8_lossy(&probe.stdout)
                    .trim()
                    .parse::<usize>()
                    .unwrap()
            }
        };

        let run_case = |tag: &'static str, extra: Vec<&'static str>| {
            let root = root.to_path_buf();
            async move {
                let manifest = root.join(format!("multi_{}.mpd", tag));
                write_mpd(&manifest);
                let out_dir = root.join(format!("out_{}", tag));
                let tmp_dir = root.join(format!("tmp_{}", tag));
                let manifest_s = manifest.to_string_lossy().into_owned();
                let out_s = out_dir.to_string_lossy().into_owned();
                let tmp_s = tmp_dir.to_string_lossy().into_owned();
                let mut argv = vec![
                    "m3u8dl",
                    manifest_s.as_str(),
                    "--auto-select",
                    "--save-dir",
                    out_s.as_str(),
                    "--tmp-dir",
                    tmp_s.as_str(),
                    "--write-meta-json",
                    "false",
                    "--no-log",
                ];
                argv.extend(extra);
                let args = Args::parse_from(argv);
                let downloader = Downloader::new(args).await.unwrap();
                downloader.run().await.unwrap();
                out_dir.join(format!("multi_{}.mp4", tag))
            }
        };

        // 完整下载 4 秒 40 帧
        let full = run_case("full", vec![]).await;
        assert_eq!(probe_frames(&full).await, 40);
        let d = probe_duration(&full).await;
        assert!((3.9..=4.1).contains(&d), "完整下载时长 {}", d);

        // 广告过滤移除 B、D 后应为 2 秒 20 帧
        let ad = run_case("ad", vec!["--ad-keyword", "chunk-stream0-00002[.]m4s"]).await;
        assert_eq!(probe_frames(&ad).await, 20);
        let d = probe_duration(&ad).await;
        assert!((1.9..=2.1).contains(&d), "广告过滤后时长 {}", d);

        // 范围保留 B、C、D：3 秒 30 帧，且 PTS 必须连续无 Period 连接空洞
        let range = run_case("range", vec!["--custom-range", "00:01-00:03"]).await;
        assert_eq!(probe_frames(&range).await, 30);
        let d = probe_duration(&range).await;
        assert!((2.9..=3.1).contains(&d), "范围过滤后时长 {}", d);
        let packets = tokio::process::Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-select_streams",
                "v:0",
                "-show_entries",
                "packet=pts_time",
                "-of",
                "csv=p=0",
            ])
            .arg(&range)
            .output()
            .await
            .unwrap();
        let mut pts: Vec<f64> = String::from_utf8_lossy(&packets.stdout)
            .lines()
            .filter_map(|line| line.trim().parse::<f64>().ok())
            .collect();
        pts.sort_by(|a, b| a.partial_cmp(b).unwrap());
        assert_eq!(pts.len(), 30);
        for pair in pts.windows(2) {
            let gap = pair[1] - pair[0];
            assert!(
                gap <= 0.11,
                "范围裁剪跨 Period 拼接后出现时间戳空洞: {} -> {}",
                pair[0],
                pair[1]
            );
        }
    }

    #[tokio::test]
    async fn test_real_ffmpeg_ad_gap_removal_keeps_continuous_timeline() {
        use clap::Parser;
        if which::which("ffmpeg").is_err() || which::which("ffprobe").is_err() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for (name, color, seconds) in [
            ("red", "red", 3),
            ("blue", "blue", 3),
            ("green", "green", 5),
        ] {
            let sub = root.join(name);
            std::fs::create_dir_all(&sub).unwrap();
            let status = tokio::process::Command::new("ffmpeg")
                .args([
                    "-v",
                    "error",
                    "-y",
                    "-f",
                    "lavfi",
                    "-i",
                    &format!("color=c={}:s=64x48:r=10", color),
                    "-t",
                    &seconds.to_string(),
                    "-c:v",
                    "libx264",
                    "-preset",
                    "ultrafast",
                    "-g",
                    "10",
                    "-pix_fmt",
                    "yuv420p",
                    "-f",
                    "dash",
                    "-seg_duration",
                    "1",
                    "-use_template",
                    "1",
                    "-use_timeline",
                    "1",
                ])
                .arg(sub.join("manifest.mpd"))
                .status()
                .await
                .unwrap();
            if !status.success() {
                return;
            }
        }

        let write_mpd = |path: &std::path::Path, periods: &[(&str, usize)]| {
            let total_seconds: usize = periods.iter().map(|(_, count)| *count).sum();
            let mut xml = format!(
                "<MPD type=\"static\" mediaPresentationDuration=\"PT{}S\">\n",
                total_seconds
            );
            for (pi, (prefix, count)) in periods.iter().enumerate() {
                xml.push_str(&format!(
                    "<Period id=\"p{}\" duration=\"PT{}S\"><AdaptationSet mimeType=\"video/mp4\" codecs=\"avc1.42c00a\"><Representation id=\"0\" bandwidth=\"14024\" width=\"64\" height=\"48\"><SegmentList timescale=\"10240\" duration=\"10240\"><Initialization sourceURL=\"{}/init-stream0.m4s\"/>",
                    pi, count, prefix
                ));
                for idx in 1..=*count {
                    xml.push_str(&format!(
                        "<SegmentURL media=\"{}/chunk-stream0-{:05}.m4s\"/>",
                        prefix, idx
                    ));
                }
                xml.push_str("</SegmentList></Representation></AdaptationSet></Period>\n");
            }
            xml.push_str("</MPD>");
            std::fs::write(path, xml).unwrap();
        };

        async fn verify_output(
            file: &std::path::Path,
            expected_frames: usize,
            expected_duration: f64,
        ) {
            let frames_probe = tokio::process::Command::new("ffprobe")
                .args([
                    "-v",
                    "error",
                    "-count_frames",
                    "-select_streams",
                    "v:0",
                    "-show_entries",
                    "stream=nb_read_frames",
                    "-of",
                    "csv=p=0",
                ])
                .arg(file)
                .output()
                .await
                .unwrap();
            let frames: usize = String::from_utf8_lossy(&frames_probe.stdout)
                .trim()
                .parse()
                .unwrap();
            assert_eq!(frames, expected_frames, "帧数不匹配: {:?}", file);
            let duration_probe = tokio::process::Command::new("ffprobe")
                .args([
                    "-v",
                    "error",
                    "-show_entries",
                    "format=duration",
                    "-of",
                    "csv=p=0",
                ])
                .arg(file)
                .output()
                .await
                .unwrap();
            let duration: f64 = String::from_utf8_lossy(&duration_probe.stdout)
                .trim()
                .parse()
                .unwrap();
            assert!(
                (duration - expected_duration).abs() <= 0.15,
                "输出时长不匹配: 预期 {}，实际 {} ({:?})",
                expected_duration,
                duration,
                file
            );
            let packets = tokio::process::Command::new("ffprobe")
                .args([
                    "-v",
                    "error",
                    "-select_streams",
                    "v:0",
                    "-show_entries",
                    "packet=pts_time",
                    "-of",
                    "csv=p=0",
                ])
                .arg(file)
                .output()
                .await
                .unwrap();
            let mut pts: Vec<f64> = String::from_utf8_lossy(&packets.stdout)
                .lines()
                .filter_map(|line| line.trim().parse::<f64>().ok())
                .collect();
            pts.sort_by(|a, b| a.partial_cmp(b).unwrap());
            assert_eq!(pts.len(), expected_frames);
            for pair in pts.windows(2) {
                let gap = pair[1] - pair[0];
                assert!(
                    gap <= 0.11,
                    "时间戳存在空洞: {} -> {} ({:?})",
                    pair[0],
                    pair[1],
                    file
                );
            }
            let decode = tokio::process::Command::new("ffmpeg")
                .args(["-v", "error", "-i"])
                .arg(file)
                .args(["-f", "null", "-"])
                .output()
                .await
                .unwrap();
            assert!(
                decode.status.success() && decode.stderr.is_empty(),
                "解码失败: {}",
                String::from_utf8_lossy(&decode.stderr)
            );
        }

        // 1) 单 Period 删除中间广告分片：A(0s) -> 广告(1s) -> B(2s) => 连续 2 秒
        let single_mpd = root.join("single_ad.mpd");
        write_mpd(&single_mpd, &[("red", 3)]);
        let out_single = root.join("out_single");
        let args = Args::parse_from([
            "m3u8dl",
            single_mpd.to_str().unwrap(),
            "--auto-select",
            "--ad-keyword",
            "chunk-stream0-00002[.]m4s",
            "--save-dir",
            out_single.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp_single").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        Downloader::new(args).await.unwrap().run().await.unwrap();
        verify_output(&out_single.join("single_ad.mp4"), 20, 2.0).await;

        // 2) 双 Period 各自删除中间广告：2 + 2 = 连续 4 秒
        let multi_mpd = root.join("multi_ad.mpd");
        write_mpd(&multi_mpd, &[("red", 3), ("blue", 3)]);
        let out_multi = root.join("out_multi");
        let args = Args::parse_from([
            "m3u8dl",
            multi_mpd.to_str().unwrap(),
            "--auto-select",
            "--ad-keyword",
            "chunk-stream0-00002[.]m4s",
            "--save-dir",
            out_multi.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp_multi").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        Downloader::new(args).await.unwrap().run().await.unwrap();
        verify_output(&out_multi.join("multi_ad.mp4"), 40, 4.0).await;

        // 3) 同一 Period 删除多个不连续广告：保留 1,3,5 三段 => 连续 3 秒
        let gaps_mpd = root.join("multi_gap.mpd");
        write_mpd(&gaps_mpd, &[("green", 5)]);
        let out_gaps = root.join("out_gaps");
        let args = Args::parse_from([
            "m3u8dl",
            gaps_mpd.to_str().unwrap(),
            "--auto-select",
            "--ad-keyword",
            "chunk-stream0-0000[24][.]m4s",
            "--save-dir",
            out_gaps.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp_gaps").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        Downloader::new(args).await.unwrap().run().await.unwrap();
        verify_output(&out_gaps.join("multi_gap.mp4"), 30, 3.0).await;
    }

    #[tokio::test]
    async fn test_real_ffmpeg_hls_discontinuity_and_live_ad_removal_preserve_pts() {
        use clap::Parser;
        if which::which("ffmpeg").is_err() || which::which("ffprobe").is_err() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for (name, color, seconds) in [("red", "red", 3), ("green", "green", 5)] {
            let sub = root.join(name);
            std::fs::create_dir_all(&sub).unwrap();
            let status = tokio::process::Command::new("ffmpeg")
                .args([
                    "-v",
                    "error",
                    "-y",
                    "-f",
                    "lavfi",
                    "-i",
                    &format!("color=c={}:s=64x48:r=10", color),
                    "-t",
                    &seconds.to_string(),
                    "-c:v",
                    "libx264",
                    "-preset",
                    "ultrafast",
                    "-g",
                    "10",
                    "-pix_fmt",
                    "yuv420p",
                    "-f",
                    "dash",
                    "-seg_duration",
                    "1",
                    "-use_template",
                    "1",
                    "-use_timeline",
                    "1",
                ])
                .arg(sub.join("manifest.mpd"))
                .status()
                .await
                .unwrap();
            if !status.success() {
                return;
            }
        }

        // 1) 带 EXT-X-DISCONTINUITY 的 HLS 点播：三个分段各属不同 MediaPart，
        //    删除中间广告部分后也应输出连续 2 秒
        std::fs::write(
            root.join("disc_ad.m3u8"),
            "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-MAP:URI=\"red/init-stream0.m4s\"\n#EXTINF:1,\nred/chunk-stream0-00001.m4s\n#EXT-X-DISCONTINUITY\n#EXTINF:1,\nred/chunk-stream0-00002.m4s\n#EXT-X-DISCONTINUITY\n#EXTINF:1,\nred/chunk-stream0-00003.m4s\n#EXT-X-ENDLIST\n",
        )
        .unwrap();
        let out_disc = root.join("out_disc");
        let args = Args::parse_from([
            "m3u8dl",
            root.join("disc_ad.m3u8").to_str().unwrap(),
            "--auto-select",
            "--ad-keyword",
            "chunk-stream0-00002[.]m4s",
            "--save-dir",
            out_disc.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp_disc").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        Downloader::new(args).await.unwrap().run().await.unwrap();
        assert_continuous_media_file(&out_disc.join("disc_ad.mp4"), 20, 2.0).await;

        // 2) HLS 直播 fMP4：5 秒清单删除第 2、4 秒广告，剩余 3 秒必须 PTS 连续
        let live_manifest = root.join("live_ad.m3u8");
        let initial_manifest = "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:0.2\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-MAP:URI=\"green/init-stream0.m4s\"\n#EXTINF:1,\ngreen/chunk-stream0-00001.m4s\n#EXTINF:1,\ngreen/chunk-stream0-00002.m4s\n#EXTINF:1,\ngreen/chunk-stream0-00003.m4s\n#EXTINF:1,\ngreen/chunk-stream0-00004.m4s\n#EXTINF:1,\ngreen/chunk-stream0-00005.m4s\n";
        std::fs::write(&live_manifest, initial_manifest).unwrap();
        let writer_manifest = live_manifest.clone();
        let writer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            std::fs::write(
                &writer_manifest,
                format!("{}#EXT-X-ENDLIST\n", initial_manifest),
            )
            .unwrap();
        });
        let out_live = root.join("out_live");
        let args = Args::parse_from([
            "m3u8dl",
            live_manifest.to_str().unwrap(),
            "--auto-select",
            "--live-record-limit",
            "3",
            "--ad-keyword",
            "chunk-stream0-0000[24][.]m4s",
            "--save-dir",
            out_live.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp_live").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        Downloader::new(args).await.unwrap().run().await.unwrap();
        writer.await.unwrap();
        assert_continuous_media_file(&out_live.join("live_ad.mp4"), 30, 3.0).await;
    }

    #[tokio::test]
    async fn test_real_ffmpeg_hls_discontinuity_same_init_timestamp_reset() {
        use clap::Parser;
        if which::which("ffmpeg").is_err() || which::which("ffprobe").is_err() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for (sub, color) in [("red", "red"), ("blue", "blue")] {
            let out_dir = root.join(sub);
            std::fs::create_dir_all(&out_dir).unwrap();
            let status = tokio::process::Command::new("ffmpeg")
                .args([
                    "-v",
                    "error",
                    "-y",
                    "-f",
                    "lavfi",
                    "-i",
                    &format!("color=c={}:s=64x48:r=10", color),
                    "-t",
                    "1",
                    "-c:v",
                    "libx264",
                    "-preset",
                    "ultrafast",
                    "-g",
                    "10",
                    "-pix_fmt",
                    "yuv420p",
                    "-f",
                    "dash",
                    "-seg_duration",
                    "1",
                    "-use_template",
                    "1",
                    "-use_timeline",
                    "1",
                ])
                .arg(out_dir.join("manifest.mpd"))
                .status()
                .await
                .unwrap();
            if !status.success() {
                return;
            }
        }
        // 两个 Period 共用逐字节相同的初始化段，但第二段媒体时间戳从零开始
        std::fs::copy(root.join("red/init-stream0.m4s"), root.join("i0.mp4")).unwrap();
        let manifest_content = "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:1\n#EXT-X-MAP:URI=\"i0.mp4\"\n#EXTINF:1,\nred/chunk-stream0-00001.m4s\n#EXT-X-DISCONTINUITY\n#EXTINF:1,\nblue/chunk-stream0-00001.m4s\n";
        std::fs::write(
            root.join("disc.m3u8"),
            format!("{}#EXT-X-ENDLIST\n", manifest_content),
        )
        .unwrap();

        for (tag, extra) in [("default", None), ("binary", Some("--binary-merge"))] {
            let out_dir = root.join(format!("out_{}", tag));
            let tmp_dir = root.join(format!("tmp_{}", tag));
            let out_s = out_dir.to_string_lossy().into_owned();
            let tmp_s = tmp_dir.to_string_lossy().into_owned();
            let manifest_s = root.join("disc.m3u8").to_string_lossy().into_owned();
            let mut argv = vec![
                "m3u8dl",
                manifest_s.as_str(),
                "--auto-select",
                "--save-dir",
                out_s.as_str(),
                "--tmp-dir",
                tmp_s.as_str(),
                "--write-meta-json",
                "false",
                "--no-log",
            ];
            if let Some(extra) = extra {
                argv.push(extra);
            }
            let args = Args::parse_from(argv);
            Downloader::new(args).await.unwrap().run().await.unwrap();
            assert_continuous_media_file(&out_dir.join("disc.mp4"), 20, 2.0).await;
        }

        // 直播场景：EXT-X-DISCONTINUITY 展平后仍必须保留断点并规范化时间戳
        let live_manifest = root.join("live_disc.m3u8");
        let live_content =
            manifest_content.replace("#EXT-X-TARGETDURATION:1", "#EXT-X-TARGETDURATION:0.2");
        std::fs::write(&live_manifest, &live_content).unwrap();
        let writer_manifest = live_manifest.clone();
        let writer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            std::fs::write(
                &writer_manifest,
                format!("{}#EXT-X-ENDLIST\n", live_content),
            )
            .unwrap();
        });
        let out_live = root.join("out_live");
        let args = Args::parse_from([
            "m3u8dl",
            live_manifest.to_str().unwrap(),
            "--auto-select",
            "--live-record-limit",
            "3",
            "--save-dir",
            out_live.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp_live").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        Downloader::new(args).await.unwrap().run().await.unwrap();
        writer.await.unwrap();
        assert_continuous_media_file(&out_live.join("live_disc.mp4"), 20, 2.0).await;
    }

    #[tokio::test]
    async fn test_real_ffmpeg_live_discontinuity_long_gop_preserves_run() {
        use clap::Parser;
        if which::which("ffmpeg").is_err() || which::which("ffprobe").is_err() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let generate = |name: &str, input: &str, duration: u32| {
            let root = root.to_path_buf();
            let name = name.to_string();
            let input = input.to_string();
            async move {
                let out_dir = root.join(&name);
                std::fs::create_dir_all(&out_dir).unwrap();
                let status = tokio::process::Command::new("ffmpeg")
                    .args([
                        "-v",
                        "error",
                        "-y",
                        "-f",
                        "lavfi",
                        "-i",
                        &input,
                        "-t",
                        &duration.to_string(),
                        "-c:v",
                        "libx264",
                        "-preset",
                        "ultrafast",
                        "-g",
                        "30",
                        "-keyint_min",
                        "30",
                        "-sc_threshold",
                        "0",
                        "-pix_fmt",
                        "yuv420p",
                        "-f",
                        "hls",
                        "-hls_time",
                        "1",
                        "-hls_flags",
                        "split_by_time",
                        "-hls_list_size",
                        "0",
                        "-hls_segment_type",
                        "fmp4",
                        "-hls_fmp4_init_filename",
                        "init.mp4",
                        "-hls_segment_filename",
                        "seg%03d.m4s",
                        "index.m3u8",
                    ])
                    .current_dir(&out_dir)
                    .status()
                    .await
                    .unwrap();
                status.success()
            }
        };
        if !generate("a", "color=c=red:s=64x48:r=10", 1).await {
            return;
        }
        if !generate("b", "testsrc2=size=64x48:rate=10", 3).await {
            return;
        }
        // 1 秒 A + 断点后共享同一 GOP 的 3 秒 B1/B2/B3
        std::fs::copy(root.join("a/init.mp4"), root.join("shared-init.mp4")).unwrap();

        let full_live_content = "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:0.2\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-MAP:URI=\"shared-init.mp4\"\n#EXTINF:1,\na/seg000.m4s\n#EXT-X-DISCONTINUITY\n#EXTINF:1,\nb/seg000.m4s\n#EXTINF:1,\nb/seg001.m4s\n#EXTINF:1,\nb/seg002.m4s\n";

        // 1) 直播初始清单就包含断点
        let manifest = root.join("live_init.m3u8");
        std::fs::write(&manifest, full_live_content).unwrap();
        let writer_manifest = manifest.clone();
        let writer_content = full_live_content.to_string();
        let writer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            std::fs::write(
                &writer_manifest,
                format!("{}#EXT-X-ENDLIST\n", writer_content),
            )
            .unwrap();
        });
        let out_init = root.join("out_init");
        let args = Args::parse_from([
            "m3u8dl",
            manifest.to_str().unwrap(),
            "--auto-select",
            "--live-record-limit",
            "3",
            "--save-dir",
            out_init.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp_init").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        Downloader::new(args).await.unwrap().run().await.unwrap();
        writer.await.unwrap();
        assert_continuous_media_file(&out_init.join("live_init.mp4"), 40, 4.0).await;

        // 2) 直播刷新时才出现断点及后续长 GOP 分片
        let refresh_manifest = root.join("live_refresh.m3u8");
        let initial_content = "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:0.2\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-MAP:URI=\"shared-init.mp4\"\n#EXTINF:1,\na/seg000.m4s\n";
        std::fs::write(&refresh_manifest, initial_content).unwrap();
        let writer_manifest = refresh_manifest.clone();
        let writer_content = format!("{}#EXT-X-ENDLIST\n", full_live_content);
        let writer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            std::fs::write(&writer_manifest, writer_content).unwrap();
        });
        let out_refresh = root.join("out_refresh");
        let args = Args::parse_from([
            "m3u8dl",
            refresh_manifest.to_str().unwrap(),
            "--auto-select",
            "--live-record-limit",
            "3",
            "--save-dir",
            out_refresh.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp_refresh").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        Downloader::new(args).await.unwrap().run().await.unwrap();
        writer.await.unwrap();
        assert_continuous_media_file(&out_refresh.join("live_refresh.mp4"), 40, 4.0).await;
    }

    #[tokio::test]
    async fn test_local_mss_downloads_generated_init_and_segments() {
        use clap::Parser;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        // 构造包含 moof->traf->tfhd(track_ID=1) 的最小 MSS 分片
        fn make_box(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
            let mut out = Vec::new();
            out.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
            out.extend_from_slice(kind);
            out.extend_from_slice(payload);
            out
        }
        let tfhd = make_box(b"tfhd", &[0, 0, 0, 0, 0, 0, 0, 1]);
        let moof = make_box(b"moof", &make_box(b"traf", &tfhd));
        let mut fragment = moof.clone();
        fragment.extend_from_slice(&make_box(b"mdat", b"FRAGMENT"));
        std::fs::write(root.join("seg.mp4"), &fragment).unwrap();
        std::fs::write(
            root.join("manifest.ism"),
            r#"<SmoothStreamingMedia Duration="20000000" TimeScale="10000000">
  <StreamIndex Type="audio" Name="audio" Url="seg.mp4">
    <QualityLevel Index="0" Bitrate="128000" FourCC="AACL" SamplingRate="48000" Channels="2" BitsPerSample="16"/>
    <c t="0" d="10000000"/>
  </StreamIndex>
</SmoothStreamingMedia>"#,
        )
        .unwrap();
        let out_dir = root.join("out");
        let args = Args::parse_from([
            "m3u8dl",
            root.join("manifest.ism").to_str().unwrap(),
            "--auto-select",
            "--binary-merge",
            "--save-dir",
            out_dir.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        Downloader::new(args).await.unwrap().run().await.unwrap();
        let output = std::fs::read(out_dir.join("manifest.m4a")).unwrap();
        assert_eq!(&output[4..8], b"ftyp");
        assert!(output.windows(8).any(|w| w == b"FRAGMENT"));
        // 合并输出包含重新生成的初始化段和原始 moof 分片
        assert!(output.windows(4).any(|w| w == b"moof"));
    }

    #[tokio::test]
    #[allow(clippy::regex_creation_in_loops)]
    async fn test_real_ffmpeg_mss_download_mux_and_decode() {
        use clap::Parser;
        if which::which("ffmpeg").is_err() || which::which("ffprobe").is_err() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mss_dir = root.join("mss");
        let status = tokio::process::Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=160x90:rate=15",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000",
                "-t",
                "4",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-g",
                "15",
                "-b:v",
                "300k",
                "-c:a",
                "aac",
                "-ac",
                "2",
                "-b:a",
                "64k",
                "-min_frag_duration",
                "1000000",
                "-f",
                "smoothstreaming",
            ])
            .arg(&mss_dir)
            .status()
            .await
            .unwrap();
        if !status.success() {
            return;
        }
        let manifest = mss_dir.join("Manifest");
        let mut content = std::fs::read_to_string(&manifest).unwrap();
        // FFmpeg 的 smoothstreaming 清单省略首个分片非零起始时间，按实际文件名补齐 t 属性
        for stream_type in ["video", "audio"] {
            let block_re = Regex::new(&format!(
                r#"(?s)<StreamIndex[^>]*Type="{}".*?</StreamIndex>"#,
                stream_type
            ))
            .unwrap();
            let Some(block_match) = block_re.find(&content) else {
                continue;
            };
            let block = block_match.as_str().to_string();
            let Some(bitrate_cap) = Regex::new(r#"Bitrate="(\d+)""#).unwrap().captures(&block)
            else {
                continue;
            };
            let bitrate = &bitrate_cap[1];
            let level_dir = mss_dir.join(format!("QualityLevels({})", bitrate));
            let prefix = format!("Fragments({}=", stream_type);
            let mut first_ts: Option<(u64, String)> = None;
            if let Ok(entries) = std::fs::read_dir(&level_dir) {
                for entry in entries.flatten() {
                    let name = entry.file_name().to_string_lossy().to_string();
                    if let Some(rest) = name.strip_prefix(&prefix) {
                        if let Some(ts) = rest.strip_suffix(')') {
                            if let Ok(ts_val) = ts.parse::<u64>() {
                                if first_ts.as_ref().map(|(v, _)| ts_val < *v).unwrap_or(true) {
                                    first_ts = Some((ts_val, ts.to_string()));
                                }
                            }
                        }
                    }
                }
            }
            let first_ts = first_ts.map(|(_, ts)| ts);
            if let Some(ts) = first_ts {
                if ts != "0" {
                    let patched = block.replacen("<c ", &format!("<c t=\"{}\" ", ts), 1);
                    content = content.replacen(&block, &patched, 1);
                }
            }
        }
        let patched_manifest = mss_dir.join("Patched.xml");
        std::fs::write(&patched_manifest, content).unwrap();

        let out_dir = root.join("out");
        let args = Args::parse_from([
            "m3u8dl",
            patched_manifest.to_str().unwrap(),
            "--auto-select",
            "-M",
            "--save-dir",
            out_dir.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        Downloader::new(args).await.unwrap().run().await.unwrap();
        let output = out_dir.join("Patched.mp4");
        assert!(output.exists());
        let probe = tokio::process::Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                "stream=codec_type,codec_name,duration,nb_frames",
                "-of",
                "default=nw=1",
            ])
            .arg(&output)
            .output()
            .await
            .unwrap();
        assert!(probe.status.success());
        let text = String::from_utf8_lossy(&probe.stdout);
        assert!(text.contains("codec_name=h264"), "{}", text);
        assert!(text.contains("codec_name=aac"), "{}", text);
        assert!(text.contains("nb_frames=60"), "{}", text);
        let decode = tokio::process::Command::new("ffmpeg")
            .args(["-v", "error", "-i"])
            .arg(&output)
            .args(["-f", "null", "-"])
            .output()
            .await
            .unwrap();
        assert!(
            decode.status.success() && decode.stderr.is_empty(),
            "MSS 混流输出解码失败: {}",
            String::from_utf8_lossy(&decode.stderr)
        );

        // 仅下载前两个分片并使用二进制合并，初始化段时长必须按保留分片重新计算
        let out_range = root.join("out_range");
        let args = Args::parse_from([
            "m3u8dl",
            patched_manifest.to_str().unwrap(),
            "--auto-select",
            "--binary-merge",
            "--custom-range",
            "0-1",
            "--save-dir",
            out_range.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp_range").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        Downloader::new(args).await.unwrap().run().await.unwrap();
        let range_video = out_range.join("Patched_0.mp4");
        let range_audio = out_range.join("Patched_1.m4a");
        assert!(range_video.exists(), "缺少 {} ", range_video.display());
        assert!(range_audio.exists(), "缺少 {}", range_audio.display());

        let video_probe = tokio::process::Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-count_frames",
                "-select_streams",
                "v:0",
                "-show_entries",
                "stream=nb_read_frames",
                "-of",
                "csv=p=0",
            ])
            .arg(&range_video)
            .output()
            .await
            .unwrap();
        let frames: usize = String::from_utf8_lossy(&video_probe.stdout)
            .trim()
            .parse()
            .unwrap();
        assert!((29..=30).contains(&frames), "range frames={}", frames);
        for file in [&range_video, &range_audio] {
            let dur_probe = tokio::process::Command::new("ffprobe")
                .args([
                    "-v",
                    "error",
                    "-show_entries",
                    "format=duration",
                    "-of",
                    "csv=p=0",
                ])
                .arg(file)
                .output()
                .await
                .unwrap();
            let duration: f64 = String::from_utf8_lossy(&dur_probe.stdout)
                .trim()
                .parse()
                .unwrap();
            assert!(
                (1.8..=2.2).contains(&duration),
                "范围二进制合并时长异常 {:?}: {}",
                file,
                duration
            );
        }

        // 时间范围 00:02-00:03（15fps）：以视频选中区间为主时间轴匹配音频，混流后时长一致
        let out_time_range = root.join("out_time_range");
        let args = Args::parse_from([
            "m3u8dl",
            patched_manifest.to_str().unwrap(),
            "--auto-select",
            "-M",
            "--custom-range",
            "00:02-00:03",
            "--save-dir",
            out_time_range.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp_time_range").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        Downloader::new(args).await.unwrap().run().await.unwrap();
        let muxed = out_time_range.join("Patched.mp4");
        assert!(muxed.exists(), "缺少 {}", muxed.display());
        let probe = tokio::process::Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                "stream=codec_type,duration,nb_frames",
                "-of",
                "default=nw=1",
            ])
            .arg(&muxed)
            .output()
            .await
            .unwrap();
        assert!(probe.status.success());
        let probe_text = String::from_utf8_lossy(&probe.stdout);
        let video_duration = probe_text
            .lines()
            .find_map(|line| line.strip_prefix("duration="))
            .and_then(|v| v.parse::<f64>().ok())
            .unwrap();
        let audio_duration = probe_text
            .lines()
            .filter_map(|line| line.strip_prefix("duration="))
            .nth(1)
            .and_then(|v| v.parse::<f64>().ok())
            .unwrap();
        assert!(
            !probe_text.contains("nb_frames=N/A"),
            "缺少帧数信息: {}",
            probe_text
        );
        let video_frames: usize = probe_text
            .lines()
            .find_map(|line| line.strip_prefix("nb_frames="))
            .and_then(|v| v.parse().ok())
            .unwrap();
        assert_eq!(video_frames, 30, "时间范围视频帧数异常: {}", probe_text);
        assert!(
            (video_duration - 2.0).abs() < 0.1,
            "时间范围视频时长异常: {}",
            video_duration
        );
        assert!(
            (audio_duration - 2.0).abs() < 0.1,
            "时间范围音频时长异常: {}",
            audio_duration
        );
        assert!(
            (video_duration - audio_duration).abs() < 0.1,
            "时间范围混流音视频时长不一致: video={} audio={}",
            video_duration,
            audio_duration
        );
        let decode = tokio::process::Command::new("ffmpeg")
            .args(["-v", "error", "-i"])
            .arg(&muxed)
            .args(["-f", "null", "-"])
            .output()
            .await
            .unwrap();
        assert!(
            decode.status.success() && decode.stderr.is_empty(),
            "时间范围 MSS 混流输出解码失败: {}",
            String::from_utf8_lossy(&decode.stderr)
        );
    }

    #[tokio::test]
    async fn test_explicit_select_mismatch_returns_error() {
        use clap::Parser;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("manifest.ism"),
            r#"<SmoothStreamingMedia Duration="20000000" TimeScale="10000000">
  <StreamIndex Type="video" Name="video" Url="QualityLevels({bitrate})/Fragments(video={start time})">
    <QualityLevel Index="0" Bitrate="300000" FourCC="H264" MaxWidth="160" MaxHeight="90" CodecPrivateData="000000016742001e9a740b5fc904000003000400000300f03c60c6580000000168ce3880"/>
    <QualityLevel Index="1" Bitrate="100000" FourCC="WVC1" MaxWidth="160" MaxHeight="90"/>
    <c t="0" d="10000000" r="2"/>
  </StreamIndex>
  <StreamIndex Type="audio" Name="audio" Language="eng" Url="QualityLevels({bitrate})/Fragments(audio={start time})">
    <QualityLevel Index="0" Bitrate="64000" FourCC="AACL" SamplingRate="48000" Channels="2"/>
    <c t="0" d="10000000" r="2"/>
  </StreamIndex>
</SmoothStreamingMedia>"#,
        )
        .unwrap();
        // 明确指定被跳过的不支持视频编码，必须报错而不是只输出音频
        let args = Args::parse_from([
            "m3u8dl",
            root.join("manifest.ism").to_str().unwrap(),
            "--auto-select",
            "--select-video",
            "WVC1",
            "-M",
            "--skip-download",
            "--save-dir",
            root.join("out").to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        let err = Downloader::new(args)
            .await
            .unwrap()
            .run()
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("--select-video"),
            "应提示未匹配到视频流，实际错误: {}",
            err
        );

        // 明确指定不存在的音频语言也必须报错
        let args = Args::parse_from([
            "m3u8dl",
            root.join("manifest.ism").to_str().unwrap(),
            "--auto-select",
            "--select-audio",
            "lang=fr",
            "--save-dir",
            root.join("out2").to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp2").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        let err = Downloader::new(args)
            .await
            .unwrap()
            .run()
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("--select-audio"),
            "应提示未匹配到音频流，实际错误: {}",
            err
        );
    }

    #[tokio::test]
    async fn test_hls_vtt_subtitle_merge_srt_conversion_and_range_shift() {
        use clap::Parser;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for (i, (start, end, payload)) in [
            (250, 1000, "First cue"),
            (2250, 3000, "Second cue"),
            (4250, 5000, "Third cue"),
        ]
        .into_iter()
        .enumerate()
        {
            let vtt = format!(
                "WEBVTT\n\n{} --> {} line:90%\n{}\n",
                crate::subtitle::format_timestamp(start as f64 / 1000.0, '.'),
                crate::subtitle::format_timestamp(end as f64 / 1000.0, '.'),
                payload
            );
            std::fs::write(root.join(format!("sub{}.vtt", i)), vtt).unwrap();
        }
        std::fs::write(
            root.join("subs.m3u8"),
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\nsub0.vtt\n#EXTINF:2,\nsub1.vtt\n#EXTINF:2,\nsub2.vtt\n#EXT-X-ENDLIST\n",
        )
        .unwrap();

        // 默认 --sub-format srt：把 VTT 合并转换为 SRT
        let out_srt = root.join("out_srt");
        let args = Args::parse_from([
            "m3u8dl",
            root.join("subs.m3u8").to_str().unwrap(),
            "--auto-select",
            "--sub-only",
            "--save-dir",
            out_srt.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp_srt").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        Downloader::new(args).await.unwrap().run().await.unwrap();
        let srt = std::fs::read_to_string(out_srt.join("subs.srt")).unwrap();
        assert!(
            srt.contains("1\n00:00:00,250 --> 00:00:01,000\nFirst cue"),
            "{}",
            srt
        );
        assert!(
            srt.contains("2\n00:00:02,250 --> 00:00:03,000\nSecond cue"),
            "{}",
            srt
        );
        assert!(
            srt.contains("3\n00:00:04,250 --> 00:00:05,000\nThird cue"),
            "{}",
            srt
        );

        // --sub-format vtt：输出 VTT 并保留设置
        let out_vtt = root.join("out_vtt");
        let args = Args::parse_from([
            "m3u8dl",
            root.join("subs.m3u8").to_str().unwrap(),
            "--auto-select",
            "--sub-only",
            "--sub-format",
            "vtt",
            "--save-dir",
            out_vtt.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp_vtt").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        Downloader::new(args).await.unwrap().run().await.unwrap();
        let vtt = std::fs::read_to_string(out_vtt.join("subs.vtt")).unwrap();
        assert!(vtt.starts_with("WEBVTT"), "{}", vtt);
        assert!(
            vtt.contains("00:00:00.250 --> 00:00:01.000 line:90%"),
            "{}",
            vtt
        );
        assert!(vtt.contains("Third cue"), "{}", vtt);

        // 分片序号范围 1-2：跳过前 2 秒，输出时间轴应向前平移 2 秒
        let out_range = root.join("out_range");
        let args = Args::parse_from([
            "m3u8dl",
            root.join("subs.m3u8").to_str().unwrap(),
            "--auto-select",
            "--sub-only",
            "--custom-range",
            "1-2",
            "--save-dir",
            out_range.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp_range").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        Downloader::new(args).await.unwrap().run().await.unwrap();
        let srt = std::fs::read_to_string(out_range.join("subs.srt")).unwrap();
        assert!(!srt.contains("First cue"), "{}", srt);
        assert!(srt.contains("00:00:00,250 --> 00:00:01,000"), "{}", srt);
        assert!(srt.contains("00:00:02,250 --> 00:00:03,000"), "{}", srt);
    }

    #[tokio::test]
    async fn test_hls_ttml_subtitle_parse_italic_and_timeline_shift() {
        use clap::Parser;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let make_ttml = |begin: &str, end: &str, text: &str| {
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<tt xmlns="http://www.w3.org/ns/ttml" xmlns:tts="http://www.w3.org/ns/ttml#styling">
<body><div><p begin="{}" end="{}"><span tts:fontStyle="italic">{}</span><br/><span>Line 2</span></p></div></body></tt>"#,
                begin, end, text
            )
        };
        std::fs::write(
            root.join("s0.ttml"),
            make_ttml("00:00:00.500", "00:00:01.200", "Hello"),
        )
        .unwrap();
        std::fs::write(
            root.join("s1.ttml"),
            make_ttml("00:00:00.800", "00:00:01.500", "World"),
        )
        .unwrap();
        std::fs::write(
            root.join("ttml.m3u8"),
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\ns0.ttml\n#EXTINF:2,\ns1.ttml\n#EXT-X-ENDLIST\n",
        )
        .unwrap();
        let out = root.join("out");
        let args = Args::parse_from([
            "m3u8dl",
            root.join("ttml.m3u8").to_str().unwrap(),
            "--auto-select",
            "--sub-only",
            "--sub-format",
            "vtt",
            "--save-dir",
            out.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        Downloader::new(args).await.unwrap().run().await.unwrap();
        let vtt = std::fs::read_to_string(out.join("ttml.vtt")).unwrap();
        assert!(vtt.contains("00:00:00.500 --> 00:00:01.200"), "{}", vtt);
        assert!(vtt.contains("<i>Hello</i>\nLine 2"), "{}", vtt);
        // 第二段本地 0.8 秒按前一段时长 2 秒平移后为 2.8 秒
        assert!(vtt.contains("00:00:02.800 --> 00:00:03.500"), "{}", vtt);
        assert!(vtt.contains("<i>World</i>\nLine 2"), "{}", vtt);
    }

    fn test_tfhd(track_id: u32, default_duration: u32) -> Vec<u8> {
        let mut body = vec![0u8, 0, 0, 0x08];
        body.extend_from_slice(&track_id.to_be_bytes());
        body.extend_from_slice(&default_duration.to_be_bytes());
        test_mp4_box(b"tfhd", &body)
    }

    fn test_mp4_box(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(payload.len() + 8);
        out.extend_from_slice(&((payload.len() + 8) as u32).to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(payload);
        out
    }

    fn test_full_box(kind: &[u8; 4], version: u8, flags: u32, body: &[u8]) -> Vec<u8> {
        let mut payload = vec![version];
        payload.extend_from_slice(&flags.to_be_bytes()[1..]);
        payload.extend_from_slice(body);
        test_mp4_box(kind, &payload)
    }

    fn test_wvtt_init(timescale: u32) -> Vec<u8> {
        let mut mdhd = vec![0u8, 0, 0, 0];
        mdhd.extend_from_slice(&0u32.to_be_bytes());
        mdhd.extend_from_slice(&0u32.to_be_bytes());
        mdhd.extend_from_slice(&timescale.to_be_bytes());
        mdhd.extend_from_slice(&10000u32.to_be_bytes());
        let mdhd = test_mp4_box(b"mdhd", &mdhd);
        let mut entry = vec![0u8; 78];
        entry.extend_from_slice(b"wvtt");
        let entry = test_mp4_box(b"wvtt", &entry);
        let mut stsd_body = vec![0u8, 0, 0, 0];
        stsd_body.extend_from_slice(&1u32.to_be_bytes());
        stsd_body.extend_from_slice(&entry);
        let stsd = test_mp4_box(b"stsd", &stsd_body);
        let stbl = test_mp4_box(b"stbl", &stsd);
        let minf = test_mp4_box(b"minf", &stbl);
        let mdia = test_mp4_box(b"mdia", &[mdhd, minf].concat());
        test_mp4_box(b"moov", &test_mp4_box(b"trak", &mdia))
    }

    fn test_wvtt_segment(base_time: u32, duration: u32, payload: &str) -> Vec<u8> {
        let tfdt = test_full_box(b"tfdt", 0, 0, &base_time.to_be_bytes());
        let tfhd = test_tfhd(1, duration);
        let payl = test_mp4_box(b"payl", payload.as_bytes());
        let sttg = test_mp4_box(b"sttg", b"align:start");
        let vttc = test_mp4_box(b"vttc", &[payl, sttg].concat());
        let mut trun_body = vec![0u8, 0, 0, 0];
        trun_body.extend_from_slice(&1u32.to_be_bytes());
        trun_body.extend_from_slice(&(vttc.len() as u32).to_be_bytes());
        let trun = test_mp4_box(b"trun", &trun_body);
        let traf = test_mp4_box(b"traf", &[tfdt, tfhd, trun].concat());
        let moof = test_mp4_box(b"moof", &traf);
        let mdat = test_mp4_box(b"mdat", &vttc);
        [moof, mdat].concat()
    }

    #[tokio::test]
    async fn test_hls_mp4_wvtt_subtitle_extract_and_convert_to_srt() {
        use clap::Parser;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("init.mp4"), test_wvtt_init(1000)).unwrap();
        std::fs::write(root.join("s0.m4s"), test_wvtt_segment(500, 500, "Hello")).unwrap();
        std::fs::write(root.join("s1.m4s"), test_wvtt_segment(2500, 700, "World")).unwrap();
        std::fs::write(
            root.join("subs.m3u8"),
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:2,\ns0.m4s\n#EXTINF:2,\ns1.m4s\n#EXT-X-ENDLIST\n",
        )
        .unwrap();
        let master = root.join("master.m3u8");
        std::fs::write(
            &master,
            "#EXTM3U\n#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"s\",NAME=\"English\",LANGUAGE=\"en\",URI=\"subs.m3u8\"\n",
        )
        .unwrap();
        let out = root.join("out");
        let args = Args::parse_from([
            "m3u8dl",
            master.to_str().unwrap(),
            "--auto-select",
            "--sub-only",
            "--save-dir",
            out.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        Downloader::new(args).await.unwrap().run().await.unwrap();
        let srt = std::fs::read_to_string(out.join("master.srt")).unwrap();
        assert!(srt.contains("00:00:00,500 --> 00:00:01,000"), "{}", srt);
        assert!(srt.contains("00:00:02,500 --> 00:00:03,200"), "{}", srt);
        assert!(srt.contains("Hello") && srt.contains("World"), "{}", srt);
    }

    #[tokio::test]
    async fn test_real_ffmpeg_hls_subtitle_timestamp_map_uses_media_origin() {
        use clap::Parser;
        if which::which("ffmpeg").is_err() || which::which("ffprobe").is_err() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let media = root.join("media");
        std::fs::create_dir_all(&media).unwrap();
        let status = tokio::process::Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=160x90:rate=25",
                "-t",
                "4",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-g",
                "25",
                "-output_ts_offset",
                "100",
                "-f",
                "hls",
                "-hls_time",
                "2",
                "-hls_list_size",
                "0",
                "-hls_segment_filename",
                media.join("v%d.ts").to_str().unwrap(),
            ])
            .arg(media.join("video.m3u8"))
            .status()
            .await
            .unwrap();
        assert!(status.success());
        // 读取 FFmpeg 实际生成的首个 TS PTS，用它构造与媒体时钟一致的 MPEGTS 映射锚点
        let first_pts_out = tokio::process::Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                "format=start_time",
                "-of",
                "default=nw=1:nk=1",
            ])
            .arg(media.join("v0.ts"))
            .output()
            .await
            .unwrap();
        let first_pts: f64 = String::from_utf8_lossy(&first_pts_out.stdout)
            .trim()
            .parse()
            .unwrap();
        assert!(first_pts > 90.0, "测试媒体应携带大起始 PTS: {}", first_pts);
        let mpegts_anchor = (first_pts * 90000.0).round() as u64;
        for (i, local_start, local_end, payload) in
            [(0, 0.5, 1.0, "Mapped cue 0"), (1, 2.5, 3.0, "Mapped cue 1")]
        {
            let vtt = format!(
                "WEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:{}\n\n{} --> {}\n{}\n",
                mpegts_anchor,
                crate::subtitle::format_timestamp(local_start, '.'),
                crate::subtitle::format_timestamp(local_end, '.'),
                payload
            );
            std::fs::write(media.join(format!("sub{}.vtt", i)), vtt).unwrap();
        }
        std::fs::write(
            media.join("subs.m3u8"),
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\nsub0.vtt\n#EXTINF:2,\nsub1.vtt\n#EXT-X-ENDLIST\n",
        )
        .unwrap();
        let master = media.join("master.m3u8");
        std::fs::write(
            &master,
            "#EXTM3U\n#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"s\",NAME=\"English\",LANGUAGE=\"en\",URI=\"subs.m3u8\"\n#EXT-X-STREAM-INF:BANDWIDTH=300000,RESOLUTION=160x90,CODECS=\"avc1.64001e\",SUBTITLES=\"s\"\nvideo.m3u8\n",
        )
        .unwrap();
        let out = root.join("out");
        let args = Args::parse_from([
            "m3u8dl",
            master.to_str().unwrap(),
            "--auto-select",
            "--save-dir",
            out.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        Downloader::new(args).await.unwrap().run().await.unwrap();
        let srt_path = std::fs::read_dir(&out)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .find(|p| p.extension().and_then(|e| e.to_str()) == Some("srt"))
            .expect("缺少字幕输出文件");
        let srt = std::fs::read_to_string(&srt_path).unwrap();
        assert!(srt.contains("00:00:00,500 --> 00:00:01,000"), "{}", srt);
        assert!(srt.contains("00:00:02,500 --> 00:00:03,000"), "{}", srt);
        assert!(!srt.contains("00:01:40"), "字幕未按媒体原点修正: {}", srt);
    }

    #[tokio::test]
    async fn test_hls_subtitle_auto_fix_disabled_preserves_raw_segments() {
        use clap::Parser;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let vtt0 = "WEBVTT\n\n00:00:00.500 --> 00:00:01.000\nOne\n";
        let vtt1 = "WEBVTT\n\n00:00:02.500 --> 00:00:03.000\nTwo\n";
        std::fs::write(root.join("s0.vtt"), vtt0).unwrap();
        std::fs::write(root.join("s1.vtt"), vtt1).unwrap();
        std::fs::write(
            root.join("subs.m3u8"),
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\ns0.vtt\n#EXTINF:2,\ns1.vtt\n#EXT-X-ENDLIST\n",
        )
        .unwrap();
        let out = root.join("out");
        let args = Args::parse_from([
            "m3u8dl",
            root.join("subs.m3u8").to_str().unwrap(),
            "--auto-select",
            "--sub-only",
            "--auto-subtitle-fix",
            "false",
            "--save-dir",
            out.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        Downloader::new(args).await.unwrap().run().await.unwrap();
        let raw = std::fs::read(out.join("subs.vtt")).unwrap();
        assert_eq!(raw, format!("{}{}", vtt0, vtt1).into_bytes());
    }

    #[tokio::test]
    async fn test_real_ffmpeg_hls_multi_language_subtitle_mux() {
        use clap::Parser;
        if which::which("ffmpeg").is_err() || which::which("ffprobe").is_err() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let media = root.join("media");
        std::fs::create_dir_all(&media).unwrap();

        // 视频 HLS
        let status = tokio::process::Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=160x90:rate=25",
                "-t",
                "4",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-g",
                "25",
                "-f",
                "hls",
                "-hls_time",
                "2",
                "-hls_list_size",
                "0",
                "-hls_segment_filename",
                media.join("v%d.ts").to_str().unwrap(),
            ])
            .arg(media.join("video.m3u8"))
            .status()
            .await
            .unwrap();
        assert!(status.success());
        // 音频 HLS
        let status = tokio::process::Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000",
                "-t",
                "4",
                "-c:a",
                "aac",
                "-b:a",
                "64k",
                "-f",
                "hls",
                "-hls_time",
                "2",
                "-hls_list_size",
                "0",
                "-hls_segment_filename",
                media.join("a%d.ts").to_str().unwrap(),
            ])
            .arg(media.join("audio.m3u8"))
            .status()
            .await
            .unwrap();
        assert!(status.success());

        // 两种语言字幕
        for (name, payload) in [("en", "English"), ("fr", "Français")] {
            for (i, start) in [(0, 0.5f64), (1, 2.5f64)] {
                let vtt = format!(
                    "WEBVTT\n\n{} --> {}\n{} cue {}\n",
                    crate::subtitle::format_timestamp(start, '.'),
                    crate::subtitle::format_timestamp(start + 0.5, '.'),
                    payload,
                    i
                );
                std::fs::write(media.join(format!("{}_{}.vtt", name, i)), vtt).unwrap();
            }
            std::fs::write(
                media.join(format!("subs_{}.m3u8", name)),
                format!(
                    "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\n{}_0.vtt\n#EXTINF:2,\n{}_1.vtt\n#EXT-X-ENDLIST\n",
                    name, name
                ),
            )
            .unwrap();
        }
        let master = media.join("master.m3u8");
        std::fs::write(
            &master,
            "#EXTM3U\n\
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"Audio\",LANGUAGE=\"eng\",DEFAULT=YES,URI=\"audio.m3u8\"\n\
#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"English\",LANGUAGE=\"eng\",DEFAULT=YES,URI=\"subs_en.m3u8\"\n\
#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"French\",LANGUAGE=\"fra\",DEFAULT=NO,URI=\"subs_fr.m3u8\"\n\
#EXT-X-STREAM-INF:BANDWIDTH=300000,RESOLUTION=160x90,CODECS=\"avc1.64001e,mp4a.40.2\",AUDIO=\"aud\",SUBTITLES=\"subs\"\n\
video.m3u8\n",
        )
        .unwrap();

        let out = root.join("out");
        let args = Args::parse_from([
            "m3u8dl",
            master.to_str().unwrap(),
            "--auto-select",
            "-M",
            "--save-dir",
            out.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        Downloader::new(args).await.unwrap().run().await.unwrap();

        let output = out.join("master.mp4");
        assert!(output.exists(), "缺少混流输出 {}", output.display());
        let probe = tokio::process::Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                "stream=codec_type,codec_name:stream_tags=language,title",
                "-of",
                "json",
            ])
            .arg(&output)
            .output()
            .await
            .unwrap();
        assert!(probe.status.success());
        let json: serde_json::Value = serde_json::from_slice(&probe.stdout).unwrap();
        let streams = json["streams"].as_array().unwrap();
        let types: Vec<&str> = streams
            .iter()
            .filter_map(|s| s["codec_type"].as_str())
            .collect();
        assert_eq!(
            types.iter().filter(|t| **t == "video").count(),
            1,
            "{:?}",
            json
        );
        assert_eq!(
            types.iter().filter(|t| **t == "audio").count(),
            1,
            "{:?}",
            json
        );
        assert_eq!(
            types.iter().filter(|t| **t == "subtitle").count(),
            2,
            "{:?}",
            json
        );
        let subtitle_tags: Vec<String> = streams
            .iter()
            .filter(|s| s["codec_type"].as_str() == Some("subtitle"))
            .filter_map(|s| s["tags"]["language"].as_str().map(|v| v.to_string()))
            .collect();
        assert!(
            subtitle_tags.iter().any(|l| l == "eng"),
            "{:?}",
            subtitle_tags
        );
        assert!(
            subtitle_tags.iter().any(|l| l == "fre" || l == "fra"),
            "{:?}",
            subtitle_tags
        );

        for index in 0..2 {
            let sub_out = tokio::process::Command::new("ffmpeg")
                .args(["-v", "error", "-i"])
                .arg(&output)
                .args(["-map", &format!("0:s:{}", index), "-f", "srt", "-"])
                .output()
                .await
                .unwrap();
            assert!(
                sub_out.status.success(),
                "提取字幕 {} 失败: {}",
                index,
                String::from_utf8_lossy(&sub_out.stderr)
            );
            let text = String::from_utf8_lossy(&sub_out.stdout);
            assert!(text.contains("00:00:00,500 --> 00:00:01,000"), "{}", text);
            assert!(text.contains("00:00:02,500 --> 00:00:03,000"), "{}", text);
            assert!(
                text.contains("English") || text.contains("Français"),
                "{}",
                text
            );
        }
    }

    #[tokio::test]
    async fn test_hls_mp4_stpp_subtitle_extract_and_convert_to_srt() {
        use clap::Parser;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mut entry = vec![0u8; 78];
        entry.extend_from_slice(b"stpp");
        let entry = test_mp4_box(b"stpp", &entry);
        let mut stsd_body = vec![0u8, 0, 0, 0];
        stsd_body.extend_from_slice(&1u32.to_be_bytes());
        stsd_body.extend_from_slice(&entry);
        let stsd = test_mp4_box(b"stsd", &stsd_body);
        let stbl = test_mp4_box(b"stbl", &stsd);
        let minf = test_mp4_box(b"minf", &stbl);
        let mdia = test_mp4_box(b"mdia", &minf);
        let init = test_mp4_box(b"moov", &test_mp4_box(b"trak", &mdia));
        std::fs::write(root.join("init.mp4"), init).unwrap();
        let xml0 = r#"<tt xmlns="http://www.w3.org/ns/ttml"><body><div><p begin="00:00:00.400" end="00:00:01.100">Stpp one</p></div></body></tt>"#;
        let xml1 = r#"<tt xmlns="http://www.w3.org/ns/ttml"><body><div><p begin="00:00:02.600" end="00:00:03.300">Stpp two</p></div></body></tt>"#;
        std::fs::write(root.join("s0.m4s"), test_mp4_box(b"mdat", xml0.as_bytes())).unwrap();
        std::fs::write(root.join("s1.m4s"), test_mp4_box(b"mdat", xml1.as_bytes())).unwrap();
        std::fs::write(
            root.join("subs.m3u8"),
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:2,\ns0.m4s\n#EXTINF:2,\ns1.m4s\n#EXT-X-ENDLIST\n",
        )
        .unwrap();
        let master = root.join("master.m3u8");
        std::fs::write(
            &master,
            "#EXTM3U\n#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"s\",NAME=\"English\",LANGUAGE=\"en\",URI=\"subs.m3u8\"\n",
        )
        .unwrap();
        let out = root.join("out");
        let args = Args::parse_from([
            "m3u8dl",
            master.to_str().unwrap(),
            "--auto-select",
            "--sub-only",
            "--save-dir",
            out.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        Downloader::new(args).await.unwrap().run().await.unwrap();
        let srt = std::fs::read_to_string(out.join("master.srt")).unwrap();
        assert!(srt.contains("00:00:00,400 --> 00:00:01,100"), "{}", srt);
        assert!(srt.contains("00:00:02,600 --> 00:00:03,300"), "{}", srt);
        assert!(
            srt.contains("Stpp one") && srt.contains("Stpp two"),
            "{}",
            srt
        );
    }

    #[tokio::test]
    async fn test_subtitle_ad_removal_rebases_timeline() {
        use clap::Parser;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for (name, start, end, payload) in [
            ("a.vtt", 0.2, 0.9, "A"),
            ("ad_seg.vtt", 2.2, 2.9, "Ad"),
            ("c.vtt", 4.2, 4.9, "C"),
        ] {
            let vtt = format!(
                "WEBVTT\n\n{} --> {}\n{}\n",
                crate::subtitle::format_timestamp(start, '.'),
                crate::subtitle::format_timestamp(end, '.'),
                payload
            );
            std::fs::write(root.join(name), vtt).unwrap();
        }
        std::fs::write(
            root.join("subs.m3u8"),
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\na.vtt\n#EXTINF:2,\nad_seg.vtt\n#EXTINF:2,\nc.vtt\n#EXT-X-ENDLIST\n",
        )
        .unwrap();
        let out = root.join("out");
        let args = Args::parse_from([
            "m3u8dl",
            root.join("subs.m3u8").to_str().unwrap(),
            "--auto-select",
            "--sub-only",
            "--ad-keyword",
            "ad_seg",
            "--save-dir",
            out.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        Downloader::new(args).await.unwrap().run().await.unwrap();
        let srt = std::fs::read_to_string(out.join("subs.srt")).unwrap();
        assert!(srt.contains("00:00:00,200 --> 00:00:00,900\nA"), "{}", srt);
        assert!(srt.contains("00:00:02,200 --> 00:00:02,900\nC"), "{}", srt);
        assert!(!srt.contains("Ad"), "{}", srt);
        assert!(!srt.contains("00:00:04"), "{}", srt);
    }

    async fn run_relative_subtitle_case(extension: &str, sub_format: &str) -> String {
        use clap::Parser;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for (i, payload) in [(0, "你好"), (1, "World")] {
            let body = if extension == "vtt" {
                format!("WEBVTT\n\n00:00:00.200 --> 00:00:00.900\n{}\n", payload)
            } else {
                format!("1\n00:00:00,200 --> 00:00:00,900\n{}\n\n", payload)
            };
            std::fs::write(root.join(format!("s{}.{}", i, extension)), body).unwrap();
        }
        std::fs::write(
            root.join("subs.m3u8"),
            format!(
                "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\ns0.{}\n#EXTINF:2,\ns1.{}\n#EXT-X-ENDLIST\n",
                extension, extension
            ),
        )
        .unwrap();
        let out = root.join("out");
        let args = Args::parse_from([
            "m3u8dl",
            root.join("subs.m3u8").to_str().unwrap(),
            "--auto-select",
            "--sub-only",
            "--sub-format",
            sub_format,
            "--save-dir",
            out.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        Downloader::new(args).await.unwrap().run().await.unwrap();
        std::fs::read_to_string(out.join(format!("subs.{}", sub_format))).unwrap()
    }

    #[tokio::test]
    async fn test_segment_relative_vtt_timestamps() {
        let srt = run_relative_subtitle_case("vtt", "srt").await;
        assert!(
            srt.contains("00:00:00,200 --> 00:00:00,900\n你好"),
            "{}",
            srt
        );
        assert!(
            srt.contains("00:00:02,200 --> 00:00:02,900\nWorld"),
            "{}",
            srt
        );
        assert!(
            !srt.contains("00:00:00,200 --> 00:00:00,900\nWorld"),
            "{}",
            srt
        );
    }

    #[tokio::test]
    async fn test_segment_relative_srt_timestamps() {
        let vtt = run_relative_subtitle_case("srt", "vtt").await;
        assert!(
            vtt.contains("00:00:00.200 --> 00:00:00.900\n你好"),
            "{}",
            vtt
        );
        assert!(
            vtt.contains("00:00:02.200 --> 00:00:02.900\nWorld"),
            "{}",
            vtt
        );
    }

    #[tokio::test]
    async fn test_subtitle_range_avoids_zero_duration() {
        use clap::Parser;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for (i, payload) in [(0, "你好"), (1, "World")] {
            let vtt = format!("WEBVTT\n\n00:00:00.200 --> 00:00:00.900\n{}\n", payload);
            std::fs::write(root.join(format!("s{}.vtt", i)), vtt).unwrap();
        }
        std::fs::write(
            root.join("subs.m3u8"),
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\ns0.vtt\n#EXTINF:2,\ns1.vtt\n#EXT-X-ENDLIST\n",
        )
        .unwrap();
        let out = root.join("out");
        let args = Args::parse_from([
            "m3u8dl",
            root.join("subs.m3u8").to_str().unwrap(),
            "--auto-select",
            "--sub-only",
            "--custom-range",
            "1-1",
            "--save-dir",
            out.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        Downloader::new(args).await.unwrap().run().await.unwrap();
        let srt = std::fs::read_to_string(out.join("subs.srt")).unwrap();
        assert!(!srt.contains("你好"), "{}", srt);
        assert!(
            srt.contains("00:00:00,200 --> 00:00:00,900\nWorld"),
            "{}",
            srt
        );
        assert!(!srt.contains("00:00:00,000 --> 00:00:00,000"), "{}", srt);
    }

    #[tokio::test]
    async fn test_dash_multi_period_subtitle_timeline() {
        use clap::Parser;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for (file, payload) in [("sub1.vtt", "Period one"), ("sub2.vtt", "Period two")] {
            let vtt = format!("WEBVTT\n\n00:00:00.200 --> 00:00:00.900\n{}\n", payload);
            std::fs::write(root.join(file), vtt).unwrap();
        }
        std::fs::write(
            root.join("manifest.mpd"),
            r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD type="static" mediaPresentationDuration="PT4S">
  <Period id="p1" duration="PT2S">
    <AdaptationSet mimeType="text/vtt" lang="en">
      <SegmentTemplate timescale="1" duration="2" media="sub1.vtt"/>
      <Representation id="s1" bandwidth="1000"/>
    </AdaptationSet>
  </Period>
  <Period id="p2" start="PT2S" duration="PT2S">
    <AdaptationSet mimeType="text/vtt" lang="en">
      <SegmentTemplate timescale="1" duration="2" media="sub2.vtt"/>
      <Representation id="s2" bandwidth="1000"/>
    </AdaptationSet>
  </Period>
</MPD>"#,
        )
        .unwrap();
        let out = root.join("out");
        let args = Args::parse_from([
            "m3u8dl",
            root.join("manifest.mpd").to_str().unwrap(),
            "--auto-select",
            "--sub-only",
            "--save-dir",
            out.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        Downloader::new(args).await.unwrap().run().await.unwrap();
        let srt = std::fs::read_to_string(out.join("manifest.srt")).unwrap();
        assert!(
            srt.contains("00:00:00,200 --> 00:00:00,900\nPeriod one"),
            "{}",
            srt
        );
        assert!(
            srt.contains("00:00:02,200 --> 00:00:02,900\nPeriod two"),
            "{}",
            srt
        );
    }

    #[tokio::test]
    async fn test_mux_video_with_embedded_audio_and_subtitles() {
        use clap::Parser;
        if which::which("ffmpeg").is_err() || which::which("ffprobe").is_err() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let media = root.join("media");
        std::fs::create_dir_all(&media).unwrap();

        // 单个 HLS 媒体播放列表中的 TS 分片同时包含 H.264 视频和 AAC 音频
        let status = tokio::process::Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=160x90:rate=25",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000",
                "-t",
                "4",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-g",
                "25",
                "-c:a",
                "aac",
                "-b:a",
                "64k",
                "-f",
                "hls",
                "-hls_time",
                "2",
                "-hls_list_size",
                "0",
                "-hls_segment_filename",
                media.join("v%d.ts").to_str().unwrap(),
            ])
            .arg(media.join("video.m3u8"))
            .status()
            .await
            .unwrap();
        assert!(status.success());

        for (i, start) in [(0, 0.5f64), (1, 2.5f64)] {
            let vtt = format!(
                "WEBVTT\n\n{} --> {}\nEmbedded cue {}\n",
                crate::subtitle::format_timestamp(start, '.'),
                crate::subtitle::format_timestamp(start + 0.5, '.'),
                i
            );
            std::fs::write(media.join(format!("s{}.vtt", i)), vtt).unwrap();
        }
        std::fs::write(
            media.join("subs.m3u8"),
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\ns0.vtt\n#EXTINF:2,\ns1.vtt\n#EXT-X-ENDLIST\n",
        )
        .unwrap();
        let master = media.join("master.m3u8");
        std::fs::write(
            &master,
            "#EXTM3U\n\
#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"English\",LANGUAGE=\"eng\",DEFAULT=YES,URI=\"subs.m3u8\"\n\
#EXT-X-STREAM-INF:BANDWIDTH=300000,RESOLUTION=160x90,CODECS=\"avc1.64001e,mp4a.40.2\",SUBTITLES=\"subs\"\n\
video.m3u8\n",
        )
        .unwrap();

        let out = root.join("out");
        let args = Args::parse_from([
            "m3u8dl",
            master.to_str().unwrap(),
            "--auto-select",
            "-M",
            "--save-dir",
            out.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        Downloader::new(args).await.unwrap().run().await.unwrap();

        let output = out.join("master.mp4");
        assert!(
            output.exists(),
            "缺少内嵌音频+字幕混流输出 {}",
            output.display()
        );
        let probe = tokio::process::Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                "stream=codec_type,codec_name",
                "-of",
                "json",
            ])
            .arg(&output)
            .output()
            .await
            .unwrap();
        assert!(probe.status.success());
        let json: serde_json::Value = serde_json::from_slice(&probe.stdout).unwrap();
        let streams = json["streams"].as_array().unwrap();
        let count = |kind: &str| {
            streams
                .iter()
                .filter(|s| s["codec_type"].as_str() == Some(kind))
                .count()
        };
        assert_eq!(count("video"), 1, "{:?}", json);
        assert_eq!(count("audio"), 1, "{:?}", json);
        assert_eq!(count("subtitle"), 1, "{:?}", json);

        let sub_out = tokio::process::Command::new("ffmpeg")
            .args(["-v", "error", "-i"])
            .arg(&output)
            .args(["-map", "0:s:0", "-f", "srt", "-"])
            .output()
            .await
            .unwrap();
        assert!(sub_out.status.success());
        let text = String::from_utf8_lossy(&sub_out.stdout);
        assert!(text.contains("00:00:00,500 --> 00:00:01,000"), "{}", text);
        assert!(text.contains("00:00:02,500 --> 00:00:03,000"), "{}", text);
        assert!(
            text.contains("Embedded cue 0") && text.contains("Embedded cue 1"),
            "{}",
            text
        );
        let decode = tokio::process::Command::new("ffmpeg")
            .args(["-v", "error", "-i"])
            .arg(&output)
            .args(["-f", "null", "-"])
            .output()
            .await
            .unwrap();
        assert!(
            decode.status.success() && decode.stderr.is_empty(),
            "混流输出解码失败: {}",
            String::from_utf8_lossy(&decode.stderr)
        );
    }

    async fn run_dash_baseurl_subtitle_case(absolute_second_period: bool) -> String {
        use clap::Parser;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let first = "WEBVTT\n\n00:00:00.200 --> 00:00:00.900\nPeriod one\n";
        let second = if absolute_second_period {
            "WEBVTT\n\n00:00:02.200 --> 00:00:02.900\nPeriod two\n"
        } else {
            "WEBVTT\n\n00:00:00.200 --> 00:00:00.900\nPeriod two\n"
        };
        std::fs::write(root.join("sub1.vtt"), first).unwrap();
        std::fs::write(root.join("sub2.vtt"), second).unwrap();
        std::fs::write(
            root.join("manifest.mpd"),
            r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD type="static" mediaPresentationDuration="PT4S">
  <Period id="p1" duration="PT2S">
    <AdaptationSet mimeType="text/vtt" lang="en">
      <Representation id="s1" bandwidth="1000"><BaseURL>sub1.vtt</BaseURL></Representation>
    </AdaptationSet>
  </Period>
  <Period id="p2" start="PT2S" duration="PT2S">
    <AdaptationSet mimeType="text/vtt" lang="en">
      <Representation id="s2" bandwidth="1000"><BaseURL>sub2.vtt</BaseURL></Representation>
    </AdaptationSet>
  </Period>
</MPD>"#,
        )
        .unwrap();
        let out = root.join("out");
        let args = Args::parse_from([
            "m3u8dl",
            root.join("manifest.mpd").to_str().unwrap(),
            "--auto-select",
            "--sub-only",
            "--save-dir",
            out.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        Downloader::new(args).await.unwrap().run().await.unwrap();
        std::fs::read_to_string(out.join("manifest.srt")).unwrap()
    }

    #[tokio::test]
    async fn test_dash_baseurl_multi_period_subtitles() {
        let srt = run_dash_baseurl_subtitle_case(false).await;
        assert!(
            srt.contains("00:00:00,200 --> 00:00:00,900\nPeriod one"),
            "{}",
            srt
        );
        assert!(
            srt.contains("00:00:02,200 --> 00:00:02,900\nPeriod two"),
            "{}",
            srt
        );
    }

    #[tokio::test]
    async fn test_dash_baseurl_absolute_subtitle_timestamps() {
        let srt = run_dash_baseurl_subtitle_case(true).await;
        assert!(
            srt.contains("00:00:00,200 --> 00:00:00,900\nPeriod one"),
            "{}",
            srt
        );
        assert!(
            srt.contains("00:00:02,200 --> 00:00:02,900\nPeriod two"),
            "{}",
            srt
        );
        assert_eq!(srt.matches("Period two").count(), 1, "{}", srt);
    }

    #[tokio::test]
    async fn test_relative_subtitle_ending_at_segment_boundary() {
        use clap::Parser;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("s0.vtt"),
            "WEBVTT\n\n00:00:00.200 --> 00:00:00.900\nFirst\n",
        )
        .unwrap();
        std::fs::write(
            root.join("s1.vtt"),
            "WEBVTT\n\n00:00:01.500 --> 00:00:02.000\nBoundary\n",
        )
        .unwrap();
        std::fs::write(
            root.join("subs.m3u8"),
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\ns0.vtt\n#EXTINF:2,\ns1.vtt\n#EXT-X-ENDLIST\n",
        )
        .unwrap();
        let out = root.join("out");
        let args = Args::parse_from([
            "m3u8dl",
            root.join("subs.m3u8").to_str().unwrap(),
            "--auto-select",
            "--sub-only",
            "--save-dir",
            out.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        Downloader::new(args).await.unwrap().run().await.unwrap();
        let srt = std::fs::read_to_string(out.join("subs.srt")).unwrap();
        assert!(
            srt.contains("00:00:00,200 --> 00:00:00,900\nFirst"),
            "{}",
            srt
        );
        assert!(
            srt.contains("00:00:03,500 --> 00:00:04,000\nBoundary"),
            "{}",
            srt
        );
    }

    #[tokio::test]
    async fn test_subtitle_range_clips_end_time() {
        use clap::Parser;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("s0.vtt"),
            "WEBVTT\n\n00:00:01.500 --> 00:00:02.500\nAcross\n",
        )
        .unwrap();
        std::fs::write(
            root.join("s1.vtt"),
            "WEBVTT\n\n00:00:02.500 --> 00:00:03.000\nSecond\n",
        )
        .unwrap();
        std::fs::write(
            root.join("subs.m3u8"),
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\ns0.vtt\n#EXTINF:2,\ns1.vtt\n#EXT-X-ENDLIST\n",
        )
        .unwrap();
        let out = root.join("out");
        let args = Args::parse_from([
            "m3u8dl",
            root.join("subs.m3u8").to_str().unwrap(),
            "--auto-select",
            "--sub-only",
            "--custom-range",
            "0-0",
            "--save-dir",
            out.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        Downloader::new(args).await.unwrap().run().await.unwrap();
        let srt = std::fs::read_to_string(out.join("subs.srt")).unwrap();
        assert!(
            srt.contains("00:00:01,500 --> 00:00:02,000\nAcross"),
            "{}",
            srt
        );
        assert!(!srt.contains("Second"), "{}", srt);
        assert!(!srt.contains("02,500"), "{}", srt);
    }

    #[tokio::test]
    async fn test_video_only_ad_filter_rebases_subtitles() {
        use clap::Parser;
        if which::which("ffmpeg").is_err() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let media = root.join("media");
        std::fs::create_dir_all(&media).unwrap();
        let status = tokio::process::Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=160x90:rate=25",
                "-t",
                "6",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-g",
                "25",
                "-f",
                "hls",
                "-hls_time",
                "2",
                "-hls_list_size",
                "0",
                "-hls_segment_filename",
                media.join("seg%d.ts").to_str().unwrap(),
            ])
            .arg(media.join("video.m3u8"))
            .status()
            .await
            .unwrap();
        assert!(status.success());
        // 只有视频中间分片的 URL 命中广告规则，字幕分片 URL 不含广告关键字
        std::fs::rename(media.join("seg1.ts"), media.join("ad_video.ts")).unwrap();
        let video_m3u = std::fs::read_to_string(media.join("video.m3u8")).unwrap();
        std::fs::write(
            media.join("video.m3u8"),
            video_m3u.replace("seg1.ts", "ad_video.ts"),
        )
        .unwrap();

        for (i, (start, end, payload)) in [
            (0, (0.2, 0.9, "A")),
            (1, (2.2, 2.9, "Ad")),
            (2, (4.2, 4.9, "C")),
        ] {
            let vtt = format!(
                "WEBVTT\n\n{} --> {}\n{}\n",
                crate::subtitle::format_timestamp(start, '.'),
                crate::subtitle::format_timestamp(end, '.'),
                payload
            );
            std::fs::write(media.join(format!("sub{}.vtt", i)), vtt).unwrap();
        }
        std::fs::write(
            media.join("subs.m3u8"),
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\nsub0.vtt\n#EXTINF:2,\nsub1.vtt\n#EXTINF:2,\nsub2.vtt\n#EXT-X-ENDLIST\n",
        )
        .unwrap();
        let master = media.join("master.m3u8");
        std::fs::write(
            &master,
            "#EXTM3U\n#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"s\",NAME=\"English\",LANGUAGE=\"eng\",URI=\"subs.m3u8\"\n#EXT-X-STREAM-INF:BANDWIDTH=300000,RESOLUTION=160x90,CODECS=\"avc1.64001e\",SUBTITLES=\"s\"\nvideo.m3u8\n",
        )
        .unwrap();
        let out = root.join("out");
        let args = Args::parse_from([
            "m3u8dl",
            master.to_str().unwrap(),
            "--auto-select",
            "--ad-keyword",
            "ad_video",
            "--binary-merge",
            "--save-dir",
            out.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        Downloader::new(args).await.unwrap().run().await.unwrap();
        let srt_path = std::fs::read_dir(&out)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .find(|p| p.extension().and_then(|e| e.to_str()) == Some("srt"))
            .expect("缺少字幕输出文件");
        let srt = std::fs::read_to_string(&srt_path).unwrap();
        assert!(srt.contains("00:00:00,200 --> 00:00:00,900\nA"), "{}", srt);
        assert!(srt.contains("00:00:02,200 --> 00:00:02,900\nC"), "{}", srt);
        assert!(!srt.contains("Ad"), "{}", srt);
        assert!(!srt.contains("04,200"), "{}", srt);
    }

    #[tokio::test]
    async fn test_whole_file_subtitle_follows_video_ad_filter_and_range() {
        use clap::Parser;
        if which::which("ffmpeg").is_err() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let media = root.join("media");
        std::fs::create_dir_all(&media).unwrap();
        let status = tokio::process::Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=160x90:rate=25",
                "-t",
                "6",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-g",
                "25",
                "-f",
                "hls",
                "-hls_time",
                "2",
                "-hls_list_size",
                "0",
                "-hls_segment_filename",
                media.join("seg%d.ts").to_str().unwrap(),
            ])
            .arg(media.join("video.m3u8"))
            .status()
            .await
            .unwrap();
        assert!(status.success());

        // 单个 VTT 字幕文件覆盖全部 6 秒视频，时间戳为源时间轴绝对时间
        std::fs::write(
            media.join("subs.vtt"),
            "WEBVTT\n\n\
00:00:00.200 --> 00:00:00.900\nA\n\n\
00:00:02.200 --> 00:00:02.900\nB\n\n\
00:00:04.200 --> 00:00:04.900\nC\n",
        )
        .unwrap();
        std::fs::write(
            media.join("subs.m3u8"),
            "#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXTINF:6,\nsubs.vtt\n#EXT-X-ENDLIST\n",
        )
        .unwrap();
        let master = media.join("master.m3u8");
        std::fs::write(
            &master,
            "#EXTM3U\n#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"s\",NAME=\"English\",LANGUAGE=\"eng\",URI=\"subs.m3u8\"\n#EXT-X-STREAM-INF:BANDWIDTH=300000,RESOLUTION=160x90,CODECS=\"avc1.64001e\",SUBTITLES=\"s\"\nvideo.m3u8\n",
        )
        .unwrap();

        let read_subtitle = |out: &Path| -> String {
            let path = std::fs::read_dir(out)
                .unwrap()
                .flatten()
                .map(|e| e.path())
                .find(|p| p.extension().and_then(|e| e.to_str()) == Some("srt"))
                .expect("缺少字幕输出文件");
            std::fs::read_to_string(path).unwrap()
        };

        // 1. 完整下载：A、B、C 全部保留
        let out_full = root.join("out_full");
        let args = Args::parse_from([
            "m3u8dl",
            master.to_str().unwrap(),
            "--auto-select",
            "--binary-merge",
            "--save-dir",
            out_full.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp_full").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        Downloader::new(args).await.unwrap().run().await.unwrap();
        let srt = read_subtitle(&out_full);
        assert!(srt.contains("00:00:00,200 --> 00:00:00,900\nA"), "{}", srt);
        assert!(srt.contains("00:00:02,200 --> 00:00:02,900\nB"), "{}", srt);
        assert!(srt.contains("00:00:04,200 --> 00:00:04,900\nC"), "{}", srt);

        // 2. 时间范围 00:02-00:03：仅保留视频 B 区间，字幕只保留 B 且归零到输出起点
        let out_range = root.join("out_range");
        let args = Args::parse_from([
            "m3u8dl",
            master.to_str().unwrap(),
            "--auto-select",
            "--binary-merge",
            "--custom-range",
            "00:02-00:03",
            "--save-dir",
            out_range.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp_range").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        Downloader::new(args).await.unwrap().run().await.unwrap();
        let srt = read_subtitle(&out_range);
        assert!(srt.contains("00:00:00,200 --> 00:00:00,900\nB"), "{}", srt);
        assert!(!srt.contains("\nA\n"), "{}", srt);
        assert!(!srt.contains("\nC\n"), "{}", srt);
        assert!(!srt.contains("00:00:04,200"), "{}", srt);

        // 3. 只过滤视频中间广告分片：字幕文件中广告区间 B 被移除，C 前移到 2.2 秒
        std::fs::rename(media.join("seg1.ts"), media.join("ad_video.ts")).unwrap();
        let video_m3u = std::fs::read_to_string(media.join("video.m3u8")).unwrap();
        std::fs::write(
            media.join("video.m3u8"),
            video_m3u.replace("seg1.ts", "ad_video.ts"),
        )
        .unwrap();
        let out_ad = root.join("out_ad");
        let args = Args::parse_from([
            "m3u8dl",
            master.to_str().unwrap(),
            "--auto-select",
            "--binary-merge",
            "--ad-keyword",
            "ad_video",
            "--save-dir",
            out_ad.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp_ad").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        Downloader::new(args).await.unwrap().run().await.unwrap();
        let srt = read_subtitle(&out_ad);
        assert!(srt.contains("00:00:00,200 --> 00:00:00,900\nA"), "{}", srt);
        assert!(srt.contains("00:00:02,200 --> 00:00:02,900\nC"), "{}", srt);
        assert!(!srt.contains("\nB\n"), "{}", srt);
        assert!(!srt.contains("00:00:04,200"), "{}", srt);
    }

    fn setup_whole_file_subtitle_manifest(root: &Path) -> std::path::PathBuf {
        let media = root.join("media");
        std::fs::create_dir_all(&media).unwrap();
        for (i, data) in [b"V0".as_slice(), b"V1", b"V2"].into_iter().enumerate() {
            std::fs::write(media.join(format!("v{}.ts", i)), data).unwrap();
        }
        std::fs::write(
            media.join("video.m3u8"),
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\nv0.ts\n#EXTINF:2,\nv1.ts\n#EXTINF:2,\nv2.ts\n#EXT-X-ENDLIST\n",
        )
        .unwrap();
        std::fs::write(
            media.join("subs.vtt"),
            "WEBVTT\n\n\
00:00:00.200 --> 00:00:00.900\nA\n\n\
00:00:02.200 --> 00:00:02.900\nB\n\n\
00:00:04.200 --> 00:00:04.900\nC\n",
        )
        .unwrap();
        std::fs::write(
            media.join("subs.m3u8"),
            "#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXTINF:6,\nsubs.vtt\n#EXT-X-ENDLIST\n",
        )
        .unwrap();
        let master = media.join("master.m3u8");
        std::fs::write(
            &master,
            "#EXTM3U\n#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"s\",NAME=\"English\",LANGUAGE=\"eng\",URI=\"subs.m3u8\"\n#EXT-X-STREAM-INF:BANDWIDTH=300000,RESOLUTION=160x90,CODECS=\"avc1.64001e\",SUBTITLES=\"s\"\nvideo.m3u8\n",
        )
        .unwrap();
        master
    }

    fn find_subtitle_output(out: &Path) -> String {
        let path = std::fs::read_dir(out)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .find(|p| p.extension().and_then(|e| e.to_str()) == Some("srt"))
            .expect("缺少字幕输出文件");
        std::fs::read_to_string(path).unwrap()
    }

    #[tokio::test]
    async fn test_subtitle_index_range_uses_video_coverage() {
        use clap::Parser;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let master = setup_whole_file_subtitle_manifest(root);
        let out = root.join("out");
        let args = Args::parse_from([
            "m3u8dl",
            master.to_str().unwrap(),
            "--auto-select",
            "--binary-merge",
            "--custom-range",
            "1-1",
            "--save-dir",
            out.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        Downloader::new(args).await.unwrap().run().await.unwrap();
        let srt = find_subtitle_output(&out);
        assert!(srt.contains("00:00:00,200 --> 00:00:00,900\nB"), "{}", srt);
        assert!(!srt.contains("\nA\n"), "{}", srt);
        assert!(!srt.contains("\nC\n"), "{}", srt);
        assert!(!srt.contains("00:00:04,200"), "{}", srt);
    }

    #[tokio::test]
    async fn test_subtitle_time_range_keeps_short_boundary_overlap() {
        use clap::Parser;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let media = root.join("media");
        std::fs::create_dir_all(&media).unwrap();
        for (i, data) in [b"V0".as_slice(), b"V1", b"V2"].into_iter().enumerate() {
            std::fs::write(media.join(format!("v{}.ts", i)), data).unwrap();
        }
        std::fs::write(
            media.join("video.m3u8"),
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\nv0.ts\n#EXTINF:2,\nv1.ts\n#EXTINF:2,\nv2.ts\n#EXT-X-ENDLIST\n",
        )
        .unwrap();
        std::fs::write(
            media.join("s0.vtt"),
            "WEBVTT\n\n00:00:02.000 --> 00:00:02.190\nBoundary\n",
        )
        .unwrap();
        std::fs::write(
            media.join("s1.vtt"),
            "WEBVTT\n\n00:00:03.000 --> 00:00:03.700\nInside\n",
        )
        .unwrap();
        // 字幕分片时长 2.2 秒和 3.8 秒，与 2 秒视频分片长度不一致
        std::fs::write(
            media.join("subs.m3u8"),
            "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:2.2,\ns0.vtt\n#EXTINF:3.8,\ns1.vtt\n#EXT-X-ENDLIST\n",
        )
        .unwrap();
        let master = media.join("master.m3u8");
        std::fs::write(
            &master,
            "#EXTM3U\n#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"s\",NAME=\"English\",LANGUAGE=\"eng\",URI=\"subs.m3u8\"\n#EXT-X-STREAM-INF:BANDWIDTH=300000,RESOLUTION=160x90,CODECS=\"avc1.64001e\",SUBTITLES=\"s\"\nvideo.m3u8\n",
        )
        .unwrap();
        let out = root.join("out");
        let args = Args::parse_from([
            "m3u8dl",
            master.to_str().unwrap(),
            "--auto-select",
            "--binary-merge",
            "--custom-range",
            "00:02-00:03",
            "--save-dir",
            out.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        Downloader::new(args).await.unwrap().run().await.unwrap();
        let srt = find_subtitle_output(&out);
        assert!(
            srt.contains("00:00:00,000 --> 00:00:00,190\nBoundary"),
            "{}",
            srt
        );
        assert!(
            srt.contains("00:00:01,000 --> 00:00:01,700\nInside"),
            "{}",
            srt
        );
    }

    #[tokio::test]
    async fn test_audio_spanning_video_range_is_trimmed_before_mux() {
        use clap::Parser;
        if which::which("ffmpeg").is_err() || which::which("ffprobe").is_err() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let media = root.join("media");
        std::fs::create_dir_all(&media).unwrap();

        // 视频：3 个 2 秒分片
        let status = tokio::process::Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=160x90:rate=25",
                "-t",
                "6",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-g",
                "25",
                "-f",
                "hls",
                "-hls_time",
                "2",
                "-hls_list_size",
                "0",
                "-hls_segment_filename",
                media.join("v%d.ts").to_str().unwrap(),
            ])
            .arg(media.join("video.m3u8"))
            .status()
            .await
            .unwrap();
        assert!(status.success());
        // 音频：单个覆盖 6 秒的分片
        let status = tokio::process::Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000",
                "-t",
                "6",
                "-c:a",
                "aac",
                "-b:a",
                "64k",
                "-f",
                "hls",
                "-hls_time",
                "6",
                "-hls_list_size",
                "0",
                "-hls_segment_filename",
                media.join("a%d.ts").to_str().unwrap(),
            ])
            .arg(media.join("audio.m3u8"))
            .status()
            .await
            .unwrap();
        assert!(status.success());
        // 整文件字幕：覆盖 6 秒
        std::fs::write(
            media.join("subs.vtt"),
            "WEBVTT\n\n\
00:00:00.200 --> 00:00:00.900\nA\n\n\
00:00:02.200 --> 00:00:02.900\nB\n\n\
00:00:04.200 --> 00:00:04.900\nC\n",
        )
        .unwrap();
        std::fs::write(
            media.join("subs.m3u8"),
            "#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXTINF:6,\nsubs.vtt\n#EXT-X-ENDLIST\n",
        )
        .unwrap();
        let master = media.join("master.m3u8");
        std::fs::write(
            &master,
            "#EXTM3U\n\
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"Audio\",LANGUAGE=\"eng\",DEFAULT=YES,URI=\"audio.m3u8\"\n\
#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"English\",LANGUAGE=\"eng\",DEFAULT=YES,URI=\"subs.m3u8\"\n\
#EXT-X-STREAM-INF:BANDWIDTH=300000,RESOLUTION=160x90,CODECS=\"avc1.64001e,mp4a.40.2\",AUDIO=\"aud\",SUBTITLES=\"subs\"\n\
video.m3u8\n",
        )
        .unwrap();

        let run_case = |name: &'static str, range: Option<&'static str>| {
            let master = master.clone();
            let root = root.to_path_buf();
            async move {
                let out = root.join(format!("out_{}", name));
                if name == "index" {
                    // 预置与旧实现固定临时文件同名的文件，必须保持不变
                    std::fs::create_dir_all(&out).unwrap();
                    std::fs::write(out.join("master_1.trimtmp.ts"), b"KEEP-ME").unwrap();
                }
                let mut argv = vec![
                    "m3u8dl".to_string(),
                    master.to_str().unwrap().to_string(),
                    "--auto-select".to_string(),
                    "-M".to_string(),
                    "--binary-merge".to_string(),
                    "--save-dir".to_string(),
                    out.to_str().unwrap().to_string(),
                    "--tmp-dir".to_string(),
                    root.join(format!("tmp_{}", name))
                        .to_str()
                        .unwrap()
                        .to_string(),
                    "--write-meta-json".to_string(),
                    "false".to_string(),
                    "--no-log".to_string(),
                ];
                if let Some(range) = range {
                    argv.push("--custom-range".to_string());
                    argv.push(range.to_string());
                }
                let args = Args::parse_from(argv);
                Downloader::new(args).await.unwrap().run().await.unwrap();
                let output = out.join("master.mp4");
                assert!(output.exists(), "缺少混流输出 {}", output.display());
                let probe = tokio::process::Command::new("ffprobe")
                    .args([
                        "-v",
                        "error",
                        "-show_entries",
                        "stream=codec_type,codec_name,duration",
                        "-of",
                        "json",
                    ])
                    .arg(&output)
                    .output()
                    .await
                    .unwrap();
                assert!(probe.status.success());
                let json: serde_json::Value = serde_json::from_slice(&probe.stdout).unwrap();
                let streams = json["streams"].as_array().unwrap();
                let video = streams
                    .iter()
                    .find(|s| s["codec_type"].as_str() == Some("video"))
                    .expect("缺少视频轨");
                let audio = streams
                    .iter()
                    .find(|s| s["codec_type"].as_str() == Some("audio"))
                    .expect("缺少音频轨");
                let sub = streams
                    .iter()
                    .find(|s| s["codec_type"].as_str() == Some("subtitle"))
                    .expect("缺少字幕轨");
                let _ = sub;
                let video_dur: f64 = video["duration"].as_str().unwrap().parse().unwrap();
                let audio_dur: f64 = audio["duration"].as_str().unwrap().parse().unwrap();
                if range.is_some() {
                    let target = 2.0;
                    assert!((video_dur - target).abs() < 0.15, "video={}", video_dur);
                    assert!(
                        (audio_dur - target).abs() < 0.2,
                        "audio duration not trimmed: {}",
                        audio_dur
                    );
                } else {
                    assert!((video_dur - 6.0).abs() < 0.2, "video={}", video_dur);
                    assert!((audio_dur - 6.0).abs() < 0.3, "audio={}", audio_dur);
                }
                let sub_out = tokio::process::Command::new("ffmpeg")
                    .args(["-v", "error", "-i"])
                    .arg(&output)
                    .args(["-map", "0:s:0", "-f", "srt", "-"])
                    .output()
                    .await
                    .unwrap();
                assert!(sub_out.status.success());
                let subtitle = String::from_utf8_lossy(&sub_out.stdout).to_string();
                let decode = tokio::process::Command::new("ffmpeg")
                    .args(["-v", "error", "-i"])
                    .arg(&output)
                    .args(["-f", "null", "-"])
                    .output()
                    .await
                    .unwrap();
                assert!(
                    decode.status.success() && decode.stderr.is_empty(),
                    "输出解码失败: {}",
                    String::from_utf8_lossy(&decode.stderr)
                );
                if name == "index" {
                    assert_eq!(
                        std::fs::read(out.join("master_1.trimtmp.ts")).unwrap(),
                        b"KEEP-ME",
                        "音频裁剪不应覆盖已有同名文件"
                    );
                    let leftover: Vec<_> = std::fs::read_dir(&out)
                        .unwrap()
                        .flatten()
                        .map(|e| e.file_name().to_string_lossy().to_string())
                        .filter(|n| n.starts_with(".m3u8dl-audio-trim-"))
                        .collect();
                    assert!(leftover.is_empty(), "临时裁剪文件未清理: {:?}", leftover);
                }
                subtitle
            }
        };

        let full_sub = run_case("full", None).await;
        assert!(
            full_sub.contains("A") && full_sub.contains("B") && full_sub.contains("C"),
            "{}",
            full_sub
        );

        for (name, range) in [("index", "1-1"), ("time", "00:02-00:03")] {
            let subtitles = run_case(name, Some(range)).await;
            assert!(
                subtitles.contains("00:00:00,200 --> 00:00:00,900\nB"),
                "{}: {}",
                name,
                subtitles
            );
            assert!(!subtitles.contains("\nA\n"), "{}: {}", name, subtitles);
            assert!(!subtitles.contains("\nC\n"), "{}: {}", name, subtitles);
        }
    }

    fn estimate_audio_frequency(samples: &[i16], sample_rate: u32) -> f64 {
        if samples.len() < 2 {
            return 0.0;
        }
        let crossings = samples
            .windows(2)
            .filter(|pair| (pair[0] < 0) != (pair[1] < 0))
            .count();
        crossings as f64 * sample_rate as f64 / (2.0 * samples.len() as f64)
    }

    async fn create_two_audio_mp4_fixture(
        path: &std::path::Path,
        languages: (&str, &str),
        swapped: bool,
        handlers: (&str, &str),
        titles: Option<(&str, &str)>,
    ) {
        let mut command = tokio::process::Command::new("ffmpeg");
        command.args([
            "-v",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=160x90:rate=10",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=880:sample_rate=48000",
            "-t",
            "2",
            "-map",
            "0:v",
        ]);
        if swapped {
            command.args(["-map", "2:a", "-map", "1:a"]);
        } else {
            command.args(["-map", "1:a", "-map", "2:a"]);
        }
        command.args([
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-b:a",
            "64k",
        ]);
        // 轨道逻辑身份跟随音频内容：English=440Hz，French=880Hz
        let english = (languages.0, handlers.0, titles.map(|t| t.0));
        let french = (languages.1, handlers.1, titles.map(|t| t.1));
        let audio_meta = if swapped {
            [french, english]
        } else {
            [english, french]
        };
        for (idx, (language, handler, title)) in audio_meta.into_iter().enumerate() {
            command
                .arg(format!("-metadata:s:a:{}", idx))
                .arg(format!("language={}", language));
            if !handler.is_empty() {
                command
                    .arg(format!("-metadata:s:a:{}", idx))
                    .arg(format!("handler_name={}", handler));
            }
            if let Some(title) = title {
                command
                    .arg(format!("-metadata:s:a:{}", idx))
                    .arg(format!("title={}", title));
            }
        }
        let output = command.arg(path).output().await.unwrap();
        assert!(
            output.status.success(),
            "生成双音轨 MP4 失败: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    async fn decode_audio_stream_samples(path: &std::path::Path, stream_index: u64) -> Vec<i16> {
        let map_arg = format!("0:{}", stream_index);
        let output = tokio::process::Command::new("ffmpeg")
            .args(["-v", "error", "-i"])
            .arg(path)
            .args([
                "-map", &map_arg, "-ac", "1", "-ar", "48000", "-f", "s16le", "-",
            ])
            .output()
            .await
            .unwrap();
        assert!(
            output.status.success(),
            "解码音轨失败: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output
            .stdout
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| i16::from_le_bytes(*b))
            .collect()
    }

    async fn probe_audio_streams_json(output: &std::path::Path) -> Vec<serde_json::Value> {
        let probe = tokio::process::Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                "stream=index,codec_type:stream_tags=language,handler_name,name,title",
                "-of",
                "json",
            ])
            .arg(output)
            .output()
            .await
            .unwrap();
        assert!(
            probe.status.success(),
            "ffprobe 无法识别输出: {}",
            String::from_utf8_lossy(&probe.stderr)
        );
        let json: serde_json::Value = serde_json::from_slice(&probe.stdout).unwrap();
        json["streams"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|stream| stream["codec_type"].as_str() == Some("audio"))
            .cloned()
            .collect()
    }

    fn stream_tag_lower(stream: &serde_json::Value, key: &str) -> String {
        stream["tags"][key]
            .as_str()
            .unwrap_or("")
            .to_ascii_lowercase()
    }

    async fn assert_audio_track_frequency(
        output: &std::path::Path,
        stream_index: u64,
        expected_freq: f64,
        context: &str,
    ) {
        let samples = decode_audio_stream_samples(output, stream_index).await;
        let first = estimate_audio_frequency(&samples[4800..24000], 48000);
        let second = estimate_audio_frequency(&samples[120000..168000], 48000);
        assert!(
            (first - expected_freq).abs() < 40.0,
            "{} first={}",
            context,
            first
        );
        assert!(
            (second - expected_freq).abs() < 60.0,
            "{} second={} (音轨串轨)",
            context,
            second
        );
    }

    #[tokio::test]
    async fn test_video_ad_filter_trims_independent_audio_ranges() {
        use clap::Parser;
        if which::which("ffmpeg").is_err() || which::which("ffprobe").is_err() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let media = root.join("media");
        std::fs::create_dir_all(&media).unwrap();

        // 视频：3 个 2 秒分片
        let status = tokio::process::Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=160x90:rate=25",
                "-t",
                "6",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-g",
                "25",
                "-f",
                "hls",
                "-hls_time",
                "2",
                "-hls_list_size",
                "0",
                "-hls_segment_filename",
                media.join("seg%d.ts").to_str().unwrap(),
            ])
            .arg(media.join("video.m3u8"))
            .status()
            .await
            .unwrap();
        assert!(status.success());
        std::fs::rename(media.join("seg1.ts"), media.join("ad_video.ts")).unwrap();
        let video_m3u = std::fs::read_to_string(media.join("video.m3u8")).unwrap();
        std::fs::write(
            media.join("video.m3u8"),
            video_m3u.replace("seg1.ts", "ad_video.ts"),
        )
        .unwrap();

        // 独立音频：单个 6 秒分片，0-2s=440Hz, 2-4s=660Hz, 4-6s=880Hz
        let expression =
            "if(lt(t,2),0.5*sin(2*PI*440*t),if(lt(t,4),0.5*sin(2*PI*660*t),0.5*sin(2*PI*880*t)))";
        let status = tokio::process::Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                &format!("aevalsrc='{}':s=48000:d=6", expression),
                "-c:a",
                "aac",
                "-b:a",
                "96k",
                "-f",
                "hls",
                "-hls_time",
                "6",
                "-hls_list_size",
                "0",
                "-hls_segment_filename",
                media.join("a%d.ts").to_str().unwrap(),
            ])
            .arg(media.join("audio.m3u8"))
            .status()
            .await
            .unwrap();
        assert!(status.success());

        // 整文件字幕
        std::fs::write(
            media.join("subs.vtt"),
            "WEBVTT\n\n\
00:00:00.200 --> 00:00:00.900\nA\n\n\
00:00:02.200 --> 00:00:02.900\nB\n\n\
00:00:04.200 --> 00:00:04.900\nC\n",
        )
        .unwrap();
        std::fs::write(
            media.join("subs.m3u8"),
            "#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXTINF:6,\nsubs.vtt\n#EXT-X-ENDLIST\n",
        )
        .unwrap();
        let master = media.join("master.m3u8");
        std::fs::write(
            &master,
            "#EXTM3U\n\
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"Audio\",LANGUAGE=\"eng\",DEFAULT=YES,URI=\"audio.m3u8\"\n\
#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"English\",LANGUAGE=\"eng\",DEFAULT=YES,URI=\"subs.m3u8\"\n\
#EXT-X-STREAM-INF:BANDWIDTH=300000,RESOLUTION=160x90,CODECS=\"avc1.64001e,mp4a.40.2\",AUDIO=\"aud\",SUBTITLES=\"subs\"\n\
video.m3u8\n",
        )
        .unwrap();

        let out = root.join("out");
        let args = Args::parse_from([
            "m3u8dl",
            master.to_str().unwrap(),
            "--auto-select",
            "-M",
            "--binary-merge",
            "--ad-keyword",
            "ad_video",
            "--save-dir",
            out.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        Downloader::new(args).await.unwrap().run().await.unwrap();
        let output = out.join("master.mp4");
        assert!(output.exists(), "缺少混流输出 {}", output.display());
        let probe = tokio::process::Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                "stream=codec_type,duration",
                "-of",
                "json",
            ])
            .arg(&output)
            .output()
            .await
            .unwrap();
        assert!(probe.status.success());
        let json: serde_json::Value = serde_json::from_slice(&probe.stdout).unwrap();
        let streams = json["streams"].as_array().unwrap();
        let duration_of = |kind: &str| -> f64 {
            streams
                .iter()
                .find(|s| s["codec_type"].as_str() == Some(kind))
                .and_then(|s| s["duration"].as_str())
                .and_then(|v| v.parse::<f64>().ok())
                .unwrap()
        };
        let video_dur = duration_of("video");
        let audio_dur = duration_of("audio");
        assert!((video_dur - 4.0).abs() < 0.25, "video={}", video_dur);
        assert!((audio_dur - 4.0).abs() < 0.25, "audio={}", audio_dur);

        // 提取解码后的音频，确认中段 660Hz 广告音频已删除，第二段为 880Hz
        let pcm = tokio::process::Command::new("ffmpeg")
            .args(["-v", "error", "-i"])
            .arg(&output)
            .args([
                "-map", "0:a:0", "-ac", "1", "-ar", "48000", "-f", "s16le", "-",
            ])
            .output()
            .await
            .unwrap();
        assert!(pcm.status.success());
        let samples: Vec<i16> = pcm
            .stdout
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| i16::from_le_bytes(*b))
            .collect();
        let first = estimate_audio_frequency(&samples[4800..24000], 48000);
        let second = estimate_audio_frequency(&samples[120000..168000], 48000);
        assert!((first - 440.0).abs() < 40.0, "首段频率异常: {}", first);
        assert!((second - 880.0).abs() < 60.0, "第二段频率异常: {}", second);

        // 字幕仍应只保留 A、C
        let sub_out = tokio::process::Command::new("ffmpeg")
            .args(["-v", "error", "-i"])
            .arg(&output)
            .args(["-map", "0:s:0", "-f", "srt", "-"])
            .output()
            .await
            .unwrap();
        let subtitle = String::from_utf8_lossy(&sub_out.stdout);
        assert!(
            subtitle.contains("A") && subtitle.contains("C"),
            "{}",
            subtitle
        );
        assert!(!subtitle.contains("\nB\n"), "{}", subtitle);
    }

    #[tokio::test]
    async fn test_ad_filter_combined_with_custom_range_preserves_audio_trim() {
        use clap::Parser;
        if which::which("ffmpeg").is_err() || which::which("ffprobe").is_err() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let media = root.join("media");
        std::fs::create_dir_all(&media).unwrap();
        let status = tokio::process::Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=160x90:rate=25",
                "-t",
                "6",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-g",
                "25",
                "-f",
                "hls",
                "-hls_time",
                "2",
                "-hls_list_size",
                "0",
                "-hls_segment_filename",
                media.join("seg%d.ts").to_str().unwrap(),
            ])
            .arg(media.join("video.m3u8"))
            .status()
            .await
            .unwrap();
        assert!(status.success());
        std::fs::rename(media.join("seg1.ts"), media.join("ad_video.ts")).unwrap();
        let video_m3u = std::fs::read_to_string(media.join("video.m3u8")).unwrap();
        std::fs::write(
            media.join("video.m3u8"),
            video_m3u.replace("seg1.ts", "ad_video.ts"),
        )
        .unwrap();
        let expression =
            "if(lt(t,2),0.5*sin(2*PI*440*t),if(lt(t,4),0.5*sin(2*PI*660*t),0.5*sin(2*PI*880*t)))";
        let status = tokio::process::Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                &format!("aevalsrc='{}':s=48000:d=6", expression),
                "-c:a",
                "aac",
                "-b:a",
                "96k",
                "-f",
                "hls",
                "-hls_time",
                "6",
                "-hls_list_size",
                "0",
                "-hls_segment_filename",
                media.join("a%d.ts").to_str().unwrap(),
            ])
            .arg(media.join("audio.m3u8"))
            .status()
            .await
            .unwrap();
        assert!(status.success());
        std::fs::write(
            media.join("subs.vtt"),
            "WEBVTT\n\n\
00:00:00.200 --> 00:00:00.900\nA\n\n\
00:00:02.200 --> 00:00:02.900\nB\n\n\
00:00:04.200 --> 00:00:04.900\nC\n",
        )
        .unwrap();
        std::fs::write(
            media.join("subs.m3u8"),
            "#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXTINF:6,\nsubs.vtt\n#EXT-X-ENDLIST\n",
        )
        .unwrap();
        let master = media.join("master.m3u8");
        std::fs::write(
            &master,
            "#EXTM3U\n\
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"Audio\",LANGUAGE=\"eng\",DEFAULT=YES,URI=\"audio.m3u8\"\n\
#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"English\",LANGUAGE=\"eng\",DEFAULT=YES,URI=\"subs.m3u8\"\n\
#EXT-X-STREAM-INF:BANDWIDTH=300000,RESOLUTION=160x90,CODECS=\"avc1.64001e,mp4a.40.2\",AUDIO=\"aud\",SUBTITLES=\"subs\"\n\
video.m3u8\n",
        )
        .unwrap();

        for (name, range, expect_len) in [
            ("range_all", "0-2", 4.0),
            ("time_all", "00:00-00:05", 4.0),
            ("range_mid", "2-2", 2.0),
        ] {
            let out = root.join(format!("out_{}", name));
            let args = Args::parse_from([
                "m3u8dl",
                master.to_str().unwrap(),
                "--auto-select",
                "-M",
                "--binary-merge",
                "--ad-keyword",
                "ad_video",
                "--custom-range",
                range,
                "--save-dir",
                out.to_str().unwrap(),
                "--tmp-dir",
                root.join(format!("tmp_{}", name)).to_str().unwrap(),
                "--write-meta-json",
                "false",
                "--no-log",
            ]);
            Downloader::new(args).await.unwrap().run().await.unwrap();
            let output = out.join("master.mp4");
            assert!(
                output.exists(),
                "{}: 缺少混流输出 {}",
                name,
                output.display()
            );
            let probe = tokio::process::Command::new("ffprobe")
                .args([
                    "-v",
                    "error",
                    "-show_entries",
                    "stream=codec_type,duration",
                    "-of",
                    "json",
                ])
                .arg(&output)
                .output()
                .await
                .unwrap();
            let json: serde_json::Value = serde_json::from_slice(&probe.stdout).unwrap();
            let streams = json["streams"].as_array().unwrap();
            let duration_of = |kind: &str| -> f64 {
                streams
                    .iter()
                    .find(|s| s["codec_type"].as_str() == Some(kind))
                    .and_then(|s| s["duration"].as_str())
                    .and_then(|v| v.parse::<f64>().ok())
                    .unwrap()
            };
            let video_dur = duration_of("video");
            let audio_dur = duration_of("audio");
            assert!(
                (video_dur - expect_len).abs() < 0.3,
                "{}: video={}",
                name,
                video_dur
            );
            assert!(
                (audio_dur - expect_len).abs() < 0.3,
                "{}: audio={} (广告音频未被正确裁剪)",
                name,
                audio_dur
            );
            let pcm = tokio::process::Command::new("ffmpeg")
                .args(["-v", "error", "-i"])
                .arg(&output)
                .args([
                    "-map", "0:a:0", "-ac", "1", "-ar", "48000", "-f", "s16le", "-",
                ])
                .output()
                .await
                .unwrap();
            assert!(pcm.status.success());
            let samples: Vec<i16> = pcm
                .stdout
                .as_chunks::<2>()
                .0
                .iter()
                .map(|b| i16::from_le_bytes(*b))
                .collect();
            if expect_len > 3.0 {
                let first = estimate_audio_frequency(&samples[4800..24000], 48000);
                let second = estimate_audio_frequency(&samples[120000..168000], 48000);
                assert!((first - 440.0).abs() < 40.0, "{}: first={}", name, first);
                assert!(
                    (second - 880.0).abs() < 60.0,
                    "{}: second={} (仍包含 660Hz 广告音频)",
                    name,
                    second
                );
            } else {
                let tone = estimate_audio_frequency(&samples[4800..48000], 48000);
                assert!((tone - 880.0).abs() < 60.0, "{}: tone={}", name, tone);
            }
        }
    }

    #[tokio::test]
    async fn test_real_ffmpeg_dash_multi_period_resolution_change_keeps_audio() {
        use clap::Parser;
        if which::which("ffmpeg").is_err() || which::which("ffprobe").is_err() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for (sub, size) in [("v1", "96x64"), ("v2", "128x64")] {
            let out_dir = root.join(sub);
            std::fs::create_dir_all(&out_dir).unwrap();
            let status = tokio::process::Command::new("ffmpeg")
                .args([
                    "-v",
                    "error",
                    "-y",
                    "-f",
                    "lavfi",
                    "-i",
                    &format!("testsrc2=size={}:rate=25", size),
                    "-t",
                    "2",
                    "-c:v",
                    "libx264",
                    "-preset",
                    "ultrafast",
                    "-g",
                    "25",
                    "-keyint_min",
                    "25",
                    "-pix_fmt",
                    "yuv420p",
                    "-f",
                    "dash",
                    "-seg_duration",
                    "2",
                    "-use_template",
                    "1",
                    "-use_timeline",
                    "1",
                ])
                .arg(out_dir.join("manifest.mpd"))
                .status()
                .await
                .unwrap();
            assert!(status.success());
        }
        for (sub, freq) in [("a1", 440), ("a2", 880)] {
            let out_dir = root.join(sub);
            std::fs::create_dir_all(&out_dir).unwrap();
            let status = tokio::process::Command::new("ffmpeg")
                .args([
                    "-v",
                    "error",
                    "-y",
                    "-f",
                    "lavfi",
                    "-i",
                    &format!("sine=frequency={}:sample_rate=48000", freq),
                    "-t",
                    "2",
                    "-c:a",
                    "aac",
                    "-b:a",
                    "64k",
                    "-f",
                    "dash",
                    "-seg_duration",
                    "2",
                    "-use_template",
                    "1",
                    "-use_timeline",
                    "1",
                ])
                .arg(out_dir.join("manifest.mpd"))
                .status()
                .await
                .unwrap();
            assert!(status.success());
        }
        std::fs::write(
            root.join("multi.mpd"),
            r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD type="static" mediaPresentationDuration="PT4S">
  <Period id="p0" duration="PT2S">
    <AdaptationSet mimeType="video/mp4" codecs="avc1.64000d">
      <Representation id="0" bandwidth="300000" width="96" height="64">
        <SegmentList timescale="1000" duration="2000">
          <Initialization sourceURL="v1/init-stream0.m4s"/>
          <SegmentURL media="v1/chunk-stream0-00001.m4s"/>
        </SegmentList>
      </Representation>
    </AdaptationSet>
    <AdaptationSet mimeType="audio/mp4" codecs="mp4a.40.2">
      <Representation id="0" bandwidth="64000">
        <SegmentList timescale="1000" duration="2000">
          <Initialization sourceURL="a1/init-stream0.m4s"/>
          <SegmentURL media="a1/chunk-stream0-00001.m4s"/>
        </SegmentList>
      </Representation>
    </AdaptationSet>
  </Period>
  <Period id="p1" start="PT2S" duration="PT2S">
    <AdaptationSet mimeType="video/mp4" codecs="avc1.64000d">
      <Representation id="0" bandwidth="300000" width="128" height="64">
        <SegmentList timescale="1000" duration="2000">
          <Initialization sourceURL="v2/init-stream0.m4s"/>
          <SegmentURL media="v2/chunk-stream0-00001.m4s"/>
        </SegmentList>
      </Representation>
    </AdaptationSet>
    <AdaptationSet mimeType="audio/mp4" codecs="mp4a.40.2">
      <Representation id="0" bandwidth="64000">
        <SegmentList timescale="1000" duration="2000">
          <Initialization sourceURL="a2/init-stream0.m4s"/>
          <SegmentURL media="a2/chunk-stream0-00001.m4s"/>
        </SegmentList>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#,
        )
        .unwrap();

        let out = root.join("out");
        let args = Args::parse_from([
            "m3u8dl",
            root.join("multi.mpd").to_str().unwrap(),
            "--auto-select",
            "--save-dir",
            out.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        Downloader::new(args).await.unwrap().run().await.unwrap();
        let audio_file = std::fs::read_dir(&out)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .find(|p| p.extension().and_then(|e| e.to_str()) == Some("m4a"))
            .expect("缺少合并音频输出文件");
        let probe = tokio::process::Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                "format=duration",
                "-of",
                "csv=p=0",
            ])
            .arg(&audio_file)
            .output()
            .await
            .unwrap();
        let duration: f64 = String::from_utf8_lossy(&probe.stdout)
            .trim()
            .parse()
            .unwrap();
        assert!(
            duration > 3.5,
            "分辨率变化的多 Period 音频不应丢失第二个 Period: {} (duration={})",
            audio_file.display(),
            duration
        );
    }

    #[tokio::test]
    async fn test_real_ffmpeg_dash_ad_and_range_trim_correct_audio_content() {
        use clap::Parser;
        if which::which("ffmpeg").is_err() || which::which("ffprobe").is_err() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let video_dir = root.join("v");
        std::fs::create_dir_all(&video_dir).unwrap();
        let status = tokio::process::Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=160x90:rate=25",
                "-t",
                "6",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-g",
                "50",
                "-keyint_min",
                "50",
                "-pix_fmt",
                "yuv420p",
                "-f",
                "dash",
                "-seg_duration",
                "2",
                "-use_template",
                "1",
                "-use_timeline",
                "1",
            ])
            .arg(video_dir.join("manifest.mpd"))
            .status()
            .await
            .unwrap();
        assert!(status.success());
        // 单个 6 秒 DASH 音频文件（BaseURL），包含 440/660/880Hz 三段
        let expression =
            "if(lt(t,2),0.5*sin(2*PI*440*t),if(lt(t,4),0.5*sin(2*PI*660*t),0.5*sin(2*PI*880*t)))";
        let status = tokio::process::Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                &format!("aevalsrc='{}':s=48000:d=6", expression),
                "-c:a",
                "aac",
                "-b:a",
                "96k",
                root.join("tone.mp4").to_str().unwrap(),
            ])
            .status()
            .await
            .unwrap();
        assert!(status.success());
        let manifest = root.join("manifest.mpd");
        std::fs::write(
            &manifest,
            r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD type="static" mediaPresentationDuration="PT6S">
  <Period id="p0" duration="PT6S">
    <AdaptationSet mimeType="video/mp4" codecs="avc1.64000d">
      <Representation id="0" bandwidth="300000" width="160" height="90">
        <SegmentList timescale="1000" duration="2000">
          <Initialization sourceURL="v/init-stream0.m4s"/>
          <SegmentURL media="v/chunk-stream0-00001.m4s"/>
          <SegmentURL media="v/chunk-stream0-00002.m4s"/>
          <SegmentURL media="v/chunk-stream0-00003.m4s"/>
        </SegmentList>
      </Representation>
    </AdaptationSet>
    <AdaptationSet mimeType="audio/mp4" codecs="mp4a.40.2">
      <Representation id="0" bandwidth="96000">
        <BaseURL>tone.mp4</BaseURL>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#,
        )
        .unwrap();

        let run_case = |name: &'static str, extra: Vec<&'static str>| {
            let manifest = manifest.clone();
            let root = root.to_path_buf();
            async move {
                let out = root.join(format!("out_{}", name));
                let mut argv = vec![
                    "m3u8dl".to_string(),
                    manifest.to_str().unwrap().to_string(),
                    "--auto-select".to_string(),
                    "-M".to_string(),
                    "--save-name".to_string(),
                    "result".to_string(),
                    "--save-dir".to_string(),
                    out.to_str().unwrap().to_string(),
                    "--tmp-dir".to_string(),
                    root.join(format!("tmp_{}", name))
                        .to_str()
                        .unwrap()
                        .to_string(),
                    "--write-meta-json".to_string(),
                    "false".to_string(),
                    "--no-log".to_string(),
                ];
                argv.extend(extra.into_iter().map(str::to_string));
                let args = Args::parse_from(argv);
                Downloader::new(args).await.unwrap().run().await.unwrap();
                let output = out.join("result.mp4");
                assert!(output.exists(), "{}: 缺少混流输出", name);
                let probe = tokio::process::Command::new("ffprobe")
                    .args([
                        "-v",
                        "error",
                        "-show_entries",
                        "stream=codec_type,duration",
                        "-of",
                        "json",
                    ])
                    .arg(&output)
                    .output()
                    .await
                    .unwrap();
                let json: serde_json::Value = serde_json::from_slice(&probe.stdout).unwrap();
                let streams = json["streams"].as_array().unwrap();
                let duration_of = |kind: &str| -> f64 {
                    streams
                        .iter()
                        .find(|s| s["codec_type"].as_str() == Some(kind))
                        .and_then(|s| s["duration"].as_str())
                        .and_then(|v| v.parse::<f64>().ok())
                        .unwrap()
                };
                let video_dur = duration_of("video");
                let audio_dur = duration_of("audio");
                let pcm = tokio::process::Command::new("ffmpeg")
                    .args(["-v", "error", "-i"])
                    .arg(&output)
                    .args([
                        "-map", "0:a:0", "-ac", "1", "-ar", "48000", "-f", "s16le", "-",
                    ])
                    .output()
                    .await
                    .unwrap();
                let samples: Vec<i16> = pcm
                    .stdout
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|b| i16::from_le_bytes(*b))
                    .collect();
                (video_dur, audio_dur, samples)
            }
        };

        // 删除中间视频广告分片：视频和音频均约 4 秒，音频应为 440Hz + 880Hz
        let (video_dur, audio_dur, samples) =
            run_case("ad", vec!["--ad-keyword", "v/chunk-stream0-00002[.]m4s"]).await;
        assert!((video_dur - 4.0).abs() < 0.3, "video={}", video_dur);
        assert!((audio_dur - 4.0).abs() < 0.3, "audio={}", audio_dur);
        let first = estimate_audio_frequency(&samples[4800..24000], 48000);
        let second = estimate_audio_frequency(&samples[120000..168000], 48000);
        assert!((first - 440.0).abs() < 40.0, "ad first={}", first);
        assert!(
            (second - 880.0).abs() < 60.0,
            "ad second={} (应删除中间 660Hz 广告音频)",
            second
        );

        // 仅保留最后 2 秒：音频应为 880Hz
        let (video_dur, audio_dur, samples) =
            run_case("range", vec!["--custom-range", "00:04-00:06"]).await;
        assert!((video_dur - 2.0).abs() < 0.3, "video={}", video_dur);
        assert!((audio_dur - 2.0).abs() < 0.3, "audio={}", audio_dur);
        let tone = estimate_audio_frequency(&samples[4800..48000], 48000);
        assert!(
            (tone - 880.0).abs() < 60.0,
            "range tone={} (最后 2 秒应保留 880Hz)",
            tone
        );
    }

    #[tokio::test]
    async fn test_real_ffmpeg_dash_multi_period_resolution_change_subtitles_and_filtered_empty_video(
    ) {
        use clap::Parser;
        if which::which("ffmpeg").is_err() || which::which("ffprobe").is_err() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for (name, size, color) in [("v0.mp4", "96x64", "red"), ("v1.mp4", "128x64", "blue")] {
            let status = tokio::process::Command::new("ffmpeg")
                .args([
                    "-v",
                    "error",
                    "-y",
                    "-f",
                    "lavfi",
                    "-i",
                    &format!("color=c={}:s={}:r=25", color, size),
                    "-t",
                    "2",
                    "-c:v",
                    "libx264",
                    "-preset",
                    "ultrafast",
                    "-g",
                    "25",
                    "-pix_fmt",
                    "yuv420p",
                ])
                .arg(root.join(name))
                .status()
                .await
                .unwrap();
            assert!(status.success());
        }
        for (name, freq) in [("a0.m4a", 440), ("a1.m4a", 880)] {
            let status = tokio::process::Command::new("ffmpeg")
                .args([
                    "-v",
                    "error",
                    "-y",
                    "-f",
                    "lavfi",
                    "-i",
                    &format!("sine=frequency={}:sample_rate=48000", freq),
                    "-t",
                    "2",
                    "-c:a",
                    "aac",
                    "-b:a",
                    "64k",
                ])
                .arg(root.join(name))
                .status()
                .await
                .unwrap();
            assert!(status.success());
        }
        std::fs::write(
            root.join("sub0.vtt"),
            "WEBVTT\n\n00:00:00.200 --> 00:00:00.900\nCue0\n",
        )
        .unwrap();
        std::fs::write(
            root.join("sub1.vtt"),
            "WEBVTT\n\n00:00:00.200 --> 00:00:00.900\nCue1\n",
        )
        .unwrap();
        let manifest = root.join("manifest.mpd");
        std::fs::write(
            &manifest,
            r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD type="static" mediaPresentationDuration="PT4S">
  <Period id="p0" duration="PT2S">
    <AdaptationSet mimeType="video/mp4" codecs="avc1.64000d">
      <Representation id="v0" bandwidth="200000" width="96" height="64"><BaseURL>v0.mp4</BaseURL></Representation>
    </AdaptationSet>
    <AdaptationSet mimeType="audio/mp4" codecs="mp4a.40.2">
      <Representation id="a0" bandwidth="64000"><BaseURL>a0.m4a</BaseURL></Representation>
    </AdaptationSet>
    <AdaptationSet mimeType="text/vtt" lang="en">
      <Representation id="s0" bandwidth="1000"><BaseURL>sub0.vtt</BaseURL></Representation>
    </AdaptationSet>
  </Period>
  <Period id="p1" start="PT2S" duration="PT2S">
    <AdaptationSet mimeType="video/mp4" codecs="avc1.64000d">
      <Representation id="v1" bandwidth="200000" width="128" height="64"><BaseURL>v1.mp4</BaseURL></Representation>
    </AdaptationSet>
    <AdaptationSet mimeType="audio/mp4" codecs="mp4a.40.2">
      <Representation id="a1" bandwidth="64000"><BaseURL>a1.m4a</BaseURL></Representation>
    </AdaptationSet>
    <AdaptationSet mimeType="text/vtt" lang="en">
      <Representation id="s1" bandwidth="1000"><BaseURL>sub1.vtt</BaseURL></Representation>
    </AdaptationSet>
  </Period>
</MPD>"#,
        )
        .unwrap();

        let run_case = |name: &'static str, extra: Vec<&'static str>| {
            let manifest = manifest.clone();
            let root = root.to_path_buf();
            async move {
                let out = root.join(format!("out_{}", name));
                let mut argv = vec![
                    "m3u8dl".to_string(),
                    manifest.to_str().unwrap().to_string(),
                    "--auto-select".to_string(),
                    "--save-dir".to_string(),
                    out.to_str().unwrap().to_string(),
                    "--tmp-dir".to_string(),
                    root.join(format!("tmp_{}", name))
                        .to_str()
                        .unwrap()
                        .to_string(),
                    "--write-meta-json".to_string(),
                    "false".to_string(),
                    "--no-log".to_string(),
                ];
                argv.extend(extra.into_iter().map(str::to_string));
                let args = Args::parse_from(argv);
                Downloader::new(args).await.unwrap().run().await.unwrap();
                out
            }
        };

        // 完整下载：不同分辨率视频不合并，但字幕与音频仍应按两个 Period 完整保留
        let out_full = run_case("full", vec![]).await;
        let subtitle = find_subtitle_output(&out_full);
        assert!(
            subtitle.contains("00:00:00,200 --> 00:00:00,900\nCue0"),
            "{}",
            subtitle
        );
        assert!(
            subtitle.contains("00:00:02,200 --> 00:00:02,900\nCue1"),
            "{}",
            subtitle
        );
        let audio_file = std::fs::read_dir(&out_full)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .find(|p| p.extension().and_then(|e| e.to_str()) == Some("m4a"))
            .expect("缺少合并音频");
        let probe = tokio::process::Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                "format=duration",
                "-of",
                "csv=p=0",
            ])
            .arg(&audio_file)
            .output()
            .await
            .unwrap();
        let audio_duration: f64 = String::from_utf8_lossy(&probe.stdout)
            .trim()
            .parse()
            .unwrap();
        assert!(audio_duration > 3.5, "audio duration={}", audio_duration);

        // 范围仅选择第二个 Period：第一条视频轨道被筛空，任务仍应成功
        let out_range = run_case("range", vec!["--custom-range", "00:02-00:03"]).await;
        let subtitle = find_subtitle_output(&out_range);
        assert!(
            subtitle.contains("00:00:00,200 --> 00:00:00,900\nCue1"),
            "{}",
            subtitle
        );
        assert!(!subtitle.contains("Cue0"), "{}", subtitle);
        assert!(
            std::fs::read_dir(&out_range).unwrap().flatten().any(|e| e
                .path()
                .extension()
                .and_then(|v| v.to_str())
                == Some("mp4")),
            "范围筛选后应保留第二条视频输出"
        );

        // 广告过滤移除第一条视频轨道：不应因空流失败，第二条视频/音频/字幕应正常输出
        let out_ad = run_case("ad", vec!["--ad-keyword", "v0[.]mp4"]).await;
        let subtitle = find_subtitle_output(&out_ad);
        assert!(
            subtitle.contains("00:00:00,200 --> 00:00:00,900\nCue1"),
            "{}",
            subtitle
        );
        assert!(!subtitle.contains("Cue0"), "{}", subtitle);
        assert!(
            std::fs::read_dir(&out_ad).unwrap().flatten().any(|e| e
                .path()
                .extension()
                .and_then(|v| v.to_str())
                == Some("mp4")),
            "广告过滤后应保留第二条有效视频输出"
        );

        // 广告过滤移除第一条视频轨道后，剩余 Period 的有效覆盖范围应更新并成功混流
        let out_ad_mux = run_case(
            "ad_mux",
            vec![
                "--ad-keyword",
                "v0[.]mp4",
                "--mux-after-done",
                "--save-name",
                "result",
            ],
        )
        .await;
        let muxed = out_ad_mux.join("result.mp4");
        assert!(
            muxed.exists(),
            "广告过滤后应生成混流输出 {}",
            muxed.display()
        );
        let probe = tokio::process::Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                "stream=codec_type,duration",
                "-of",
                "json",
            ])
            .arg(&muxed)
            .output()
            .await
            .unwrap();
        assert!(probe.status.success());
        let json: serde_json::Value = serde_json::from_slice(&probe.stdout).unwrap();
        let streams = json["streams"].as_array().unwrap();
        assert_eq!(
            streams
                .iter()
                .filter(|s| s["codec_type"].as_str() == Some("video"))
                .count(),
            1,
            "{:?}",
            json
        );
        assert_eq!(
            streams
                .iter()
                .filter(|s| s["codec_type"].as_str() == Some("audio"))
                .count(),
            1,
            "{:?}",
            json
        );
        assert_eq!(
            streams
                .iter()
                .filter(|s| s["codec_type"].as_str() == Some("subtitle"))
                .count(),
            1,
            "{:?}",
            json
        );
        let sub_out = tokio::process::Command::new("ffmpeg")
            .args(["-v", "error", "-i"])
            .arg(&muxed)
            .args(["-map", "0:s:0", "-f", "srt", "-"])
            .output()
            .await
            .unwrap();
        assert!(sub_out.status.success());
        let subtitle = String::from_utf8_lossy(&sub_out.stdout);
        assert!(
            subtitle.contains("00:00:00,200 --> 00:00:00,900\nCue1"),
            "{}",
            subtitle
        );
        assert!(!subtitle.contains("Cue0"), "{}", subtitle);
    }

    #[tokio::test]
    async fn test_real_ffmpeg_dash_three_periods_ad_filter_keeps_later_subtitles() {
        use clap::Parser;
        if which::which("ffmpeg").is_err() || which::which("ffprobe").is_err() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for (name, size, color) in [
            ("v0.mp4", "96x64", "red"),
            ("v1.mp4", "96x64", "green"),
            ("v2.mp4", "128x64", "blue"),
        ] {
            let status = tokio::process::Command::new("ffmpeg")
                .args([
                    "-v",
                    "error",
                    "-y",
                    "-f",
                    "lavfi",
                    "-i",
                    &format!("color=c={}:s={}:r=25", color, size),
                    "-t",
                    "2",
                    "-c:v",
                    "libx264",
                    "-preset",
                    "ultrafast",
                    "-g",
                    "25",
                    "-pix_fmt",
                    "yuv420p",
                ])
                .arg(root.join(name))
                .status()
                .await
                .unwrap();
            assert!(status.success());
        }
        for (name, freq) in [("a0.m4a", 440), ("a1.m4a", 880), ("a2.m4a", 1320)] {
            let status = tokio::process::Command::new("ffmpeg")
                .args([
                    "-v",
                    "error",
                    "-y",
                    "-f",
                    "lavfi",
                    "-i",
                    &format!("sine=frequency={}:sample_rate=48000", freq),
                    "-t",
                    "2",
                    "-c:a",
                    "aac",
                    "-b:a",
                    "64k",
                ])
                .arg(root.join(name))
                .status()
                .await
                .unwrap();
            assert!(status.success());
        }
        for i in 0..3 {
            std::fs::write(
                root.join(format!("sub{}.vtt", i)),
                format!("WEBVTT\n\n00:00:00.200 --> 00:00:00.900\nCue{}\n", i),
            )
            .unwrap();
        }
        let manifest = root.join("manifest.mpd");
        std::fs::write(
            &manifest,
            r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD type="static" mediaPresentationDuration="PT6S">
  <Period id="p0" duration="PT2S">
    <AdaptationSet mimeType="video/mp4" codecs="avc1.64000d">
      <Representation id="v0" bandwidth="200000" width="96" height="64"><BaseURL>v0.mp4</BaseURL></Representation>
    </AdaptationSet>
    <AdaptationSet mimeType="audio/mp4" codecs="mp4a.40.2">
      <Representation id="a0" bandwidth="64000"><BaseURL>a0.m4a</BaseURL></Representation>
    </AdaptationSet>
    <AdaptationSet mimeType="text/vtt" lang="en">
      <Representation id="s0" bandwidth="1000"><BaseURL>sub0.vtt</BaseURL></Representation>
    </AdaptationSet>
  </Period>
  <Period id="p1" start="PT2S" duration="PT2S">
    <AdaptationSet mimeType="video/mp4" codecs="avc1.64000d">
      <Representation id="v1" bandwidth="200000" width="96" height="64"><BaseURL>v1.mp4</BaseURL></Representation>
    </AdaptationSet>
    <AdaptationSet mimeType="audio/mp4" codecs="mp4a.40.2">
      <Representation id="a1" bandwidth="64000"><BaseURL>a1.m4a</BaseURL></Representation>
    </AdaptationSet>
    <AdaptationSet mimeType="text/vtt" lang="en">
      <Representation id="s1" bandwidth="1000"><BaseURL>sub1.vtt</BaseURL></Representation>
    </AdaptationSet>
  </Period>
  <Period id="p2" start="PT4S" duration="PT2S">
    <AdaptationSet mimeType="video/mp4" codecs="avc1.64000d">
      <Representation id="v2" bandwidth="200000" width="128" height="64"><BaseURL>v2.mp4</BaseURL></Representation>
    </AdaptationSet>
    <AdaptationSet mimeType="audio/mp4" codecs="mp4a.40.2">
      <Representation id="a2" bandwidth="64000"><BaseURL>a2.m4a</BaseURL></Representation>
    </AdaptationSet>
    <AdaptationSet mimeType="text/vtt" lang="en">
      <Representation id="s2" bandwidth="1000"><BaseURL>sub2.vtt</BaseURL></Representation>
    </AdaptationSet>
  </Period>
</MPD>"#,
        )
        .unwrap();
        let out = root.join("out");
        let args = Args::parse_from([
            "m3u8dl",
            manifest.to_str().unwrap(),
            "--auto-select",
            "--ad-keyword",
            "v0[.]mp4",
            "--save-dir",
            out.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        Downloader::new(args).await.unwrap().run().await.unwrap();
        let subtitle = find_subtitle_output(&out);
        assert!(
            subtitle.contains("00:00:00,200 --> 00:00:00,900\nCue1"),
            "{}",
            subtitle
        );
        assert!(
            subtitle.contains("00:00:02,200 --> 00:00:02,900\nCue2"),
            "{}",
            subtitle
        );
        assert!(!subtitle.contains("Cue0"), "{}", subtitle);
        let audio_file = std::fs::read_dir(&out)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .find(|p| p.extension().and_then(|e| e.to_str()) == Some("m4a"))
            .expect("缺少合并音频");
        let probe = tokio::process::Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                "format=duration",
                "-of",
                "csv=p=0",
            ])
            .arg(&audio_file)
            .output()
            .await
            .unwrap();
        let audio_duration: f64 = String::from_utf8_lossy(&probe.stdout)
            .trim()
            .parse()
            .unwrap();
        assert!(audio_duration > 3.5, "audio duration={}", audio_duration);
    }

    #[tokio::test]
    async fn test_real_ffmpeg_hls_ts_default_merge_preserves_duration() {
        use clap::Parser;
        if which::which("ffmpeg").is_err() || which::which("ffprobe").is_err() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let media = root.join("media");
        std::fs::create_dir_all(&media).unwrap();
        let status = tokio::process::Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=160x90:rate=10",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000",
                "-t",
                "60",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-g",
                "20",
                "-keyint_min",
                "20",
                "-c:a",
                "aac",
                "-b:a",
                "64k",
                "-f",
                "hls",
                "-hls_time",
                "2",
                "-hls_list_size",
                "0",
                "-hls_segment_filename",
                media.join("seg%03d.ts").to_str().unwrap(),
            ])
            .arg(media.join("index.m3u8"))
            .status()
            .await
            .unwrap();
        assert!(status.success());
        let segment_count = std::fs::read_dir(&media)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("seg"))
            .count();
        assert_eq!(segment_count, 30);

        let run_mode = |mode: &'static str, extra: Vec<&'static str>| {
            let manifest = media.join("index.m3u8");
            let root = root.to_path_buf();
            async move {
                let out = root.join(format!("out_{}", mode));
                let mut argv = vec![
                    "m3u8dl".to_string(),
                    manifest.to_str().unwrap().to_string(),
                    "--auto-select".to_string(),
                    "--use-system-proxy".to_string(),
                    "false".to_string(),
                    "--save-dir".to_string(),
                    out.to_str().unwrap().to_string(),
                    "--tmp-dir".to_string(),
                    root.join(format!("tmp_{}", mode))
                        .to_str()
                        .unwrap()
                        .to_string(),
                    "--write-meta-json".to_string(),
                    "false".to_string(),
                    "--no-log".to_string(),
                ];
                argv.extend(extra.into_iter().map(str::to_string));
                let args = Args::parse_from(argv);
                Downloader::new(args).await.unwrap().run().await.unwrap();
                out.join("index.ts")
            }
        };

        for (mode, extra) in [
            ("default", vec![]),
            ("protocol", vec!["--use-ffmpeg-concat-protocol"]),
        ] {
            let output = run_mode(mode, extra).await;
            assert!(output.exists(), "{}: 缺少输出 {}", mode, output.display());
            let duration_probe = tokio::process::Command::new("ffprobe")
                .args([
                    "-v",
                    "error",
                    "-show_entries",
                    "format=duration",
                    "-of",
                    "csv=p=0",
                ])
                .arg(&output)
                .output()
                .await
                .unwrap();
            let duration: f64 = String::from_utf8_lossy(&duration_probe.stdout)
                .trim()
                .parse()
                .unwrap();
            assert!(
                (duration - 60.0).abs() < 0.3,
                "{}: 合并后时长异常 {}",
                mode,
                duration
            );
            let packets_probe = tokio::process::Command::new("ffprobe")
                .args([
                    "-v",
                    "error",
                    "-select_streams",
                    "v:0",
                    "-show_entries",
                    "packet=pts_time",
                    "-of",
                    "csv=p=0",
                ])
                .arg(&output)
                .output()
                .await
                .unwrap();
            assert!(packets_probe.status.success());
            let frames = String::from_utf8_lossy(&packets_probe.stdout)
                .lines()
                .filter(|line| !line.trim().is_empty())
                .count();
            assert_eq!(frames, 600, "{}: 帧数异常", mode);
        }
    }

    #[tokio::test]
    async fn test_real_ffmpeg_hls_fmp4_range_default_resets_timestamps() {
        use clap::Parser;
        if which::which("ffmpeg").is_err() || which::which("ffprobe").is_err() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for (label, bf, extra) in [
            ("default_bf0", "0", Vec::<&str>::new()),
            ("default_bf3", "3", Vec::<&str>::new()),
            ("demuxer_bf3", "3", vec!["--use-ffmpeg-concat-demuxer"]),
        ] {
            let media = root.join(format!("media_{}", label));
            std::fs::create_dir_all(&media).unwrap();
            let status = tokio::process::Command::new("ffmpeg")
                .args([
                    "-v",
                    "error",
                    "-y",
                    "-f",
                    "lavfi",
                    "-i",
                    "testsrc2=size=160x90:rate=10",
                    "-t",
                    "10",
                    "-c:v",
                    "libx264",
                    "-preset",
                    "ultrafast",
                    "-g",
                    "20",
                    "-keyint_min",
                    "20",
                    "-bf",
                    bf,
                    "-pix_fmt",
                    "yuv420p",
                    "-f",
                    "hls",
                    "-hls_time",
                    "2",
                    "-hls_list_size",
                    "0",
                    "-hls_segment_type",
                    "fmp4",
                    "-hls_fmp4_init_filename",
                    "init.mp4",
                    "-hls_segment_filename",
                    media.join("seg%03d.m4s").to_str().unwrap(),
                ])
                .arg(media.join("index.m3u8"))
                .status()
                .await
                .unwrap();
            assert!(status.success());

            let out = root.join(format!("out_{}", label));
            let mut argv = vec![
                "m3u8dl".to_string(),
                media.join("index.m3u8").to_str().unwrap().to_string(),
                "--auto-select".to_string(),
                "--custom-range".to_string(),
                "3-4".to_string(),
                "--save-dir".to_string(),
                out.to_str().unwrap().to_string(),
                "--tmp-dir".to_string(),
                root.join(format!("tmp_{}", label))
                    .to_str()
                    .unwrap()
                    .to_string(),
                "--write-meta-json".to_string(),
                "false".to_string(),
                "--no-log".to_string(),
            ];
            argv.extend(extra.into_iter().map(str::to_string));
            let args = Args::parse_from(argv);
            Downloader::new(args).await.unwrap().run().await.unwrap();
            let output = out.join("index.mp4");
            assert!(output.exists(), "{}: 缺少输出 {}", label, output.display());
            let probe = tokio::process::Command::new("ffprobe")
                .args([
                    "-v",
                    "error",
                    "-show_entries",
                    "format=start_time,duration",
                    "-show_entries",
                    "stream=nb_frames",
                    "-select_streams",
                    "v:0",
                    "-of",
                    "json",
                ])
                .arg(&output)
                .output()
                .await
                .unwrap();
            assert!(probe.status.success(), "{}: ffprobe 无法识别输出", label);
            let json: serde_json::Value = serde_json::from_slice(&probe.stdout).unwrap();
            let start: f64 = json["format"]["start_time"]
                .as_str()
                .unwrap()
                .parse()
                .unwrap();
            let duration: f64 = json["format"]["duration"]
                .as_str()
                .unwrap()
                .parse()
                .unwrap();
            let frames: usize = json["streams"][0]["nb_frames"]
                .as_str()
                .unwrap()
                .parse()
                .unwrap();
            assert!(
                start.abs() < 0.05,
                "{}: fMP4 范围合并起始时间未归零: {}",
                label,
                start
            );
            assert!(
                (duration - 4.0).abs() < 0.15,
                "{}: fMP4 范围合并时长异常: {}",
                label,
                duration
            );
            assert_eq!(frames, 40, "{}", label);
        }
    }

    #[tokio::test]
    async fn test_real_ffmpeg_hls_multiple_audio_tracks_preserved() {
        use clap::Parser;
        if which::which("ffmpeg").is_err() || which::which("ffprobe").is_err() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let media = root.join("media");
        std::fs::create_dir_all(&media).unwrap();
        let status = tokio::process::Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=160x90:rate=10",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=880:sample_rate=48000",
                "-t",
                "2",
                "-map",
                "0:v",
                "-map",
                "1:a",
                "-map",
                "2:a",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-g",
                "10",
                "-keyint_min",
                "10",
                "-c:a",
                "aac",
                "-b:a",
                "64k",
                "-f",
                "mpegts",
                media.join("base.ts").to_str().unwrap(),
            ])
            .status()
            .await
            .unwrap();
        assert!(status.success());
        std::fs::copy(media.join("base.ts"), media.join("seg000.ts")).unwrap();
        std::fs::copy(media.join("base.ts"), media.join("seg001.ts")).unwrap();
        // 以实际生成的源分片轨道数为基准，兼容不同 FFmpeg 版本的 TS 复用行为
        let probe_stream_types = |file: std::path::PathBuf| async move {
            let probe = tokio::process::Command::new("ffprobe")
                .args([
                    "-v",
                    "error",
                    "-show_entries",
                    "stream=codec_type",
                    "-of",
                    "csv=p=0",
                ])
                .arg(&file)
                .output()
                .await
                .unwrap();
            assert!(
                probe.status.success(),
                "ffprobe 无法识别 {}",
                file.display()
            );
            String::from_utf8_lossy(&probe.stdout).into_owned()
        };
        let base_text = probe_stream_types(media.join("base.ts")).await;
        let expected_video = base_text.lines().filter(|l| l.trim() == "video").count();
        let expected_audio = base_text.lines().filter(|l| l.trim() == "audio").count();
        assert!(expected_video >= 1, "源分片缺少视频轨: {}", base_text);
        assert!(expected_audio >= 2, "源分片缺少多音轨: {}", base_text);
        let single_playlist = media.join("single.m3u8");
        std::fs::write(
            &single_playlist,
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\nseg000.ts\n#EXT-X-ENDLIST\n",
        )
        .unwrap();
        let multi_playlist = media.join("multi.m3u8");
        std::fs::write(
            &multi_playlist,
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\nseg000.ts\n#EXTINF:2,\nseg001.ts\n#EXT-X-ENDLIST\n",
        )
        .unwrap();

        for (name, manifest) in [("single", &single_playlist), ("multi", &multi_playlist)] {
            for (mode, extra) in [
                ("default", Vec::<&str>::new()),
                ("protocol", vec!["--use-ffmpeg-concat-protocol"]),
                ("demuxer", vec!["--use-ffmpeg-concat-demuxer"]),
            ] {
                let tag = format!("{}_{}", name, mode);
                let out = root.join(format!("out_{}", tag));
                let mut argv = vec![
                    "m3u8dl".to_string(),
                    manifest.to_str().unwrap().to_string(),
                    "--auto-select".to_string(),
                    "--use-system-proxy".to_string(),
                    "false".to_string(),
                    "--save-dir".to_string(),
                    out.to_str().unwrap().to_string(),
                    "--tmp-dir".to_string(),
                    root.join(format!("tmp_{}", tag))
                        .to_str()
                        .unwrap()
                        .to_string(),
                    "--write-meta-json".to_string(),
                    "false".to_string(),
                    "--no-log".to_string(),
                ];
                argv.extend(extra.into_iter().map(str::to_string));
                let args = Args::parse_from(argv);
                Downloader::new(args).await.unwrap().run().await.unwrap();
                let output = out.join(format!("{}.ts", name));
                assert!(output.exists(), "{}: 缺少输出 {}", tag, output.display());
                let text = probe_stream_types(output).await;
                let video = text.lines().filter(|l| l.trim() == "video").count();
                let audio = text.lines().filter(|l| l.trim() == "audio").count();
                assert_eq!(video, expected_video, "{}: {}", tag, text);
                assert_eq!(audio, expected_audio, "{}: 多音轨丢失: {}", tag, text);
            }
        }
    }

    #[tokio::test]
    async fn test_hls_disguised_segment_extension_uses_standard_output_extension() {
        use clap::Parser;
        if which::which("ffmpeg").is_err() || which::which("ffprobe").is_err() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let media = root.join("media");
        std::fs::create_dir_all(&media).unwrap();
        let status = tokio::process::Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=160x90:rate=10",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000",
                "-t",
                "2",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-g",
                "10",
                "-c:a",
                "aac",
                "-b:a",
                "64k",
                "-f",
                "hls",
                "-hls_time",
                "1",
                "-hls_list_size",
                "0",
                "-hls_segment_filename",
                media.join("seg%d.ts").to_str().unwrap(),
            ])
            .arg(media.join("source.m3u8"))
            .status()
            .await
            .unwrap();
        assert!(status.success());
        let mut segment_names = Vec::new();
        for entry in std::fs::read_dir(&media).unwrap().flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with("seg") && name.ends_with(".ts") {
                segment_names.push(name);
            }
        }
        segment_names.sort();
        for name in &segment_names {
            let css = format!("{}.css", name.trim_end_matches(".ts"));
            std::fs::rename(media.join(name), media.join(&css)).unwrap();
        }
        let mut playlist = String::from("#EXTM3U\n#EXT-X-TARGETDURATION:1\n");
        for name in &segment_names {
            playlist.push_str(&format!(
                "#EXTINF:1,\n{}.css\n",
                name.trim_end_matches(".ts")
            ));
        }
        playlist.push_str("#EXT-X-ENDLIST\n");
        std::fs::write(media.join("index.m3u8"), playlist).unwrap();

        let out = root.join("out");
        let args = Args::parse_from([
            "m3u8dl",
            media.join("index.m3u8").to_str().unwrap(),
            "--auto-select",
            "--use-system-proxy",
            "false",
            "--save-dir",
            out.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        Downloader::new(args).await.unwrap().run().await.unwrap();
        assert!(
            !out.join("index.css").exists(),
            "不应输出无法被FFmpeg识别的 .css 扩展名"
        );
        let output = out.join("index.ts");
        assert!(output.exists(), "缺少输出 {}", output.display());
        let probe = tokio::process::Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                "stream=codec_type",
                "-of",
                "csv=p=0",
            ])
            .arg(&output)
            .output()
            .await
            .unwrap();
        assert!(probe.status.success(), "ffprobe 无法识别输出");
        let text = String::from_utf8_lossy(&probe.stdout);
        assert!(text.contains("video") && text.contains("audio"), "{}", text);
    }

    #[tokio::test]
    async fn test_stream_extension_preserves_known_formats_and_handles_empty_with_init() {
        use crate::entity::{MediaPart, MediaSegment, Playlist};
        use clap::Parser;

        let dir = tempfile::tempdir().unwrap();
        let args = Args::parse_from([
            "m3u8dl",
            "dummy",
            "--use-system-proxy",
            "false",
            "--save-dir",
            dir.path().to_str().unwrap(),
            "--tmp-dir",
            dir.path().join("tmp").to_str().unwrap(),
        ]);
        let downloader = Downloader::new(args).await.unwrap();
        let mk = |media_type: Option<MediaType>, extension: Option<&str>, with_init: bool| {
            let mut stream = StreamSpec::new("u");
            stream.media_type = media_type;
            stream.extension = extension.map(|v| v.to_string());
            if with_init {
                let mut playlist = Playlist::new("u");
                let mut part = MediaPart::new();
                part.media_init = Some(MediaSegment::new(0, "init"));
                playlist.add_media_part(part);
                stream.playlist = Some(playlist);
            }
            stream
        };
        // 合法音频扩展名即使被解析为视频也保留
        assert_eq!(
            downloader.stream_extension(&mk(Some(MediaType::Video), Some("aac"), false)),
            "aac"
        );
        // DASH WebM 音频保留 webm
        assert_eq!(
            downloader.stream_extension(&mk(Some(MediaType::Audio), Some("webm"), false)),
            "webm"
        );
        // AC3 / E-AC3 保留并在 ec3 时规范化
        assert_eq!(
            downloader.stream_extension(&mk(Some(MediaType::Audio), Some("ac3"), false)),
            "ac3"
        );
        assert_eq!(
            downloader.stream_extension(&mk(Some(MediaType::Audio), Some("ec3"), false)),
            "eac3"
        );
        assert_eq!(
            downloader.stream_extension(&mk(Some(MediaType::Audio), Some("eac3"), false)),
            "eac3"
        );
        // M4A 被识别为音频时保持 m4a 输出
        assert_eq!(
            downloader.stream_extension(&mk(Some(MediaType::Audio), Some("m4a"), false)),
            "m4a"
        );
        // 伪装扩展名按容器回退
        assert_eq!(
            downloader.stream_extension(&mk(Some(MediaType::Video), Some("css"), false)),
            "ts"
        );
        assert_eq!(
            downloader.stream_extension(&mk(Some(MediaType::Video), Some("css"), true)),
            "mp4"
        );
        // 无扩展名 fMP4 通过初始化段识别为 mp4/m4a
        assert_eq!(
            downloader.stream_extension(&mk(Some(MediaType::Video), None, true)),
            "mp4"
        );
        assert_eq!(
            downloader.stream_extension(&mk(Some(MediaType::Audio), None, true)),
            "m4a"
        );
        assert_eq!(
            downloader.stream_extension(&mk(Some(MediaType::Video), None, false)),
            "ts"
        );
    }

    #[tokio::test]
    async fn test_real_ffmpeg_multiple_complete_m4a_segments_merge_without_loss() {
        use clap::Parser;
        if which::which("ffmpeg").is_err() || which::which("ffprobe").is_err() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let media = root.join("media");
        std::fs::create_dir_all(&media).unwrap();
        for (name, freq) in [("a.m4a", 440), ("b.m4a", 880)] {
            let status = tokio::process::Command::new("ffmpeg")
                .args([
                    "-v",
                    "error",
                    "-y",
                    "-f",
                    "lavfi",
                    "-i",
                    &format!("sine=frequency={}:sample_rate=48000", freq),
                    "-t",
                    "2",
                    "-c:a",
                    "aac",
                    "-b:a",
                    "96k",
                ])
                .arg(media.join(name))
                .status()
                .await
                .unwrap();
            assert!(status.success());
        }
        let manifest = media.join("audio.m3u8");
        std::fs::write(
            &manifest,
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\na.m4a\n#EXTINF:2,\nb.m4a\n#EXT-X-ENDLIST\n",
        )
        .unwrap();

        for (mode, extra) in [
            ("default", Vec::<&str>::new()),
            ("protocol", vec!["--use-ffmpeg-concat-protocol"]),
        ] {
            let out = root.join(format!("out_{}", mode));
            let mut argv = vec![
                "m3u8dl".to_string(),
                manifest.to_str().unwrap().to_string(),
                "--auto-select".to_string(),
                "--use-system-proxy".to_string(),
                "false".to_string(),
                "--save-dir".to_string(),
                out.to_str().unwrap().to_string(),
                "--tmp-dir".to_string(),
                root.join(format!("tmp_{}", mode))
                    .to_str()
                    .unwrap()
                    .to_string(),
                "--write-meta-json".to_string(),
                "false".to_string(),
                "--no-log".to_string(),
            ];
            argv.extend(extra.into_iter().map(str::to_string));
            let args = Args::parse_from(argv);
            Downloader::new(args).await.unwrap().run().await.unwrap();
            let output = out.join("audio.m4a");
            assert!(output.exists(), "{}: 缺少输出 {}", mode, output.display());
            let probe = tokio::process::Command::new("ffprobe")
                .args([
                    "-v",
                    "error",
                    "-show_entries",
                    "format=duration",
                    "-of",
                    "csv=p=0",
                ])
                .arg(&output)
                .output()
                .await
                .unwrap();
            let duration: f64 = String::from_utf8_lossy(&probe.stdout)
                .trim()
                .parse()
                .unwrap();
            assert!(
                (duration - 4.0).abs() < 0.2,
                "{}: M4A 合并时长异常 {}",
                mode,
                duration
            );
            let pcm = tokio::process::Command::new("ffmpeg")
                .args(["-v", "error", "-i"])
                .arg(&output)
                .args(["-ac", "1", "-ar", "48000", "-f", "s16le", "-"])
                .output()
                .await
                .unwrap();
            assert!(pcm.status.success());
            let samples: Vec<i16> = pcm
                .stdout
                .as_chunks::<2>()
                .0
                .iter()
                .map(|b| i16::from_le_bytes(*b))
                .collect();
            let first = estimate_audio_frequency(&samples[4800..24000], 48000);
            let second = estimate_audio_frequency(&samples[120000..168000], 48000);
            assert!((first - 440.0).abs() < 40.0, "{}: first={}", mode, first);
            assert!(
                (second - 880.0).abs() < 60.0,
                "{}: second={} (后续 M4A 分片丢失)",
                mode,
                second
            );
        }
    }

    #[tokio::test]
    async fn test_real_ffmpeg_complete_mp4_validates_tracks_and_normalizes_timebase() {
        use clap::Parser;
        if which::which("ffmpeg").is_err() || which::which("ffprobe").is_err() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let media = root.join("media");
        std::fs::create_dir_all(&media).unwrap();

        // 两个 2 秒完整视频文件：H.264 与 MPEG-4 编码
        for (name, codec) in [("h264.mp4", "libx264"), ("mpeg4.mp4", "mpeg4")] {
            let status = tokio::process::Command::new("ffmpeg")
                .args([
                    "-v",
                    "error",
                    "-y",
                    "-f",
                    "lavfi",
                    "-i",
                    "testsrc2=size=160x90:rate=10",
                    "-t",
                    "2",
                    "-c:v",
                    codec,
                ])
                .args(if codec == "libx264" {
                    vec!["-preset", "ultrafast", "-pix_fmt", "yuv420p"]
                } else {
                    vec!["-q:v", "5"]
                })
                .arg(media.join(name))
                .status()
                .await
                .unwrap();
            assert!(status.success());
        }
        // 纯视频与视频+音频（轨道结构不一致）
        let status = tokio::process::Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=160x90:rate=10",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000",
                "-t",
                "2",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "aac",
                "-b:a",
                "64k",
                media.join("av.mp4").to_str().unwrap(),
            ])
            .status()
            .await
            .unwrap();
        assert!(status.success());
        // 相同编码参数但不同 video timescale
        for (name, timescale) in [("tb1.mp4", "10240"), ("tb2.mp4", "90000")] {
            let status = tokio::process::Command::new("ffmpeg")
                .args([
                    "-v",
                    "error",
                    "-y",
                    "-f",
                    "lavfi",
                    "-i",
                    "testsrc2=size=160x90:rate=10",
                    "-t",
                    "2",
                    "-c:v",
                    "libx264",
                    "-preset",
                    "ultrafast",
                    "-pix_fmt",
                    "yuv420p",
                    "-video_track_timescale",
                    timescale,
                ])
                .arg(media.join(name))
                .status()
                .await
                .unwrap();
            assert!(status.success());
        }

        let write_playlist = |name: &str, first: &str, second: &str| -> std::path::PathBuf {
            let path = media.join(name);
            std::fs::write(
                &path,
                format!(
                    "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\n{}\n#EXTINF:2,\n{}\n#EXT-X-ENDLIST\n",
                    first, second
                ),
            )
            .unwrap();
            path
        };
        let incompatible_codec = write_playlist("codec.m3u8", "h264.mp4", "mpeg4.mp4");
        let incompatible_tracks = write_playlist("tracks.m3u8", "h264.mp4", "av.mp4");
        let different_timebase = write_playlist("timebase.m3u8", "tb1.mp4", "tb2.mp4");

        let run = |manifest: std::path::PathBuf, tag: &'static str| {
            let root = root.to_path_buf();
            async move {
                let out = root.join(format!("out_{}", tag));
                let args = Args::parse_from([
                    "m3u8dl",
                    manifest.to_str().unwrap(),
                    "--auto-select",
                    "--use-system-proxy",
                    "false",
                    "--save-dir",
                    out.to_str().unwrap(),
                    "--tmp-dir",
                    root.join(format!("tmp_{}", tag)).to_str().unwrap(),
                    "--write-meta-json",
                    "false",
                    "--no-log",
                ]);
                let result = Downloader::new(args).await.unwrap().run().await;
                (out, result)
            }
        };

        let (out_codec, result) = run(incompatible_codec, "codec").await;
        let err = result.unwrap_err().to_string();
        assert!(err.contains("不兼容"), "{}", err);
        assert!(!out_codec.join("codec.mp4").exists());

        let (out_tracks, result) = run(incompatible_tracks, "tracks").await;
        let err = result.unwrap_err().to_string();
        assert!(err.contains("不兼容"), "{}", err);
        assert!(!out_tracks.join("tracks.mp4").exists());

        let (out_tb, result) = run(different_timebase, "timebase").await;
        result.unwrap();
        let output = out_tb.join("timebase.mp4");
        assert!(output.exists(), "缺少输出 {}", output.display());
        let probe = tokio::process::Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                "format=duration",
                "-show_entries",
                "stream=codec_type,time_base",
                "-of",
                "json",
            ])
            .arg(&output)
            .output()
            .await
            .unwrap();
        assert!(probe.status.success());
        let json: serde_json::Value = serde_json::from_slice(&probe.stdout).unwrap();
        let duration: f64 = json["format"]["duration"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        assert!((duration - 4.0).abs() < 0.2, "duration={}", duration);
        let frames_probe = tokio::process::Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-select_streams",
                "v:0",
                "-show_entries",
                "packet=pts_time",
                "-of",
                "csv=p=0",
            ])
            .arg(&output)
            .output()
            .await
            .unwrap();
        let frames = String::from_utf8_lossy(&frames_probe.stdout)
            .lines()
            .filter(|line| !line.trim().is_empty())
            .count();
        assert_eq!(frames, 40);
        let decode = tokio::process::Command::new("ffmpeg")
            .args(["-v", "error", "-i"])
            .arg(&output)
            .args(["-f", "null", "-"])
            .output()
            .await
            .unwrap();
        assert!(
            decode.status.success() && decode.stderr.is_empty(),
            "解码失败: {}",
            String::from_utf8_lossy(&decode.stderr)
        );
    }

    #[tokio::test]
    async fn test_real_ffmpeg_complete_mp4_remaps_reordered_language_audio_tracks() {
        use clap::Parser;
        if which::which("ffmpeg").is_err() || which::which("ffprobe").is_err() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let media = root.join("media");
        std::fs::create_dir_all(&media).unwrap();
        // 第一段顺序: video, eng(440Hz), fra(880Hz)
        let status = tokio::process::Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=160x90:rate=10",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=880:sample_rate=48000",
                "-t",
                "2",
                "-map",
                "0:v",
                "-map",
                "1:a",
                "-map",
                "2:a",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "aac",
                "-b:a",
                "64k",
                "-metadata:s:a:0",
                "language=eng",
                "-metadata:s:a:1",
                "language=fra",
                media.join("seg1.mp4").to_str().unwrap(),
            ])
            .status()
            .await
            .unwrap();
        assert!(status.success());
        // 第二段交换音轨顺序: video, fra(880Hz), eng(440Hz)
        let status = tokio::process::Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=160x90:rate=10",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=880:sample_rate=48000",
                "-t",
                "2",
                "-map",
                "0:v",
                "-map",
                "2:a",
                "-map",
                "1:a",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "aac",
                "-b:a",
                "64k",
                "-metadata:s:a:0",
                "language=fra",
                "-metadata:s:a:1",
                "language=eng",
                media.join("seg2.mp4").to_str().unwrap(),
            ])
            .status()
            .await
            .unwrap();
        assert!(status.success());
        let manifest = media.join("lang.m3u8");
        std::fs::write(
            &manifest,
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\nseg1.mp4\n#EXTINF:2,\nseg2.mp4\n#EXT-X-ENDLIST\n",
        )
        .unwrap();
        let out = root.join("out");
        let args = Args::parse_from([
            "m3u8dl",
            manifest.to_str().unwrap(),
            "--auto-select",
            "--use-system-proxy",
            "false",
            "--save-dir",
            out.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        Downloader::new(args).await.unwrap().run().await.unwrap();
        let output = out.join("lang.mp4");
        assert!(output.exists(), "缺少输出 {}", output.display());
        let probe = tokio::process::Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                "stream=index,codec_type:stream_tags=language",
                "-of",
                "json",
            ])
            .arg(&output)
            .output()
            .await
            .unwrap();
        assert!(probe.status.success());
        let json: serde_json::Value = serde_json::from_slice(&probe.stdout).unwrap();
        let streams = json["streams"].as_array().unwrap();
        let mut languages = std::collections::HashMap::new();
        for stream in streams {
            if stream["codec_type"].as_str() == Some("audio") {
                let idx = stream["index"].as_u64().unwrap();
                let lang = stream["tags"]["language"].as_str().unwrap().to_string();
                languages.insert(lang, idx);
            }
        }
        assert!(
            languages.contains_key("eng") && languages.contains_key("fra"),
            "{:?}",
            languages
        );
        for (language, expected_freq) in [("eng", 440.0), ("fra", 880.0)] {
            let stream_index = languages[language];
            let pcm = tokio::process::Command::new("ffmpeg")
                .args(["-v", "error", "-i"])
                .arg(&output)
                .args([
                    "-map",
                    &format!("0:{}", stream_index),
                    "-ac",
                    "1",
                    "-ar",
                    "48000",
                    "-f",
                    "s16le",
                    "-",
                ])
                .output()
                .await
                .unwrap();
            assert!(pcm.status.success());
            let samples: Vec<i16> = pcm
                .stdout
                .as_chunks::<2>()
                .0
                .iter()
                .map(|b| i16::from_le_bytes(*b))
                .collect();
            let first = estimate_audio_frequency(&samples[4800..24000], 48000);
            let second = estimate_audio_frequency(&samples[120000..168000], 48000);
            assert!(
                (first - expected_freq).abs() < 40.0,
                "{} first={}",
                language,
                first
            );
            assert!(
                (second - expected_freq).abs() < 60.0,
                "{} second={} (音轨串轨)",
                language,
                second
            );
        }
    }

    #[tokio::test]
    async fn test_real_ffmpeg_complete_mp4_remaps_same_language_tracks_by_metadata() {
        use clap::Parser;
        if which::which("ffmpeg").is_err() || which::which("ffprobe").is_err() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let media = root.join("media");
        std::fs::create_dir_all(&media).unwrap();

        let cases = [
            ("handler_eng", "eng", ("English", "French"), None),
            ("handler_und", "und", ("English", "French"), None),
        ];
        for (case, language, handlers, titles) in cases {
            let case_dir = media.join(case);
            std::fs::create_dir_all(&case_dir).unwrap();
            let seg1 = case_dir.join("seg1.mp4");
            let seg2 = case_dir.join("seg2.mp4");
            create_two_audio_mp4_fixture(&seg1, (language, language), false, handlers, titles)
                .await;
            create_two_audio_mp4_fixture(&seg2, (language, language), true, handlers, titles).await;
            let manifest = case_dir.join("same.m3u8");
            std::fs::write(
                &manifest,
                "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\nseg1.mp4\n#EXTINF:2,\nseg2.mp4\n#EXT-X-ENDLIST\n",
            )
            .unwrap();

            let out = root.join(format!("out_{}", case));
            let args = Args::parse_from([
                "m3u8dl",
                manifest.to_str().unwrap(),
                "--auto-select",
                "--use-system-proxy",
                "false",
                "--save-dir",
                out.to_str().unwrap(),
                "--tmp-dir",
                root.join(format!("tmp_{}", case)).to_str().unwrap(),
                "--write-meta-json",
                "false",
                "--no-log",
            ]);
            Downloader::new(args).await.unwrap().run().await.unwrap();
            let output = out.join("same.mp4");
            assert!(output.exists(), "{}: 缺少输出 {}", case, output.display());
            let audios = probe_audio_streams_json(&output).await;
            assert_eq!(audios.len(), 2, "{}: 音轨数量异常", case);
            for (pos, (stream, expected_label)) in
                audios.iter().zip(["English", "French"]).enumerate()
            {
                assert_eq!(
                    stream_tag_lower(stream, "handler_name"),
                    expected_label.to_ascii_lowercase(),
                    "{}: 第 {} 条音轨标签未按基准顺序重排: {:?}",
                    case,
                    pos + 1,
                    stream["tags"]
                );
            }
            let english_idx = audios[0]["index"].as_u64().unwrap();
            let french_idx = audios[1]["index"].as_u64().unwrap();
            assert_audio_track_frequency(&output, english_idx, 440.0, &format!("{} English", case))
                .await;
            assert_audio_track_frequency(&output, french_idx, 880.0, &format!("{} French", case))
                .await;
        }
    }

    #[tokio::test]
    async fn test_real_ffmpeg_hls_discontinuity_remaps_reordered_language_audio_tracks() {
        use clap::Parser;
        if which::which("ffmpeg").is_err() || which::which("ffprobe").is_err() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let media = root.join("media");
        std::fs::create_dir_all(&media).unwrap();
        let seg1 = media.join("seg1.mp4");
        let seg2 = media.join("seg2.mp4");
        create_two_audio_mp4_fixture(&seg1, ("eng", "fra"), false, ("English", "French"), None)
            .await;
        create_two_audio_mp4_fixture(&seg2, ("eng", "fra"), true, ("English", "French"), None)
            .await;
        let manifest = media.join("disc.m3u8");
        std::fs::write(
            &manifest,
            "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\nseg1.mp4\n#EXT-X-DISCONTINUITY\n#EXTINF:2,\nseg2.mp4\n#EXT-X-ENDLIST\n",
        )
        .unwrap();
        let out = root.join("out");
        let args = Args::parse_from([
            "m3u8dl",
            manifest.to_str().unwrap(),
            "--auto-select",
            "--use-system-proxy",
            "false",
            "--save-dir",
            out.to_str().unwrap(),
            "--tmp-dir",
            root.join("tmp").to_str().unwrap(),
            "--write-meta-json",
            "false",
            "--no-log",
        ]);
        Downloader::new(args).await.unwrap().run().await.unwrap();
        let output = out.join("disc.mp4");
        assert!(output.exists(), "缺少输出 {}", output.display());
        let audios = probe_audio_streams_json(&output).await;
        assert_eq!(audios.len(), 2, "DISCONTINUITY 合并后音轨数量异常");
        assert_eq!(stream_tag_lower(&audios[0], "language"), "eng");
        assert_eq!(stream_tag_lower(&audios[1], "language"), "fra");
        assert_eq!(stream_tag_lower(&audios[0], "handler_name"), "english");
        assert_eq!(stream_tag_lower(&audios[1], "handler_name"), "french");
        let english_idx = audios[0]["index"].as_u64().unwrap();
        let french_idx = audios[1]["index"].as_u64().unwrap();
        assert_audio_track_frequency(&output, english_idx, 440.0, "discontinuity English").await;
        assert_audio_track_frequency(&output, french_idx, 880.0, "discontinuity French").await;
    }

    #[tokio::test]
    async fn test_real_ffmpeg_remaps_audio_when_partial_metadata_missing() {
        use clap::Parser;
        if which::which("ffmpeg").is_err() || which::which("ffprobe").is_err() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for (mode, discontinuity) in [("segments", false), ("discontinuity", true)] {
            let media = root.join(format!("media_{}", mode));
            std::fs::create_dir_all(&media).unwrap();
            let seg1 = media.join("seg1.mp4");
            let seg2 = media.join("seg2.mp4");
            // 第一段：English=440Hz(handler English), French=880Hz(handler French)
            create_two_audio_mp4_fixture(&seg1, ("eng", "eng"), false, ("English", "French"), None)
                .await;
            // 第二段交换顺序，并缺失 English 轨的 handler_name
            create_two_audio_mp4_fixture(&seg2, ("eng", "eng"), true, ("", "French"), None).await;
            let manifest = media.join("partial.m3u8");
            let separator = if discontinuity {
                "#EXT-X-DISCONTINUITY\n"
            } else {
                ""
            };
            std::fs::write(
                &manifest,
                format!(
                    "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\nseg1.mp4\n{}#EXTINF:2,\nseg2.mp4\n#EXT-X-ENDLIST\n",
                    separator
                ),
            )
            .unwrap();
            let out = root.join(format!("out_{}", mode));
            let args = Args::parse_from([
                "m3u8dl",
                manifest.to_str().unwrap(),
                "--auto-select",
                "--use-system-proxy",
                "false",
                "--save-dir",
                out.to_str().unwrap(),
                "--tmp-dir",
                root.join(format!("tmp_{}", mode)).to_str().unwrap(),
                "--write-meta-json",
                "false",
                "--no-log",
            ]);
            Downloader::new(args).await.unwrap().run().await.unwrap();
            let output = out.join("partial.mp4");
            assert!(output.exists(), "{}: 缺少输出 {}", mode, output.display());
            let audios = probe_audio_streams_json(&output).await;
            assert_eq!(audios.len(), 2, "{}: 音轨数量异常", mode);
            // 精确匹配 French 轨后，English 轨应通过剩余候选正确匹配
            assert_eq!(stream_tag_lower(&audios[1], "handler_name"), "french");
            let first_idx = audios[0]["index"].as_u64().unwrap();
            let second_idx = audios[1]["index"].as_u64().unwrap();
            assert_audio_track_frequency(&output, first_idx, 440.0, &format!("{} English", mode))
                .await;
            assert_audio_track_frequency(&output, second_idx, 880.0, &format!("{} French", mode))
                .await;
        }
    }

    #[test]
    fn test_plan_part_track_mappings_warns_when_reference_identity_duplicated() {
        use crate::merger::{MediaProbeInfo, MediaStreamProbe};
        use std::io::Write;
        use std::sync::{Arc, Mutex};

        #[derive(Clone)]
        struct SharedBuffer(Arc<Mutex<Vec<u8>>>);
        struct SharedWriter(Arc<Mutex<Vec<u8>>>);
        impl Write for SharedWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for SharedBuffer {
            type Writer = SharedWriter;
            fn make_writer(&'a self) -> Self::Writer {
                SharedWriter(self.0.clone())
            }
        }

        let make_stream = |index: usize, handler: Option<&str>| MediaStreamProbe {
            index,
            codec_type: "audio".to_string(),
            stable_key: "codec_type=audio,codec_name=aac".to_string(),
            time_base: Some("1/48000".to_string()),
            language: Some("eng".to_string()),
            handler_name: handler.map(str::to_string),
            title: None,
        };
        // 参考分片两条音轨身份完全一致；候选分片顺序交换且仅一条有明确 handler_name
        let reference = MediaProbeInfo {
            streams: vec![
                make_stream(0, Some("SoundHandler")),
                make_stream(1, Some("SoundHandler")),
            ],
        };
        let candidate = MediaProbeInfo {
            streams: vec![
                make_stream(0, Some("SoundHandler")),
                make_stream(1, Some("English")),
            ],
        };
        let buffer = SharedBuffer(Arc::new(Mutex::new(Vec::new())));
        let subscriber = tracing_subscriber::fmt()
            .with_writer(buffer.clone())
            .with_ansi(false)
            .with_max_level(tracing::Level::WARN)
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);
        let mappings =
            plan_part_track_mappings(&[reference, candidate], "完整 MP4/M4A 分片").unwrap();
        assert_eq!(mappings[1], vec![0, 1]);
        let logs = String::from_utf8(buffer.0.lock().unwrap().clone()).unwrap();
        assert!(logs.contains("无法唯一区分"), "未输出歧义警告: {}", logs);
    }

    #[test]
    fn test_plan_part_track_mappings_uses_title_to_remap_same_language_tracks() {
        use crate::merger::{MediaProbeInfo, MediaStreamProbe};

        let make_stream = |index: usize, title: &str| MediaStreamProbe {
            index,
            codec_type: "audio".to_string(),
            stable_key: "codec_type=audio,codec_name=aac".to_string(),
            time_base: Some("1/48000".to_string()),
            language: Some("eng".to_string()),
            handler_name: Some("soundhandler".to_string()),
            title: Some(title.to_string()),
        };
        let reference = MediaProbeInfo {
            streams: vec![make_stream(1, "english"), make_stream(2, "french")],
        };
        let candidate = MediaProbeInfo {
            streams: vec![make_stream(1, "french"), make_stream(2, "english")],
        };
        let mappings =
            plan_part_track_mappings(&[reference, candidate], "完整 MP4/M4A 分片").unwrap();
        assert_eq!(mappings[0], vec![1, 2]);
        assert_eq!(mappings[1], vec![2, 1]);
    }
}
