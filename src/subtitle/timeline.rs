use super::{format_timestamp, parse_timestamp_seconds, WebVttSub};
use anyhow::{anyhow, Result};
use regex::Regex;
use std::sync::OnceLock;

fn local_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"LOCAL:(\d+:\d+:\d+(?:\.\d+)?)").unwrap())
}

fn mpegts_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"MPEGTS:(\d+)").unwrap())
}

fn timing_line_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?m)^(?P<start>\d+:\d{2}(?::\d{2})?[.,]\d{1,3})[ \t]+-->[ \t]+(?P<end>\d+:\d{2}(?::\d{2})?[.,]\d{1,3})(?P<settings>[^\r\n]*)$",
        )
        .unwrap()
    })
}

fn timestamp_map_line_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?m)^X-TIMESTAMP-MAP[^\r\n]*\n?").unwrap())
}

fn block_split_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\n[ \t]*\n").unwrap())
}

/// 判断文本中是否包含 HLS X-TIMESTAMP-MAP
pub fn has_timestamp_map(text: &str) -> bool {
    text.contains("X-TIMESTAMP-MAP")
}

/// 读取 X-TIMESTAMP-MAP 的 LOCAL 与 MPEGTS 秒值
pub fn read_timestamp_map(text: &str) -> Result<Option<(String, f64, f64)>> {
    let Some(find) = text.find("X-TIMESTAMP-MAP") else {
        return Ok(None);
    };
    let end = text[find..]
        .find(['\r', '\n'])
        .map(|offset| find + offset)
        .unwrap_or(text.len());
    let map = text[find..end].to_string();
    let local = local_regex().captures(&map);
    let mpegts = mpegts_regex().captures(&map);
    let (Some(local), Some(mpegts)) = (local, mpegts) else {
        return Err(anyhow!("无效的 HLS 字幕 X-TIMESTAMP-MAP: {}", map));
    };
    let local_seconds = parse_timestamp_seconds(&local[1])?;
    let mpegts_seconds = mpegts[1]
        .parse::<u64>()
        .map_err(|_| anyhow!("无效的 MPEGTS 时间戳: {}", &mpegts[1]))?
        as f64
        / 90000.0;
    Ok(Some((map, local_seconds, mpegts_seconds)))
}

/// 将一段 VTT 字幕映射到公共媒体时间轴，返回展开回绕后的 MPEGTS 锚点秒数
pub fn normalize(
    sub: &mut WebVttSub,
    text: &str,
    media_origin: f64,
    segment_start: f64,
) -> Result<f64> {
    let mut offset = -media_origin;
    let mut timestamp = 0.0f64;
    if let Some((_, local_time, mapped_mpegts)) = read_timestamp_map(text)? {
        timestamp = mapped_mpegts;
        let cue_time = sub.cues.first().map(|c| c.start).unwrap_or(local_time);
        let wrap = (1u64 << 33) as f64 / 90000.0;
        let base = media_origin + segment_start - (timestamp + cue_time - local_time);
        timestamp += (base / wrap).round() * wrap;
        offset += timestamp - local_time;
    }
    for cue in &mut sub.cues {
        cue.start += offset;
        cue.end += offset;
    }
    sub.mpegts_timestamp = 0;
    Ok(timestamp)
}

/// 纯字幕无媒体 PTS 可探测时，通过分片区间重叠量选择最合理的时钟解释
pub fn normalize_subtitle_only(
    sub: &mut WebVttSub,
    text: &str,
    hls_time: Option<f64>,
    source_time: Option<f64>,
    duration: f64,
) -> Result<()> {
    let local_start = hls_time.unwrap_or(0.0);
    let source_start = source_time.unwrap_or(local_start);
    let source_base = source_start - local_start;
    let timestamp = normalize(sub, text, source_base, local_start)?;
    let candidates = [0.0, source_base, -timestamp, source_base - timestamp];
    let mut distinct: Vec<f64> = Vec::new();
    for value in candidates {
        if !distinct.iter().any(|v| (v - value).abs() < 1e-9) {
            distinct.push(value);
        }
    }
    let overlap = |offset: f64| -> f64 {
        sub.cues
            .iter()
            .map(|cue| {
                let start = (cue.start + offset).max(local_start);
                let end = (cue.end + offset).min(local_start + duration);
                (end - start).max(0.0)
            })
            .sum()
    };
    let mut adjustment = distinct[0];
    let mut best = overlap(adjustment);
    for value in distinct.into_iter().skip(1) {
        let score = overlap(value);
        if score > best + 1e-9 {
            best = score;
            adjustment = value;
        }
    }
    if adjustment != 0.0 {
        for cue in &mut sub.cues {
            cue.start += adjustment;
            cue.end += adjustment;
        }
    }
    Ok(())
}

