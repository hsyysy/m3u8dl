use crate::entity::{MediaPart, MediaSegment, Playlist, StreamSpec};
use crate::enums::{EncryptMethod, MediaType};
use crate::parser::manifest_detector::merge_base_url;
use anyhow::{anyhow, Result};
use async_trait::async_trait;

/// HLS标签常量
#[allow(dead_code)]
pub mod hls_tags {
    pub const EXT_M3U: &str = "#EXTM3U";
    pub const EXT_X_VERSION: &str = "#EXT-X-VERSION";
    pub const EXT_X_TARGETDURATION: &str = "#EXT-X-TARGETDURATION";
    pub const EXT_X_MEDIA_SEQUENCE: &str = "#EXT-X-MEDIA-SEQUENCE";
    pub const EXT_X_DISCONTINUITY_SEQUENCE: &str = "#EXT-X-DISCONTINUITY-SEQUENCE";
    pub const EXT_X_ALLOW_CACHE: &str = "#EXT-X-ALLOW-CACHE";
    pub const EXT_X_PLAYLIST_TYPE: &str = "#EXT-X-PLAYLIST-TYPE";
    pub const EXT_X_KEY: &str = "#EXT-X-KEY";
    pub const EXT_X_STREAM_INF: &str = "#EXT-X-STREAM-INF";
    pub const EXT_X_MEDIA: &str = "#EXT-X-MEDIA";
    pub const EXT_X_DISCONTINUITY: &str = "#EXT-X-DISCONTINUITY";
    pub const EXT_X_CUE_OUT: &str = "#EXT-X-CUE-OUT";
    pub const EXT_X_CUE_OUT_CONT: &str = "#EXT-X-CUE-OUT-CONT";
    pub const EXT_X_CUE_IN: &str = "#EXT-X-CUE-IN";
    pub const EXT_X_ENDLIST: &str = "#EXT-X-ENDLIST";
    pub const EXT_INF: &str = "#EXTINF";
    pub const EXT_X_BYTERANGE: &str = "#EXT-X-BYTERANGE";
    pub const EXT_X_MAP: &str = "#EXT-X-MAP";
    pub const EXT_X_PROGRAM_DATE_TIME: &str = "#EXT-X-PROGRAM-DATE-TIME";
    pub const EXT_X_DATERANGE: &str = "#EXT-X-DATERANGE";
    pub const EXT_X_I_FRAME_STREAM_INF: &str = "#EXT-X-I-FRAME-STREAM-INF";
}

/// 当前生效的加密信息: (加密方法, 密钥, IV)
type CurrentKey = (EncryptMethod, Option<Vec<u8>>, Option<Vec<u8>>);

/// HLS提取器
pub struct HlsExtractor {
    /// 可选的HTTP客户端，用于下载远程KEY
    http_client: Option<reqwest::Client>,
}

impl HlsExtractor {
    #[allow(dead_code)]
    pub fn new() -> Self {
        Self { http_client: None }
    }

    pub fn with_http_client(client: reqwest::Client) -> Self {
        Self {
            http_client: Some(client),
        }
    }

    /// 检测是否是HLS内容
    pub fn is_hls(content: &str) -> bool {
        let trimmed = content.trim_start_matches('\u{feff}').trim_start();
        trimmed.starts_with(hls_tags::EXT_M3U)
            || trimmed.contains(hls_tags::EXT_X_VERSION)
            || trimmed.contains(hls_tags::EXT_X_STREAM_INF)
            || trimmed.contains(hls_tags::EXT_X_TARGETDURATION)
    }

    /// 将标签行解析为属性表，正确处理引号内的逗号，并避免把
    /// `AVERAGE-BANDWIDTH` 之类的属性误匹配为 `BANDWIDTH`。
    fn parse_attribute_map(line: &str) -> std::collections::HashMap<String, String> {
        let mut map = std::collections::HashMap::new();
        let body = match line.find(':') {
            Some(pos) => &line[pos + 1..],
            None => return map,
        };

        let mut parts: Vec<String> = Vec::new();
        let mut current = String::new();
        let mut in_quotes = false;
        for ch in body.chars() {
            match ch {
                '"' => {
                    in_quotes = !in_quotes;
                    current.push(ch);
                }
                ',' if !in_quotes => {
                    parts.push(std::mem::take(&mut current));
                }
                _ => current.push(ch),
            }
        }
        if !current.is_empty() {
            parts.push(current);
        }

        for part in parts {
            if let Some((k, v)) = part.trim().split_once('=') {
                let key = k.trim().to_string();
                let mut value = v.trim().to_string();
                if value.len() >= 2 && value.starts_with('"') && value.ends_with('"') {
                    value = value[1..value.len() - 1].to_string();
                }
                map.insert(key, value);
            }
        }
        map
    }

    /// 解析属性 (带引号)
    fn parse_attribute(line: &str, attr: &str) -> Option<String> {
        Self::parse_attribute_map(line).get(attr).cloned()
    }

    /// 解析简单属性 (没有引号)
    fn parse_simple_attribute(line: &str, attr: &str) -> Option<String> {
        Self::parse_attribute_map(line).get(attr).cloned()
    }

