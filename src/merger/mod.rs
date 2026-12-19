use anyhow::{anyhow, Result};
use std::path::{Path, PathBuf};
use tracing::{error, info, warn};
use which::which;

/// 校验输出文件存在、为普通文件且非空
async fn validate_nonempty_output(output: &Path) -> Result<()> {
    let metadata = tokio::fs::metadata(output)
        .await
        .map_err(|e| anyhow!("输出文件不存在 {}: {}", output.display(), e))?;
    if !metadata.is_file() || metadata.len() == 0 {
        return Err(anyhow!("输出文件无效或为空: {}", output.display()));
    }
    Ok(())
}

/// 校验合并输出；校验失败时删除无效/空输出文件
async fn validate_merge_output(output: &Path) -> Result<()> {
    match validate_nonempty_output(output).await {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = tokio::fs::remove_file(output).await;
            Err(e)
        }
    }
}

/// 单个媒体轨道的 ffprobe 探测信息
#[derive(Debug, Clone)]
pub struct MediaStreamProbe {
    /// 文件内的原始绝对 stream index（供 FFmpeg -map 显式映射）
    pub index: usize,
    pub codec_type: String,
    pub stable_key: String,
    pub time_base: Option<String>,
    /// 轨道语言标签（统一小写）
    pub language: Option<String>,
    /// 轨道 handler_name 标签（统一小写），用于区分同语言多音轨
    pub handler_name: Option<String>,
    /// 轨道标题标签（统一小写，兼容 MP4 的 name 标签）
    pub title: Option<String>,
}

impl MediaStreamProbe {
    /// 判断两条轨道的基础内容是否兼容（轨道类型、编码参数、语言标签）
    pub fn same_track_content(&self, other: &Self) -> bool {
        self.codec_type == other.codec_type
            && self.stable_key == other.stable_key
            && self.language == other.language
    }

    /// 判断两条轨道是否为同一逻辑轨道（基础内容及 handler_name/标题等辅助标签均一致）
    pub fn same_track_identity(&self, other: &Self) -> bool {
        self.same_track_content(other)
            && self.handler_name == other.handler_name
            && self.title == other.title
    }
}

/// 媒体文件的轨道探测信息（保持文件内原始轨道顺序）
#[derive(Debug, Clone)]
pub struct MediaProbeInfo {
    pub streams: Vec<MediaStreamProbe>,
}

impl MediaProbeInfo {
    /// 轨道数量、顺序、结构与编码参数（不含 time_base）是否一致
    pub fn content_matches(&self, other: &Self) -> bool {
        self.streams.len() == other.streams.len()
            && self
                .streams
                .iter()
                .zip(&other.streams)
                .all(|(a, b)| a.same_track_content(b))
    }

    pub fn time_bases_match(&self, other: &Self) -> bool {
        self.streams.len() == other.streams.len()
            && self
                .streams
                .iter()
                .zip(&other.streams)
                .all(|(a, b)| a.time_base == b.time_base)
    }

    /// 取视频轨 time_base 的分母作为统一后的 video_track_timescale
    pub fn video_timescale(&self) -> Option<u64> {
        self.streams
            .iter()
            .find(|s| s.codec_type == "video")
            .and_then(|s| s.time_base.as_deref())
            .and_then(parse_time_base_timescale)
    }
}

fn parse_time_base_timescale(time_base: &str) -> Option<u64> {
    let (num, den) = time_base.trim().split_once('/')?;
    let denominator: u64 = den.trim().parse().ok()?;
    if denominator == 0 {
        return None;
    }
    let numerator: f64 = num.trim().parse().ok()?;
    if !numerator.is_finite() || numerator <= 0.0 {
        return None;
    }
    if (numerator - 1.0).abs() < f64::EPSILON {
        Some(denominator)
    } else {
        let scale = denominator as f64 / numerator;
        if scale >= 1.0 && scale.is_finite() {
            Some(scale.round() as u64)
        } else {
            None
        }
    }
}

/// 混流时附带的外部/下载字幕轨道
#[derive(Debug, Clone)]
pub struct SubtitleMuxInput {
    pub path: PathBuf,
    pub language: Option<String>,
    pub name: Option<String>,
}

/// 流合并器
pub struct StreamMerger {
    ffmpeg_path: Option<PathBuf>,
    use_concat_demuxer: bool,
    binary_merge: bool,
}

impl StreamMerger {
    pub fn new(ffmpeg_path: Option<PathBuf>, use_concat_demuxer: bool, binary_merge: bool) -> Self {
        Self {
            ffmpeg_path,
            use_concat_demuxer,
            binary_merge,
        }
    }

    /// 合并TS分片
    pub async fn merge_ts(&self, input_files: &[PathBuf], output: &Path) -> Result<()> {
        if input_files.is_empty() {
            return Err(anyhow!("没有可合并的文件"));
        }

        if self.binary_merge {
            self.binary_merge_files(input_files, output).await
        } else {
            self.ffmpeg_concat(input_files, output).await
        }
    }

