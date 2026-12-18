pub mod mp4;
pub mod timeline;
pub mod ttml;

use anyhow::{anyhow, Result};
use regex::Regex;
use std::sync::OnceLock;

/// 单条字幕
#[derive(Debug, Clone, PartialEq)]
pub struct SubCue {
    /// 起始时间（秒）
    pub start: f64,
    /// 结束时间（秒）
    pub end: f64,
    /// 字幕正文
    pub payload: String,
    /// VTT 设置（alignment/position 等）
    pub settings: String,
}

impl SubCue {
    pub fn new(
        start: f64,
        end: f64,
        payload: impl Into<String>,
        settings: impl Into<String>,
    ) -> Self {
        Self {
            start,
            end,
            payload: payload.into(),
            settings: settings.into(),
        }
    }
}

/// 字幕集合，兼容 WebVTT/SRT 的通用中间表示
#[derive(Debug, Clone, Default)]
pub struct WebVttSub {
    pub cues: Vec<SubCue>,
    pub mpegts_timestamp: i64,
}

fn class_tag_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?s)<c\.[^>]*>(.*?)</c>").unwrap())
}

fn timestamp_map_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"X-TIMESTAMP-MAP[^\r\n]*").unwrap())
}

fn mpegts_value_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"MPEGTS:(\d+)").unwrap())
}

fn whitespace_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\s+").unwrap())
}

/// 解析字幕时间戳，支持累计小时（可超过 23）、逗号小数、分秒形式与秒后缀
pub fn parse_timestamp_seconds(timestamp: &str) -> Result<f64> {
    let timestamp = timestamp.trim().replace(',', ".");
    if timestamp.is_empty() {
        return Err(anyhow!("空字幕时间戳"));
    }
    if let Some(seconds) = timestamp.strip_suffix('s') {
        return parse_positive_number(seconds, timestamp.as_str());
    }
    let mut seconds = 0.0f64;
    for component in timestamp.split(':') {
        let value = parse_positive_number(component, timestamp.as_str())?;
        seconds = seconds * 60.0 + value;
    }
    Ok(seconds)
}

fn parse_positive_number(value: &str, original: &str) -> Result<f64> {
    let parsed = value
        .trim()
        .parse::<f64>()
        .map_err(|_| anyhow!("无效字幕时间戳: {}", original))?;
    if !parsed.is_finite() || parsed < 0.0 {
        return Err(anyhow!("无效字幕时间戳: {}", original));
    }
    Ok(parsed)
}

/// 将秒格式化为字幕时间戳，小时数不折回一天
pub fn format_timestamp(seconds: f64, separator: char) -> String {
    let total_ms = (seconds.abs() * 1000.0).round() as u64;
    let millis = total_ms % 1000;
    let total_seconds = total_ms / 1000;
    let secs = total_seconds % 60;
    let total_minutes = total_seconds / 60;
    let mins = total_minutes % 60;
    let hours = total_minutes / 60;
    format!(
        "{:02}:{:02}:{:02}{}{:03}",
        hours, mins, secs, separator, millis
    )
}

impl WebVttSub {
    /// 从 WebVTT 文本解析字幕
    pub fn parse(text: &str, base_timestamp_ms: i64) -> Result<Self> {
        let text = text.trim_start_matches('\u{feff}');
        if !text.trim_start().starts_with("WEBVTT") {
            return Err(anyhow!("不是有效的 WEBVTT 字幕"));
        }
        let mut sub = Self::default();
        if let Some(m) = timestamp_map_regex().find(text) {
            if let Some(caps) = mpegts_value_regex().captures(m.as_str()) {
                if let Ok(value) = caps[1].parse::<i64>() {
                    sub.mpegts_timestamp = value;
                }
            }
        }

        let mut need_payload = false;
        let mut time_line = String::new();
        let mut payloads: Vec<String> = Vec::new();
        // 末尾补空行，保证最后一个 cue 能落盘
        let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
        for raw_line in normalized.split('\n').chain(std::iter::once("")) {
            let line = raw_line.trim();
            if line.contains("--> ") || line.contains("-->") {
                // 只在尚未收集正文时把时间行作为新 cue 起点
                if need_payload {
                    push_vtt_cue(&mut sub, &time_line, &payloads)?;
                    payloads.clear();
                }
                need_payload = true;
                time_line = line.to_string();
                continue;
            }
            if !need_payload {
                continue;
            }
            if line.is_empty() {
                if !payloads.is_empty() {
                    push_vtt_cue(&mut sub, &time_line, &payloads)?;
                    payloads.clear();
                }
                need_payload = false;
            } else {
                payloads.push(line.to_string());
            }
        }
        if need_payload && !payloads.is_empty() {
            push_vtt_cue(&mut sub, &time_line, &payloads)?;
        }

        if base_timestamp_ms != 0 {
            let base = base_timestamp_ms as f64 / 1000.0;
            for cue in &mut sub.cues {
                if cue.start - base >= -1e-9 {
                    cue.start -= base;
                    cue.end -= base;
                } else {
                    break;
                }
            }
        }
        Ok(sub)
    }