    /// 检测是否是主播放列表
    fn is_master_playlist(content: &str) -> bool {
        // 注意：使用 "#EXT-X-MEDIA:" 而非 "#EXT-X-MEDIA"，
        // 避免把含有 #EXT-X-MEDIA-SEQUENCE 的媒体播放列表误判为主播放列表
        content.contains(hls_tags::EXT_X_STREAM_INF)
            || content.contains("#EXT-X-MEDIA:")
            || content.contains(hls_tags::EXT_X_I_FRAME_STREAM_INF)
    }

    /// 解析主播放列表
    fn parse_master_playlist(&self, content: &str, base_url: &str) -> Result<Vec<StreamSpec>> {
        let mut streams = Vec::new();
        let lines: Vec<&str> = content.lines().collect();

        let mut i = 0;
        let mut expect_playlist = false;
        let mut current_stream = StreamSpec::new(base_url);

        while i < lines.len() {
            let line = lines[i].trim();

            if line.is_empty() || line.starts_with("#EXTM3U") {
                i += 1;
                continue;
            }

            // EXT-X-STREAM-INF
            if line.starts_with(hls_tags::EXT_X_STREAM_INF) {
                current_stream = StreamSpec::new(base_url);
                current_stream.media_type = Some(MediaType::Video);

                // 带宽
                if let Some(bw) = Self::parse_simple_attribute(line, "BANDWIDTH")
                    .or_else(|| Self::parse_simple_attribute(line, "AVERAGE-BANDWIDTH"))
                {
                    current_stream.bandwidth = bw.parse().ok();
                }

                // 分辨率
                if let Some(res) = Self::parse_attribute(line, "RESOLUTION") {
                    current_stream.resolution = Some(res);
                }

                // 编解码器
                if let Some(codecs) = Self::parse_attribute(line, "CODECS") {
                    current_stream.codecs = Some(codecs);
                }

                // 帧率
                if let Some(fr) = Self::parse_simple_attribute(line, "FRAME-RATE") {
                    current_stream.frame_rate = fr.parse().ok();
                }

                // 视频色域
                if let Some(vr) = Self::parse_attribute(line, "VIDEO-RANGE") {
                    current_stream.video_range = Some(vr);
                }

                // 外部ID
                if let Some(audio) = Self::parse_attribute(line, "AUDIO") {
                    current_stream.audio_id = Some(audio);
                }
                if let Some(video) = Self::parse_attribute(line, "VIDEO") {
                    current_stream.video_id = Some(video);
                }
                if let Some(sub) = Self::parse_attribute(line, "SUBTITLES") {
                    current_stream.subtitle_id = Some(sub);
                }

                expect_playlist = true;
            }
            // EXT-X-MEDIA
            else if line.starts_with(hls_tags::EXT_X_MEDIA) {
                current_stream = StreamSpec::new(base_url);

                let media_type = Self::parse_attribute(line, "TYPE").map(|t| match t.as_str() {
                    "AUDIO" => MediaType::Audio,
                    "SUBTITLES" => MediaType::Subtitles,
                    "CLOSED-CAPTIONS" => MediaType::ClosedCaptions,
                    _ => MediaType::Video,
                });

                current_stream.media_type = media_type;

                // URI - CLOSED-CAPTIONS 类型可能没有URI
                if let Some(uri) = Self::parse_attribute(line, "URI") {
                    let url = merge_base_url(base_url, &uri);
                    current_stream.extension = infer_extension(&url);
                    current_stream.url = url;
                } else {
                    // 没有URI的媒体流 (如CLOSED-CAPTIONS)，跳过
                    i += 1;
                    continue;
                }

                // Group ID
                if let Some(gid) = Self::parse_attribute(line, "GROUP-ID") {
                    current_stream.group_id = Some(gid);
                }

                // Language
                if let Some(lang) = Self::parse_attribute(line, "LANGUAGE") {
                    current_stream.language = Some(lang);
                }

                // Name
                if let Some(name) = Self::parse_attribute(line, "NAME") {
                    current_stream.name = Some(name);
                }

                // Default
                if let Some(def) = Self::parse_attribute(line, "DEFAULT") {
                    current_stream.default = Some(def == "YES");
                }

                // Channels
                if let Some(ch) = Self::parse_attribute(line, "CHANNELS") {
                    current_stream.channels = Some(ch);
                }

                // Characteristics
                if let Some(chars) = Self::parse_attribute(line, "CHARACTERISTICS") {
                    let parts: Vec<&str> = chars.split(',').collect();
                    if let Some(last) = parts.last() {
                        let sub_parts: Vec<&str> = last.split('.').collect();
                        if let Some(last_sub) = sub_parts.last() {
                            current_stream.characteristics = Some(last_sub.to_string());
                        }
                    }
                }

                streams.push(current_stream.clone());
            }
            // EXT-X-I-FRAME-STREAM-INF (URI 在属性中)
            else if line.starts_with(hls_tags::EXT_X_I_FRAME_STREAM_INF) {
                let mut stream = StreamSpec::new(base_url);
                stream.media_type = Some(MediaType::Video);
                if let Some(bw) = Self::parse_simple_attribute(line, "BANDWIDTH") {
                    stream.bandwidth = bw.parse().ok();
                }
                if let Some(res) = Self::parse_attribute(line, "RESOLUTION") {
                    stream.resolution = Some(res);
                }
                if let Some(codecs) = Self::parse_attribute(line, "CODECS") {
                    stream.codecs = Some(codecs);
                }
                if let Some(uri) = Self::parse_attribute(line, "URI") {
                    stream.url = merge_base_url(base_url, &uri);
                    stream.extension = infer_extension(&stream.url);
                    streams.push(stream);
                }
            }
            // 播放列表URL
            else if expect_playlist && !line.starts_with('#') {
                let url = merge_base_url(base_url, line);
                current_stream.url = url;
                current_stream.extension = infer_extension(&current_stream.url);
                expect_playlist = false;
                streams.push(current_stream.clone());
            }

            i += 1;
        }

        Ok(streams)
    }