    /// 按字节顺序拼接文件（不额外校验或记录最终输出日志）
    async fn concatenate_files(&self, input_files: &[PathBuf], output: &Path) -> Result<()> {
        // 确保输出目录存在
        if let Some(parent) = output.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| anyhow!("创建输出目录失败: {}", e))?;
        }

        let mut output_file = tokio::fs::File::create(output)
            .await
            .map_err(|e| anyhow!("创建输出文件失败: {}", e))?;

        for input in input_files {
            if !input.exists() {
                warn!("跳过不存在的文件: {}", input.display());
                continue;
            }
            let data = tokio::fs::read(input)
                .await
                .map_err(|e| anyhow!("读取文件失败 {}: {}", input.display(), e))?;

            tokio::io::AsyncWriteExt::write_all(&mut output_file, &data)
                .await
                .map_err(|e| anyhow!("写入失败: {}", e))?;
        }

        tokio::io::AsyncWriteExt::flush(&mut output_file)
            .await
            .map_err(|e| anyhow!("刷新文件失败: {}", e))?;
        Ok(())
    }

    /// 二进制合并
    async fn binary_merge_files(&self, input_files: &[PathBuf], output: &Path) -> Result<()> {
        info!("使用二进制合并: {} 个文件", input_files.len());
        self.concatenate_files(input_files, output).await?;
        validate_merge_output(output).await?;
        info!("二进制合并完成: {}", output.display());
        Ok(())
    }

    /// 将输入分片按字节顺序拼接为唯一临时文件，再交给 FFmpeg 无损重封装。
    /// 用于连续 TS 分片或单初始化段 fMP4，既避免 concat 协议命令行长度超限，
    /// 又避免 concat demuxer 对分片时间戳/时长重新累加造成的异常。
    pub async fn merge_sequential_remux(
        &self,
        input_files: &[PathBuf],
        output: &Path,
    ) -> Result<()> {
        if input_files.is_empty() {
            return Err(anyhow!("没有可合并的文件"));
        }
        if let Some(parent) = output.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| anyhow!("创建输出目录失败: {}", e))?;
        }
        // 单个完整文件直接复制，避免无意义重封装及默认轨道筛选导致轨道丢失
        if input_files.len() == 1 {
            tokio::fs::copy(&input_files[0], output)
                .await
                .map_err(|e| anyhow!("复制文件失败: {}", e))?;
            validate_merge_output(output).await?;
            info!("单文件直接复制: {}", output.display());
            return Ok(());
        }

        let ffmpeg = self.find_ffmpeg()?;
        info!("使用FFmpeg顺序重封装合并: {} 个文件", input_files.len());

        let parent = output
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let ext = output
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("ts")
            .to_string();
        let temp_file = tempfile::Builder::new()
            .prefix(".m3u8dl-concat-")
            .suffix(&format!(".{}", ext))
            .tempfile_in(parent)
            .map_err(|e| anyhow!("创建顺序拼接临时文件失败: {}", e))?;
        let temp_path = temp_file.into_temp_path();
        let temp_path_buf = temp_path.to_path_buf();

        self.concatenate_files(input_files, &temp_path_buf).await?;
        validate_nonempty_output(&temp_path_buf).await?;

        let status = tokio::process::Command::new(&ffmpeg)
            .args(["-v", "error", "-y", "-i"])
            .arg(&temp_path_buf)
            // 显式映射所有兼容轨道，避免 FFmpeg 自动选择时丢失多音轨/字幕/数据轨
            .args([
                "-map", "0:v?", "-map", "0:a?", "-map", "0:s?", "-map", "0:d?", "-c", "copy",
            ])
            .arg(output)
            .output()
            .await
            .map_err(|e| anyhow!("执行FFmpeg顺序重封装失败: {}", e))?;
        if !status.status.success() {
            let stderr = String::from_utf8_lossy(&status.stderr);
            error!("FFmpeg错误: {}", stderr);
            return Err(anyhow!("FFmpeg顺序重封装失败"));
        }
        validate_merge_output(output).await?;
        self.validate_media_streams(&ffmpeg, output).await?;
        info!("FFmpeg顺序重封装合并完成: {}", output.display());
        Ok(())
    }

    /// 使用FFmpeg合并
    async fn ffmpeg_concat(&self, input_files: &[PathBuf], output: &Path) -> Result<()> {
        let ffmpeg = self.find_ffmpeg()?;

        if input_files.is_empty() {
            return Err(anyhow!("没有可合并的文件"));
        }

        // 如果只有一个文件且不需要转封装，直接复制
        if input_files.len() == 1 {
            tokio::fs::copy(&input_files[0], output)
                .await
                .map_err(|e| anyhow!("复制文件失败: {}", e))?;
            validate_merge_output(output).await?;
            info!("单文件直接复制: {}", output.display());
            return Ok(());
        }

        info!("使用FFmpeg合并: {} 个文件", input_files.len());

        // 确保输出目录存在
        if let Some(parent) = output.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| anyhow!("创建输出目录失败: {}", e))?;
        }

        if self.use_concat_demuxer {
            self.ffmpeg_concat_demuxer(&ffmpeg, input_files, output)
                .await
        } else {
            self.ffmpeg_concat_protocol(&ffmpeg, input_files, output)
                .await
        }
    }

    /// FFmpeg concat 协议模式
    async fn ffmpeg_concat_protocol(
        &self,
        ffmpeg: &Path,
        input_files: &[PathBuf],
        output: &Path,
    ) -> Result<()> {
        // 构建 concat 协议 URL: "concat:file1|file2|file3"
        let concat_input: String = input_files
            .iter()
            .filter(|f| f.exists())
            .map(|f| f.to_string_lossy().to_string())
            .collect::<Vec<_>>()
            .join("|");

        if concat_input.is_empty() {
            return Err(anyhow!("没有可用的输入文件"));
        }

        let concat_url = format!("concat:{}", concat_input);

        let status = tokio::process::Command::new(ffmpeg)
            .arg("-i")
            .arg(&concat_url)
            .args([
                "-map", "0:v?", "-map", "0:a?", "-map", "0:s?", "-map", "0:d?", "-c", "copy",
            ])
            .arg("-y")
            .arg(output)
            .output()
            .await
            .map_err(|e| anyhow!("执行FFmpeg失败: {}", e))?;

        if !status.status.success() {
            let stderr = String::from_utf8_lossy(&status.stderr);
            error!("FFmpeg错误: {}", stderr);
            return Err(anyhow!("FFmpeg合并失败"));
        }
        validate_merge_output(output).await?;
        self.validate_media_streams(ffmpeg, output).await?;

        info!("FFmpeg concat协议合并完成: {}", output.display());
        Ok(())
    }

    /// FFmpeg concat demuxer 模式
    async fn ffmpeg_concat_demuxer(
        &self,
        ffmpeg: &Path,
        input_files: &[PathBuf],
        output: &Path,
    ) -> Result<()> {
        // 使用独立临时文件作为 concat 列表，绝不复用/删除用户输出目录中的既有文件
        let mut list_content = String::new();

        for input in input_files {
            if !input.exists() {
                warn!("跳过不存在的文件: {}", input.display());
                continue;
            }
            // concat demuxer 会相对列表文件所在目录解析相对路径，
            // 因此必须写入绝对路径，避免输出文件位于子目录时找不到输入
            let absolute = std::fs::canonicalize(input).unwrap_or_else(|_| {
                if input.is_absolute() {
                    input.clone()
                } else {
                    std::env::current_dir().unwrap_or_default().join(input)
                }
            });
            // 转义单引号
            let escaped = absolute.to_string_lossy().replace("'", "'\\''");
            list_content.push_str(&format!("file '{}'\n", escaped));
        }
        if list_content.is_empty() {
            return Err(anyhow!("没有可用的输入文件"));
        }

        let mut list_file = tempfile::Builder::new()
            .prefix("m3u8dl-concat-")
            .suffix(".txt")
            .tempfile()
            .map_err(|e| anyhow!("创建临时列表文件失败: {}", e))?;
        {
            use std::io::Write;
            list_file
                .write_all(list_content.as_bytes())
                .map_err(|e| anyhow!("写入临时列表文件失败: {}", e))?;
            list_file
                .flush()
                .map_err(|e| anyhow!("刷新临时列表文件失败: {}", e))?;
        }
        let list_path = list_file.path().to_path_buf();

        let status = tokio::process::Command::new(ffmpeg)
            .arg("-f")
            .arg("concat")
            .arg("-safe")
            .arg("0")
            .arg("-i")
            .arg(&list_path)
            .args([
                "-map", "0:v?", "-map", "0:a?", "-map", "0:s?", "-map", "0:d?", "-c", "copy",
            ])
            .arg("-y")
            .arg(output)
            .output()
            .await
            .map_err(|e| anyhow!("执行FFmpeg失败: {}", e))?;
        drop(list_file);

        if !status.status.success() {
            let stderr = String::from_utf8_lossy(&status.stderr);
            error!("FFmpeg错误: {}", stderr);
            return Err(anyhow!("FFmpeg合并失败"));
        }
        validate_merge_output(output).await?;
        self.validate_media_streams(ffmpeg, output).await?;

        info!("FFmpeg concat demuxer合并完成: {}", output.display());
        Ok(())
    }

    /// 使用 ffprobe 提取媒体文件的轨道关键参数（含 time_base），用于多部分拼接前的兼容性校验。
    /// 返回 Ok(None) 表示未找到 ffprobe。
    pub async fn probe_media_info(&self, file: &Path) -> Result<Option<MediaProbeInfo>> {
        let ffmpeg = self.find_ffmpeg()?;
        let Some(ffprobe) = self.find_ffprobe(&ffmpeg) else {
            return Ok(None);
        };
        let output = tokio::process::Command::new(&ffprobe)
            .args([
                "-v",
                "error",
                "-show_entries",
                "stream=codec_type,codec_name,profile,width,height,pix_fmt,sample_aspect_ratio,r_frame_rate,channels,sample_rate,channel_layout,time_base:stream_tags=language,handler_name,title,name",
                "-of",
                "json",
            ])
            .arg(file)
            .output()
            .await
            .map_err(|e| anyhow!("执行ffprobe失败: {}", e))?;
        if !output.status.success() {
            return Err(anyhow!(
                "ffprobe分析失败: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        let json: serde_json::Value = serde_json::from_slice(&output.stdout)
            .map_err(|e| anyhow!("解析ffprobe输出失败: {}", e))?;
        let streams = json
            .get("streams")
            .and_then(|v| v.as_array())
            .ok_or_else(|| anyhow!("ffprobe输出缺少streams信息"))?;
        let keys = [
            "codec_type",
            "codec_name",
            "profile",
            "width",
            "height",
            "pix_fmt",
            "sample_aspect_ratio",
            "r_frame_rate",
            "channels",
            "sample_rate",
            "channel_layout",
        ];
        let mut probed_streams = Vec::new();
        for (position, stream) in streams.iter().enumerate() {
            let Some(obj) = stream.as_object() else {
                continue;
            };
            let stream_index = obj
                .get("index")
                .and_then(|v| v.as_u64())
                .map(|v| v as usize)
                .unwrap_or(position);
            let tags = obj.get("tags").and_then(|v| v.as_object());
            let read_tag = |keys: &[&str]| -> Option<String> {
                keys.iter().find_map(|key| {
                    tags.and_then(|tags| tags.get(*key))
                        .and_then(|v| v.as_str())
                        .map(|s| s.trim().to_lowercase())
                        .filter(|s| !s.is_empty())
                })
            };
            let language = read_tag(&["language"]);
            let handler_name = read_tag(&["handler_name"]);
            let title = read_tag(&["title", "name"]);
            let mut fields = Vec::new();
            for key in keys {
                if let Some(value) = obj.get(key) {
                    match value {
                        serde_json::Value::String(s) if !s.is_empty() => {
                            fields.push(format!("{}={}", key, s));
                        }
                        serde_json::Value::Number(n) => {
                            fields.push(format!("{}={}", key, n));
                        }
                        _ => {}
                    }
                }
            }
            let codec_type = obj
                .get("codec_type")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown")
                .to_string();
            let time_base = obj
                .get("time_base")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string());
            probed_streams.push(MediaStreamProbe {
                index: stream_index,
                codec_type,
                stable_key: fields.join(","),
                time_base,
                language,
                handler_name,
                title,
            });
        }
        if probed_streams.is_empty() {
            return Err(anyhow!("ffprobe未解析到任何媒体轨道"));
        }
        Ok(Some(MediaProbeInfo {
            streams: probed_streams,
        }))
    }

    /// 使用指定流映射无损重新封装媒体部分：
    /// - 按 stream_map 统一轨道排列顺序（未提供时默认视频、音频、字幕）
    /// - 将起始时间戳归零（修复裁剪后残留原始偏移导致的拼接空洞）
    /// - 可选统一视频轨道 timescale
    ///
    /// stream_map 为按输出顺序排列的输入绝对 stream index。
    pub async fn normalize_media_part_with_map(
        &self,
        input: &Path,
        output: &Path,
        video_timescale: Option<u64>,
        stream_map: Option<&[usize]>,
    ) -> Result<()> {
        let ffmpeg = self.find_ffmpeg()?;
        if let Some(parent) = output.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| anyhow!("创建输出目录失败: {}", e))?;
        }
        let mut command = tokio::process::Command::new(&ffmpeg);
        command.args(["-v", "error", "-y", "-i"]).arg(input);
        match stream_map {
            Some(map) if !map.is_empty() => {
                for index in map {
                    command.arg("-map").arg(format!("0:{}", index));
                }
            }
            _ => {
                command.args(["-map", "0:v?", "-map", "0:a?", "-map", "0:s?"]);
            }
        }
        command.args(["-c", "copy", "-avoid_negative_ts", "make_zero"]);
        if let Some(timescale) = video_timescale {
            command
                .arg("-video_track_timescale")
                .arg(timescale.to_string());
        }
        let status = command
            .arg(output)
            .output()
            .await
            .map_err(|e| anyhow!("执行FFmpeg规范化部分文件失败: {}", e))?;
        if !status.status.success() {
            return Err(anyhow!(
                "FFmpeg规范化部分文件失败: {}",
                String::from_utf8_lossy(&status.stderr).trim()
            ));
        }
        validate_merge_output(output).await?;
        Ok(())
    }

    /// 按时间区间裁剪音频输出文件（原地替换；单区间优先无损复制，失败或多区间时重新编码）
    pub async fn trim_audio_in_place(&self, path: &Path, ranges: &[(f64, f64)]) -> Result<()> {
        let ffmpeg = self.find_ffmpeg()?;
        if ranges.is_empty()
            || ranges
                .iter()
                .any(|(start, end)| !start.is_finite() || !end.is_finite() || *end <= *start + 1e-6)
        {
            return Err(anyhow!("无效的音频裁剪范围: {:?}", ranges));
        }
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("m4a")
            .to_string();
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        // 使用唯一临时文件，绝不触碰输出目录中已有的同名临时文件
        let temp_file = tempfile::Builder::new()
            .prefix(".m3u8dl-audio-trim-")
            .suffix(&format!(".{}", ext))
            .tempfile_in(parent)
            .map_err(|e| anyhow!("创建音频裁剪临时文件失败: {}", e))?;
        let temp_path = temp_file.into_temp_path();
        let temp_output = temp_path.to_path_buf();

        if ranges.len() == 1 {
            let (start, end) = ranges[0];
            let start_arg = format!("{:.6}", start);
            let duration_arg = format!("{:.6}", end - start);
            let end_arg = format!("{:.6}", end);
            let status = tokio::process::Command::new(&ffmpeg)
                .args(["-v", "error", "-y", "-i"])
                .arg(path)
                .args([
                    "-map",
                    "0:a:0",
                    "-ss",
                    &start_arg,
                    "-t",
                    &duration_arg,
                    "-c:a",
                    "copy",
                    "-avoid_negative_ts",
                    "make_zero",
                ])
                .arg(&temp_output)
                .output()
                .await
                .map_err(|e| anyhow!("执行FFmpeg裁剪音频失败: {}", e))?;

            if !status.status.success()
                || !temp_output.exists()
                || temp_output.metadata().map(|m| m.len()).unwrap_or(0) == 0
            {
                let _ = tokio::fs::remove_file(&temp_output).await;
                let filter = format!(
                    "atrim=start={}:end={},asetpts=PTS-STARTPTS",
                    start_arg, end_arg
                );
                let status = tokio::process::Command::new(&ffmpeg)
                    .args(["-v", "error", "-y", "-i"])
                    .arg(path)
                    .args([
                        "-map", "0:a:0", "-af", &filter, "-c:a", "aac", "-b:a", "192k",
                    ])
                    .arg(&temp_output)
                    .output()
                    .await
                    .map_err(|e| anyhow!("执行FFmpeg重新编码裁剪音频失败: {}", e))?;
                if !status.status.success() {
                    return Err(anyhow!(
                        "FFmpeg裁剪音频失败: {}",
                        String::from_utf8_lossy(&status.stderr).trim()
                    ));
                }
            }
        } else {
            // 多个保留区间：逐段 atrim 后使用 concat 过滤器拼接
            let mut filter = String::new();
            for (index, (start, end)) in ranges.iter().enumerate() {
                filter.push_str(&format!(
                    "[0:a]atrim=start={:.6}:end={:.6},asetpts=PTS-STARTPTS[a{}];",
                    start, end, index
                ));
            }
            for index in 0..ranges.len() {
                filter.push_str(&format!("[a{}]", index));
            }
            filter.push_str(&format!("concat=n={}:v=0:a=1[out]", ranges.len()));
            let status = tokio::process::Command::new(&ffmpeg)
                .args(["-v", "error", "-y", "-i"])
                .arg(path)
                .args([
                    "-filter_complex",
                    &filter,
                    "-map",
                    "[out]",
                    "-c:a",
                    "aac",
                    "-b:a",
                    "192k",
                ])
                .arg(&temp_output)
                .output()
                .await
                .map_err(|e| anyhow!("执行FFmpeg多区间裁剪音频失败: {}", e))?;
            if !status.status.success() {
                return Err(anyhow!(
                    "FFmpeg多区间裁剪音频失败: {}",
                    String::from_utf8_lossy(&status.stderr).trim()
                ));
            }
        }

        validate_nonempty_output(&temp_output).await?;
        temp_path
            .persist(path)
            .map_err(|e| anyhow!("替换裁剪后的音频文件失败: {}", e))?;
        Ok(())
    }

    /// 使用 ffprobe 读取容器总时长（秒）
    pub async fn probe_duration(&self, file: &Path) -> Result<Option<f64>> {
        let ffmpeg = self.find_ffmpeg()?;
        let Some(ffprobe) = self.find_ffprobe(&ffmpeg) else {
            return Ok(None);
        };
        let output = tokio::process::Command::new(&ffprobe)
            .args([
                "-v",
                "error",
                "-show_entries",
                "format=duration",
                "-of",
                "default=nokey=1:noprint_wrappers=1",
            ])
            .arg(file)
            .output()
            .await
            .map_err(|e| anyhow!("执行ffprobe失败: {}", e))?;
        if !output.status.success() {
            return Err(anyhow!(
                "ffprobe读取时长失败: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        let text = String::from_utf8_lossy(&output.stdout);
        text.trim()
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite() && *v >= 0.0)
            .map(Some)
            .ok_or_else(|| anyhow!("无法解析ffprobe时长: {}", text.trim()))
    }

    /// 查找FFmpeg - 搜索用户指定路径、系统PATH、当前目录
    fn find_ffmpeg(&self) -> Result<PathBuf> {
        // 1. 用户指定的路径
        if let Some(ref path) = self.ffmpeg_path {
            if path.exists() {
                return Ok(path.clone());
            }
            return Err(anyhow!("指定的FFmpeg路径不存在: {}", path.display()));
        }

        // 2. 搜索系统PATH
        if let Ok(path) = which("ffmpeg") {
            return Ok(path);
        }

        // 3. 当前目录
        for candidate in &["ffmpeg", "ffmpeg.exe"] {
            let path = PathBuf::from(candidate);
            if path.exists() {
                return Ok(path);
            }
        }

        Err(anyhow!(
            "未找到FFmpeg，请安装FFmpeg或通过 --ffmpeg-binary-path 指定路径"
        ))
    }

    /// 混流音视频
    #[allow(dead_code)]
    pub async fn mux_av(&self, video_file: &Path, audio_file: &Path, output: &Path) -> Result<()> {
        self.mux_av_with_subtitles(video_file, audio_file, &[], output)
            .await
    }

    /// 混流音视频，并可附带一条或多条字幕轨道
    pub async fn mux_av_with_subtitles(
        &self,
        video_file: &Path,
        audio_file: &Path,
        subtitles: &[SubtitleMuxInput],
        output: &Path,
    ) -> Result<()> {
        let ffmpeg = self.find_ffmpeg()?;
        info!(
            "混流音视频{}: {} + {} -> {}",
            if subtitles.is_empty() {
                String::new()
            } else {
                format!("及 {} 条字幕", subtitles.len())
            },
            video_file.display(),
            audio_file.display(),
            output.display()
        );

        // 确保输出目录存在
        if let Some(parent) = output.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| anyhow!("创建输出目录失败: {}", e))?;
        }

        let mut command = tokio::process::Command::new(&ffmpeg);
        command.arg("-i").arg(video_file);
        command.arg("-i").arg(audio_file);
        for subtitle in subtitles {
            command.arg("-i").arg(&subtitle.path);
        }
        // 显式映射：只取第一个输入的 0 号视频轨、第二个输入的 0 号音频轨，
        // 避免 FFmpeg 自动挑选视频文件内自带的音轨而忽略用户的独立音轨
        command.arg("-map").arg("0:v:0");
        command.arg("-map").arg("1:a:0");
        for index in 0..subtitles.len() {
            command.arg("-map").arg(format!("{}:0", index + 2));
        }
        command.arg("-c").arg("copy");
        if !subtitles.is_empty() {
            let is_mkv = output
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.eq_ignore_ascii_case("mkv"))
                .unwrap_or(false);
            // MP4 必须使用 mov_text，Matroska 使用 SRT 保持最大播放器兼容性
            command
                .arg("-c:s")
                .arg(if is_mkv { "srt" } else { "mov_text" });
            for (index, subtitle) in subtitles.iter().enumerate() {
                if let Some(language) = subtitle.language.as_deref().filter(|v| !v.is_empty()) {
                    command
                        .arg(format!("-metadata:s:s:{}", index))
                        .arg(format!("language={}", normalize_mux_language(language)));
                }
                if let Some(name) = subtitle.name.as_deref().filter(|v| !v.is_empty()) {
                    command
                        .arg(format!("-metadata:s:s:{}", index))
                        .arg(format!("title={}", name));
                }
            }
        }
        command.arg("-y").arg(output);

        let status = command
            .output()
            .await
            .map_err(|e| anyhow!("执行FFmpeg失败: {}", e))?;

        if !status.status.success() {
            let stderr = String::from_utf8_lossy(&status.stderr);
            error!("FFmpeg错误: {}", stderr);
            return Err(anyhow!("FFmpeg混流失败"));
        }

        // 外部程序退出码为 0 不代表真正写出了有效文件，删除源文件前必须校验
        self.validate_mux_output_streams(&ffmpeg, output, subtitles.len(), true)
            .await?;

        info!("混流完成: {}", output.display());
        Ok(())
    }

    /// 混流已包含音频的视频文件与外挂字幕（不要求独立音频输入）
    pub async fn mux_video_with_subtitles(
        &self,
        video_file: &Path,
        subtitles: &[SubtitleMuxInput],
        output: &Path,
    ) -> Result<()> {
        let ffmpeg = self.find_ffmpeg()?;
        if subtitles.is_empty() {
            return Err(anyhow!("没有可混入的字幕轨道"));
        }
        info!(
            "混流视频及 {} 条字幕: {} -> {}",
            subtitles.len(),
            video_file.display(),
            output.display()
        );
        if let Some(parent) = output.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| anyhow!("创建输出目录失败: {}", e))?;
        }

        let mut command = tokio::process::Command::new(&ffmpeg);
        command.arg("-i").arg(video_file);
        for subtitle in subtitles {
            command.arg("-i").arg(&subtitle.path);
        }
        command.arg("-map").arg("0:v:0");
        // 保留视频内嵌音频（存在时自动映射）
        command.arg("-map").arg("0:a?");
        for index in 0..subtitles.len() {
            command.arg("-map").arg(format!("{}:s:0", index + 1));
        }
        command.arg("-c").arg("copy");
        let is_mkv = output
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.eq_ignore_ascii_case("mkv"))
            .unwrap_or(false);
        command
            .arg("-c:s")
            .arg(if is_mkv { "srt" } else { "mov_text" });
        for (index, subtitle) in subtitles.iter().enumerate() {
            if let Some(language) = subtitle.language.as_deref().filter(|v| !v.is_empty()) {
                command
                    .arg(format!("-metadata:s:s:{}", index))
                    .arg(format!("language={}", normalize_mux_language(language)));
            }
            if let Some(name) = subtitle.name.as_deref().filter(|v| !v.is_empty()) {
                command
                    .arg(format!("-metadata:s:s:{}", index))
                    .arg(format!("title={}", name));
            }
        }
        command.arg("-y").arg(output);

        let status = command
            .output()
            .await
            .map_err(|e| anyhow!("执行FFmpeg失败: {}", e))?;
        if !status.status.success() {
            let stderr = String::from_utf8_lossy(&status.stderr);
            error!("FFmpeg错误: {}", stderr);
            return Err(anyhow!("FFmpeg混流失败"));
        }
        let require_audio = self
            .probe_has_audio(&ffmpeg, video_file)
            .await
            .unwrap_or(true);
        self.validate_mux_output_streams(&ffmpeg, output, subtitles.len(), require_audio)
            .await?;
        info!("混流完成: {}", output.display());
        Ok(())
    }

    async fn probe_has_audio(&self, ffmpeg: &Path, input: &Path) -> Option<bool> {
        let ffprobe = self.find_ffprobe(ffmpeg)?;
        let output = tokio::process::Command::new(ffprobe)
            .args([
                "-v",
                "error",
                "-select_streams",
                "a",
                "-show_entries",
                "stream=index",
                "-of",
                "csv=p=0",
            ])
            .arg(input)
            .output()
            .await
            .ok()?;
        if !output.status.success() {
            return None;
        }
        Some(!String::from_utf8_lossy(&output.stdout).trim().is_empty())
    }

    /// 校验合并输出至少包含一条有效媒体轨道（ffprobe 可用时）
    async fn validate_media_streams(&self, ffmpeg: &Path, output: &Path) -> Result<()> {
        let Some(ffprobe) = self.find_ffprobe(ffmpeg) else {
            warn!("未找到ffprobe，跳过合并输出轨道有效性校验");
            return Ok(());
        };
        let probe = tokio::process::Command::new(&ffprobe)
            .args([
                "-v",
                "error",
                "-show_entries",
                "stream=codec_type",
                "-of",
                "csv=p=0",
            ])
            .arg(output)
            .output()
            .await
            .map_err(|e| anyhow!("执行ffprobe校验合并输出失败: {}", e))?;
        if !probe.status.success() {
            let _ = tokio::fs::remove_file(output).await;
            return Err(anyhow!(
                "合并输出媒体校验失败: {}",
                String::from_utf8_lossy(&probe.stderr).trim()
            ));
        }
        let text = String::from_utf8_lossy(&probe.stdout);
        if text.lines().all(|line| line.trim().is_empty()) {
            let _ = tokio::fs::remove_file(output).await;
            return Err(anyhow!("合并输出不包含任何有效媒体轨道"));
        }
        Ok(())
    }

    /// 尝试查找与 FFmpeg 同目录或系统 PATH 中的 ffprobe
    fn find_ffprobe(&self, ffmpeg: &Path) -> Option<PathBuf> {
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
        which("ffprobe").ok()
    }

    /// 校验混流输出非空，并在 ffprobe 可用时校验同时包含视频轨和音频轨
    #[allow(dead_code)]
    async fn validate_mux_output(&self, ffmpeg: &Path, output: &Path) -> Result<()> {
        self.validate_mux_output_streams(ffmpeg, output, 0, true)
            .await
    }

    /// 校验混流输出轨道（视频、可选音频以及期望的字幕数量）
    async fn validate_mux_output_streams(
        &self,
        ffmpeg: &Path,
        output: &Path,
        expected_subtitles: usize,
        require_audio: bool,
    ) -> Result<()> {
        if let Err(e) = validate_nonempty_output(output).await {
            let _ = tokio::fs::remove_file(output).await;
            return Err(anyhow!("混流输出校验失败: {}", e));
        }

        if let Some(ffprobe) = self.find_ffprobe(ffmpeg) {
            let result = tokio::process::Command::new(&ffprobe)
                .args([
                    "-v",
                    "error",
                    "-show_entries",
                    "stream=codec_type",
                    "-of",
                    "csv=p=0",
                ])
                .arg(output)
                .output()
                .await;
            match result {
                Ok(probe) if probe.status.success() => {
                    let text = String::from_utf8_lossy(&probe.stdout);
                    let has_video = text.lines().any(|l| l.trim() == "video");
                    let has_audio = text.lines().any(|l| l.trim() == "audio");
                    let subtitle_count = text.lines().filter(|l| l.trim() == "subtitle").count();
                    if !has_video || (require_audio && !has_audio) {
                        return Err(anyhow!(
                            "混流输出轨道校验失败: 需要{}轨道，实际为: {}",
                            if require_audio {
                                "视频和音频"
                            } else {
                                "视频"
                            },
                            text.trim()
                        ));
                    }
                    if subtitle_count < expected_subtitles {
                        return Err(anyhow!(
                            "混流输出字幕轨道校验失败: 预期 {} 条，实际 {} 条: {}",
                            expected_subtitles,
                            subtitle_count,
                            text.trim()
                        ));
                    }
                }
                Ok(probe) => {
                    let stderr = String::from_utf8_lossy(&probe.stderr);
                    return Err(anyhow!("ffprobe校验混流输出失败: {}", stderr.trim()));
                }
                Err(e) => {
                    warn!("执行ffprobe校验失败，仅校验输出文件非空: {}", e);
                }
            }
        } else {
            warn!("未找到ffprobe，仅校验混流输出文件非空");
        }
        Ok(())
    }
}

