use super::{SubCue, WebVttSub};
use anyhow::{anyhow, Result};
use quick_xml::events::Event;
use quick_xml::Reader;
use regex::Regex;
use std::collections::HashMap;
use std::sync::OnceLock;

fn tt_root_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?s)<tt[\s>][\s\S]*?</tt>").unwrap())
}

fn image_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"(?s)<(?:[A-Za-z0-9_-]+:)?image\b[^>]*(?:xml:id|id)\s*=\s*"([^"]+)"[^>]*>([\s\S]*?)</(?:[A-Za-z0-9_-]+:)?image>"#)
            .unwrap()
    })
}

/// TTML 时间参数上下文（ttp:frameRate / frameRateMultiplier / subFrameRate / tickRate）
#[derive(Debug, Clone, Copy)]
pub struct TtmlTimingContext {
    pub frame_rate: f64,
    pub frame_rate_multiplier: f64,
    pub sub_frame_rate: f64,
    pub tick_rate: Option<f64>,
}

impl Default for TtmlTimingContext {
    fn default() -> Self {
        Self {
            frame_rate: 30.0,
            frame_rate_multiplier: 1.0,
            sub_frame_rate: 1.0,
            tick_rate: None,
        }
    }
}

impl TtmlTimingContext {
    pub fn from_attrs(attrs: &HashMap<String, String>) -> Self {
        let frame_rate = attrs
            .get("frameRate")
            .and_then(|v| v.trim().parse::<f64>().ok())
            .filter(|v| v.is_finite() && *v > 0.0)
            .unwrap_or(30.0);
        let frame_rate_multiplier = attrs
            .get("frameRateMultiplier")
            .and_then(|v| {
                let parts: Vec<&str> = v.split_whitespace().collect();
                if parts.len() >= 2 {
                    let num = parts[0].parse::<f64>().ok()?;
                    let den = parts[1].parse::<f64>().ok()?;
                    if num.is_finite() && den.is_finite() && num > 0.0 && den > 0.0 {
                        return Some(num / den);
                    }
                }
                None
            })
            .unwrap_or(1.0);
        let sub_frame_rate = attrs
            .get("subFrameRate")
            .and_then(|v| v.trim().parse::<f64>().ok())
            .filter(|v| v.is_finite() && *v > 0.0)
            .unwrap_or(1.0);
        let tick_rate = attrs
            .get("tickRate")
            .and_then(|v| v.trim().parse::<f64>().ok())
            .filter(|v| v.is_finite() && *v > 0.0);
        Self {
            frame_rate,
            frame_rate_multiplier,
            sub_frame_rate,
            tick_rate,
        }
    }

    pub fn effective_frame_rate(&self) -> f64 {
        self.frame_rate * self.frame_rate_multiplier
    }

    pub fn effective_tick_rate(&self) -> f64 {
        self.tick_rate
            .unwrap_or_else(|| self.effective_frame_rate() * self.sub_frame_rate)
    }
}