    /// 解析媒体播放列表
    async fn parse_media_playlist(&self, content: &str, base_url: &str) -> Result<Vec<StreamSpec>> {
        let mut stream = StreamSpec::new(base_url);
        let mut playlist = Playlist::new(base_url);

        let lines: Vec<&str> = content.lines().collect();
        let mut media_part = MediaPart::new();

        let mut segment_index: usize = 0;
        let mut media_sequence: usize = 0;
        let mut current_duration: f64 = 0.0;
        let mut current_duration_invalid = false;
        let mut current_title: Option<String> = None;
        // current_byte_range 保存最后一次出现的范围，用于"省略offset"的累计计算
        // byte_range_pending 表示当前分片是否有 #EXT-X-BYTERANGE 标签
        let mut current_byte_range: Option<(u64, u64)> = None; // (offset, length)
        let mut byte_range_pending = false;
        let mut current_key: Option<CurrentKey> = None;
        let mut current_init: Option<MediaSegment> = None;
        let mut current_date_time: Option<chrono::DateTime<chrono::Utc>> = None;
        // 当前不连续段内时间（放弃 EXT-X-DISCONTINUITY 后归零）与过滤前源时间
        let mut hls_time = 0.0f64;
        let mut source_time = 0.0f64;

        // 检查是否直播
        let has_endlist = content.contains(hls_tags::EXT_X_ENDLIST);
        playlist.is_live = !has_endlist;

        let mut i = 0;
        while i < lines.len() {
            let line = lines[i].trim();

            if line.is_empty() {
                i += 1;
                continue;
            }

            // EXTINF
            if let Some(after_tag) = line.strip_prefix(hls_tags::EXT_INF) {
                // 解析时长；NaN/Infinity/负数/超大值视为非法，稍后回退到 TARGETDURATION
                let after_colon = after_tag.trim_start_matches(':');
                let parts: Vec<&str> = after_colon.splitn(2, ',').collect();

                if !parts.is_empty() {
                    match parts[0].trim().parse::<f64>() {
                        Ok(d) if d.is_finite() && (0.0..=1e9).contains(&d) => {
                            current_duration = d;
                            current_duration_invalid = false;
                        }
                        _ => {
                            current_duration = 0.0;
                            current_duration_invalid = true;
                        }
                    }
                }

                if parts.len() > 1 {
                    let title = parts[1].trim();
                    current_title = if title.is_empty() {
                        None
                    } else {
                        Some(title.to_string())
                    };
                }
            }
            // EXT-X-MEDIA-SEQUENCE
            else if let Some(after_tag) = line.strip_prefix(hls_tags::EXT_X_MEDIA_SEQUENCE) {
                if let Ok(seq) = after_tag.trim_start_matches(':').trim().parse::<usize>() {
                    media_sequence = seq;
                }
            }
            // EXT-X-BYTERANGE
            else if let Some(after_tag) = line.strip_prefix(hls_tags::EXT_X_BYTERANGE) {
                let range_str = after_tag.trim_start_matches(':').trim();

                let parts: Vec<&str> = range_str.split('@').collect();
                if parts.len() == 2 {
                    if let (Ok(length), Ok(offset)) =
                        (parts[0].parse::<u64>(), parts[1].parse::<u64>())
                    {
                        current_byte_range = Some((offset, length));
                        byte_range_pending = true;
                    }
                } else if parts.len() == 1 {
                    if let Ok(length) = parts[0].parse::<u64>() {
                        // 省略offset时，使用前一个分片的 offset + length
                        let offset = current_byte_range.map(|(off, len)| off + len).unwrap_or(0);
                        current_byte_range = Some((offset, length));
                        byte_range_pending = true;
                    }
                }
            }
            // EXT-X-KEY
            else if line.starts_with(hls_tags::EXT_X_KEY) {
                let method = Self::parse_attribute(line, "METHOD")
                    .map(|m| EncryptMethod::from_str(&m))
                    .unwrap_or(EncryptMethod::None);

                // 仅处理 identity 或未指定 KEYFORMAT 的密钥，忽略 Widevine/FairPlay 等
                let key_format = Self::parse_attribute(line, "KEYFORMAT");
                let identity_key = key_format
                    .as_deref()
                    .map(|f| f.eq_ignore_ascii_case("identity"))
                    .unwrap_or(true);

                if method != EncryptMethod::None && !identity_key {
                    i += 1;
                    continue;
                }

                let key = if method != EncryptMethod::None {
                    if let Some(uri) = Self::parse_attribute(line, "URI") {
                        if uri.starts_with("data:") {
                            // Data URI
                            parse_data_uri(&uri)
                        } else {
                            // 远程或本地 KEY URL
                            let key_url = merge_base_url(base_url, &uri);
                            match self.fetch_key(&key_url).await {
                                Some(k) => Some(k),
                                None => {
                                    tracing::warn!("无法读取KEY: {}", key_url);
                                    None
                                }
                            }
                        }
                    } else {
                        None
                    }
                } else {
                    None
                };

                // 校验 AES-128 密钥长度
                let key = if matches!(
                    method,
                    EncryptMethod::Aes128
                        | EncryptMethod::Aes128Ecb
                        | EncryptMethod::SampleAes
                        | EncryptMethod::SampleAesCtr
                ) {
                    match key {
                        Some(k) if k.len() == 16 => Some(k),
                        Some(k) => {
                            tracing::warn!("HLS密钥长度不是16字节: {}", k.len());
                            None
                        }
                        None => None,
                    }
                } else {
                    key
                };

                let iv = Self::parse_attribute(line, "IV").and_then(|iv| parse_hex_iv(&iv));

                // 如果KEYMETHOD为NONE，清除当前key
                if method == EncryptMethod::None {
                    current_key = None;
                } else {
                    current_key = Some((method, key, iv));
                }
            }
            // EXT-X-MAP
            else if line.starts_with(hls_tags::EXT_X_MAP) {
                if let Some(uri) = Self::parse_attribute(line, "URI") {
                    let url = merge_base_url(base_url, &uri);
                    let mut init_segment = MediaSegment::new(0, url);

                    // 检查字节范围 (offset 省略时默认为 0)
                    if let Some(range) = Self::parse_attribute(line, "BYTERANGE") {
                        let parts: Vec<&str> = range.split('@').collect();
                        let length = parts.first().and_then(|v| v.parse::<u64>().ok());
                        let offset = parts
                            .get(1)
                            .and_then(|v| v.parse::<u64>().ok())
                            .unwrap_or(0);
                        if let Some(length) = length {
                            init_segment = init_segment.with_range(offset, length);
                        }
                    }
                    if let Some((method, key, iv)) = &current_key {
                        init_segment.encrypt_info.method = *method;
                        init_segment.encrypt_info.key = key.clone();
                        init_segment.encrypt_info.iv = iv.clone();
                    }

                    // EXT-X-MAP 生效范围内若已有分片，则切分 MediaPart，保证初始化段
                    // 与具体分片严格关联，而不是覆盖之前的初始化段
                    if !media_part.media_segments.is_empty() {
                        playlist.add_media_part(media_part);
                        media_part = MediaPart::new();
                    }
                    media_part.media_init = Some(init_segment.clone());
                    current_init = Some(init_segment.clone());
                    // 兼容旧字段：保留第一个初始化段
                    if playlist.media_init.is_none() {
                        playlist.set_init_segment(init_segment);
                    }
                }
            }
            // EXT-X-PROGRAM-DATE-TIME
            else if let Some(after_tag) = line.strip_prefix(hls_tags::EXT_X_PROGRAM_DATE_TIME) {
                let time_str = after_tag.trim_start_matches(':').trim();

                // 解析ISO 8601时间
                if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(time_str) {
                    current_date_time = Some(dt.with_timezone(&chrono::Utc));
                }
            }
            // EXT-X-TARGETDURATION
            else if let Some(after_tag) = line.strip_prefix(hls_tags::EXT_X_TARGETDURATION) {
                if let Ok(td) = after_tag.trim_start_matches(':').trim().parse::<f64>() {
                    if td.is_finite() && td > 0.0 {
                        playlist.target_duration = Some(td);
                        if playlist.is_live {
                            playlist.refresh_interval_ms = td * 1000.0;
                        }
                    }
                }
            }
            // EXT-X-DISCONTINUITY
            else if line == hls_tags::EXT_X_DISCONTINUITY {
                // 保存当前媒体部分并开始新的
                if !media_part.media_segments.is_empty() {
                    playlist.add_media_part(media_part);
                    media_part = MediaPart::new();
                }
                // 断点之后的时间戳可能从零重置，即使初始化段/编码完全相同，
                // 也必须作为独立部分规范化时间轴后再拼接
                media_part.force_separate = true;
                // 若之前存在初始化段且新部分还未声明新的 EXT-X-MAP，则沿用
                if media_part.media_init.is_none() {
                    if let Some(ref init) = current_init {
                        media_part.media_init = Some(init.clone());
                    }
                }
                // 断续处重置字节范围偏移和标志
                current_byte_range = None;
                byte_range_pending = false;
                hls_time = 0.0;
            }
            // 分片URL
            else if !line.starts_with('#') && !line.is_empty() {
                let url = merge_base_url(base_url, line);
                let duration = if current_duration_invalid {
                    playlist.target_duration.unwrap_or(0.0)
                } else {
                    current_duration
                };
                // HLS 默认 IV 使用媒体序列号；索引同时用于分片命名与默认 IV
                let segment_no = media_sequence + segment_index;
                let mut segment = MediaSegment::new(segment_no, url);

                segment.duration = duration;
                segment.hls_time = Some(hls_time);
                segment.source_time = Some(source_time);
                hls_time += duration;
                source_time += duration;
                if let Some(title) = &current_title {
                    segment.title = Some(title.clone());
                }
                // 只有当前分片有 #EXT-X-BYTERANGE 标签时才应用字节范围
                // current_byte_range 仍然保留，供下一个省略 offset 的 BYTERANGE 计算
                if byte_range_pending {
                    if let Some((offset, length)) = current_byte_range {
                        segment = segment.with_range(offset, length);
                    }
                    byte_range_pending = false;
                }
                if let Some((method, key, iv)) = &current_key {
                    segment.encrypt_info.method = *method;
                    segment.encrypt_info.key = key.clone();
                    segment.encrypt_info.iv = iv.clone();
                }
                if let Some(dt) = current_date_time {
                    segment.date_time = Some(dt);
                    // 未显式给出下一个 PROGRAM-DATE-TIME 时按累计时长递推
                    current_date_time = Some(
                        dt + chrono::Duration::milliseconds((duration * 1000.0).round() as i64),
                    );
                }

                if media_part.media_init.is_none() {
                    if let Some(ref init) = current_init {
                        media_part.media_init = Some(init.clone());
                    }
                }
                media_part.add_segment(segment);

                segment_index += 1;
                current_duration = 0.0;
                current_duration_invalid = false;
                current_title = None;
            }

            i += 1;
        }

        // 添加最后的媒体部分
        if !media_part.media_segments.is_empty() {
            if media_part.media_init.is_none() {
                if let Some(ref init) = current_init {
                    media_part.media_init = Some(init.clone());
                }
            }
            playlist.add_media_part(media_part);
        }

        // 推断扩展名：优先分片 URL，其次 init 分片
        stream.extension = playlist
            .all_segments()
            .first()
            .and_then(|s| infer_extension(&s.url))
            .or_else(|| {
                playlist
                    .media_init
                    .as_ref()
                    .and_then(|s| infer_extension(&s.url))
            });

        // 推断媒体类型：字幕/独立音频扩展名直接识别，其余默认为视频
        stream.media_type = Some(match stream.extension.as_deref() {
            Some("vtt" | "srt" | "ttml" | "xml") => MediaType::Subtitles,
            Some(
                "aac" | "mp3" | "flac" | "wav" | "ogg" | "oga" | "opus" | "mka" | "m4a" | "ac3"
                | "ec3" | "eac3",
            ) => MediaType::Audio,

            _ => MediaType::Video,
        });

        stream.playlist = Some(playlist);

        Ok(vec![stream])
    }

