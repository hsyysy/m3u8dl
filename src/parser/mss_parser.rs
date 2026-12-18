use crate::entity::stream_spec::{MSSChunk, MSSData, MSSQualityLevel};
use crate::entity::{MediaPart, MediaSegment, Playlist, StreamSpec};
use crate::enums::MediaType;
use crate::parser::manifest_detector::merge_base_url;
use anyhow::{anyhow, Result};
use async_trait::async_trait;
use quick_xml::events::{BytesStart, Event};
use quick_xml::Reader;

/// 生成 MSS 初始化段 (ftyp+moov) 所需参数
#[derive(Debug, Clone)]
pub struct MssMoovParams<'a> {
    pub four_cc: &'a str,
    pub codec_private_data: &'a str,
    pub stream_type: &'a str,
    pub timescale: u32,
    pub duration: u64,
    pub bandwidth: u32,
    pub width: u32,
    pub height: u32,
    pub channels: u32,
    pub sampling_rate: u32,
    pub bits_per_sample: u32,
    pub nal_unit_length_field: u32,
    pub track_id: u32,
    pub language: Option<&'a str>,
    pub handler_name: Option<&'a str>,
}

/// MSS (Smooth Streaming) 提取器
pub struct MssExtractor;

impl MssExtractor {
    pub fn new() -> Self {
        Self
    }

    /// 检测是否是MSS内容
    pub fn is_mss(content: &str) -> bool {
        let trimmed = content
            .trim_start_matches('\u{feff}')
            .trim_start()
            .to_lowercase();
        trimmed.contains("smoothstreamingmedia")
            || trimmed.contains("schemas.microsoft.com/2008/10/smoothstreaming")
            || trimmed.contains("<ism")
    }

