use crate::entity::{MediaPart, MediaSegment, Playlist, StreamSpec};
use crate::enums::{MediaType, RoleType};
use crate::parser::manifest_detector::merge_base_url;
use anyhow::{anyhow, Result};
use async_trait::async_trait;
use quick_xml::events::{BytesStart, Event};
use quick_xml::Reader;
use std::collections::HashSet;
use tracing::debug;

/// DASH提取器
#[derive(Default)]
pub struct DashExtractor;

impl DashExtractor {
    pub fn new() -> Self {
        Self
    }

    /// 检测是否是DASH内容
    pub fn is_dash(content: &str) -> bool {
        let trimmed = content.trim_start_matches('\u{feff}').trim_start();
        let lower = trimmed.to_lowercase();
        lower.contains("<mpd")
    }

    /// 解析MPD
    async fn parse_mpd(&self, content: &str, base_url: &str) -> Result<Vec<StreamSpec>> {
        let content = content.trim_start_matches('\u{feff}');
        let mut reader = Reader::from_str(content);
        let mut state = MpdParser::new(base_url);
        let mut buf = Vec::new();

        loop {
            match reader.read_event_into(&mut buf) {
                Ok(Event::Start(e)) => {
                    let name = local_name(e.name().as_ref()).to_string();
                    state.handle_start(&e, &name, false)?;
                }
                Ok(Event::Empty(e)) => {
                    let name = local_name(e.name().as_ref()).to_string();
                    state.handle_start(&e, &name, true)?;
                }
                Ok(Event::End(e)) => {
                    let name = local_name(e.name().as_ref()).to_string();
                    state.handle_end(&name)?;
                }
                Ok(Event::Text(e)) => {
                    if let Some(base_text) = state.base_text.as_mut() {
                        if let Ok(text) = e.unescape() {
                            base_text.push_str(&text);
                        }
                    }
                }
                Ok(Event::CData(e)) => {
                    if let Some(base_text) = state.base_text.as_mut() {
                        let text = String::from_utf8_lossy(e.as_ref());
                        base_text.push_str(&text);
                    }
                }
                Ok(Event::Eof) => break,
                Err(e) => return Err(anyhow!("XML解析错误: {}", e)),
                _ => {}
            }
            buf.clear();
        }

        state.finish()
    }
}

fn local_name(raw: &[u8]) -> &str {
    let s = std::str::from_utf8(raw).unwrap_or("");
    s.rsplit(':').next().unwrap_or(s)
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
        .find(|(k, _)| k == name || k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.clone())
}

fn get_attr_i64(attrs: &[(String, String)], name: &str) -> Option<i64> {
    get_attr(attrs, name).and_then(|v| v.trim().parse().ok())
}

fn get_attr_u64(attrs: &[(String, String)], name: &str) -> Option<u64> {
    get_attr(attrs, name).and_then(|v| v.trim().parse().ok())
}

/// 解析 ISO-8601 时长，如 PT1H2M3.5S / P1DT2H
fn parse_iso_duration(s: &str) -> Option<f64> {
    let s = s.trim();
    if !s.starts_with('P') {
        return None;
    }
    let mut total = 0.0;
    let mut num = String::new();
    let mut in_time = false;
    for ch in s[1..].chars() {
        match ch {
            'T' => {
                in_time = true;
            }
            '0'..='9' | '.' => num.push(ch),
            unit => {
                if num.is_empty() {
                    continue;
                }
                let value: f64 = num.parse().ok()?;
                let multiplier = match (in_time, unit) {
                    (false, 'D') => 86400.0,
                    (false, 'W') => 7.0 * 86400.0,
                    (true, 'H') => 3600.0,
                    (true, 'M') => 60.0,
                    (true, 'S') => 1.0,
                    _ => return None,
                };
                total += value * multiplier;
                num.clear();
            }
        }
    }
    if !num.is_empty() {
        return None;
    }
    Some(total)
}

/// 解析 frameRate（支持 30000/1001 这种分数）
fn parse_frame_rate(s: &str) -> Option<f64> {
    let s = s.trim();
    if let Some((a, b)) = s.split_once('/') {
        let a: f64 = a.trim().parse().ok()?;
        let b: f64 = b.trim().parse().ok()?;
        if b != 0.0 && a.is_finite() && b.is_finite() {
            return Some(a / b);
        }
        None
    } else {
        s.parse::<f64>().ok().filter(|v| v.is_finite())
    }
}

/// 解析 start-end 字节范围
fn parse_range(s: &str) -> Option<(u64, u64)> {
    let (start, end) = s.trim().split_once('-')?;
    let start: u64 = start.trim().parse().ok()?;
    let end: u64 = end.trim().parse().ok()?;
    if end < start {
        return None;
    }
    Some((start, end - start + 1))
}

/// 解析角色类型
fn parse_role_type(s: &str) -> Option<RoleType> {
    match s.to_lowercase().as_str() {
        "main" => Some(RoleType::Main),
        "alternate" => Some(RoleType::Alternate),
        "supplementary" => Some(RoleType::Supplementary),
        "commentary" => Some(RoleType::Commentary),
        "dub" => Some(RoleType::Dub),
        "emergency" => Some(RoleType::Emergency),
        "caption" => Some(RoleType::Caption),
        "subtitle" | "forced_subtitle" => Some(RoleType::Subtitle),
        "sign" => Some(RoleType::Sign),
        "description" => Some(RoleType::Description),
        _ => None,
    }
}

fn normalize_kid(kid: &str) -> Option<String> {
    let cleaned: String = kid
        .chars()
        .filter(|c| *c != '-' && !c.is_whitespace())
        .collect::<String>()
        .to_ascii_lowercase();
    if cleaned.len() == 32 && cleaned.chars().all(|c| c.is_ascii_hexdigit()) {
        Some(cleaned)
    } else {
        None
    }
}