/// ISO 639-2/B 常见语言码映射为 FFmpeg/Matroska 常用的 ISO 639-2/T 三字母码
fn normalize_mux_language(language: &str) -> String {
    let lower = language.trim().to_ascii_lowercase();
    match lower.as_str() {
        "en" | "eng" => "eng".to_string(),
        "zh" | "zho" | "chi" => "chi".to_string(),
        "ja" | "jpn" => "jpn".to_string(),
        "ko" | "kor" => "kor".to_string(),
        "fr" | "fra" | "fre" => "fre".to_string(),
        "de" | "deu" | "ger" => "ger".to_string(),
        "es" | "spa" => "spa".to_string(),
        "ru" | "rus" => "rus".to_string(),
        "und" => "und".to_string(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn has_tool(name: &str) -> bool {
        which::which(name).is_ok()
    }

    #[tokio::test]
    async fn test_mux_av_uses_explicit_audio_input_mapping() {
        if !has_tool("ffmpeg") || !has_tool("ffprobe") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let video = root.join("video.ts");
        let audio = root.join("audio.ts");
        let output = root.join("out.mp4");

        // 视频文件自带 440Hz 双声道音频
        let v_status = tokio::process::Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=64x48:rate=10",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000",
                "-ac",
                "2",
                "-t",
                "1",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "aac",
                "-f",
                "mpegts",
            ])
            .arg(&video)
            .status()
            .await
            .unwrap();
        assert!(v_status.success());

        // 独立音频文件为 880Hz 单声道
        let a_status = tokio::process::Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=880:sample_rate=44100",
                "-ac",
                "1",
                "-t",
                "1",
                "-c:a",
                "aac",
                "-f",
                "mpegts",
            ])
            .arg(&audio)
            .status()
            .await
            .unwrap();
        assert!(a_status.success());

        let merger = StreamMerger::new(None, false, false);
        merger.mux_av(&video, &audio, &output).await.unwrap();

        // 输出音轨必须来自独立音频输入（单声道），而不是视频自带的双声道音轨
        let probe = tokio::process::Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-select_streams",
                "a",
                "-show_entries",
                "stream=channels",
                "-of",
                "csv=p=0",
            ])
            .arg(&output)
            .output()
            .await
            .unwrap();
        assert!(probe.status.success());
        let channels = String::from_utf8_lossy(&probe.stdout).trim().to_string();
        assert_eq!(
            channels, "1",
            "混流应保留独立单声道音轨，实际声道数: {}",
            channels
        );

        // 同时确认视频与音频轨道都存在
        let streams = tokio::process::Command::new("ffprobe")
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
        let text = String::from_utf8_lossy(&streams.stdout);
        assert!(text.lines().any(|l| l.trim() == "video"));
        assert!(text.lines().any(|l| l.trim() == "audio"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_mux_av_rejects_success_without_output() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let fake = root.join("fake_ffmpeg");
        std::fs::write(&fake, "#!/bin/sh\nexit 0\n").unwrap();
        let mut perms = std::fs::metadata(&fake).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&fake, perms).unwrap();

        let video = root.join("v.ts");
        let audio = root.join("a.ts");
        let output = root.join("out.mp4");
        std::fs::write(&video, b"v").unwrap();
        std::fs::write(&audio, b"a").unwrap();

        let merger = StreamMerger::new(Some(fake), false, false);
        let err = merger.mux_av(&video, &audio, &output).await.unwrap_err();
        assert!(err.to_string().contains("混流输出"));
        // 源文件仍保留
        assert!(video.exists() && audio.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_merge_ts_rejects_fake_ffmpeg_success_without_output() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let fake = root.join("fake_ffmpeg");
        std::fs::write(&fake, "#!/bin/sh\nexit 0\n").unwrap();
        let mut perms = std::fs::metadata(&fake).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&fake, perms).unwrap();

        let f1 = root.join("f1.ts");
        let f2 = root.join("f2.ts");
        std::fs::write(&f1, b"a").unwrap();
        std::fs::write(&f2, b"b").unwrap();
        let files = vec![f1.clone(), f2.clone()];

        // concat 协议模式：伪 FFmpeg 返回 0 但不写文件，必须报错
        let out_protocol = root.join("protocol.ts");
        let merger = StreamMerger::new(Some(fake.clone()), false, false);
        assert!(merger.merge_ts(&files, &out_protocol).await.is_err());
        assert!(!out_protocol.exists());

        // concat demuxer 模式同样校验，且不得覆盖/删除用户已有的同名 concat.txt
        let out_demuxer = root.join("demuxer.ts");
        let user_concat = out_demuxer.with_extension("concat.txt");
        std::fs::write(&user_concat, b"KEEP-ME").unwrap();
        let merger_demuxer = StreamMerger::new(Some(fake.clone()), true, false);
        assert!(merger_demuxer.merge_ts(&files, &out_demuxer).await.is_err());
        assert!(!out_demuxer.exists());
        assert_eq!(
            std::fs::read(&user_concat).unwrap(),
            b"KEEP-ME",
            "合并过程不应覆盖或删除用户已存在的 concat.txt"
        );

        // 单文件复制空文件也必须报错
        let empty = root.join("empty.ts");
        std::fs::write(&empty, b"").unwrap();
        let out_copy = root.join("copy.ts");
        assert!(merger.merge_ts(&[empty], &out_copy).await.is_err());
        assert!(!out_copy.exists());

        // 二进制合并不依赖 FFmpeg，应正常生成非空输出
        let out_binary = root.join("binary.ts");
        let merger_binary = StreamMerger::new(Some(fake), false, true);
        merger_binary.merge_ts(&files, &out_binary).await.unwrap();
        assert_eq!(std::fs::read(&out_binary).unwrap(), b"ab");
    }
}