    /// 解析ISM (Smooth Streaming Manifest)
    async fn parse_ism(&self, content: &str, base_url: &str) -> Result<Vec<StreamSpec>> {
        let content = content.trim_start_matches('\u{feff}');
        let mut reader = Reader::from_str(content);
        let mut streams = Vec::new();
        let mut diagnostics: Vec<String> = Vec::new();
        let mut buf = Vec::new();

        // SmoothStreamingMedia 全局参数
        let mut time_scale: u64 = 10_000_000;
        let mut duration_ticks: Option<u64> = None;
        let mut is_live = false;

        // 当前 StreamIndex 状态
        let mut stream_time_scale: u64 = time_scale;
        let mut stream_duration_ticks: Option<u64> = None;
        let mut stream_type: Option<String> = None;
        let mut stream_name: Option<String> = None;
        let mut stream_language: Option<String> = None;
        let mut stream_url_template: Option<String> = None;
        let mut quality_levels: Vec<MSSQualityLevel> = Vec::new();
        // (timestamp, duration_ticks, repeat)
        let mut chunk_defs: Vec<(u64, u64, i64)> = Vec::new();
        let mut current_time: u64 = 0;

        loop {
            match reader.read_event_into(&mut buf) {
                Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                    let name_raw = e.name();
                    let name = local_name(name_raw.as_ref());
                    let attrs = attr_map(&e);
                    match name {
                        "SmoothStreamingMedia" => {
                            if let Some(ts) =
                                get_attr(&attrs, "TimeScale").and_then(|v| v.parse::<u64>().ok())
                            {
                                if ts > 0 {
                                    time_scale = ts;
                                }
                            }
                            duration_ticks =
                                get_attr(&attrs, "Duration").and_then(|v| v.parse::<u64>().ok());
                            is_live = get_attr(&attrs, "IsLive")
                                .map(|v| v.eq_ignore_ascii_case("true") || v == "1")
                                .unwrap_or(false);
                        }
                        "StreamIndex" => {
                            stream_type = get_attr(&attrs, "Type");
                            stream_name = get_attr(&attrs, "Name");
                            stream_language = get_attr(&attrs, "Language");
                            stream_url_template =
                                get_attr(&attrs, "Url").or_else(|| get_attr(&attrs, "UrlTemplate"));
                            // StreamIndex 可声明独立 TimeScale；根 Duration 以根时间基表示，需要换算
                            stream_time_scale = get_attr(&attrs, "TimeScale")
                                .and_then(|v| v.parse::<u64>().ok())
                                .filter(|v| *v > 0)
                                .unwrap_or(time_scale);
                            stream_duration_ticks = duration_ticks
                                .map(|d| d.saturating_mul(stream_time_scale) / time_scale.max(1));
                            quality_levels.clear();
                            chunk_defs.clear();
                            current_time = 0;
                        }
                        "QualityLevel" => {
                            let ql = MSSQualityLevel {
                                index: get_attr(&attrs, "Index")
                                    .and_then(|s| s.parse().ok())
                                    .unwrap_or(quality_levels.len() as u32),
                                bitrate: get_attr(&attrs, "Bitrate")
                                    .and_then(|s| s.parse().ok())
                                    .unwrap_or(0),
                                four_cc: get_attr(&attrs, "FourCC").unwrap_or_default(),
                                max_width: get_attr(&attrs, "MaxWidth")
                                    .and_then(|s| s.parse().ok()),
                                max_height: get_attr(&attrs, "MaxHeight")
                                    .and_then(|s| s.parse().ok()),
                                audio_tag: get_attr(&attrs, "AudioTag"),
                                nal_unit_length_field: get_attr(&attrs, "NALUnitLengthField")
                                    .and_then(|s| s.parse().ok()),
                                channels: get_attr(&attrs, "Channels"),
                                sampling_rate: get_attr(&attrs, "SamplingRate")
                                    .and_then(|s| s.parse().ok()),
                                bits_per_sample: get_attr(&attrs, "BitsPerSample")
                                    .and_then(|s| s.parse().ok()),
                                codec_private_data: get_attr(&attrs, "CodecPrivateData"),
                                url: get_attr(&attrs, "Url"),
                            };
                            quality_levels.push(ql);
                        }
                        "c" => {
                            if let Some(t) =
                                get_attr(&attrs, "t").and_then(|v| v.parse::<u64>().ok())
                            {
                                current_time = t;
                            }
                            if let Some(d) =
                                get_attr(&attrs, "d").and_then(|v| v.parse::<u64>().ok())
                            {
                                let r = get_attr(&attrs, "r")
                                    .and_then(|v| v.parse::<i64>().ok())
                                    .unwrap_or(0);
                                chunk_defs.push((current_time, d, r));
                                // 下一 c 元素若没有 t，延续当前时间
                                let repeat_count = if r > 0 {
                                    r as u64
                                } else if r == 0 {
                                    1
                                } else {
                                    let remaining = stream_duration_ticks
                                        .map(|total| total.saturating_sub(current_time))
                                        .unwrap_or(d);
                                    ((remaining as f64 / d as f64).ceil() as u64).max(1)
                                };
                                current_time += d * repeat_count;
                            }
                        }
                        _ => {}
                    }
                }
                Ok(Event::End(e)) => {
                    let name_raw = e.name();
                    let name = local_name(name_raw.as_ref());
                    if name == "StreamIndex" {
                        if let Some(ref type_str) = stream_type {
                            build_streams(
                                &mut streams,
                                base_url,
                                type_str,
                                stream_name.as_deref(),
                                stream_language.as_deref(),
                                stream_url_template.as_deref(),
                                &quality_levels,
                                &chunk_defs,
                                time_scale,
                                stream_time_scale,
                                stream_duration_ticks,
                                is_live,
                                &mut diagnostics,
                            )?;
                        }
                        stream_type = None;
                        stream_name = None;
                        stream_language = None;
                        stream_url_template = None;
                        quality_levels.clear();
                        chunk_defs.clear();
                    }
                }
                Ok(Event::Eof) => break,
                Err(e) => return Err(anyhow!("XML解析错误: {}", e)),
                _ => {}
            }
            buf.clear();
        }

        if streams.is_empty() && !diagnostics.is_empty() {
            return Err(anyhow!("MSS 清单没有可用轨道:\n{}", diagnostics.join("\n")));
        }