    /// 异步读取远程或本地KEY
    async fn fetch_key(&self, url: &str) -> Option<Vec<u8>> {
        if let Some(path) = crate::util::source_util::local_path(url) {
            match tokio::fs::read(&path).await {
                Ok(data) => {
                    tracing::debug!("读取本地KEY成功: {} ({} 字节)", path.display(), data.len());
                    return Some(data);
                }
                Err(e) => {
                    tracing::warn!("读取本地KEY失败 {}: {}", path.display(), e);
                    return None;
                }
            }
        }
        if let Some(ref client) = self.http_client {
            tracing::debug!("下载远程KEY: {}", url);
            match client.get(url).send().await {
                Ok(resp) => {
                    if resp.status().is_success() {
                        match resp.bytes().await {
                            Ok(data) => {
                                tracing::debug!("远程KEY下载成功: {} 字节", data.len());
                                return Some(data.to_vec());
                            }
                            Err(e) => tracing::warn!("读取远程KEY失败: {}", e),
                        }
                    } else {
                        tracing::warn!("下载远程KEY失败: HTTP {}", resp.status());
                    }
                }
                Err(e) => tracing::warn!("请求远程KEY失败: {}", e),
            }
        } else {
            tracing::warn!("无法下载远程KEY (无HTTP客户端): {}", url);
        }
        None
    }
}