/// 修复 SRT/VTT 字幕时间轴（用于混流前或外部导入字幕）
pub fn repair(
    text: &str,
    origin: f64,
    duration: f64,
    timestamp_map: Option<&str>,
) -> SubtitleRepairResult {
    let normalized = text
        .trim_start_matches('\u{feff}')
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    let matches: Vec<regex::Captures> = timing_line_regex().captures_iter(&normalized).collect();
    if matches.is_empty() {
        return SubtitleRepairResult {
            text: text.to_string(),
            changed: false,
            unresolved: false,
            offset: 0.0,
        };
    }

    let mut sub = WebVttSub::default();
    for caps in &matches {
        let start = match parse_timestamp_seconds(&caps["start"]) {
            Ok(v) => v,
            Err(_) => {
                return SubtitleRepairResult {
                    text: text.to_string(),
                    changed: false,
                    unresolved: true,
                    offset: 0.0,
                }
            }
        };
        let end = match parse_timestamp_seconds(&caps["end"]) {
            Ok(v) => v,
            Err(_) => {
                return SubtitleRepairResult {
                    text: text.to_string(),
                    changed: false,
                    unresolved: true,
                    offset: 0.0,
                }
            }
        };
        sub.cues
            .push(super::SubCue::new(start, end, String::new(), String::new()));
    }

    let relative_overlap = cues_overlap(&sub, duration);
    let first_start = sub.cues[0].start;
    let has_map = timestamp_map.is_some() || has_timestamp_map(&normalized);
    let normalize_text = timestamp_map.unwrap_or(&normalized);
    if normalize(&mut sub, normalize_text, origin, 0.0).is_err() {
        return SubtitleRepairResult {
            text: text.to_string(),
            changed: false,
            unresolved: true,
            offset: 0.0,
        };
    }
    let mapped_overlap = cues_overlap(&sub, duration);
    let offset = sub.cues[0].start - first_start;

    if mapped_overlap <= 0.0 {
        return SubtitleRepairResult {
            text: text.to_string(),
            changed: false,
            unresolved: relative_overlap <= 0.0 || has_map,
            offset: 0.0,
        };
    }
    if !has_map && relative_overlap > 0.0 {
        return SubtitleRepairResult {
            text: text.to_string(),
            changed: false,
            unresolved: offset.abs() >= 0.000001,
            offset: 0.0,
        };
    }
    if !has_map && offset.abs() < 0.000001 {
        return SubtitleRepairResult {
            text: text.to_string(),
            changed: false,
            unresolved: false,
            offset: 0.0,
        };
    }

    let mut cue_index = 0usize;
    let mut output: Vec<String> = Vec::new();
    for block in block_split_regex().split(&normalized) {
        let Some(caps) = timing_line_regex().captures(block) else {
            output.push(timestamp_map_line_regex().replace(block, "").to_string());
            continue;
        };
        let Some(cue) = sub.cues.get(cue_index) else {
            break;
        };
        cue_index += 1;
        if cue.end <= 0.0 || cue.start >= duration {
            continue;
        }
        let start = cue.start.max(0.0).min(duration);
        let end = cue.end.min(duration).max(start);
        let separator = if caps["start"].contains(',') {
            ','
        } else {
            '.'
        };
        let settings = &caps["settings"];
        let timing = format!(
            "{} --> {}{}",
            format_timestamp(start, separator),
            format_timestamp(end, separator),
            settings
        );
        let full = caps.get(0).unwrap();
        let mut replaced = String::new();
        replaced.push_str(&block[..full.start()]);
        replaced.push_str(&timing);
        replaced.push_str(&block[full.end()..]);
        output.push(replaced);
    }

    SubtitleRepairResult {
        text: output.join("\n\n"),
        changed: true,
        unresolved: false,
        offset,
    }
}

fn cues_overlap(sub: &WebVttSub, duration: f64) -> f64 {
    sub.cues
        .iter()
        .map(|cue| {
            let start = cue.start.max(0.0);
            let end = cue.end.min(duration);
            (end - start).max(0.0)
        })
        .sum()
}