        // MSS 清单中的分片时间戳可能带有公共起始偏移（如首个分片从非零时间开始）。
        // 将各轨道统一减去所有轨道的最小起始时间，得到相对播放时间轴；
        // 原始时间戳已用于生成下载 URL，这里仅修正 source_time 供范围筛选使用。
        let timeline_origin = streams
            .iter()
            .filter_map(|stream| stream.playlist.as_ref())
            .flat_map(|playlist| playlist.media_parts.iter())
            .flat_map(|part| part.media_segments.iter())
            .filter_map(|segment| segment.source_time)
            .fold(f64::INFINITY, f64::min);
        if timeline_origin.is_finite() && timeline_origin > 0.0 {
            for stream in &mut streams {
                if let Some(playlist) = stream.playlist.as_mut() {
                    for part in &mut playlist.media_parts {
                        for segment in &mut part.media_segments {
                            if let Some(source_time) = segment.source_time.as_mut() {
                                *source_time = (*source_time - timeline_origin).max(0.0);
                            }
                        }
                    }
                }
            }
        }
        Ok(streams)
    }
}

#[allow(clippy::too_many_arguments)]
fn build_streams(
    streams: &mut Vec<StreamSpec>,
    base_url: &str,
    stream_type: &str,
    stream_name: Option<&str>,
    stream_language: Option<&str>,
    url_template: Option<&str>,
    quality_levels: &[MSSQualityLevel],
    chunk_defs: &[(u64, u64, i64)],
    root_time_scale: u64,
    time_scale: u64,
    media_duration_ticks: Option<u64>,
    is_live: bool,
    diagnostics: &mut Vec<String>,
) -> Result<()> {
    let _ = root_time_scale;
    let media_type = match stream_type.to_ascii_lowercase().as_str() {
        "audio" => MediaType::Audio,
        "text" => MediaType::Subtitles,
        _ => MediaType::Video,
    };
    let type_for_url = stream_type.to_ascii_lowercase();

    // 没有 QualityLevel 时仍生成一个默认流
    let qualities: Vec<MSSQualityLevel> = if quality_levels.is_empty() {
        vec![MSSQualityLevel {
            index: 0,
            bitrate: 0,
            four_cc: String::new(),
            max_width: None,
            max_height: None,
            audio_tag: None,
            nal_unit_length_field: None,
            channels: None,
            sampling_rate: None,
            bits_per_sample: None,
            codec_private_data: None,
            url: None,
        }]
    } else {
        quality_levels.to_vec()
    };

    for ql in qualities {
        let mut stream = StreamSpec::new(base_url);
        stream.media_type = Some(media_type);
        stream.period_id = Some(ql.index.to_string());
        stream.group_id = stream_name.map(|s| s.to_string());
        stream.name = Some(ql.index.to_string());
        stream.language = stream_language
            .map(|l| l.to_string())
            .filter(|l| !l.is_empty());
        stream.bandwidth = Some(ql.bitrate);
        stream.codecs = if ql.four_cc.is_empty() {
            None
        } else {
            Some(map_fourcc_codecs(&ql.four_cc))
        };
        if ql.max_width.unwrap_or(0) > 0 && ql.max_height.unwrap_or(0) > 0 {
            stream.resolution = Some(format!(
                "{}x{}",
                ql.max_width.unwrap_or(0),
                ql.max_height.unwrap_or(0)
            ));
        }
        stream.channels = ql.channels.clone();
        stream.extension = Some("mp4".to_string());

        let template = ql
            .url
            .as_deref()
            .or(url_template)
            .map(normalize_placeholders);

        let mut playlist = Playlist::new(base_url);
        playlist.is_live = is_live;
        let mut part = MediaPart::new();
        let mut chunks_for_data = Vec::new();
        let mut seg_index = 0usize;

        for &(start, d, r) in chunk_defs {
            let count: u64 = if r > 0 {
                r as u64
            } else if r == 0 {
                1
            } else {
                let remaining = media_duration_ticks
                    .map(|total| total.saturating_sub(start))
                    .unwrap_or(d);
                ((remaining as f64 / d as f64).ceil() as u64).max(1)
            };

            let mut ts = start;
            for _ in 0..count {
                let expanded = match &template {
                    Some(tmpl) => tmpl
                        .replace("{bitrate}", &ql.bitrate.to_string())
                        .replace("{Bitrate}", &ql.bitrate.to_string())
                        .replace("{start time}", &ts.to_string())
                        .replace("{start_time}", &ts.to_string()),
                    None => format!(
                        "QualityLevels({})/Fragments({}={})",
                        ql.bitrate, type_for_url, ts
                    ),
                };
                let url = merge_base_url(base_url, &expanded);
                let duration = d as f64 / time_scale.max(1) as f64;
                let mut segment = MediaSegment::new(seg_index, url.clone()).with_duration(duration);
                segment.source_time = Some(ts as f64 / time_scale.max(1) as f64);
                part.add_segment(segment);
                chunks_for_data.push(MSSChunk {
                    index: seg_index as u32,
                    duration,
                    url,
                    timestamp: ts,
                });
                seg_index += 1;
                ts += d;
            }
        }

        if !part.media_segments.is_empty() {
            if stream_type.eq_ignore_ascii_case("text") {
                let msg = format!(
                    "跳过 MSS 流 {} ({}): 暂不支持 MSS 文本轨道",
                    ql.index, ql.four_cc
                );
                tracing::warn!("{}", msg);
                diagnostics.push(msg);
                continue;
            }
            let init_bytes = match super::mss_moov::generate_mss_init(&MssMoovParams {
                four_cc: &ql.four_cc,
                codec_private_data: ql.codec_private_data.as_deref().unwrap_or(""),
                stream_type,
                timescale: time_scale.min(u32::MAX as u64) as u32,
                duration: media_duration_ticks.unwrap_or(0),
                bandwidth: ql.bitrate,
                width: ql.max_width.unwrap_or(0),
                height: ql.max_height.unwrap_or(0),
                channels: ql
                    .channels
                    .as_deref()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(2),
                sampling_rate: ql.sampling_rate.unwrap_or(48000),
                bits_per_sample: ql.bits_per_sample.unwrap_or(16),
                nal_unit_length_field: ql.nal_unit_length_field.unwrap_or(4),
                track_id: 2,
                language: stream_language,
                handler_name: stream_name,
            }) {
                Ok(bytes) => bytes,
                Err(e) => {
                    let msg = format!("跳过 MSS 流 {} ({}): {}", ql.index, ql.four_cc, e);
                    tracing::warn!("{}", msg);
                    diagnostics.push(msg);
                    continue;
                }
            };
            use base64::Engine;
            let encoded = base64::engine::general_purpose::STANDARD.encode(init_bytes);
            let init = MediaSegment::new(0, format!("base64://{}", encoded));
            part.media_init = Some(init.clone());
            playlist.set_init_segment(init);
            playlist.add_media_part(part);
        }

        stream.mss_data = Some(MSSData {
            four_cc: ql.four_cc.clone(),
            stream_index: ql.index,
            quality_levels: quality_levels.to_vec(),
            chunks: chunks_for_data,
            stream_type: stream_type.to_string(),
            timescale: time_scale.min(u32::MAX as u64) as u32,
            duration: media_duration_ticks.unwrap_or(0),
            bandwidth: ql.bitrate,
            width: ql.max_width.unwrap_or(0),
            height: ql.max_height.unwrap_or(0),
            channels: ql
                .channels
                .as_deref()
                .and_then(|v| v.parse().ok())
                .unwrap_or(2),
            sampling_rate: ql.sampling_rate.unwrap_or(48000),
            bits_per_sample: ql.bits_per_sample.unwrap_or(16),
            nal_unit_length_field: ql.nal_unit_length_field.unwrap_or(4),
            codec_private_data: ql.codec_private_data.clone().unwrap_or_default(),
            language: stream_language.map(|s| s.to_string()),
            handler_name: stream_name.map(|s| s.to_string()),
        });
        stream.playlist = Some(playlist);
        streams.push(stream);
    }
    Ok(())
}

