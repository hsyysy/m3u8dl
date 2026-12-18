use super::{SubCue, WebVttSub};
use anyhow::{anyhow, Result};

struct Mp4Box<'a> {
    kind: [u8; 4],
    payload: &'a [u8],
}

fn read_u32(data: &[u8], offset: usize) -> Result<u32> {
    let bytes = data
        .get(offset..offset + 4)
        .ok_or_else(|| anyhow!("MP4 box 数据截断"))?;
    Ok(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

fn read_u64(data: &[u8], offset: usize) -> Result<u64> {
    let bytes = data
        .get(offset..offset + 8)
        .ok_or_else(|| anyhow!("MP4 box 数据截断"))?;
    Ok(u64::from_be_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ]))
}

fn parse_boxes(data: &[u8]) -> Result<Vec<Mp4Box<'_>>> {
    let mut boxes = Vec::new();
    let mut offset = 0usize;
    while offset + 8 <= data.len() {
        let size32 = read_u32(data, offset)? as usize;
        if size32 == 1 {
            let size64 = read_u64(data, offset + 8)? as usize;
            if size64 < 16 || offset + size64 > data.len() {
                return Err(anyhow!("MP4 box 大小非法"));
            }
            boxes.push(Mp4Box {
                kind: [
                    data[offset + 4],
                    data[offset + 5],
                    data[offset + 6],
                    data[offset + 7],
                ],
                payload: &data[offset + 16..offset + size64],
            });
            offset += size64;
        } else {
            let size = if size32 == 0 {
                data.len() - offset
            } else {
                size32
            };
            if size < 8 || offset + size > data.len() {
                return Err(anyhow!("MP4 box 大小非法"));
            }
            boxes.push(Mp4Box {
                kind: [
                    data[offset + 4],
                    data[offset + 5],
                    data[offset + 6],
                    data[offset + 7],
                ],
                payload: &data[offset + 8..offset + size],
            });
            offset += size;
        }
    }
    Ok(boxes)
}

fn find_box<'a>(data: &'a [u8], name: &[u8; 4]) -> Result<Option<Mp4Box<'a>>> {
    Ok(parse_boxes(data)?.into_iter().find(|b| &b.kind == name))
}

/// 检查初始化段是否为 wvtt 字幕并返回 mdhd timescale
pub fn check_wvtt_init(data: &[u8]) -> Result<Option<u32>> {
    let Some(moov) = find_box(data, b"moov")? else {
        return Ok(None);
    };
    let mut timescale = None;
    for trak in parse_boxes(moov.payload)? {
        if &trak.kind != b"trak" {
            continue;
        }
        let Some(mdia) = find_box(trak.payload, b"mdia")? else {
            continue;
        };
        if let Some(mdhd) = find_box(mdia.payload, b"mdhd")? {
            if let Some(ts) = parse_mdhd_timescale(mdhd.payload)? {
                timescale = Some(ts);
            }
        }
        let Some(minf) = find_box(mdia.payload, b"minf")? else {
            continue;
        };
        let Some(stbl) = find_box(minf.payload, b"stbl")? else {
            continue;
        };
        let Some(stsd) = find_box(stbl.payload, b"stsd")? else {
            continue;
        };
        if stsd_payload_has_entry(stsd.payload, b"wvtt")? {
            return Ok(timescale);
        }
    }
    Ok(None)
}