#[derive(Debug, Clone)]
struct TimelineEntry {
    t: Option<i64>,
    d: i64,
    r: i64,
}

#[derive(Debug, Clone, Default)]
struct SegmentTemplate {
    media: Option<String>,
    initialization: Option<String>,
    timescale: Option<u64>,
    duration: Option<u64>,
    start_number: Option<u64>,
    presentation_time_offset: Option<i64>,
    timeline: Option<Vec<TimelineEntry>>,
}

impl SegmentTemplate {
    fn from_attrs(attrs: &[(String, String)]) -> Self {
        Self {
            media: get_attr(attrs, "media"),
            initialization: get_attr(attrs, "initialization"),
            timescale: get_attr_u64(attrs, "timescale"),
            duration: get_attr_u64(attrs, "duration"),
            start_number: get_attr_u64(attrs, "startNumber"),
            presentation_time_offset: get_attr_i64(attrs, "presentationTimeOffset"),
            timeline: None,
        }
    }

    /// 合并父子层级的 SegmentTemplate，子级属性覆盖父级
    fn merge(&self, child: &Self) -> Self {
        Self {
            media: child.media.clone().or_else(|| self.media.clone()),
            initialization: child
                .initialization
                .clone()
                .or_else(|| self.initialization.clone()),
            timescale: child.timescale.or(self.timescale),
            duration: child.duration.or(self.duration),
            start_number: child.start_number.or(self.start_number),
            presentation_time_offset: child
                .presentation_time_offset
                .or(self.presentation_time_offset),
            timeline: child.timeline.clone().or_else(|| self.timeline.clone()),
        }
    }
}

#[derive(Debug, Clone, Default)]
struct SegmentUrlEntry {
    media: Option<String>,
    media_range: Option<(u64, u64)>,
}

#[derive(Debug, Clone, Default)]
struct SegmentListState {
    duration: Option<u64>,
    timescale: Option<u64>,
    start_number: Option<u64>,
    init_source: Option<String>,
    init_range: Option<(u64, u64)>,
    urls: Vec<SegmentUrlEntry>,
}

impl SegmentListState {
    fn from_attrs(attrs: &[(String, String)]) -> Self {
        Self {
            duration: get_attr_u64(attrs, "duration"),
            timescale: get_attr_u64(attrs, "timescale"),
            start_number: get_attr_u64(attrs, "startNumber"),
            init_source: None,
            init_range: None,
            urls: Vec::new(),
        }
    }

    fn merge(&self, child: &Self) -> Self {
        Self {
            duration: child.duration.or(self.duration),
            timescale: child.timescale.or(self.timescale),
            start_number: child.start_number.or(self.start_number),
            init_source: child
                .init_source
                .clone()
                .or_else(|| self.init_source.clone()),
            init_range: child.init_range.or(self.init_range),
            urls: if !child.urls.is_empty() {
                child.urls.clone()
            } else {
                self.urls.clone()
            },
        }
    }
}

#[derive(Debug, Clone, Default)]
struct SegmentBaseState {
    index_range: Option<(u64, u64)>,
    init_source: Option<String>,
    init_range: Option<(u64, u64)>,
}

impl SegmentBaseState {
    fn from_attrs(attrs: &[(String, String)]) -> Self {
        Self {
            index_range: get_attr(attrs, "indexRange").and_then(|r| parse_range(&r)),
            init_source: None,
            init_range: None,
        }
    }

    fn merge(&self, child: &Self) -> Self {
        Self {
            index_range: child.index_range.or(self.index_range),
            init_source: child
                .init_source
                .clone()
                .or_else(|| self.init_source.clone()),
            init_range: child.init_range.or(self.init_range),
        }
    }
}

struct PeriodInfo {
    id: Option<String>,
    start: Option<f64>,
    duration: Option<f64>,
}

struct PendingRep {
    stream: StreamSpec,
    base_url: String,
    template: Option<SegmentTemplate>,
    segment_list: Option<SegmentListState>,
    segment_base: Option<SegmentBaseState>,
    kid: Option<String>,
    index_range: Option<(u64, u64)>,
    period_idx: usize,
}

struct MpdParser<'a> {
    base_url: &'a str,
    mpd_type: String,
    media_duration: Option<f64>,
    minimum_update_period: Option<f64>,
    base_stack: Vec<String>,
    base_text: Option<String>,

    in_representation: bool,
    open_template: Option<SegmentTemplate>,
    open_segment_list: Option<SegmentListState>,
    open_segment_base: Option<SegmentBaseState>,

    adapt_proto: Option<StreamSpec>,
    adapt_template: Option<SegmentTemplate>,
    adapt_list: Option<SegmentListState>,
    adapt_base: Option<SegmentBaseState>,
    adapt_kid: Option<String>,

    current_stream: Option<StreamSpec>,
    rep_template: Option<SegmentTemplate>,
    rep_list: Option<SegmentListState>,
    rep_base: Option<SegmentBaseState>,
    rep_kid: Option<String>,
    rep_index_range: Option<(u64, u64)>,

    current_period: usize,
    periods: Vec<PeriodInfo>,
    pending: Vec<PendingRep>,
}

impl<'a> MpdParser<'a> {
    fn new(base_url: &'a str) -> Self {
        Self {
            base_url,
            mpd_type: "static".to_string(),
            media_duration: None,
            minimum_update_period: None,
            base_stack: vec![base_url.to_string()],
            base_text: None,
            in_representation: false,
            open_template: None,
            open_segment_list: None,
            open_segment_base: None,
            adapt_proto: None,
            adapt_template: None,
            adapt_list: None,
            adapt_base: None,
            adapt_kid: None,
            current_stream: None,
            rep_template: None,
            rep_list: None,
            rep_base: None,
            rep_kid: None,
            rep_index_range: None,
            current_period: 0,
            periods: Vec::new(),
            pending: Vec::new(),
        }
    }