fn normalize_placeholders(t: &str) -> String {
    t.replace("{Bitrate}", "{bitrate}")
        .replace("{start_time}", "{start time}")
}

fn map_fourcc_codecs(fourcc: &str) -> String {
    match fourcc.to_ascii_uppercase().as_str() {
        "AVC1" | "H264" | "DAVC" => "avc1".to_string(),
        "HVC1" | "HEV1" | "HEVC" => "hvc1".to_string(),
        "AACL" | "AAC" | "AACH" | "AACP" => "mp4a.40.2".to_string(),
        "EC-3" => "ec-3".to_string(),
        "AC-3" => "ac-3".to_string(),
        _ => fourcc.to_ascii_lowercase(),
    }
}

fn local_name(raw: &[u8]) -> &str {
    let s = std::str::from_utf8(raw).unwrap_or("");
    let s = s.rsplit(':').next().unwrap_or(s);
    // 去掉命名空间前缀（如 mss:c），已由上一行处理；保持大小写
    s
}

fn attr_map(e: &BytesStart<'_>) -> Vec<(String, String)> {
    e.attributes()
        .filter_map(|a| a.ok())
        .map(|a| {
            let key = local_name(a.key.as_ref()).to_string();
            let value = a
                .unescape_value()
                .map(|v| v.into_owned())
                .unwrap_or_else(|_| String::from_utf8_lossy(a.value.as_ref()).into_owned());
            (key, value)
        })
        .collect()
}