/// 从 TTML 文本提取字幕（支持一个文本中包含多个 <tt> 根元素）
pub fn extract_from_ttml(xml: &str, base_timestamp_ms: i64) -> Result<WebVttSub> {
    let docs = split_ttml_documents(xml);
    if docs.is_empty() {
        return Ok(WebVttSub::default());
    }
    let mut sub = WebVttSub::default();
    for doc in docs {
        extract_document(&doc, &mut sub)?;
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

fn split_ttml_documents(xml: &str) -> Vec<String> {
    let matches: Vec<String> = tt_root_regex()
        .find_iter(xml)
        .map(|m| m.as_str().to_string())
        .collect();
    if matches.is_empty() {
        if xml.contains("<tt") {
            vec![xml.to_string()]
        } else {
            Vec::new()
        }
    } else {
        matches
    }
}

fn extract_document(xml: &str, sub: &mut WebVttSub) -> Result<()> {
    let mut images: HashMap<String, String> = HashMap::new();
    for caps in image_regex().captures_iter(xml) {
        images.insert(caps[1].trim().to_string(), caps[2].trim().to_string());
    }

    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(false);
    let mut buf = Vec::new();
    let mut state: Option<ParagraphState> = None;
    let mut finished: Vec<ParagraphCue> = Vec::new();
    let mut timing_context = TtmlTimingContext::default();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = local_name_bytes(e.name().as_ref());
                let attrs = collect_attrs(&e);
                if name == "tt" {
                    timing_context = TtmlTimingContext::from_attrs(&attrs);
                } else if name == "p" {
                    state = Some(ParagraphState::new(&attrs, &images, &timing_context));
                } else if let Some(p) = state.as_mut() {
                    if name == "span" {
                        if p.child_depth == 0 {
                            p.flush_line();
                        }
                        if is_italic(&attrs) {
                            p.line.push_str("<i>");
                            p.italic_depth += 1;
                        } else {
                            p.italic_depth += 0;
                        }
                        p.span_stack.push(is_italic(&attrs));
                    } else if name == "br" {
                        p.flush_line();
                    }
                    p.child_depth += 1;
                }
            }
            Ok(Event::Empty(e)) => {
                let name = local_name_bytes(e.name().as_ref());
                let attrs = collect_attrs(&e);
                if name == "tt" {
                    timing_context = TtmlTimingContext::from_attrs(&attrs);
                }
                if let Some(p) = state.as_mut() {
                    if name == "br" {
                        p.flush_line();
                    } else if name == "span" {
                        if p.child_depth == 0 {
                            p.flush_line();
                        }
                        if !p.line.is_empty() && p.child_depth == 0 {
                            p.flush_line();
                        }
                    }
                    let _ = attrs;
                } else if name == "p" {
                    let p = ParagraphState::new(&attrs, &images, &timing_context);
                    finished.push(p.finish());
                }
            }
            Ok(Event::Text(e)) => {
                if let Some(p) = state.as_mut() {
                    let text = e
                        .unescape()
                        .map(|v| v.into_owned())
                        .unwrap_or_else(|_| String::from_utf8_lossy(e.as_ref()).into_owned());
                    p.line.push_str(&text);
                }
            }
            Ok(Event::CData(e)) => {
                if let Some(p) = state.as_mut() {
                    p.line.push_str(&String::from_utf8_lossy(e.as_ref()));
                }
            }
            Ok(Event::End(e)) => {
                let name = local_name_bytes(e.name().as_ref());
                if name == "p" {
                    if let Some(p) = state.take() {
                        finished.push(p.finish());
                    }
                } else if let Some(p) = state.as_mut() {
                    if name == "span" {
                        if p.span_stack.pop().unwrap_or(false) {
                            p.line.push_str("</i>");
                            p.italic_depth = p.italic_depth.saturating_sub(1);
                        }
                        p.child_depth = p.child_depth.saturating_sub(1);
                        if p.child_depth == 0 {
                            p.flush_line();
                        }
                    } else {
                        p.child_depth = p.child_depth.saturating_sub(1);
                    }
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(anyhow!("TTML XML 解析错误: {}", e)),
            _ => {}
        }
        buf.clear();
    }

    for paragraph in finished {
        if let Some(error) = paragraph.timing_error {
            return Err(anyhow!(error));
        }
        let Some(start) = paragraph.start else {
            continue;
        };
        let end = match paragraph.end {
            Some(v) => v,
            None => match paragraph.dur {
                Some(v) => start + v,
                None => continue,
            },
        };
        if end <= start {
            continue;
        }
        let mut payload = paragraph.payload;
        if let Some(bg) = paragraph.background_image {
            let id = bg.trim_start_matches('#');
            if let Some(data) = images.get(id) {
                payload = format!("Base64::{}", data);
            }
        }
        if payload.trim().is_empty() {
            continue;
        }

        // 同一段被拆分时延长上一条；重复内容跳过
        if let Some(last) = sub.cues.last_mut() {
            if (last.end - start).abs() < 1e-3
                && last.payload == payload
                && last.settings == paragraph.region
            {
                last.end = end;
                continue;
            }
        }
        if sub.cues.iter().any(|cue| {
            (cue.start - start).abs() < 1e-3
                && (cue.end - end).abs() < 1e-3
                && cue.payload == payload
        }) {
            continue;
        }
        if let Some(existing) = sub
            .cues
            .iter_mut()
            .find(|cue| (cue.start - start).abs() < 1e-3 && (cue.end - end).abs() < 1e-3)
        {
            existing.payload.push('\n');
            existing.payload.push_str(&payload);
            continue;
        }
        sub.cues
            .push(SubCue::new(start, end, payload, paragraph.region));
    }

    Ok(())
}

struct ParagraphState {
    start: Option<f64>,
    end: Option<f64>,
    dur: Option<f64>,
    region: String,
    background_image: Option<String>,
    line: String,
    lines: Vec<String>,
    child_depth: usize,
    span_stack: Vec<bool>,
    italic_depth: usize,
    timing_error: Option<String>,
}

impl ParagraphState {
    fn new(
        attrs: &HashMap<String, String>,
        images: &HashMap<String, String>,
        timing_context: &TtmlTimingContext,
    ) -> Self {
        let mut timing_error = None;
        let mut parse_attr = |key: &str| -> Option<f64> {
            let raw = attrs.get(key)?;
            match parse_ttml_time_with_context(raw, timing_context) {
                Ok(v) => Some(v),
                Err(e) => {
                    if timing_error.is_none() {
                        timing_error = Some(format!("TTML {} 时间解析失败 '{}': {}", key, raw, e));
                    }
                    None
                }
            }
        };
        let begin = parse_attr("begin");
        let end = parse_attr("end");
        let dur = parse_attr("dur");
        let region = attrs.get("region").cloned().unwrap_or_default();
        let mut background_image = attrs.get("backgroundImage").cloned();
        if let Some(bg) = &background_image {
            let id = bg.trim_start_matches('#');
            if !images.contains_key(id) {
                background_image = None;
            }
        }
        Self {
            start: begin,
            end,
            dur,
            region,
            background_image,
            line: String::new(),
            lines: Vec::new(),
            child_depth: 0,
            span_stack: Vec::new(),
            italic_depth: 0,
            timing_error,
        }
    }

    fn flush_line(&mut self) {
        let trimmed = self.line.trim();
        if !trimmed.is_empty() {
            self.lines.push(trimmed.to_string());
        }
        self.line.clear();
    }

    fn finish(mut self) -> ParagraphCue {
        self.flush_line();
        ParagraphCue {
            start: self.start,
            end: self.end,
            dur: self.dur,
            region: self.region,
            background_image: self.background_image,
            payload: self.lines.join("\n"),
            timing_error: self.timing_error,
        }
    }
}

struct ParagraphCue {
    start: Option<f64>,
    end: Option<f64>,
    dur: Option<f64>,
    region: String,
    background_image: Option<String>,
    payload: String,
    timing_error: Option<String>,
}

fn local_name_bytes(name: &[u8]) -> String {
    let s = String::from_utf8_lossy(name);
    s.rsplit(':').next().unwrap_or(&s).to_string()
}

fn collect_attrs(e: &quick_xml::events::BytesStart<'_>) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for attr in e.attributes().flatten() {
        let key = String::from_utf8_lossy(attr.key.as_ref()).to_string();
        let local = key.rsplit(':').next().unwrap_or(&key).to_string();
        let value = attr
            .unescape_value()
            .map(|v| v.into_owned())
            .unwrap_or_else(|_| String::from_utf8_lossy(&attr.value).into_owned());
        map.insert(local, value);
    }
    map
}