/// 检查初始化段是否为 stpp (TTML) 字幕
pub fn check_stpp_init(data: &[u8]) -> Result<bool> {
    let Some(moov) = find_box(data, b"moov")? else {
        return Ok(false);
    };
    for trak in parse_boxes(moov.payload)? {
        if &trak.kind != b"trak" {
            continue;
        }
        let Some(mdia) = find_box(trak.payload, b"mdia")? else {
            continue;
        };
        let Some(minf) = find_box(mdia.payload, b"minf")? else {
            continue;
        };
        let Some(stbl) = find_box(minf.payload, b"stbl")? else {
            continue;
        };
        let Some(stsd) = find_box(stbl.payload, b"stsd")? else {
            continue;
        };
        if stsd_payload_has_entry(stsd.payload, b"stpp")? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn parse_mdhd_timescale(payload: &[u8]) -> Result<Option<u32>> {
    let version = *payload.first().ok_or_else(|| anyhow!("mdhd box 为空"))?;
    let offset = match version {
        0 => 12,
        1 => 20,
        _ => return Ok(None),
    };
    if payload.len() < offset + 4 {
        return Ok(None);
    }
    let ts = read_u32(payload, offset)?;
    Ok(if ts == 0 { None } else { Some(ts) })
}

fn stsd_payload_has_entry(payload: &[u8], target: &[u8; 4]) -> Result<bool> {
    if payload.len() < 8 {
        return Ok(false);
    }
    let entries = &payload[8..];
    for entry in parse_boxes(entries)? {
        if &entry.kind == target {
            return Ok(true);
        }
    }
    Ok(false)
}

/// 读取首个片段 moof/traf/tfdt 的起始时间（秒）
#[allow(dead_code)]
pub fn read_tfdt_start_time(data: &[u8], timescale: u32) -> Result<Option<f64>> {
    if timescale == 0 {
        return Ok(None);
    }
    let Some(moof) = find_box(data, b"moof")? else {
        return Ok(None);
    };
    for traf in parse_boxes(moof.payload)? {
        if &traf.kind != b"traf" {
            continue;
        }
        for child in parse_boxes(traf.payload)? {
            if &child.kind == b"tfdt" {
                let version = *child
                    .payload
                    .first()
                    .ok_or_else(|| anyhow!("tfdt box 为空"))?;
                let value = match version {
                    0 => read_u32(child.payload, 4)? as u64,
                    1 => read_u64(child.payload, 4)?,
                    _ => return Err(anyhow!("不支持的 tfdt version: {}", version)),
                };
                return Ok(Some(value as f64 / timescale as f64));
            }
        }
    }
    Ok(None)
}

/// 从 fMP4 wvtt 片段提取字幕 cue，追加到 cues 中并合并被拆分的同一条字幕
pub fn extract_wvtt_segment(data: &[u8], timescale: u32, cues: &mut Vec<SubCue>) -> Result<()> {
    if timescale == 0 {
        return Err(anyhow!("wvtt 字幕缺少 timescale"));
    }
    let boxes = parse_boxes(data)?;
    let Some(moof) = boxes.iter().find(|b| &b.kind == b"moof") else {
        return Ok(());
    };
    let Some(mdat) = boxes.iter().find(|b| &b.kind == b"mdat") else {
        return Err(anyhow!("wvtt 片段缺少 mdat"));
    };

    let mut base_time: Option<u64> = None;
    let mut default_duration: u64 = 0;
    let mut default_size: u32 = 0;
    let mut samples: Vec<(u64, u32, i64)> = Vec::new();

    for traf in parse_boxes(moof.payload)? {
        if &traf.kind != b"traf" {
            continue;
        }
        for child in parse_boxes(traf.payload)? {
            match &child.kind {
                b"tfdt" => {
                    let version = *child
                        .payload
                        .first()
                        .ok_or_else(|| anyhow!("tfdt box 为空"))?;
                    let value = match version {
                        0 => read_u32(child.payload, 4)? as u64,
                        1 => read_u64(child.payload, 4)?,
                        _ => return Err(anyhow!("不支持的 tfdt version: {}", version)),
                    };
                    base_time = Some(value);
                }
                b"tfhd" => {
                    if child.payload.len() < 8 {
                        return Err(anyhow!("tfhd box 数据截断"));
                    }
                    let flags = u32::from_be_bytes([
                        0,
                        child.payload[1],
                        child.payload[2],
                        child.payload[3],
                    ]);
                    // fullbox 4 字节之后固定为 track_ID(4 字节)
                    let mut cursor = 8usize;
                    if flags & 0x000001 != 0 {
                        cursor += 8;
                    }
                    if flags & 0x000002 != 0 {
                        cursor += 4;
                    }
                    if flags & 0x000008 != 0 && cursor + 4 <= child.payload.len() {
                        default_duration = read_u32(child.payload, cursor)? as u64;
                        cursor += 4;
                    }
                    if flags & 0x000010 != 0 && cursor + 4 <= child.payload.len() {
                        default_size = read_u32(child.payload, cursor)?;
                    }
                }
                b"trun" => {
                    if child.payload.len() < 8 {
                        return Err(anyhow!("trun box 数据截断"));
                    }
                    let version = child.payload[0];
                    let flags = u32::from_be_bytes([
                        0,
                        child.payload[1],
                        child.payload[2],
                        child.payload[3],
                    ]);
                    let sample_count = read_u32(child.payload, 4)? as usize;
                    let mut cursor = 8usize;
                    if flags & 0x1 != 0 {
                        cursor += 4;
                    }
                    if flags & 0x4 != 0 {
                        cursor += 4;
                    }
                    for _ in 0..sample_count {
                        let mut duration = default_duration;
                        let mut size = default_size;
                        let mut cto: i64 = 0;
                        if flags & 0x100 != 0 {
                            duration = read_u32(child.payload, cursor)? as u64;
                            cursor += 4;
                        }
                        if flags & 0x200 != 0 {
                            size = read_u32(child.payload, cursor)?;
                            cursor += 4;
                        }
                        if flags & 0x400 != 0 {
                            cursor += 4;
                        }
                        if flags & 0x800 != 0 {
                            let raw = read_u32(child.payload, cursor)?;
                            cto = if version == 1 {
                                raw as i32 as i64
                            } else {
                                raw as i64
                            };
                            cursor += 4;
                        }
                        samples.push((duration, size, cto));
                    }
                }
                _ => {}
            }
        }
    }

    if samples.is_empty() {
        return Ok(());
    }
    let base = base_time.unwrap_or(0);
    let mut current_time = base;
    let mut data_offset = 0usize;
    for (duration, size, cto) in samples {
        let sample_size = if size == 0 {
            mdat.payload.len().saturating_sub(data_offset)
        } else {
            size as usize
        };
        if data_offset + sample_size > mdat.payload.len() {
            return Err(anyhow!("wvtt 样本长度超出 mdat"));
        }
        let sample_data = &mdat.payload[data_offset..data_offset + sample_size];
        data_offset += sample_size;
        if duration == 0 {
            return Err(anyhow!("wvtt 样本时长未知"));
        }
        let start = if cto != 0 {
            base as i64 + cto
        } else {
            current_time as i64
        };
        let end = start + duration as i64;
        current_time = end as u64;
        if start < 0 {
            continue;
        }
        if let Some(cue) = parse_vttc(
            sample_data,
            start as f64 / timescale as f64,
            end as f64 / timescale as f64,
        )? {
            merge_or_push_cue(cues, cue);
        }
    }
    Ok(())
}

fn parse_vttc(data: &[u8], start: f64, end: f64) -> Result<Option<SubCue>> {
    let mut payload = String::new();
    let mut settings = String::new();
    for b in parse_boxes(data)? {
        match &b.kind {
            b"vttc" => {
                for child in parse_boxes(b.payload)? {
                    match &child.kind {
                        b"payl" => {
                            payload = String::from_utf8_lossy(child.payload).into_owned();
                        }
                        b"sttg" => {
                            settings = String::from_utf8_lossy(child.payload).into_owned();
                        }
                        _ => {}
                    }
                }
            }
            b"payl" => {
                payload = String::from_utf8_lossy(b.payload).into_owned();
            }
            b"sttg" => {
                settings = String::from_utf8_lossy(b.payload).into_owned();
            }
            _ => {}
        }
    }
    if payload.is_empty() {
        Ok(None)
    } else {
        Ok(Some(SubCue::new(start, end, payload, settings)))
    }
}

fn merge_or_push_cue(cues: &mut Vec<SubCue>, cue: SubCue) {
    if let Some(last) = cues.last_mut() {
        if (last.end - cue.start).abs() < 1e-6
            && last.payload == cue.payload
            && last.settings == cue.settings
        {
            last.end = cue.end;
            return;
        }
    }
    cues.push(cue);
}

/// 从 fMP4 stpp 片段的 mdat 中提取 TTML 文档文本
pub fn extract_ttml_from_mp4(data: &[u8]) -> Result<Vec<String>> {
    let mut documents = Vec::new();
    for b in parse_boxes(data)? {
        if &b.kind == b"mdat" {
            let text = String::from_utf8_lossy(b.payload);
            let trimmed = text.trim_matches('\0').trim();
            if !trimmed.is_empty() {
                documents.push(trimmed.to_string());
            }
        }
    }
    Ok(documents)
}

/// 将多个 wvtt 片段提取为 WebVttSub
#[allow(dead_code)]
pub fn extract_wvtt_segments<'a>(
    segments: impl IntoIterator<Item = &'a [u8]>,
    timescale: u32,
) -> Result<WebVttSub> {
    let mut sub = WebVttSub::default();
    for data in segments {
        extract_wvtt_segment(data, timescale, &mut sub.cues)?;
    }
    Ok(sub)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_box(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(payload.len() + 8);
        out.extend_from_slice(&((payload.len() + 8) as u32).to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(payload);
        out
    }

    fn full_box(kind: &[u8; 4], version: u8, flags: u32, body: &[u8]) -> Vec<u8> {
        let mut payload = vec![version];
        payload.extend_from_slice(&flags.to_be_bytes()[1..]);
        payload.extend_from_slice(body);
        make_box(kind, &payload)
    }

    fn sample_entry(kind: &[u8; 4]) -> Vec<u8> {
        let mut payload = vec![0u8; 78];
        payload.extend_from_slice(kind);
        make_box(kind, &payload)
    }

    fn vtt_init(timescale: u32) -> Vec<u8> {
        let mut mdhd_body = Vec::new();
        mdhd_body.extend_from_slice(&0u32.to_be_bytes());
        mdhd_body.extend_from_slice(&0u32.to_be_bytes());
        mdhd_body.extend_from_slice(&timescale.to_be_bytes());
        mdhd_body.extend_from_slice(&1000u32.to_be_bytes());
        let mdhd = full_box(b"mdhd", 0, 0, &mdhd_body);
        let stsd_body = {
            let mut p = Vec::new();
            p.extend_from_slice(&1u32.to_be_bytes());
            p.extend_from_slice(&sample_entry(b"wvtt"));
            p
        };
        let stsd = full_box(b"stsd", 0, 0, &stsd_body);
        let stbl = make_box(b"stbl", &stsd);
        let minf = make_box(b"minf", &stbl);
        let mdia = make_box(b"mdia", &[mdhd, minf].concat());
        let trak = make_box(b"trak", &mdia);
        make_box(b"moov", &trak)
    }

    fn vttc_cue(payload: &str, settings: &str) -> Vec<u8> {
        let payl = make_box(b"payl", payload.as_bytes());
        let sttg = if settings.is_empty() {
            Vec::new()
        } else {
            make_box(b"sttg", settings.as_bytes())
        };
        make_box(b"vttc", &[payl, sttg].concat())
    }

    fn make_wvtt_segment(base_time: u32, duration: u32, sample: &[u8]) -> Vec<u8> {
        let tfdt = full_box(b"tfdt", 0, 0, &base_time.to_be_bytes());
        // tfhd flags: default-sample-duration present
        let mut tfhd_body = Vec::new();
        tfhd_body.extend_from_slice(&1u32.to_be_bytes()); // track id
        tfhd_body.extend_from_slice(&duration.to_be_bytes());
        let tfhd = full_box(b"tfhd", 0, 0x8, &tfhd_body);
        // trun flags: sample-size present
        let mut trun_body = Vec::new();
        trun_body.extend_from_slice(&1u32.to_be_bytes()); // sample count
        trun_body.extend_from_slice(&(sample.len() as u32).to_be_bytes());
        let trun = full_box(b"trun", 0, 0x200, &trun_body);
        let traf = make_box(b"traf", &[tfdt, tfhd, trun].concat());
        let moof = make_box(b"moof", &traf);
        let mdat = make_box(b"mdat", sample);
        [moof, mdat].concat()
    }

    #[test]
    fn detects_wvtt_init_and_timescale() {
        let init = vtt_init(1000);
        assert_eq!(check_wvtt_init(&init).unwrap(), Some(1000));
        assert!(!check_stpp_init(&init).unwrap());
    }

    #[test]
    fn extracts_wvtt_cues_and_merges_split_samples() {
        let init = vtt_init(1000);
        assert_eq!(check_wvtt_init(&init).unwrap(), Some(1000));
        let s1 = make_wvtt_segment(500, 500, &vttc_cue("Hello", "align:start"));
        let s2 = make_wvtt_segment(1000, 500, &vttc_cue("Hello", "align:start"));
        let sub = extract_wvtt_segments([s1.as_slice(), s2.as_slice()], 1000).unwrap();
        assert_eq!(sub.cues.len(), 1, "{:?}", sub.cues);
        assert_eq!(sub.cues[0].payload, "Hello");
        assert_eq!(sub.cues[0].settings, "align:start");
        assert!((sub.cues[0].start - 0.5).abs() < 1e-6);
        assert!((sub.cues[0].end - 1.5).abs() < 1e-6);
        assert!(
            (read_tfdt_start_time(&make_wvtt_segment(300, 500, &vttc_cue("x", "")), 1000)
                .unwrap()
                .unwrap()
                - 0.3)
                .abs()
                < 1e-6
        );
    }

    #[test]
    fn extracts_ttml_document_from_stpp_mdat() {
        let stsd_body = {
            let mut p = Vec::new();
            p.extend_from_slice(&1u32.to_be_bytes());
            p.extend_from_slice(&sample_entry(b"stpp"));
            p
        };
        let stsd = full_box(b"stsd", 0, 0, &stsd_body);
        let init = make_box(
            b"moov",
            &make_box(
                b"trak",
                &make_box(b"mdia", &make_box(b"minf", &make_box(b"stbl", &stsd))),
            ),
        );
        assert!(check_stpp_init(&init).unwrap());
        let xml = r#"<tt xmlns="http://www.w3.org/ns/ttml"><body><div><p begin="00:00:01.000" end="00:00:02.000">Hi</p></div></body></tt>"#;
        let seg = make_box(b"mdat", xml.as_bytes());
        let docs = extract_ttml_from_mp4(&seg).unwrap();
        assert_eq!(docs.len(), 1);
        assert!(docs[0].contains("Hi"));
    }
}