fn get_attr(attrs: &[(String, String)], name: &str) -> Option<String> {
    attrs
        .iter()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.clone())
}

#[async_trait]
impl super::Extractor for MssExtractor {
    async fn extract(&self, content: &str, base_url: &str) -> Result<Vec<StreamSpec>> {
        self.parse_ism(content, base_url).await
    }

    fn can_parse(&self, content: &str) -> bool {
        Self::is_mss(content)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::Extractor;

    #[test]
    fn test_mss_quality_levels_repeat_and_urls() {
        let content = r#"
        <SmoothStreamingMedia MajorVersion="2" MinorVersion="1" Duration="40000000" TimeScale="10000000">
          <StreamIndex Type="audio" Name="audio" Language="eng" Url="QualityLevels({bitrate})/Fragments(audio={start time})">
            <QualityLevel Index="0" Bitrate="128000" FourCC="AACL" SamplingRate="48000" Channels="2"/>
            <QualityLevel Index="1" Bitrate="64000" FourCC="AACL" SamplingRate="44100" Channels="2"/>
            <c t="0" d="20000000" r="2" />
          </StreamIndex>
          <StreamIndex Type="video" Name="video" Url="QualityLevels({Bitrate})/Fragments(video={start_time})">
            <QualityLevel Index="0" Bitrate="2000000" FourCC="H264" MaxWidth="1280" MaxHeight="720" CodecPrivateData="000000016742001e9a740b5fc904000003000400000300f03c60c6580000000168ce3880"/>
            <c t="0" d="20000000" />
            <c d="20000000" r="0" />
          </StreamIndex>
        </SmoothStreamingMedia>
        "#;
        let extractor = MssExtractor::new();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let streams = rt
            .block_on(extractor.extract(content, "https://example.com/vod.ism/Manifest"))
            .unwrap();
        assert_eq!(streams.len(), 3);

        let audios: Vec<_> = streams
            .iter()
            .filter(|s| s.media_type == Some(MediaType::Audio))
            .collect();
        assert_eq!(audios.len(), 2);
        for audio in &audios {
            let playlist = audio.playlist.as_ref().unwrap();
            let segs = playlist.all_segments();
            assert_eq!(segs.len(), 2); // MSS r=2 表示总共 2 个分片
            assert_eq!(segs[0].duration, 2.0);
            assert_eq!(audio.extension.as_deref(), Some("mp4"));
            let bitrate = audio.bandwidth.unwrap();
            assert_eq!(
                segs[0].url,
                format!(
                    "https://example.com/vod.ism/QualityLevels({})/Fragments(audio=0)",
                    bitrate
                )
            );
            assert_eq!(
                segs[1].url,
                format!(
                    "https://example.com/vod.ism/QualityLevels({})/Fragments(audio=20000000)",
                    bitrate
                )
            );
        }

        let video = streams
            .iter()
            .find(|s| s.media_type == Some(MediaType::Video))
            .unwrap();
        let playlist = video.playlist.as_ref().unwrap();
        assert_eq!(playlist.all_segments().len(), 2);
        assert_eq!(playlist.total_duration(), 4.0);
        assert_eq!(video.resolution.as_deref(), Some("1280x720"));
        assert_eq!(
            playlist.all_segments()[1].url,
            "https://example.com/vod.ism/QualityLevels(2000000)/Fragments(video=20000000)"
        );
    }

    #[test]
    fn test_detect_mss_without_xml_decl() {
        assert!(MssExtractor::is_mss(
            "<SmoothStreamingMedia></SmoothStreamingMedia>"
        ));
        assert!(!MssExtractor::is_mss("#EXTM3U"));
    }

    #[test]
    fn test_mss_stream_index_independent_timescale() {
        let content = r#"
        <SmoothStreamingMedia Duration="6080" TimeScale="1000">
          <StreamIndex Type="video" Name="video" TimeScale="10000000" Url="QualityLevels({bitrate})/Fragments(video={start time})">
            <QualityLevel Index="0" Bitrate="300000" FourCC="H264" MaxWidth="160" MaxHeight="90" CodecPrivateData="000000016742001e9a740b5fc904000003000400000300f03c60c6580000000168ce3880"/>
            <c t="0" d="10000000" r="6" />
          </StreamIndex>
        </SmoothStreamingMedia>
        "#;
        let extractor = MssExtractor::new();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let streams = rt
            .block_on(extractor.extract(content, "https://example.com/vod.ism/Manifest"))
            .unwrap();
        assert_eq!(streams.len(), 1);
        let stream = &streams[0];
        let playlist = stream.playlist.as_ref().unwrap();
        assert_eq!(playlist.all_segments().len(), 6);
        for segment in playlist.all_segments() {
            assert!((segment.duration - 1.0).abs() < 1e-6);
        }
        let mss = stream.mss_data.as_ref().unwrap();
        assert_eq!(mss.timescale, 10_000_000);
        assert_eq!(mss.duration, 60_800_000);
        let init_url = playlist.media_init.as_ref().unwrap().url.as_str();
        let encoded = init_url.strip_prefix("base64://").unwrap();
        use base64::Engine;
        let init = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .unwrap();
        // 10000000 = 0x00989680
        assert!(init.windows(4).any(|w| w == [0x00, 0x98, 0x96, 0x80]));
    }

    #[test]
    fn test_mss_missing_codec_private_data_rejected() {
        let content = r#"
        <SmoothStreamingMedia Duration="20000000" TimeScale="10000000">
          <StreamIndex Type="video" Name="video" Url="QualityLevels({bitrate})/Fragments(video={start time})">
            <QualityLevel Index="0" Bitrate="300000" FourCC="H264" MaxWidth="160" MaxHeight="90"/>
            <c t="0" d="10000000"/>
          </StreamIndex>
        </SmoothStreamingMedia>
        "#;
        let extractor = MssExtractor::new();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let err = rt
            .block_on(extractor.extract(content, "https://example.com/vod.ism/Manifest"))
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("CodecPrivateData"), "错误信息: {}", msg);
    }