fn is_italic(attrs: &HashMap<String, String>) -> bool {
    let style = attrs.get("fontStyle").map(|s| s.to_ascii_lowercase());
    matches!(style.as_deref(), Some("italic") | Some("oblique"))
        || attrs
            .get("style")
            .map(|s| s.to_ascii_lowercase().contains("italic") || s.contains("oblique"))
            .unwrap_or(false)
}

/// 解析 TTML 时间表达式（使用默认时间参数）
#[allow(dead_code)]
pub fn parse_ttml_time(input: &str) -> Result<f64> {
    parse_ttml_time_with_context(input, &TtmlTimingContext::default())
}

/// 解析 TTML 时间表达式，支持 clock time（含 HH:MM:SS:FF[.SS] 帧时间）
/// 以及 offset time 的 h/m/s/ms/f/t 单位
pub fn parse_ttml_time_with_context(input: &str, context: &TtmlTimingContext) -> Result<f64> {
    let input = input.trim();
    if input.is_empty() {
        return Err(anyhow!("空 TTML 时间"));
    }
    if input.contains(':') {
        let parts: Vec<&str> = input.split(':').collect();
        if parts.len() == 4 {
            let hours = parse_time_number(parts[0], input)?;
            let minutes = parse_time_number(parts[1], input)?;
            let secs = parse_time_number(parts[2], input)?;
            let frame_field = parts[3].trim();
            let (frame_part, sub_part) = match frame_field.split_once('.') {
                Some((f, s)) => (f, Some(s)),
                None => (frame_field, None),
            };
            let frames = frame_part
                .parse::<f64>()
                .map_err(|_| anyhow!("无效 TTML 帧时间: {}", input))?;
            if !frames.is_finite() || frames < 0.0 {
                return Err(anyhow!("无效 TTML 帧时间: {}", input));
            }
            let subframes = match sub_part {
                Some(s) => {
                    let value = s
                        .parse::<f64>()
                        .map_err(|_| anyhow!("无效 TTML 子帧时间: {}", input))?;
                    if !value.is_finite() || value < 0.0 {
                        return Err(anyhow!("无效 TTML 子帧时间: {}", input));
                    }
                    value
                }
                None => 0.0,
            };
            let frame_rate = context.effective_frame_rate();
            let total_frames = frames + subframes / context.sub_frame_rate;
            return Ok(hours * 3600.0 + minutes * 60.0 + secs + total_frames / frame_rate);
        }
        if !(2..=3).contains(&parts.len()) {
            return Err(anyhow!("无效 TTML 时间: {}", input));
        }
        let mut seconds = 0.0f64;
        for part in parts {
            let value = parse_time_number(part, input)?;
            seconds = seconds * 60.0 + value;
        }
        return Ok(seconds);
    }
    let lower = input.to_ascii_lowercase();
    let (number, multiplier) = if let Some(v) = lower.strip_suffix("ms") {
        (v, 0.001)
    } else if let Some(v) = lower.strip_suffix('s') {
        (v, 1.0)
    } else if let Some(v) = lower.strip_suffix('m') {
        (v, 60.0)
    } else if let Some(v) = lower.strip_suffix('h') {
        (v, 3600.0)
    } else if let Some(v) = lower.strip_suffix('f') {
        (v, 1.0 / context.effective_frame_rate())
    } else if let Some(v) = lower.strip_suffix('t') {
        (v, 1.0 / context.effective_tick_rate())
    } else {
        (lower.as_str(), 1.0)
    };
    let value = parse_time_number(number, input)?;
    Ok(value * multiplier)
}