    /// 从 SRT 文本解析字幕
    pub fn parse_srt(text: &str, base_timestamp_ms: i64) -> Result<Self> {
        let text = text.trim_start_matches('\u{feff}');
        let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
        let mut sub = Self::default();
        for block in normalized.split("\n\n") {
            let block = block.trim();
            if block.is_empty() {
                continue;
            }
            let lines: Vec<&str> = block.lines().collect();
            let Some(time_idx) = lines.iter().position(|l| l.contains("-->")) else {
                continue;
            };
            let Some((start, end, settings)) = parse_timing_line(lines[time_idx])? else {
                continue;
            };
            let payload = lines[time_idx + 1..]
                .iter()
                .map(|l| l.trim())
                .collect::<Vec<_>>()
                .join("\n");
            if payload.trim().is_empty() {
                continue;
            }
            sub.cues.push(SubCue::new(start, end, payload, settings));
        }
        if base_timestamp_ms != 0 {
            let base = base_timestamp_ms as f64 / 1000.0;
            sub.cues.retain_mut(|cue| {
                if cue.start - base >= -1e-9 {
                    cue.start -= base;
                    cue.end -= base;
                    true
                } else {
                    false
                }
            });
        }
        Ok(sub)
    }

    /// 自动识别 WebVTT 或 SRT 文本
    #[allow(dead_code)]
    pub fn parse_auto(text: &str, base_timestamp_ms: i64) -> Result<Self> {
        let trimmed = text.trim_start_matches('\u{feff}').trim_start();
        if trimmed.starts_with("WEBVTT") {
            Self::parse(text, base_timestamp_ms)
        } else {
            Self::parse_srt(text, base_timestamp_ms)
        }
    }

    /// 追加另一段字幕并按 MPEGTS 映射修复其时间戳
    pub fn add_cues_from_one(&mut self, mut other: WebVttSub) {
        self.fix_timestamp(&mut other);
        for mut item in other.cues {
            if self.cues.iter().any(|cue| cue_approx_eq(cue, &item)) {
                continue;
            }
            if let Some(last) = self.cues.last_mut() {
                if (item.start - last.end) <= 0.001 + 1e-9
                    && item.start >= last.end - 1e-3
                    && item.payload == last.payload
                    && item.settings == last.settings
                {
                    last.end = item.end;
                    continue;
                }
            }
            item.payload = remove_zero_width_space(&item.payload);
            self.cues.push(item);
        }
    }

    fn fix_timestamp(&self, other: &mut WebVttSub) {
        if other.mpegts_timestamp == 0 {
            return;
        }
        let should_fix = match (self.cues.last(), other.cues.first()) {
            (Some(last), Some(first)) => {
                let overlap = first.start < last.end - 1e-9;
                let same_cue = cue_approx_eq(last, first);
                // 相对时间戳分片即使首尾结束时间相同，只要内容不同且发生重叠，
                // 也说明它属于下一时间段，需要按 MPEGTS 偏移平移
                overlap && (!same_cue || (first.end - last.end).abs() > 1e-9)
            }
            _ => self.cues.is_empty(),
        };
        if !should_fix {
            return;
        }
        let offset = (other.mpegts_timestamp - self.mpegts_timestamp) as f64 / 90000.0;
        if let Some(first) = other.cues.first() {
            if first.start < offset - 1e-9 {
                for cue in &mut other.cues {
                    cue.start += offset;
                    cue.end += offset;
                }
            }
        }
    }

    /// 向前平移字幕，时间不会小于 0
    #[allow(dead_code)]
    pub fn left_shift_time(&mut self, seconds: f64) {
        for cue in &mut self.cues {
            cue.start = (cue.start - seconds).max(0.0);
            cue.end = (cue.end - seconds).max(0.0);
        }
    }