/// 解析 HLS IV（HEX，可带 0x 前缀，不足 16 字节左侧补零）
fn parse_hex_iv(iv: &str) -> Option<Vec<u8>> {
    let trimmed = iv.trim();
    let hex_part = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .unwrap_or(trimmed);
    if hex_part.is_empty()
        || hex_part.len() > 32
        || !hex_part.chars().all(|c| c.is_ascii_hexdigit())
    {
        return None;
    }
    let padded = format!("{:0>32}", hex_part);
    hex::decode(padded).ok().filter(|v| v.len() == 16)
}

/// 根据 URL 推断合适的输出扩展名
fn infer_extension(url: &str) -> Option<String> {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    let filename = path.rsplit('/').next().unwrap_or(path);
    let ext = filename.rsplit_once('.')?.1.to_ascii_lowercase();
    if ext.is_empty() || ext.len() > 5 || !ext.chars().all(|c| c.is_ascii_alphanumeric()) {
        return None;
    }
    Some(match ext.as_str() {
        "m3u8" | "m3u" | "mpd" | "ism" => return None,
        // 保留 m4a 供媒体类型判断使用，输出扩展名阶段再规范化
        "m4a" => "m4a".to_string(),
        "m4s" | "mp4" | "m4v" => "mp4".to_string(),
        "ec3" | "eac3" => "eac3".to_string(),
        other => other.to_string(),
    })
}