fn parse_time_number(value: &str, original: &str) -> Result<f64> {
    let parsed = value
        .trim()
        .parse::<f64>()
        .map_err(|_| anyhow!("无效 TTML 时间: {}", original))?;
    if !parsed.is_finite() || parsed < 0.0 {
        return Err(anyhow!("无效 TTML 时间: {}", original));
    }
    Ok(parsed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_plain_ttml_with_span_br_and_italic() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<tt xmlns="http://www.w3.org/ns/ttml" xmlns:tts="http://www.w3.org/ns/ttml#styling">
  <body><div>
    <p begin="00:00:01.000" end="00:00:03.000"><span tts:fontStyle="italic">Hello</span><br/><span>World</span></p>
    <p begin="4.5s" dur="1.5s">Second</p>
  </div></body>
</tt>"#;
        let sub = extract_from_ttml(xml, 0).unwrap();
        assert_eq!(sub.cues.len(), 2, "{:?}", sub.cues);
        assert_eq!(sub.cues[0].payload, "<i>Hello</i>\nWorld");
        assert!((sub.cues[0].start - 1.0).abs() < 1e-6);
        assert!((sub.cues[0].end - 3.0).abs() < 1e-6);
        assert_eq!(sub.cues[1].payload, "Second");
        assert!((sub.cues[1].start - 4.5).abs() < 1e-6);
        assert!((sub.cues[1].end - 6.0).abs() < 1e-6);
    }

    #[test]
    fn parse_concat_ttml_documents_and_extend_split_paragraph() {
        let xml = r#"<tt xmlns="http://www.w3.org/ns/ttml"><body><div>
<p begin="00:00:01.000" end="00:00:02.000">Hello</p>
<p begin="00:00:02.000" end="00:00:03.000">Hello</p>
</div></body></tt>
<tt xmlns="http://www.w3.org/ns/ttml"><body><div>
<p begin="00:00:04.000" end="00:00:05.000">Second</p>
</div></body></tt>"#;
        let sub = extract_from_ttml(xml, 0).unwrap();
        assert_eq!(sub.cues.len(), 2, "{:?}", sub.cues);
        assert!((sub.cues[0].end - 3.0).abs() < 1e-6);
        assert_eq!(sub.cues[1].payload, "Second");
    }

    #[test]
    fn parse_ttml_time_expressions() {
        assert!((parse_ttml_time("00:01:02.500").unwrap() - 62.5).abs() < 1e-6);
        assert!((parse_ttml_time("1000ms").unwrap() - 1.0).abs() < 1e-6);
        assert!((parse_ttml_time("2m").unwrap() - 120.0).abs() < 1e-6);
    }

    #[test]
    fn parse_ttml_image_background_as_base64_cue() {
        let xml = r##"<tt xmlns="http://www.w3.org/ns/ttml" xmlns:smpte="http://www.smpte-ra.org/schemas/2052-1/2010/smpte-tt">
<metadata><smpte:image xml:id="img1">QUJD</smpte:image></metadata>
<body><div><p begin="00:00:01.000" end="00:00:02.000" smpte:backgroundImage="#img1"></p></div></body></tt>"##;
        let sub = extract_from_ttml(xml, 0).unwrap();
        assert_eq!(sub.cues.len(), 1);
        assert_eq!(sub.cues[0].payload, "Base64::QUJD");
    }

    #[test]
    fn parse_ttml_frame_rate_time_expression() {
        let xml = r#"<tt xmlns="http://www.w3.org/ns/ttml"
    xmlns:ttp="http://www.w3.org/ns/ttml#parameter"
    ttp:frameRate="25">
  <body><div>
    <p begin="00:00:01:05" end="00:00:01:15">Frame clock</p>
    <p begin="30f" end="40f">Frame offset</p>
  </div></body>
</tt>"#;
        let sub = extract_from_ttml(xml, 0).unwrap();
        // 两条时间完全相同的字幕按 TTML 提取规则合并为同一条多行字幕
        assert_eq!(sub.cues.len(), 1, "{:?}", sub.cues);
        assert!((sub.cues[0].start - 1.2).abs() < 1e-6, "{:?}", sub.cues);
        assert!((sub.cues[0].end - 1.6).abs() < 1e-6, "{:?}", sub.cues);
        assert_eq!(sub.cues[0].payload, "Frame clock\nFrame offset");

        let context = TtmlTimingContext {
            frame_rate: 25.0,
            ..Default::default()
        };
        assert!(
            (parse_ttml_time_with_context("00:00:01:05", &context).unwrap() - 1.2).abs() < 1e-6
        );
        assert!(
            (parse_ttml_time_with_context("00:00:01:15", &context).unwrap() - 1.6).abs() < 1e-6
        );
        assert!((parse_ttml_time_with_context("30f", &context).unwrap() - 1.2).abs() < 1e-6);
        assert!((parse_ttml_time_with_context("40f", &context).unwrap() - 1.6).abs() < 1e-6);
    }

    #[test]
    fn parse_ttml_frame_and_tick_units() {
        let xml = r#"<tt xmlns="http://www.w3.org/ns/ttml"
    xmlns:ttp="http://www.w3.org/ns/ttml#parameter"
    ttp:frameRate="30" ttp:frameRateMultiplier="1000 1001"
    ttp:subFrameRate="2" ttp:tickRate="10000000">
  <body><div>
    <p begin="12000000t" end="16000000t">Tick cue</p>
    <p begin="00:00:01:05.1" end="00:00:01:15">Subframe cue</p>
    <p begin="30f" end="60f">NTSC frame cue</p>
  </div></body>
</tt>"#;
        let sub = extract_from_ttml(xml, 0).unwrap();
        assert_eq!(sub.cues.len(), 3, "{:?}", sub.cues);
        assert!((sub.cues[0].start - 1.2).abs() < 1e-6, "{:?}", sub.cues);
        assert!((sub.cues[0].end - 1.6).abs() < 1e-6, "{:?}", sub.cues);
        let effective = 30.0 * 1000.0 / 1001.0;
        let expected_start = 1.0 + (5.0 + 0.5) / effective;
        let expected_end = 1.0 + 15.0 / effective;
        assert!(
            (sub.cues[1].start - expected_start).abs() < 1e-6,
            "{:?}",
            sub.cues
        );
        assert!(
            (sub.cues[1].end - expected_end).abs() < 1e-6,
            "{:?}",
            sub.cues
        );
        assert!(
            (sub.cues[2].start - 30.0 / effective).abs() < 1e-6,
            "{:?}",
            sub.cues
        );
        assert!(
            (sub.cues[2].end - 60.0 / effective).abs() < 1e-6,
            "{:?}",
            sub.cues
        );
    }

    #[test]
    fn invalid_ttml_time_is_reported_instead_of_silently_dropped() {
        let xml = r#"<tt xmlns="http://www.w3.org/ns/ttml"><body><div>
<p begin="not-a-time" end="00:00:02.000">Hello</p>
</div></body></tt>"#;
        let err = extract_from_ttml(xml, 0).unwrap_err();
        assert!(err.to_string().contains("TTML"), "{}", err);
    }
}