    /// 移除起始时间之前的 cue，并把跨越起点的 cue 起点裁剪到 0
    #[allow(dead_code)]
    pub fn clip_before_start(&mut self) {
        self.cues.retain(|cue| cue.end > 0.0);
        for cue in &mut self.cues {
            if cue.start < 0.0 {
                cue.start = 0.0;
            }
        }
    }

    fn non_empty_cues(&self) -> impl Iterator<Item = &SubCue> {
        self.cues
            .iter()
            .filter(|cue| !cue.payload.trim().is_empty())
    }

    /// 输出 WebVTT 文本
    pub fn to_vtt(&self) -> String {
        let mut out = String::from("WEBVTT\n\n");
        for cue in self.non_empty_cues() {
            let start = format_timestamp(cue.start, '.');
            let end = format_timestamp(cue.end, '.');
            if cue.settings.trim().is_empty() {
                out.push_str(&format!("{} --> {}\n", start, end));
            } else {
                out.push_str(&format!("{} --> {} {}\n", start, end, cue.settings.trim()));
            }
            out.push_str(cue.payload.trim_matches('\n'));
            out.push_str("\n\n");
        }
        out.push('\n');
        out
    }

    /// 输出 SRT 文本
    pub fn to_srt(&self) -> String {
        let mut out = String::new();
        for (index, cue) in (1..).zip(self.non_empty_cues()) {
            let start = format_timestamp(cue.start, ',');
            let end = format_timestamp(cue.end, ',');
            out.push_str(&format!("{}\n{} --> {}\n", index, start, end));
            out.push_str(cue.payload.trim_matches('\n'));
            out.push_str("\n\n");
        }
        out.push('\n');
        if out.trim().is_empty() {
            "1\r\n00:00:00,000 --> 00:00:01,000".to_string()
        } else {
            out
        }
    }

    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.non_empty_cues().next().is_none()
    }
}

fn parse_timing_line(line: &str) -> Result<Option<(f64, f64, String)>> {
    let normalized = line.replace("-->", " ");
    let mut parts = whitespace_regex().split(normalized.trim());
    let start = match parts.next() {
        Some(v) => v,
        None => return Ok(None),
    };
    let end = match parts.next() {
        Some(v) => v,
        None => return Ok(None),
    };
    let settings = parts.collect::<Vec<_>>().join(" ");
    let start = parse_timestamp_seconds(start)?;
    let end = parse_timestamp_seconds(end)?;
    Ok(Some((start, end, settings)))
}

fn push_vtt_cue(sub: &mut WebVttSub, time_line: &str, payloads: &[String]) -> Result<()> {
    let Some((start, end, settings)) = parse_timing_line(time_line)? else {
        return Ok(());
    };
    let payload = payloads
        .iter()
        .map(|line| line.trim())
        .collect::<Vec<_>>()
        .join("\n");
    let payload: String = payload
        .chars()
        .filter(|c| *c != '\u{200b}')
        .collect::<String>();
    if payload.trim().is_empty() {
        return Ok(());
    }
    let cleaned = class_tag_regex().replace_all(&payload, "$1").to_string();
    sub.cues.push(SubCue::new(start, end, cleaned, settings));
    Ok(())
}

fn remove_zero_width_space(text: &str) -> String {
    text.chars().filter(|c| *c != '\u{200b}').collect()
}

fn cue_approx_eq(a: &SubCue, b: &SubCue) -> bool {
    (a.start - b.start).abs() < 1e-6
        && (a.end - b.end).abs() < 1e-6
        && a.payload == b.payload
        && a.settings == b.settings
}