    #[test]
    fn test_mss_skips_unsupported_quality_level_keeps_supported() {
        let content = r#"
        <SmoothStreamingMedia Duration="20000000" TimeScale="10000000">
          <StreamIndex Type="video" Name="video" Url="QualityLevels({bitrate})/Fragments(video={start time})">
            <QualityLevel Index="0" Bitrate="300000" FourCC="H264" MaxWidth="160" MaxHeight="90" CodecPrivateData="000000016742001e9a740b5fc904000003000400000300f03c60c6580000000168ce3880"/>
            <QualityLevel Index="1" Bitrate="100000" FourCC="WVC1" MaxWidth="160" MaxHeight="90"/>
            <c t="0" d="10000000" r="2"/>
          </StreamIndex>
        </SmoothStreamingMedia>
        "#;
        let extractor = MssExtractor::new();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let streams = rt
            .block_on(extractor.extract(content, "https://example.com/vod.ism/Manifest"))
            .unwrap();
        assert_eq!(streams.len(), 1);
        assert_eq!(streams[0].codecs.as_deref(), Some("avc1"));
        assert_eq!(streams[0].bandwidth, Some(300000));
        assert!(streams[0].playlist.as_ref().unwrap().media_init.is_some());
    }

    #[test]
    fn test_mss_all_unsupported_quality_levels_fails() {
        let content = r#"
        <SmoothStreamingMedia Duration="20000000" TimeScale="10000000">
          <StreamIndex Type="video" Name="video" Url="QualityLevels({bitrate})/Fragments(video={start time})">
            <QualityLevel Index="0" Bitrate="100000" FourCC="WVC1" MaxWidth="160" MaxHeight="90"/>
            <c t="0" d="10000000"/>
          </StreamIndex>
        </SmoothStreamingMedia>
        "#;
        let extractor = MssExtractor::new();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let err = rt
            .block_on(extractor.extract(content, "https://example.com/vod.ism/Manifest"))
            .unwrap_err();
        assert!(err.to_string().contains("WVC1"), "错误信息: {}", err);
    }