/// 解析data URI
fn parse_data_uri(uri: &str) -> Option<Vec<u8>> {
    if !uri.starts_with("data:") {
        return None;
    }

    let after_data = &uri[5..];
    let parts: Vec<&str> = after_data.splitn(2, ',').collect();

    if parts.len() != 2 {
        return None;
    }

    let data = parts[1];

    if parts[0].contains("base64") {
        use base64::Engine;
        base64::engine::general_purpose::STANDARD.decode(data).ok()
    } else {
        // URL编码数据
        Some(urlencoding::decode(data).ok()?.into_owned().into_bytes())
    }
}

#[async_trait]
impl super::Extractor for HlsExtractor {
    async fn extract(&self, content: &str, base_url: &str) -> Result<Vec<StreamSpec>> {
        let content = content.trim_start_matches('\u{feff}').trim();

        if !content.starts_with(hls_tags::EXT_M3U) {
            return Err(anyhow!("无效的M3U8文件"));
        }

        if Self::is_master_playlist(content) {
            self.parse_master_playlist(content, base_url)
        } else {
            self.parse_media_playlist(content, base_url).await
        }
    }

    fn can_parse(&self, content: &str) -> bool {
        Self::is_hls(content)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::Extractor;

    #[test]
    fn test_is_hls() {
        assert!(HlsExtractor::is_hls("#EXTM3U\n#EXT-X-VERSION:3"));
        assert!(!HlsExtractor::is_hls("<?xml version=\"1.0\"?>"));
    }

    #[test]
    fn test_parse_simple_media_playlist() {
        let content = r#"#EXTM3U
#EXT-X-VERSION:3
#EXT-X-TARGETDURATION:10
#EXTINF:10.0,
video0.ts
#EXTINF:10.0,
video1.ts
#EXT-X-ENDLIST
"#;

        let extractor = HlsExtractor::new();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let streams = rt
            .block_on(extractor.parse_media_playlist(content, "https://example.com/"))
            .unwrap();

        assert_eq!(streams.len(), 1);
        let stream = &streams[0];
        assert!(stream.playlist.is_some());

        let playlist = stream.playlist.as_ref().unwrap();
        assert_eq!(playlist.segment_count(), 2);
        assert!(!playlist.is_live);
    }

    #[test]
    fn test_byte_range_cumulative_offset() {
        let content = r#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-TARGETDURATION:10
#EXT-X-MAP:URI="init.mp4"
#EXT-X-BYTERANGE:1000@0
segment.mp4
#EXT-X-BYTERANGE:2000
segment.mp4
#EXT-X-BYTERANGE:1500
segment.mp4
#EXT-X-ENDLIST
"#;

        let extractor = HlsExtractor::new();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let streams = rt
            .block_on(extractor.parse_media_playlist(content, "https://example.com/"))
            .unwrap();

        let playlist = streams[0].playlist.as_ref().unwrap();
        let segments: Vec<_> = playlist
            .media_parts
            .iter()
            .flat_map(|p| &p.media_segments)
            .collect();

        // 第1段: offset=0, length=1000
        assert_eq!(segments[0].start_range, Some(0));
        assert_eq!(segments[0].expect_length, Some(1000));

        // 第2段: offset=0+1000=1000, length=2000
        assert_eq!(segments[1].start_range, Some(1000));
        assert_eq!(segments[1].expect_length, Some(2000));

        // 第3段: offset=1000+2000=3000, length=1500
        assert_eq!(segments[2].start_range, Some(3000));
        assert_eq!(segments[2].expect_length, Some(1500));
    }

    #[test]
    fn test_ext_x_key_none_clears_encryption() {
        let content = r#"#EXTM3U
#EXT-X-VERSION:3
#EXT-X-TARGETDURATION:10
#EXT-X-KEY:METHOD=AES-128,URI="https://example.com/key",IV=0x1234567890abcdef1234567890abcdef
#EXTINF:10.0,
encrypted.ts
#EXT-X-KEY:METHOD=NONE
#EXTINF:10.0,
clear.ts
#EXT-X-ENDLIST
"#;

        let extractor = HlsExtractor::new();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let streams = rt
            .block_on(extractor.parse_media_playlist(content, "https://example.com/"))
            .unwrap();

        let playlist = streams[0].playlist.as_ref().unwrap();
        let segments: Vec<_> = playlist
            .media_parts
            .iter()
            .flat_map(|p| &p.media_segments)
            .collect();

        // 第1段应加密
        assert!(segments[0].is_encrypted());
        // 第2段应不加密 (METHOD=NONE清除了加密)
        assert!(!segments[1].is_encrypted());
    }

    #[test]
    fn test_byte_range_not_applied_to_plain_segment() {
        // 混合了 byterange 和普通分片：普通分片不应继承前一个 byterange
        let content = r#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-TARGETDURATION:10
#EXT-X-MAP:URI="init.mp4"
#EXT-X-BYTERANGE:1000@0
segment.mp4
#EXTINF:10.0,
plain.ts
#EXT-X-BYTERANGE:2000@0
segment.mp4
#EXT-X-ENDLIST
"#;

        let extractor = HlsExtractor::new();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let streams = rt
            .block_on(extractor.parse_media_playlist(content, "https://example.com/"))
            .unwrap();

        let playlist = streams[0].playlist.as_ref().unwrap();
        let segments: Vec<_> = playlist
            .media_parts
            .iter()
            .flat_map(|p| &p.media_segments)
            .collect();

        assert_eq!(segments.len(), 3);
        // 第1段有 byterange
        assert_eq!(segments[0].start_range, Some(0));
        assert_eq!(segments[0].expect_length, Some(1000));
        // 第2段是普通分片，不应继承 byterange
        assert_eq!(segments[1].start_range, None);
        assert_eq!(segments[1].expect_length, None);
        // 第3段有 byterange
        assert_eq!(segments[2].start_range, Some(0));
        assert_eq!(segments[2].expect_length, Some(2000));
    }

    #[test]
    fn test_attribute_parser_exact_names_and_quoted_commas() {
        let line = r#"#EXT-X-STREAM-INF:AVERAGE-BANDWIDTH=500000,BANDWIDTH=1000000,CODECS="avc1.640028,mp4a.40.2",RESOLUTION=1920x1080,AUDIO="aud""#;
        assert_eq!(
            HlsExtractor::parse_simple_attribute(line, "BANDWIDTH").as_deref(),
            Some("1000000")
        );
        assert_eq!(
            HlsExtractor::parse_attribute(line, "CODECS").as_deref(),
            Some("avc1.640028,mp4a.40.2")
        );
        assert_eq!(
            HlsExtractor::parse_attribute(line, "AUDIO").as_deref(),
            Some("aud")
        );
        assert_eq!(
            HlsExtractor::parse_attribute(line, "RESOLUTION").as_deref(),
            Some("1920x1080")
        );
    }

    #[test]
    fn test_master_playlist_media_groups_and_bandwidth() {
        let content = r#"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="aud",NAME="English",LANGUAGE="en",DEFAULT=YES,CHANNELS="2",URI="audio.m3u8"
#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID="subs",NAME="English",LANGUAGE="en",URI="sub.m3u8"
#EXT-X-STREAM-INF:AVERAGE-BANDWIDTH=500000,BANDWIDTH=1000000,RESOLUTION=1280x720,CODECS="avc1.64001f,mp4a.40.2",AUDIO="aud",SUBTITLES="subs"
video.m3u8
"#;
        let extractor = HlsExtractor::new();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let streams = rt
            .block_on(extractor.extract(content, "https://example.com/master.m3u8"))
            .unwrap();
        assert_eq!(streams.len(), 3);

        let audio = streams
            .iter()
            .find(|s| s.media_type == Some(MediaType::Audio))
            .unwrap();
        assert_eq!(audio.group_id.as_deref(), Some("aud"));
        assert_eq!(audio.language.as_deref(), Some("en"));
        assert_eq!(audio.channels.as_deref(), Some("2"));
        assert_eq!(audio.default, Some(true));
        assert_eq!(audio.url, "https://example.com/audio.m3u8");
        assert!(audio.extension.is_none());

        let video = streams
            .iter()
            .find(|s| s.media_type == Some(MediaType::Video))
            .unwrap();
        assert_eq!(video.bandwidth, Some(1000000));
        assert_eq!(video.resolution.as_deref(), Some("1280x720"));
        assert_eq!(video.codecs.as_deref(), Some("avc1.64001f,mp4a.40.2"));
        assert_eq!(video.audio_id.as_deref(), Some("aud"));
        assert_eq!(video.subtitle_id.as_deref(), Some("subs"));
        assert_eq!(video.url, "https://example.com/video.m3u8");
        assert!(video.extension.is_none());
    }

    #[test]
    fn test_media_sequence_date_time_and_duration_fallback() {
        let content = r#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:100
#EXT-X-PROGRAM-DATE-TIME:2026-10-01T23:59:59.500+08:00
#EXTINF:0.5,
a.ts
#EXTINF:NaN,
b.ts
#EXTINF:-5,
c.ts
#EXT-X-ENDLIST
"#;
        let extractor = HlsExtractor::new();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let streams = rt
            .block_on(extractor.parse_media_playlist(content, "https://example.com/live/"))
            .unwrap();
        let segs: Vec<_> = streams[0].playlist.as_ref().unwrap().all_segments();
        assert_eq!(segs.len(), 3);
        assert_eq!(segs[0].index, 100);
        assert_eq!(segs[1].index, 101);
        assert_eq!(segs[2].index, 102);
        assert_eq!(segs[0].duration, 0.5);
        assert_eq!(segs[1].duration, 2.0);
        assert_eq!(segs[2].duration, 2.0);
        let d0 = segs[0].date_time.unwrap();
        let d1 = segs[1].date_time.unwrap();
        let d2 = segs[2].date_time.unwrap();
        assert_eq!((d1 - d0).num_milliseconds(), 500);
        assert_eq!((d2 - d1).num_milliseconds(), 2000);
        assert_eq!(streams[0].extension.as_deref(), Some("ts"));
    }

    #[test]
    fn test_data_uri_key_iv_and_map_encryption() {
        let content = r#"#EXTM3U
#EXT-X-VERSION:7
#EXT-X-TARGETDURATION:4
#EXT-X-KEY:METHOD=AES-128,URI="data:;base64,EREREREREREREREREREREQ==",IV=0x1
#EXT-X-MAP:URI="init.mp4",BYTERANGE="500"
#EXTINF:4,
seg1.m4s
#EXT-X-ENDLIST
"#;
        let extractor = HlsExtractor::new();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let streams = rt
            .block_on(extractor.parse_media_playlist(content, "https://example.com/"))
            .unwrap();
        let playlist = streams[0].playlist.as_ref().unwrap();
        let init = playlist.media_init.as_ref().unwrap();
        assert_eq!(init.start_range, Some(0));
        assert_eq!(init.expect_length, Some(500));
        assert_eq!(init.encrypt_info.method, EncryptMethod::Aes128);
        assert_eq!(init.encrypt_info.key.as_deref(), Some(&[0x11u8; 16][..]));
        let segs = playlist.all_segments();
        assert_eq!(segs[0].encrypt_info.method, EncryptMethod::Aes128);
        assert_eq!(segs[0].encrypt_info.key.as_deref(), Some(&[0x11u8; 16][..]));
        assert_eq!(
            segs[0].encrypt_info.iv.as_deref(),
            Some(
                &[0u8; 15][..]
                    .iter()
                    .copied()
                    .chain(std::iter::once(1u8))
                    .collect::<Vec<u8>>()[..]
            )
        );
        assert_eq!(streams[0].extension.as_deref(), Some("mp4"));
    }

    #[test]
    fn test_live_refresh_interval_follows_target_duration() {
        let content = "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\na.ts\n";
        let extractor = HlsExtractor::new();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let streams = rt
            .block_on(extractor.parse_media_playlist(content, "https://example.com/"))
            .unwrap();
        let playlist = streams[0].playlist.as_ref().unwrap();
        assert!(playlist.is_live);
        assert_eq!(playlist.refresh_interval_ms, 4000.0);
    }

    #[test]
    fn test_multiple_ext_x_maps_are_attached_to_their_parts() {
        let content = r#"#EXTM3U
#EXT-X-VERSION:7
#EXT-X-TARGETDURATION:2
#EXT-X-MAP:URI="init1.mp4"
#EXTINF:2,
seg1.m4s
#EXT-X-DISCONTINUITY
#EXT-X-MAP:URI="init2.mp4"
#EXTINF:2,
seg2.m4s
#EXT-X-ENDLIST
"#;
        let extractor = HlsExtractor::new();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let streams = rt
            .block_on(extractor.parse_media_playlist(content, "https://example.com/"))
            .unwrap();
        let playlist = streams[0].playlist.as_ref().unwrap();
        assert_eq!(playlist.media_parts.len(), 2);
        assert_eq!(
            playlist.media_parts[0].media_init.as_ref().unwrap().url,
            "https://example.com/init1.mp4"
        );
        assert_eq!(
            playlist.media_parts[0].media_segments[0].url,
            "https://example.com/seg1.m4s"
        );
        assert_eq!(
            playlist.media_parts[1].media_init.as_ref().unwrap().url,
            "https://example.com/init2.mp4"
        );
        assert_eq!(
            playlist.media_parts[1].media_segments[0].url,
            "https://example.com/seg2.m4s"
        );
        // 兼容字段保留第一个初始化段
        assert_eq!(
            playlist.media_init.as_ref().unwrap().url,
            "https://example.com/init1.mp4"
        );
    }

    #[test]
    fn test_audio_only_playlist_extensions_detected_as_audio() {
        let extractor = HlsExtractor::new();
        let rt = tokio::runtime::Runtime::new().unwrap();
        for (file, expected_extension) in [
            ("a.m4a", "m4a"),
            ("a.ac3", "ac3"),
            ("a.ec3", "eac3"),
            ("a.eac3", "eac3"),
        ] {
            let content = format!(
                "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\n{}\n#EXT-X-ENDLIST\n",
                file
            );
            let streams = rt
                .block_on(extractor.parse_media_playlist(&content, "https://example.com/"))
                .unwrap();
            assert_eq!(streams[0].media_type, Some(MediaType::Audio), "{}", file);
            assert_eq!(
                streams[0].extension.as_deref(),
                Some(expected_extension),
                "{}",
                file
            );
        }
    }
}