/// 将字幕按固定开始时间平移并裁剪到媒体时长范围内
#[allow(dead_code)]
pub fn clamp_cues_to_range(sub: &mut WebVttSub, duration: f64) {
    sub.cues.retain(|cue| cue.end > 0.0 && cue.start < duration);
    for cue in &mut sub.cues {
        cue.start = cue.start.max(0.0);
        cue.end = cue.end.min(duration);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_vtt_preserves_content_and_strips_class_tags() {
        let vtt = "WEBVTT\n\n00:12:18.195 --> 00:12:22.032 line:85.19%,end\n遠つ<ruby>御祖<c.dssrtu><rt>みおや</rt></c></ruby>よ\n";
        let sub = WebVttSub::parse(vtt, 0).unwrap();
        assert_eq!(sub.cues.len(), 1);
        assert_eq!(
            sub.cues[0].payload,
            "遠つ<ruby>御祖<rt>みおや</rt></ruby>よ"
        );
        assert_eq!(sub.cues[0].settings, "line:85.19%,end");
    }

    #[test]
    fn parse_vtt_multiline_and_skip_empty_payload() {
        let vtt = "WEBVTT\n\n00:01:00.000 --> 00:01:05.000\nLine 1\nLine 2\n\n00:02:00.000 --> 00:02:05.000\n\n";
        let sub = WebVttSub::parse(vtt, 0).unwrap();
        assert_eq!(sub.cues.len(), 1);
        assert_eq!(sub.cues[0].payload, "Line 1\nLine 2");
        assert_eq!(sub.cues[0].settings, "");
    }

    #[test]
    fn parse_vtt_timestamp_map() {
        let sub = WebVttSub::parse(
            "WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:90000\n\n00:01:00.000 --> 00:01:05.000\nHello\n",
            0,
        )
        .unwrap();
        assert_eq!(sub.mpegts_timestamp, 90000);
    }

    #[test]
    fn parse_and_format_accumulated_hours() {
        for (text, ms) in [
            ("742:20:24.094", 2672424094i64),
            ("766:21:38.142", 2758898142i64),
            ("01:02.125", 62125i64),
            ("00:00:02,002", 2002i64),
            ("17.25s", 17250i64),
        ] {
            let seconds = parse_timestamp_seconds(text).unwrap();
            assert!(
                (seconds - ms as f64 / 1000.0).abs() < 1e-6,
                "{} -> {}",
                text,
                seconds
            );
        }
        let sub = WebVttSub::parse("WEBVTT\n\n766:21:38.142 --> 766:21:44.148\ncue\n", 0).unwrap();
        assert!(sub.to_vtt().contains("766:21:38.142 --> 766:21:44.148"));
        assert!(sub.to_srt().contains("766:21:38,142 --> 766:21:44,148"));
        let roundtrip = WebVttSub::parse(&sub.to_vtt(), 0).unwrap();
        assert!((roundtrip.cues[0].start - sub.cues[0].start).abs() < 1e-3);
        let srt = format!("WEBVTT\n\n{}", sub.to_srt());
        let from_srt = WebVttSub::parse(&srt, 0).unwrap();
        assert!((from_srt.cues[0].end - sub.cues[0].end).abs() < 1e-3);
    }

    #[test]
    fn srt_roundtrip_and_shift() {
        let srt = "1\n00:00:05,000 --> 00:00:10,000\n<i>Hello</i>\nsecond line\n\n";
        let mut sub = WebVttSub::parse_srt(srt, 0).unwrap();
        assert_eq!(sub.cues.len(), 1);
        assert_eq!(sub.cues[0].payload, "<i>Hello</i>\nsecond line");
        sub.left_shift_time(3.0);
        assert!((sub.cues[0].start - 2.0).abs() < 1e-6);
        let output = sub.to_srt();
        assert!(output.contains("00:00:02,000 --> 00:00:07,000"));
        let vtt = sub.to_vtt();
        assert!(vtt.starts_with("WEBVTT"), "{}", vtt);
        assert!(vtt.contains("00:00:02.000 --> 00:00:07.000"), "{}", vtt);
    }

    #[test]
    fn add_cues_keeps_fractional_mpegts_offset() {
        let mut first =
            WebVttSub::parse("WEBVTT\n\n00:00:00.000 --> 00:00:00.100\nFirst\n", 0).unwrap();
        let mut second =
            WebVttSub::parse("WEBVTT\n\n00:00:00.000 --> 00:00:00.200\nSecond\n", 0).unwrap();
        second.mpegts_timestamp = 45000;
        first.add_cues_from_one(second);
        assert_eq!(first.cues.len(), 2);
        assert!((first.cues[1].start - 0.5).abs() < 1e-6);
        assert!((first.cues[1].end - 0.7).abs() < 1e-6);
    }

    #[test]
    fn add_cues_merges_contiguous_identical_payload() {
        let mut first =
            WebVttSub::parse("WEBVTT\n\n00:00:00.000 --> 00:00:01.000\nSame\n", 0).unwrap();
        let second =
            WebVttSub::parse("WEBVTT\n\n00:00:01.000 --> 00:00:02.000\nSame\n", 0).unwrap();
        first.add_cues_from_one(second);
        assert_eq!(first.cues.len(), 1);
        assert!((first.cues[0].end - 2.0).abs() < 1e-6);
    }
}