    #[test]
    fn test_mss_relative_timeline_origin_preserves_av_offset() {
        let content = r#"
        <SmoothStreamingMedia Duration="30000000" TimeScale="10000000">
          <StreamIndex Type="video" Name="video" Url="QualityLevels({bitrate})/Fragments(video={start time})">
            <QualityLevel Index="0" Bitrate="300000" FourCC="H264" MaxWidth="160" MaxHeight="90" CodecPrivateData="000000016742001e9a740b5fc904000003000400000300f03c60c6580000000168ce3880"/>
            <c t="5000000" d="10000000" r="3"/>
          </StreamIndex>
          <StreamIndex Type="audio" Name="audio" Url="QualityLevels({bitrate})/Fragments(audio={start time})">
            <QualityLevel Index="0" Bitrate="64000" FourCC="AACL" SamplingRate="48000" Channels="2"/>
            <c t="4000000" d="10000000" r="2"/>
          </StreamIndex>
        </SmoothStreamingMedia>
        "#;
        let extractor = MssExtractor::new();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let streams = rt
            .block_on(extractor.extract(content, "https://example.com/vod.ism/Manifest"))
            .unwrap();
        assert_eq!(streams.len(), 2);
        let video = streams
            .iter()
            .find(|s| s.media_type == Some(MediaType::Video))
            .unwrap();
        let video_times: Vec<f64> = video
            .playlist
            .as_ref()
            .unwrap()
            .all_segments()
            .iter()
            .map(|s| s.source_time.unwrap())
            .collect();
        for (actual, expected) in video_times.iter().zip([0.1, 1.1, 2.1]) {
            assert!((*actual - expected).abs() < 1e-6, "{:?}", video_times);
        }
        let audio = streams
            .iter()
            .find(|s| s.media_type == Some(MediaType::Audio))
            .unwrap();
        let audio_times: Vec<f64> = audio
            .playlist
            .as_ref()
            .unwrap()
            .all_segments()
            .iter()
            .map(|s| s.source_time.unwrap())
            .collect();
        for (actual, expected) in audio_times.iter().zip([0.0, 1.0]) {
            assert!((*actual - expected).abs() < 1e-6, "{:?}", audio_times);
        }
        // 分片 URL 仍使用清单中的原始绝对时间戳
        assert!(video.playlist.as_ref().unwrap().all_segments()[0]
            .url
            .contains("video=5000000"));
    }
}