    fn handle_start(&mut self, e: &BytesStart<'_>, name: &str, is_empty: bool) -> Result<()> {
        let attrs = attr_map(e);
        match name {
            "MPD" => {
                if let Some(t) = get_attr(&attrs, "type") {
                    self.mpd_type = t.to_ascii_lowercase();
                }
                self.media_duration = get_attr(&attrs, "mediaPresentationDuration")
                    .and_then(|v| parse_iso_duration(&v));
                self.minimum_update_period =
                    get_attr(&attrs, "minimumUpdatePeriod").and_then(|v| parse_iso_duration(&v));
            }
            "Period" => {
                let id = get_attr(&attrs, "id");
                let start = get_attr(&attrs, "start").and_then(|v| parse_iso_duration(&v));
                let duration = get_attr(&attrs, "duration").and_then(|v| parse_iso_duration(&v));
                self.current_period = self.periods.len();
                self.periods.push(PeriodInfo {
                    id,
                    start,
                    duration,
                });
                self.push_base();
                // 重置 AdaptationSet 级状态
                self.reset_adaptation();
                if is_empty {
                    self.handle_end("Period")?;
                }
            }
            "AdaptationSet" => {
                self.reset_adaptation();
                let mut proto = StreamSpec::new(self.base_url);
                if let Some(pid) = self
                    .periods
                    .get(self.current_period)
                    .and_then(|p| p.id.clone())
                {
                    proto.period_id = Some(pid);
                }

                let content_type = get_attr(&attrs, "contentType");
                let mime = get_attr(&attrs, "mimeType");
                proto.media_type = content_type
                    .as_deref()
                    .and_then(media_type_from_content_type);
                if proto.media_type.is_none() {
                    proto.media_type = mime.as_deref().and_then(media_type_from_mime);
                }
                proto.language = get_attr(&attrs, "lang");
                proto.codecs = get_attr(&attrs, "codecs");
                proto.group_id = get_attr(&attrs, "group");
                proto.role = get_attr(&attrs, "role").and_then(|r| parse_role_type(&r));
                proto.frame_rate = get_attr(&attrs, "frameRate").and_then(|v| parse_frame_rate(&v));
                proto.channels = get_attr(&attrs, "audioSamplingRate");
                if let (Some(w), Some(h)) = (get_attr(&attrs, "width"), get_attr(&attrs, "height"))
                {
                    proto.resolution = Some(format!("{}x{}", w, h));
                }
                self.adapt_proto = Some(proto);
                self.push_base();
                if is_empty {
                    self.handle_end("AdaptationSet")?;
                }
            }
            "Representation" => {
                let mut stream = self
                    .adapt_proto
                    .clone()
                    .unwrap_or_else(|| StreamSpec::new(self.base_url));
                if let Some(id) = get_attr(&attrs, "id") {
                    stream.name = Some(id);
                }
                if let Some(bw) = get_attr_u64(&attrs, "bandwidth") {
                    stream.bandwidth = Some(bw.min(u32::MAX as u64) as u32);
                }
                let width = get_attr(&attrs, "width");
                let height = get_attr(&attrs, "height");
                if let (Some(w), Some(h)) = (width, height) {
                    stream.resolution = Some(format!("{}x{}", w, h));
                }
                if let Some(fr) = get_attr(&attrs, "frameRate") {
                    stream.frame_rate = parse_frame_rate(&fr);
                }
                if let Some(codecs) = get_attr(&attrs, "codecs") {
                    stream.codecs = Some(codecs);
                }
                if let Some(ch) = get_attr(&attrs, "audioSamplingRate") {
                    stream.channels = Some(ch);
                }
                if let Some(mime) = get_attr(&attrs, "mimeType") {
                    if stream.media_type.is_none() {
                        stream.media_type = media_type_from_mime(&mime);
                    }
                }
                if let Some(role) = get_attr(&attrs, "role") {
                    stream.role = parse_role_type(&role);
                }
                self.rep_index_range = get_attr(&attrs, "indexRange").and_then(|r| parse_range(&r));
                self.current_stream = Some(stream);
                self.rep_template = None;
                self.rep_list = None;
                self.rep_base = None;
                self.rep_kid = None;
                self.in_representation = true;
                self.push_base();
                if is_empty {
                    self.handle_end("Representation")?;
                }
            }
            "BaseURL" => {
                if !is_empty {
                    self.base_text = Some(String::new());
                }
            }
            "SegmentTemplate" => {
                let template = SegmentTemplate::from_attrs(&attrs);
                if is_empty {
                    self.merge_template(template);
                } else {
                    self.open_template = Some(template);
                }
            }
            "S" => {
                if let Some(ref mut tpl) = self.open_template {
                    let d = get_attr_i64(&attrs, "d").unwrap_or(0);
                    if d > 0 {
                        let entry = TimelineEntry {
                            t: get_attr_i64(&attrs, "t"),
                            d,
                            r: get_attr_i64(&attrs, "r").unwrap_or(0),
                        };
                        tpl.timeline.get_or_insert_with(Vec::new).push(entry);
                    }
                }
            }
            "SegmentList" => {
                let list = SegmentListState::from_attrs(&attrs);
                if is_empty {
                    self.merge_segment_list(list);
                } else {
                    self.open_segment_list = Some(list);
                }
            }
            "SegmentURL" => {
                if let Some(ref mut list) = self.open_segment_list {
                    list.urls.push(SegmentUrlEntry {
                        media: get_attr(&attrs, "media"),
                        media_range: get_attr(&attrs, "mediaRange").and_then(|r| parse_range(&r)),
                    });
                }
            }
            "Initialization" => {
                let source = get_attr(&attrs, "sourceURL");
                let range = get_attr(&attrs, "range").and_then(|r| parse_range(&r));
                if let Some(ref mut list) = self.open_segment_list {
                    list.init_source = source;
                    list.init_range = range;
                } else if let Some(ref mut base) = self.open_segment_base {
                    base.init_source = source;
                    base.init_range = range;
                }
            }
            "SegmentBase" => {
                let base = SegmentBaseState::from_attrs(&attrs);
                if is_empty {
                    self.merge_segment_base(base);
                } else {
                    self.open_segment_base = Some(base);
                }
            }
            "Role" => {
                if let Some(value) = get_attr(&attrs, "value") {
                    if let Some(role) = parse_role_type(&value) {
                        if self.in_representation {
                            if let Some(ref mut stream) = self.current_stream {
                                stream.role = Some(role);
                            }
                        } else if let Some(ref mut proto) = self.adapt_proto {
                            proto.role = Some(role);
                        }
                    }
                }
            }
            "ContentProtection" => {
                let kid = get_attr(&attrs, "default_KID").and_then(|k| normalize_kid(&k));
                if let Some(kid) = kid {
                    if self.in_representation {
                        self.rep_kid = Some(kid);
                    } else {
                        self.adapt_kid = Some(kid);
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn handle_end(&mut self, name: &str) -> Result<()> {
        match name {
            "BaseURL" => {
                if let Some(text) = self.base_text.take() {
                    let text = text.trim();
                    if !text.is_empty() {
                        let parent = self.base_stack.last().cloned().unwrap_or_default();
                        let resolved = merge_base_url(&parent, text);
                        if let Some(last) = self.base_stack.last_mut() {
                            *last = resolved;
                        }
                    }
                }
            }
            "SegmentTemplate" => {
                if let Some(t) = self.open_template.take() {
                    self.merge_template(t);
                }
            }
            "SegmentList" => {
                if let Some(l) = self.open_segment_list.take() {
                    self.merge_segment_list(l);
                }
            }
            "SegmentBase" => {
                if let Some(b) = self.open_segment_base.take() {
                    self.merge_segment_base(b);
                }
            }
            "Representation" => {
                if self.in_representation {
                    let mut stream = self
                        .current_stream
                        .take()
                        .unwrap_or_else(|| StreamSpec::new(self.base_url));
                    let template = match (self.rep_template.take(), self.adapt_template.clone()) {
                        (Some(rep), Some(adapt)) => Some(adapt.merge(&rep)),
                        (Some(rep), None) => Some(rep),
                        (None, Some(adapt)) => Some(adapt),
                        (None, None) => None,
                    };
                    let list = self.rep_list.take().or_else(|| self.adapt_list.clone());
                    let base = self.rep_base.take().or_else(|| self.adapt_base.clone());
                    let kid = self.rep_kid.take().or_else(|| self.adapt_kid.clone());
                    let rep_base = self
                        .base_stack
                        .last()
                        .cloned()
                        .unwrap_or_else(|| self.base_url.to_string());
                    stream.url = rep_base.clone();
                    self.pending.push(PendingRep {
                        stream,
                        base_url: rep_base,
                        template,
                        segment_list: list,
                        segment_base: base,
                        kid,
                        index_range: self.rep_index_range.take(),
                        period_idx: self.current_period,
                    });
                    self.in_representation = false;
                    self.pop_base();
                }
            }
            "AdaptationSet" => {
                self.reset_adaptation();
                self.pop_base();
            }
            "Period" => {
                self.pop_base();
            }
            _ => {}
        }
        Ok(())
    }

    fn push_base(&mut self) {
        let current = self
            .base_stack
            .last()
            .cloned()
            .unwrap_or_else(|| self.base_url.to_string());
        self.base_stack.push(current);
    }

    fn pop_base(&mut self) {
        if self.base_stack.len() > 1 {
            self.base_stack.pop();
        }
    }

    fn reset_adaptation(&mut self) {
        self.adapt_proto = None;
        self.adapt_template = None;
        self.adapt_list = None;
        self.adapt_base = None;
        self.adapt_kid = None;
        self.open_template = None;
        self.open_segment_list = None;
        self.open_segment_base = None;
    }

    fn merge_template(&mut self, template: SegmentTemplate) {
        if self.in_representation {
            self.rep_template = Some(match self.rep_template.take() {
                Some(existing) => existing.merge(&template),
                None => template,
            });
        } else {
            self.adapt_template = Some(match self.adapt_template.take() {
                Some(existing) => existing.merge(&template),
                None => template,
            });
        }
    }

    fn merge_segment_list(&mut self, list: SegmentListState) {
        if self.in_representation {
            self.rep_list = Some(match self.rep_list.take() {
                Some(existing) => existing.merge(&list),
                None => list,
            });
        } else {
            self.adapt_list = Some(match self.adapt_list.take() {
                Some(existing) => existing.merge(&list),
                None => list,
            });
        }
    }

    fn merge_segment_base(&mut self, base: SegmentBaseState) {
        if self.in_representation {
            self.rep_base = Some(match self.rep_base.take() {
                Some(existing) => existing.merge(&base),
                None => base,
            });
        } else {
            self.adapt_base = Some(match self.adapt_base.take() {
                Some(existing) => existing.merge(&base),
                None => base,
            });
        }
    }

    fn finish(mut self) -> Result<Vec<StreamSpec>> {
        // 补全 Period 时长：显式 duration > 下一 Period start 差值 > MPD 总时长
        for i in 0..self.periods.len() {
            if self.periods[i].duration.is_none() {
                if let Some(next_start) = self.periods.get(i + 1).and_then(|p| p.start) {
                    let start = self.periods[i].start.unwrap_or(0.0);
                    self.periods[i].duration = Some((next_start - start).max(0.0));
                } else if let Some(mpd_dur) = self.media_duration {
                    let start = self.periods[i].start.unwrap_or(0.0);
                    self.periods[i].duration = Some((mpd_dur - start).max(0.0));
                }
            }
        }

        let is_live = self.mpd_type == "dynamic";
        let mut streams = Vec::new();
        // 计算每个 Period 在完整演示时间轴上的起点，供字幕解析相对时间戳
        let mut period_offsets: Vec<f64> = Vec::with_capacity(self.periods.len());
        let mut period_cursor = 0.0f64;
        for period in &self.periods {
            let start = period.start.unwrap_or(period_cursor);
            let duration = period.duration.unwrap_or(0.0);
            period_offsets.push(start);
            period_cursor = start + duration;
        }
        let pending_reps = std::mem::take(&mut self.pending);

        for pending in pending_reps {
            let period_duration = self
                .periods
                .get(pending.period_idx)
                .and_then(|p| p.duration);
            let mut playlist = Playlist::new(self.base_url);
            playlist.is_live = is_live;
            if is_live {
                if let Some(mup) = self.minimum_update_period {
                    playlist.refresh_interval_ms = (mup * 1000.0).max(1000.0);
                }
            }

            if let Some(template) = &pending.template {
                self.build_from_template(&pending, template, period_duration, &mut playlist);
            } else if let Some(list) = &pending.segment_list {
                self.build_from_segment_list(&pending, list, &mut playlist);
            } else if pending.segment_base.is_some() || pending.index_range.is_some() {
                self.build_from_segment_base(&pending, &mut playlist);
            } else if !pending.base_url.ends_with('/') && !is_live {
                // 没有分片描述时直接使用 BaseURL 作为单一媒体文件；
                // 独立字幕文件必须继承 Period 时长，才能推进多 Period 字幕时间轴
                let seg = MediaSegment::new(0, pending.base_url.clone())
                    .with_duration(period_duration.unwrap_or(0.0));
                playlist.add_media_part(MediaPart::new().with_segments(vec![seg]));
            }

            // 去重（相同 URL + 字节范围只保留第一次出现）
            dedupe_playlist(&mut playlist);

            // 写入 Period 边界元数据，供多 Period 轨道合并与混流匹配使用
            let period_start = self.periods.get(pending.period_idx).and_then(|p| p.start);
            let period_source_start = period_start
                .or_else(|| period_offsets.get(pending.period_idx).copied())
                .unwrap_or(0.0);
            for part in &mut playlist.media_parts {
                part.period_index = Some(pending.period_idx);
                part.period_start = period_start;
                part.period_duration = period_duration;
                // 所有媒体类型都在过滤前记录原始演示时间轴位置（含 Period 起始偏移），
                // 供广告过滤/范围裁剪后的字幕与音频时间映射使用
                let mut local_elapsed = 0.0f64;
                for segment in &mut part.media_segments {
                    if segment.source_time.is_none() {
                        segment.source_time = Some(period_source_start + local_elapsed);
                    }
                    local_elapsed += segment.duration;
                }
            }

            // 将 DASH 的全局初始化段规范化到每个 MediaPart，下载/合并阶段统一以 part.media_init 为准
            if let Some(init) = playlist.media_init.clone() {
                for part in &mut playlist.media_parts {
                    if part.media_init.is_none() {
                        part.media_init = Some(init.clone());
                    }
                }
            }

            // 写入 KID 元数据
            if let Some(ref kid) = pending.kid {
                if let Some(ref mut init) = playlist.media_init {
                    init.encrypt_info.kid = Some(kid.clone());
                }
                for part in &mut playlist.media_parts {
                    if let Some(init) = part.media_init.as_mut() {
                        init.encrypt_info.kid = Some(kid.clone());
                    }
                    for seg in &mut part.media_segments {
                        seg.encrypt_info.kid = Some(kid.clone());
                    }
                }
            }

            let mut stream = pending.stream;
            // Period ID 以实际解析到的 Period 为准
            if stream.period_id.is_none() {
                stream.period_id = self
                    .periods
                    .get(pending.period_idx)
                    .and_then(|p| p.id.clone());
            }
            stream.extension = playlist
                .all_segments()
                .first()
                .and_then(|s| infer_extension(&s.url))
                .or_else(|| {
                    playlist
                        .media_init
                        .as_ref()
                        .and_then(|s| infer_extension(&s.url))
                })
                .or_else(|| Some("mp4".to_string()));
            if stream.media_type.is_none() {
                stream.media_type = Some(MediaType::Video);
            }
            stream.period_index = Some(pending.period_idx);
            stream.playlist = Some(playlist);
            streams.push(stream);
        }

        Ok(streams)
    }

    fn build_from_template(
        &self,
        pending: &PendingRep,
        template: &SegmentTemplate,
        period_duration: Option<f64>,
        playlist: &mut Playlist,
    ) {
        let timescale = template.timescale.unwrap_or(1).max(1) as f64;
        let start_number = template.start_number.unwrap_or(1);
        let pto = template.presentation_time_offset.unwrap_or(0);
        let rep_id = pending.stream.name.clone();
        let bandwidth = pending.stream.bandwidth;

        if let Some(ref init_tpl) = template.initialization {
            let expanded = expand_template(init_tpl, rep_id.as_deref(), bandwidth, None, None);
            let url = merge_base_url(&pending.base_url, &expanded);
            playlist.set_init_segment(MediaSegment::new(0, url));
        }

        let media_tpl = match &template.media {
            Some(m) => m.clone(),
            None => return,
        };

        let mut segments = Vec::new();
        let mut index = 0usize;

        if let Some(timeline) = &template.timeline {
            let mut current_time: i64 = 0;
            let mut number = start_number;
            for (i, s) in timeline.iter().enumerate() {
                if let Some(t) = s.t {
                    current_time = t;
                }
                if s.d <= 0 {
                    continue;
                }
                let mut repeat = s.r;
                if repeat < 0 {
                    let end_time =
                        timeline
                            .get(i + 1)
                            .and_then(|next| next.t)
                            .unwrap_or_else(|| {
                                period_duration
                                    .map(|d| pto + (d * timescale).round() as i64)
                                    .unwrap_or(current_time)
                            });
                    let count = ((end_time - current_time) as f64 / s.d as f64).ceil() as i64;
                    repeat = (count - 1).max(0);
                }
                for _ in 0..=repeat {
                    let time = current_time;
                    let expanded = expand_template(
                        &media_tpl,
                        rep_id.as_deref(),
                        bandwidth,
                        Some(number),
                        Some(time),
                    );
                    let url = merge_base_url(&pending.base_url, &expanded);
                    let mut seg =
                        MediaSegment::new(index, url).with_duration(s.d as f64 / timescale);
                    if media_tpl.contains("$Time") {
                        seg.name_from_var = Some(time.to_string());
                    }
                    segments.push(seg);
                    index += 1;
                    number += 1;
                    current_time += s.d;
                }
            }
        } else if let (Some(duration), Some(period_dur)) = (template.duration, period_duration) {
            if duration > 0 && period_dur > 0.0 {
                let seg_duration = duration as f64 / timescale;
                let total = (period_dur * timescale / duration as f64).ceil() as u64;
                for i in 0..total {
                    let number = start_number + i;
                    let expanded = expand_template(
                        &media_tpl,
                        rep_id.as_deref(),
                        bandwidth,
                        Some(number),
                        None,
                    );
                    let url = merge_base_url(&pending.base_url, &expanded);
                    let mut seg = MediaSegment::new(i as usize, url).with_duration(seg_duration);
                    seg.name_from_var = Some(number.to_string());
                    segments.push(seg);
                }
            }
        }

        if !segments.is_empty() {
            playlist.add_media_part(MediaPart::new().with_segments(segments));
        }
    }

    fn build_from_segment_list(
        &self,
        pending: &PendingRep,
        list: &SegmentListState,
        playlist: &mut Playlist,
    ) {
        let timescale = list.timescale.unwrap_or(1).max(1) as f64;
        let duration = list.duration.map(|d| d as f64 / timescale).unwrap_or(0.0);

        let init_url = list
            .init_source
            .as_ref()
            .map(|s| merge_base_url(&pending.base_url, s))
            .or_else(|| list.init_range.map(|_| pending.base_url.clone()));
        if let Some(url) = init_url {
            let mut init = MediaSegment::new(0, url);
            if let Some((start, len)) = list.init_range {
                init = init.with_range(start, len);
            }
            playlist.set_init_segment(init);
        }

        let mut segments = Vec::new();
        for (idx, entry) in list.urls.iter().enumerate() {
            let target = entry
                .media
                .as_deref()
                .map(|m| merge_base_url(&pending.base_url, m))
                .unwrap_or_else(|| pending.base_url.clone());
            let mut seg = MediaSegment::new(idx, target).with_duration(duration);
            if let Some((start, len)) = entry.media_range {
                seg = seg.with_range(start, len);
            }
            segments.push(seg);
        }
        if !segments.is_empty() {
            playlist.add_media_part(MediaPart::new().with_segments(segments));
        }
    }

    fn build_from_segment_base(&self, pending: &PendingRep, playlist: &mut Playlist) {
        let base = pending.segment_base.clone().unwrap_or_default();
        // SegmentBase 通常直接下载完整媒体文件，初始化数据已包含在同一个文件中。
        // 只有 initialization sourceURL 指向不同资源时才需要单独拼接初始化段。
        let init_url = base
            .init_source
            .as_ref()
            .map(|s| merge_base_url(&pending.base_url, s))
            .filter(|url| url != &pending.base_url);
        if let Some(url) = init_url {
            let mut init = MediaSegment::new(0, url);
            if let Some((start, len)) = base.init_range {
                init = init.with_range(start, len);
            }
            playlist.set_init_segment(init);
        } else if let Some((start, len)) = base.init_range {
            debug!(
                "SegmentBase 初始化范围 {}..{} 位于同一媒体文件内，下载完整文件时跳过单独初始化段",
                start,
                start + len
            );
        }
        let segment = MediaSegment::new(0, pending.base_url.clone());
        playlist.add_media_part(MediaPart::new().with_segments(vec![segment]));
    }
}

fn media_type_from_content_type(s: &str) -> Option<MediaType> {
    match s.trim().to_ascii_lowercase().as_str() {
        "audio" => Some(MediaType::Audio),
        "video" => Some(MediaType::Video),
        "text" | "subtitle" | "subtitles" => Some(MediaType::Subtitles),
        _ => None,
    }
}

fn media_type_from_mime(s: &str) -> Option<MediaType> {
    let lower = s.to_ascii_lowercase();
    if lower.starts_with("video/") {
        Some(MediaType::Video)
    } else if lower.starts_with("audio/") {
        Some(MediaType::Audio)
    } else if lower.starts_with("text/")
        || lower == "application/ttml+xml"
        || lower.contains("stpp")
        || lower.contains("vtt")
    {
        Some(MediaType::Subtitles)
    } else {
        None
    }
}

fn infer_extension(url: &str) -> Option<String> {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    let filename = path.rsplit('/').next().unwrap_or(path);
    let ext = filename.rsplit_once('.')?.1.to_ascii_lowercase();
    if ext.is_empty() || ext.len() > 5 || !ext.chars().all(|c| c.is_ascii_alphanumeric()) {
        return None;
    }
    Some(match ext.as_str() {
        "m4s" | "mp4" | "m4v" | "m4a" => "mp4".to_string(),
        other => other.to_string(),
    })
}

fn dedupe_playlist(playlist: &mut Playlist) {
    let mut seen = HashSet::new();
    for part in &mut playlist.media_parts {
        part.media_segments.retain(|seg| {
            let key = format!(
                "{}|{}|{}",
                seg.url,
                seg.start_range
                    .as_ref()
                    .map(|v| v.to_string())
                    .unwrap_or_default(),
                seg.expect_length
                    .as_ref()
                    .map(|v| v.to_string())
                    .unwrap_or_default()
            );
            seen.insert(key)
        });
    }
    playlist
        .media_parts
        .retain(|p| !p.media_segments.is_empty());
}

/// 按 DASH 模板规则替换 $RepresentationID$ / $Bandwidth$ / $Number$ / $Time$ / $$
fn expand_template(
    template: &str,
    rep_id: Option<&str>,
    bandwidth: Option<u32>,
    number: Option<u64>,
    time: Option<i64>,
) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;

    while let Some(start) = rest.find('$') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        if let Some(stripped) = after.strip_prefix('$') {
            out.push('$');
            rest = stripped;
            continue;
        }
        if let Some(end) = after.find('$') {
            let token = &after[..end];
            let (name, fmt) = match token.find('%') {
                Some(pos) => (&token[..pos], Some(&token[pos..])),
                None => (token, None),
            };
            let value = match name {
                "RepresentationID" => rep_id.map(|s| s.to_string()),
                "Bandwidth" => bandwidth.map(|b| b.to_string()),
                "Number" => number.map(|n| n.to_string()),
                "Time" => time.map(|t| t.to_string()),
                _ => None,
            };
            if let Some(value) = value {
                out.push_str(&format_template_value(&value, fmt));
            } else {
                // 无法替换的变量保持原样，避免生成错误 URL
                out.push('$');
                out.push_str(token);
                out.push('$');
            }
            rest = &after[end + 1..];
        } else {
            out.push_str(&rest[start..]);
            rest = "";
        }
    }
    out.push_str(rest);
    out
}

fn format_template_value(value: &str, fmt: Option<&str>) -> String {
    let fmt = match fmt {
        Some(f) => f,
        None => return value.to_string(),
    };
    // 支持 %0Nd / %Nd / %d
    if !fmt.starts_with('%') || !fmt.ends_with('d') {
        return value.to_string();
    }
    let spec = &fmt[1..fmt.len() - 1];
    let digits: String = spec.chars().filter(|c| c.is_ascii_digit()).collect();
    if let Ok(width) = digits.parse::<usize>() {
        if width > 0 {
            // 数值宽度：符号保留，前面补零
            if let Some(stripped) = value.strip_prefix('-') {
                return format!("-{:0>width$}", stripped, width = width.saturating_sub(1));
            }
            return format!("{:0>width$}", value, width = width);
        }
    }
    value.to_string()
}

#[async_trait]
impl super::Extractor for DashExtractor {
    async fn extract(&self, content: &str, base_url: &str) -> Result<Vec<StreamSpec>> {
        self.parse_mpd(content, base_url).await
    }

    fn can_parse(&self, content: &str) -> bool {
        Self::is_dash(content)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::Extractor;

    fn parse(content: &str) -> Vec<StreamSpec> {
        let extractor = DashExtractor::new();
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(extractor.extract(content, "https://example.com/path/manifest.mpd"))
            .unwrap()
    }

    #[test]
    fn test_detect_without_xml_declaration() {
        assert!(DashExtractor::is_dash("<MPD type=\"static\"></MPD>"));
        assert!(DashExtractor::is_dash(
            "<?xml version=\"1.0\"?>\n<MPD></MPD>"
        ));
        assert!(!DashExtractor::is_dash("#EXTM3U"));
    }

    #[test]
    fn test_duration_template_default_start_number_and_format() {
        let mpd = r#"
        <MPD type="static" mediaPresentationDuration="PT12S">
          <Period duration="PT12S">
            <AdaptationSet mimeType="video/mp4">
              <SegmentTemplate timescale="1" duration="5" initialization="$RepresentationID$-init.mp4" media="$RepresentationID$-$Number%03d$.m4s"/>
              <Representation id="v1" bandwidth="1000000" width="1920" height="1080" frameRate="30000/1001" codecs="avc1.640028"/>
            </AdaptationSet>
          </Period>
        </MPD>
        "#;
        let streams = parse(mpd);
        assert_eq!(streams.len(), 1);
        let stream = &streams[0];
        assert_eq!(stream.name.as_deref(), Some("v1"));
        assert_eq!(stream.resolution.as_deref(), Some("1920x1080"));
        assert!((stream.frame_rate.unwrap() - 29.97002997).abs() < 0.001);
        assert_eq!(stream.media_type, Some(MediaType::Video));
        assert_eq!(stream.extension.as_deref(), Some("mp4"));

        let playlist = stream.playlist.as_ref().unwrap();
        let init = playlist.media_init.as_ref().unwrap();
        assert_eq!(init.url, "https://example.com/path/v1-init.mp4");
        let segs = playlist.all_segments();
        assert_eq!(segs.len(), 3); // ceil(12 / 5) = 3
        assert_eq!(segs[0].url, "https://example.com/path/v1-001.m4s");
        assert_eq!(segs[0].duration, 5.0);
        assert_eq!(segs[2].url, "https://example.com/path/v1-003.m4s");
    }

    #[test]
    fn test_segment_timeline_repeat_and_time_variable() {
        let mpd = r#"
        <MPD type="static" mediaPresentationDuration="PT20S">
          <Period>
            <AdaptationSet mimeType="video/mp4">
              <Representation id="v" bandwidth="500000">
                <SegmentTemplate timescale="1000" initialization="init.mp4" media="seg-$Time$.m4s" startNumber="10">
                  <SegmentTimeline>
                    <S t="0" d="4000" r="2"/>
                    <S d="2000" r="1"/>
                  </SegmentTimeline>
                </SegmentTemplate>
              </Representation>
            </AdaptationSet>
          </Period>
        </MPD>
        "#;
        let streams = parse(mpd);
        let playlist = streams[0].playlist.as_ref().unwrap();
        let segs = playlist.all_segments();
        assert_eq!(segs.len(), 5);
        assert_eq!(segs[0].url, "https://example.com/path/seg-0.m4s");
        assert_eq!(segs[1].url, "https://example.com/path/seg-4000.m4s");
        assert_eq!(segs[2].url, "https://example.com/path/seg-8000.m4s");
        assert_eq!(segs[3].url, "https://example.com/path/seg-12000.m4s");
        assert_eq!(segs[4].url, "https://example.com/path/seg-14000.m4s");
        assert_eq!(segs[0].duration, 4.0);
        assert_eq!(segs[3].duration, 2.0);
    }

    #[test]
    fn test_nested_base_url_and_representation_template_override() {
        let mpd = r#"
        <MPD type="static" mediaPresentationDuration="PT4S">
          <BaseURL>media/</BaseURL>
          <Period>
            <BaseURL>video/</BaseURL>
            <AdaptationSet mimeType="video/mp4">
              <SegmentTemplate timescale="1" duration="2" media="adapt-$Number$.m4s" startNumber="1"/>
              <Representation id="v" bandwidth="1000">
                <BaseURL>1080/</BaseURL>
                <SegmentTemplate media="rep-$Number$.m4s"/>
              </Representation>
            </AdaptationSet>
          </Period>
        </MPD>
        "#;
        let streams = parse(mpd);
        let playlist = streams[0].playlist.as_ref().unwrap();
        let segs = playlist.all_segments();
        assert_eq!(segs.len(), 2);
        assert_eq!(
            segs[0].url,
            "https://example.com/path/media/video/1080/rep-1.m4s"
        );
        assert_eq!(
            segs[1].url,
            "https://example.com/path/media/video/1080/rep-2.m4s"
        );
    }

    #[test]
    fn test_segment_list_init_range_and_dedupe() {
        let mpd = r#"
        <MPD type="static" mediaPresentationDuration="PT6S">
          <Period duration="PT6S">
            <AdaptationSet mimeType="audio/mp4" lang="eng">
              <Representation id="a" bandwidth="128000">
                <SegmentList timescale="1" duration="2">
                  <Initialization sourceURL="audio-init.mp4" range="0-99"/>
                  <SegmentURL media="a1.m4s"/>
                  <SegmentURL media="a2.m4s"/>
                  <SegmentURL media="a1.m4s"/>
                </SegmentList>
              </Representation>
            </AdaptationSet>
          </Period>
        </MPD>
        "#;
        let streams = parse(mpd);
        let stream = &streams[0];
        assert_eq!(stream.media_type, Some(MediaType::Audio));
        assert_eq!(stream.language.as_deref(), Some("eng"));
        let playlist = stream.playlist.as_ref().unwrap();
        let init = playlist.media_init.as_ref().unwrap();
        assert_eq!(init.url, "https://example.com/path/audio-init.mp4");
        assert_eq!(init.start_range, Some(0));
        assert_eq!(init.expect_length, Some(100));
        let segs = playlist.all_segments();
        assert_eq!(segs.len(), 2);
        assert_eq!(segs[0].url, "https://example.com/path/a1.m4s");
        assert_eq!(segs[1].url, "https://example.com/path/a2.m4s");
        assert_eq!(segs[0].duration, 2.0);
    }

    #[test]
    fn test_multi_period_and_role_language_and_kid() {
        let mpd = r#"
        <MPD xmlns:cenc="urn:mpeg:cenc:2013" type="static" mediaPresentationDuration="PT8S">
          <Period id="p0" start="PT0S">
            <AdaptationSet mimeType="video/mp4">
              <ContentProtection cenc:default_KID="11111111-1111-1111-1111-111111111111"/>
              <Role value="main"/>
              <Representation id="v" bandwidth="1000">
                <SegmentTemplate duration="2" initialization="p0-init.mp4" media="p0-$Number$.m4s"/>
              </Representation>
            </AdaptationSet>
          </Period>
          <Period id="p1" start="PT4S">
            <AdaptationSet mimeType="video/mp4">
              <ContentProtection cenc:default_KID="22222222-2222-2222-2222-222222222222"/>
              <Representation id="v" bandwidth="1000">
                <SegmentTemplate duration="2" initialization="p1-init.mp4" media="p1-$Number$.m4s"/>
              </Representation>
            </AdaptationSet>
          </Period>
        </MPD>
        "#;
        let streams = parse(mpd);
        assert_eq!(streams.len(), 2);
        assert_eq!(streams[0].period_id.as_deref(), Some("p0"));
        assert_eq!(streams[1].period_id.as_deref(), Some("p1"));
        assert_eq!(streams[0].role, Some(RoleType::Main));
        for stream in &streams {
            let playlist = stream.playlist.as_ref().unwrap();
            assert_eq!(playlist.all_segments().len(), 2);
            assert_eq!(playlist.total_duration(), 4.0);
        }
        assert_eq!(
            streams[0]
                .playlist
                .as_ref()
                .unwrap()
                .media_init
                .as_ref()
                .unwrap()
                .encrypt_info
                .kid
                .as_deref(),
            Some("11111111111111111111111111111111")
        );
        assert_eq!(
            streams[1].playlist.as_ref().unwrap().all_segments()[0]
                .encrypt_info
                .kid
                .as_deref(),
            Some("22222222222222222222222222222222")
        );
    }

    #[test]
    fn test_expand_template_escape_and_unknown() {
        assert_eq!(
            expand_template("a-$$-$Number%04d$-x", None, None, Some(7), None),
            "a-$-0007-x"
        );
        assert_eq!(
            expand_template("a-$Unknown$", None, None, None, None),
            "a-$Unknown$"
        );
    }
}