/// 字幕时间轴修复结果
#[derive(Debug, Clone)]
pub struct SubtitleRepairResult {
    pub text: String,
    pub changed: bool,
    pub unresolved: bool,
    pub offset: f64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repair_broadcast_srt_uses_media_origin_and_preserves_opening_silence() {
        let text = "1\n00:16:40,750 --> 00:16:41,250\n<i>Hello</i>\nsecond line\n\n";
        let result = repair(text, 1000.25, 3.0, None);
        assert!(result.changed);
        assert!(!result.unresolved);
        assert!((result.offset + 1000.25).abs() < 1e-6);
        assert!(result.text.contains("00:00:00,500 --> 00:00:01,000"));
        assert!(result.text.contains("<i>Hello</i>\nsecond line"));
    }

    #[test]
    fn repair_relative_srt_keeps_exact_text() {
        let text = "\u{feff}1\r\n00:00:00,500 --> 00:00:01,000\r\nHello\r\n\r\n";
        let result = repair(text, 1000.0, 3.0, None);
        assert!(!result.changed);
        assert!(!result.unresolved);
        assert_eq!(result.text, text);
    }

    #[test]
    fn repair_ambiguous_and_lost_clock_reported_unresolved_without_shifting() {
        let text = "1\n00:00:20,500 --> 00:00:21,000\nHello\n\n";
        let result = repair(text, 10.0, 60.0, None);
        assert!(!result.changed);
        assert!(result.unresolved);
        assert_eq!(result.text, text);

        let text = "1\n00:16:40,500 --> 00:16:41,000\nHello\n\n";
        let result = repair(text, 0.0, 3.0, None);
        assert!(!result.changed);
        assert!(result.unresolved);
        assert_eq!(result.text, text);
    }

    #[test]
    fn repair_vtt_with_timestamp_map_and_style_blocks() {
        let text = "WEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00:05.000,MPEGTS:90000000\n\n\
STYLE\n::cue(.green) { color: lime; }\n\n\
cue-id\n00:00:07.500 --> 00:00:08.000 align:start position:10%\n<c.green>Hello</c>\n\n";
        let result = repair(text, 1000.0, 5.0, None);
        assert!(result.changed);
        assert!(result
            .text
            .contains("00:00:02.500 --> 00:00:03.000 align:start position:10%"));
        assert!(result.text.contains("cue-id"));
        assert!(result.text.contains("::cue(.green) { color: lime; }"));
        assert!(result.text.contains("<c.green>Hello</c>"));
        assert!(!result.text.contains("X-TIMESTAMP-MAP"));
    }

    #[test]
    fn repair_vtt_clock_wrap_is_expanded_before_normalization() {
        let text = "WEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:90000000\n\n\
00:00:02.500 --> 00:00:03.000\nHello\n\n";
        let origin = (1u64 << 33) as f64 / 90000.0 + 1000.25;
        let result = repair(text, origin, 5.0, None);
        assert!(result.changed);
        assert!(result.text.contains("00:00:02.250 --> 00:00:02.750"));
    }

    #[test]
    fn repair_shifted_cues_are_clipped_to_media_interval() {
        let text = "1\n00:16:38,000 --> 00:16:39,000\nBefore\n \n\
2\n00:16:39,750 --> 00:16:40,750\nCrossing\n\n\
3\n00:16:42,500 --> 00:16:44,000\nTail\n\n\
4\n00:16:45,000 --> 00:16:46,000\nAfter\n\n";
        let result = repair(text, 1000.0, 3.0, None);
        assert!(result.changed);
        assert!(!result.text.contains("Before"));
        assert!(!result.text.contains("After"));
        assert!(result.text.contains("00:00:00,000 --> 00:00:00,750"));
        assert!(result.text.contains("00:00:02,500 --> 00:00:03,000"));
    }

    #[test]
    fn repair_broadcast_hours_beyond_one_day_are_not_wrapped() {
        let text = "1\n773:03:32,732 --> 773:03:33,232\nHello\n\n";
        let result = repair(text, 2783012.232, 3.0, None);
        assert!(result.changed);
        assert!(result.text.contains("00:00:00,500 --> 00:00:01,000"));
    }

    #[test]
    fn normalize_subtitle_only_keeps_timestamp_map_clock_when_best() {
        let text = "WEBVTT\nX-TIMESTAMP-MAP=LOCAL:742:20:24.094,MPEGTS:3240000000\n\n\
742:20:24.344 --> 742:20:25.094\ncue-0\n\n";
        let mut sub = WebVttSub::parse(text, 0).unwrap();
        normalize_subtitle_only(&mut sub, text, Some(0.0), Some(0.0), 2.0).unwrap();
        assert!((sub.cues[0].start - 0.25).abs() < 0.002, "{:?}", sub.cues);
        assert!((sub.cues[0].end - 1.0).abs() < 0.002, "{:?}", sub.cues);
    }
}
