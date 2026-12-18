use super::mss_parser::MssMoovParams;

/// 极简大端 MP4 写入器
struct Mp4Writer {
    buf: Vec<u8>,
}

impl Mp4Writer {
    fn new() -> Self {
        Self { buf: Vec::new() }
    }
    fn u8(&mut self, v: u8) {
        self.buf.push(v);
    }
    fn u16(&mut self, v: u16) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }
    fn i16(&mut self, v: i16) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }
    fn u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }
    fn u64(&mut self, v: u64) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }
    fn bytes(&mut self, v: &[u8]) {
        self.buf.extend_from_slice(v);
    }
    fn zeros(&mut self, n: usize) {
        self.buf.extend(std::iter::repeat_n(0u8, n));
    }
    fn into_vec(self) -> Vec<u8> {
        self.buf
    }
}

fn make_box(kind: &str, payload: &[u8]) -> Vec<u8> {
    let mut w = Mp4Writer::new();
    w.u32((8 + payload.len()) as u32);
    w.bytes(kind.as_bytes());
    w.bytes(payload);
    w.into_vec()
}

fn full_box(kind: &str, version: u8, flags: u32, payload: &[u8]) -> Vec<u8> {
    let mut w = Mp4Writer::new();
    w.u8(version);
    w.bytes(&flags.to_be_bytes()[1..]);
    w.bytes(payload);
    make_box(kind, &w.into_vec())
}

fn unity_matrix() -> [u32; 9] {
    [0x0001_0000, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000]
}

fn language_code(language: Option<&str>) -> u16 {
    let lang = language.filter(|l| l.len() == 3).unwrap_or("und");
    let bytes = lang.as_bytes();
    let mut code = 0u16;
    for b in bytes.iter().take(3) {
        code = (code << 5) | ((*b as u16).wrapping_sub(0x60) & 0x1f);
    }
    code
}

fn split_annex_b_nals(data: &[u8]) -> Vec<&[u8]> {
    let mut nals = Vec::new();
    let mut i = 0usize;
    while i + 3 <= data.len() {
        let start_len = if data[i..].starts_with(&[0, 0, 0, 1]) {
            4
        } else if data[i..].starts_with(&[0, 0, 1]) {
            3
        } else {
            i += 1;
            continue;
        };
        i += start_len;
        let start = i;
        while i < data.len() && !data[i..].starts_with(&[0, 0, 1]) {
            i += 1;
        }
        let mut end = i;
        // 4 字节起始码前多出的前导 0 归入尾部零字节
        while end > start && data[end - 1] == 0 {
            end -= 1;
        }
        if end > start {
            nals.push(&data[start..end]);
        }
    }
    nals
}

fn strip_emulation_prevention(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut zeros = 0usize;
    for &b in data {
        if zeros >= 2 && b == 0x03 {
            zeros = 0;
            continue;
        }
        out.push(b);
        if b == 0 {
            zeros += 1;
        } else {
            zeros = 0;
        }
    }
    out
}

fn build_avcc(sps: &[u8], pps: &[u8], nal_len: u8) -> Option<Vec<u8>> {
    if sps.len() < 4 {
        return None;
    }
    let len_size = (nal_len.clamp(1, 4) - 1) & 0x03;
    let mut w = Mp4Writer::new();
    w.u8(1);
    w.u8(sps[1]);
    w.u8(sps[2]);
    w.u8(sps[3]);
    w.u8(0xfc | len_size);
    w.u8(0xe1);
    w.u16(sps.len() as u16);
    w.bytes(sps);
    w.u8(1);
    w.u16(pps.len() as u16);
    w.bytes(pps);
    Some(make_box("avcC", &w.into_vec()))
}

fn build_hvcc(vps: &[u8], sps: &[u8], pps: &[u8], nal_len: u8) -> Option<Vec<u8>> {
    let sps_clean = strip_emulation_prevention(sps);
    if sps_clean.len() < 15 {
        return None;
    }
    // 跳过 2 字节 NAL 头后：index2 是 sps_video_parameter_set_id 等，
    // index3 才是 general_profile_space + tier + profile_idc
    let profile_byte = sps_clean[3];
    let profile_space = (profile_byte & 0xc0) >> 6;
    let tier_flag = (profile_byte & 0x20) >> 5;
    let profile_idc = profile_byte & 0x1f;
    let compat = u32::from_be_bytes([sps_clean[4], sps_clean[5], sps_clean[6], sps_clean[7]]);
    let constraint = &sps_clean[8..14];
    let level_idc = sps_clean[14];
    let len_minus_one = (nal_len.clamp(1, 4) - 1) & 0x03;
    let mut w = Mp4Writer::new();
    w.u8(1);
    w.u8((profile_space << 6) | (tier_flag << 5) | profile_idc);
    w.u32(compat);
    w.bytes(constraint);
    w.u8(level_idc);
    w.u16(0xf000);
    w.u8(0xfc);
    w.u8(0xfc);
    w.u8(0xf8);
    w.u8(0xf8);
    w.u16(0);
    w.u8(len_minus_one);
    w.u8(3);
    for (nal_type, nal) in [(0x20u8, vps), (0x21u8, sps), (0x22u8, pps)] {
        w.u8(nal_type);
        w.u16(1);
        w.u16(nal.len() as u16);
        w.bytes(nal);
    }
    Some(make_box("hvcC", &w.into_vec()))
}

fn sampling_frequency_index(rate: u32) -> u8 {
    match rate {
        96000 => 0x0,
        88200 => 0x1,
        64000 => 0x2,
        48000 => 0x3,
        44100 => 0x4,
        32000 => 0x5,
        24000 => 0x6,
        22050 => 0x7,
        16000 => 0x8,
        12000 => 0x9,
        11025 => 0xa,
        8000 => 0xb,
        7350 => 0xc,
        _ => 0x0,
    }
}

fn generate_aac_asc(fourcc: &str, sampling_rate: u32, channels: u32) -> Vec<u8> {
    let index_freq = sampling_frequency_index(sampling_rate);
    let channel_bits = (channels.clamp(1, 7) as u8) & 0x07;
    if fourcc == "AACH" {
        let ext_index = sampling_frequency_index(sampling_rate.saturating_mul(2));
        vec![
            (0x05 << 3) | (index_freq >> 1),
            ((index_freq & 1) << 7) | (channel_bits << 3) | (ext_index >> 1),
            ((ext_index & 1) << 7) | (0x02 << 2),
            0,
        ]
    } else {
        vec![
            (0x02 << 3) | (index_freq >> 1),
            ((index_freq & 1) << 7) | (channel_bits << 3),
        ]
    }
}

fn build_esds(audio_specific_config: &[u8], track_id: u32, bandwidth: u32) -> Vec<u8> {
    let mut w = Mp4Writer::new();
    // ES_Descriptor
    w.u8(0x03);
    w.u8((20 + audio_specific_config.len()) as u8);
    w.u16((track_id & 0xffff) as u16);
    w.u8(0);
    // DecoderConfigDescriptor
    w.u8(0x04);
    w.u8((15 + audio_specific_config.len()) as u8);
    w.u8(0x40);
    w.u8((0x05 << 2) | 1);
    w.bytes(&[0xff, 0xff, 0xff]);
    w.u32(bandwidth);
    w.u32(bandwidth);
    // DecoderSpecificInfo
    w.u8(0x05);
    w.u8(audio_specific_config.len() as u8);
    w.bytes(audio_specific_config);
    full_box("esds", 0, 0, &w.into_vec())
}

fn build_sample_entry(params: &MssMoovParams<'_>) -> Option<Vec<u8>> {
    let fourcc = params.four_cc.to_ascii_uppercase();
    let is_audio = params.stream_type.eq_ignore_ascii_case("audio");
    let is_video = params.stream_type.eq_ignore_ascii_case("video");
    let mut w = Mp4Writer::new();
    w.zeros(6);
    w.u16(1); // data_reference_index

    if is_audio {
        w.zeros(8); // reserved2
        w.u16(params.channels.max(1) as u16);
        w.u16(params.bits_per_sample.max(1) as u16);
        w.u16(0);
        w.u16(0);
        w.u32(params.sampling_rate.saturating_mul(1) << 16);
        let asc = if params.codec_private_data.trim().is_empty() {
            if fourcc.starts_with("AAC") {
                generate_aac_asc(&fourcc, params.sampling_rate, params.channels.max(1))
            } else {
                return None;
            }
        } else {
            hex::decode(params.codec_private_data.trim()).ok()?
        };
        let esds = build_esds(&asc, params.track_id, params.bandwidth);
        w.bytes(&esds);
        if fourcc.starts_with("AAC") {
            return Some(make_box("mp4a", &w.into_vec()));
        }
        return None;
    }

    if is_video {
        w.u16(0);
        w.u16(0);
        w.zeros(12);
        w.u16(params.width.min(u16::MAX as u32) as u16);
        w.u16(params.height.min(u16::MAX as u32) as u16);
        w.u32(0x0048_0000);
        w.u32(0x0048_0000);
        w.u32(0);
        w.u16(1);
        w.zeros(32);
        w.u16(0x0018);
        w.i16(-1);

        let codec_hex = params.codec_private_data.trim();
        if codec_hex.is_empty() {
            return None;
        }
        let cpd = hex::decode(codec_hex).ok()?;
        let nals = split_annex_b_nals(&cpd);
        let nal_len = params.nal_unit_length_field.clamp(1, 4) as u8;
        match fourcc.as_str() {
            "H264" | "AVC1" | "DAVC" => {
                let sps = nals.iter().find(|n| !n.is_empty() && (n[0] & 0x1f) == 7)?;
                let pps = nals.iter().find(|n| !n.is_empty() && (n[0] & 0x1f) == 8)?;
                w.bytes(&build_avcc(sps, pps, nal_len)?);
                Some(make_box("avc1", &w.into_vec()))
            }
            "HVC1" | "HEV1" | "DVHE" | "DVH1" => {
                let vps = nals
                    .iter()
                    .find(|n| !n.is_empty() && ((n[0] >> 1) & 0x3f) == 32)?;
                let sps = nals
                    .iter()
                    .find(|n| !n.is_empty() && ((n[0] >> 1) & 0x3f) == 33)?;
                let pps = nals
                    .iter()
                    .find(|n| !n.is_empty() && ((n[0] >> 1) & 0x3f) == 34)?;
                w.bytes(&build_hvcc(vps, sps, pps, nal_len)?);
                let entry_type = if fourcc == "DVHE" || fourcc == "DVH1" {
                    "dvh1"
                } else {
                    "hvc1"
                };
                Some(make_box(entry_type, &w.into_vec()))
            }
            _ => None,
        }
    } else {
        None
    }
}

fn build_stsd(params: &MssMoovParams<'_>) -> Option<Vec<u8>> {
    let entry = build_sample_entry(params)?;
    let mut w = Mp4Writer::new();
    w.u32(1);
    w.bytes(&entry);
    Some(full_box("stsd", 0, 0, &w.into_vec()))
}

fn build_minf(params: &MssMoovParams<'_>) -> Option<Vec<u8>> {
    let stream_type = params.stream_type.to_ascii_lowercase();
    let mut w = Mp4Writer::new();
    if stream_type == "audio" {
        w.bytes(&full_box("smhd", 0, 0, &[0, 0, 0, 0]));
    } else if stream_type == "video" {
        w.bytes(&full_box("vmhd", 0, 1, &[0; 8]));
    } else if stream_type == "text" {
        w.bytes(&full_box("sthd", 0, 0, &[]));
    } else {
        return None;
    }

    let mut dref = Mp4Writer::new();
    dref.u32(1);
    dref.bytes(&full_box("url ", 0, 1, &[]));
    w.bytes(&make_box("dinf", &full_box("dref", 0, 0, &dref.into_vec())));

    let stsd = build_stsd(params)?;
    let mut stbl = Mp4Writer::new();
    stbl.bytes(&full_box("stts", 0, 0, &[0, 0, 0, 0]));
    stbl.bytes(&full_box("stsc", 0, 0, &[0, 0, 0, 0]));
    stbl.bytes(&full_box("stco", 0, 0, &[0, 0, 0, 0]));
    stbl.bytes(&full_box("stsz", 0, 0, &[0; 8]));
    stbl.bytes(&stsd);
    w.bytes(&make_box("stbl", &stbl.into_vec()));
    Some(w.into_vec())
}

pub fn generate_mss_init(params: &MssMoovParams<'_>) -> Result<Vec<u8>, String> {
    let fourcc = params.four_cc.to_ascii_uppercase();
    let supported = matches!(
        fourcc.as_str(),
        "H264"
            | "AVC1"
            | "DAVC"
            | "HVC1"
            | "HEV1"
            | "DVHE"
            | "DVH1"
            | "AACL"
            | "AAC"
            | "AACH"
            | "AACP"
    );
    if !supported {
        return Err(format!("不支持的 MSS FourCC: {}", params.four_cc));
    }
    let stream_type = params.stream_type.to_ascii_lowercase();
    if !matches!(stream_type.as_str(), "audio" | "video") {
        return Err(format!("不支持的 MSS 轨道类型: {}", params.stream_type));
    }
    if stream_type == "video" && params.codec_private_data.trim().is_empty() {
        return Err(format!(
            "{} 缺少 CodecPrivateData（无法提取 SPS/PPS）",
            fourcc
        ));
    }
    let timescale = if params.timescale == 0 {
        10_000_000
    } else {
        params.timescale
    };
    let duration = params.duration;
    let track_id = if params.track_id == 0 {
        1
    } else {
        params.track_id
    };

    let mut ftyp = Mp4Writer::new();
    ftyp.bytes(b"isml");
    ftyp.u32(1);
    ftyp.bytes(b"iso5iso6piffmsdh");
    let ftyp_box = make_box("ftyp", &ftyp.into_vec());

    // mvhd
    let creation_time = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut mvhd = Mp4Writer::new();
    mvhd.u64(creation_time);
    mvhd.u64(creation_time);
    mvhd.u32(timescale);
    mvhd.u64(duration);
    mvhd.u32(0x0001_0000);
    mvhd.u16(0x0100);
    mvhd.zeros(10);
    for m in unity_matrix() {
        mvhd.u32(m);
    }
    mvhd.zeros(24);
    mvhd.u32(0xffff_ffff);
    let mvhd_box = full_box("mvhd", 1, 0, &mvhd.into_vec());

    // tkhd
    let width = params.width.min(u16::MAX as u32);
    let height = params.height.min(u16::MAX as u32);
    let mut tkhd = Mp4Writer::new();
    tkhd.u64(creation_time);
    tkhd.u64(creation_time);
    tkhd.u32(track_id);
    tkhd.u32(0);
    tkhd.u64(duration);
    tkhd.zeros(8);
    tkhd.i16(0);
    tkhd.i16(0);
    tkhd.u16(if stream_type == "audio" { 0x0100 } else { 0 });
    tkhd.u16(0);
    for m in unity_matrix() {
        tkhd.u32(m);
    }
    tkhd.u32(width << 16);
    tkhd.u32(height << 16);
    let tkhd_box = full_box("tkhd", 1, 7, &tkhd.into_vec());

    // mdhd
    let mut mdhd = Mp4Writer::new();
    mdhd.u64(creation_time);
    mdhd.u64(creation_time);
    mdhd.u32(timescale);
    mdhd.u64(duration);
    mdhd.u16(language_code(params.language));
    mdhd.u16(0);
    let mdhd_box = full_box("mdhd", 1, 0, &mdhd.into_vec());

    // hdlr
    let handler = match stream_type.as_str() {
        "audio" => "soun",
        "video" => "vide",
        _ => "subt",
    };
    let mut hdlr = Mp4Writer::new();
    hdlr.u32(0);
    hdlr.bytes(handler.as_bytes());
    hdlr.zeros(12);
    hdlr.bytes(params.handler_name.unwrap_or("RE Handler").as_bytes());
    hdlr.u8(0);
    let hdlr_box = full_box("hdlr", 0, 0, &hdlr.into_vec());

    let minf_payload = build_minf(params)
        .ok_or_else(|| "生成 MSS 采样描述失败（缺少或无法解析编码参数）".to_string())?;
    let minf_box = make_box("minf", &minf_payload);

    let mut mdia = Mp4Writer::new();
    mdia.bytes(&mdhd_box);
    mdia.bytes(&hdlr_box);
    mdia.bytes(&minf_box);
    let mdia_box = make_box("mdia", &mdia.into_vec());

    let mut trak = Mp4Writer::new();
    trak.bytes(&tkhd_box);
    trak.bytes(&mdia_box);
    let trak_box = make_box("trak", &trak.into_vec());

    // mvex: mehd + trex
    let mehd_box = full_box("mehd", 1, 0, &duration.to_be_bytes());
    let mut trex = Mp4Writer::new();
    trex.u32(track_id);
    trex.u32(1);
    trex.zeros(12);
    let trex_box = full_box("trex", 0, 0, &trex.into_vec());
    let mut mvex = Mp4Writer::new();
    mvex.bytes(&mehd_box);
    mvex.bytes(&trex_box);
    let mvex_box = make_box("mvex", &mvex.into_vec());

    let mut moov = Mp4Writer::new();
    moov.bytes(&mvhd_box);
    moov.bytes(&trak_box);
    moov.bytes(&mvex_box);
    let moov_box = make_box("moov", &moov.into_vec());

    let mut out = Vec::new();
    out.extend_from_slice(&ftyp_box);
    out.extend_from_slice(&moov_box);
    Ok(out)
}

/// 从 MSS fMP4 首个分片中解析 moof -> traf -> tfhd 的 track_ID
pub fn extract_mss_track_id(fragment: &[u8]) -> Option<u32> {
    fn find_box<'a>(data: &'a [u8], target: &[u8; 4]) -> Option<&'a [u8]> {
        let mut pos = 0usize;
        while pos + 8 <= data.len() {
            let size = u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]])
                as usize;
            let typ = &data[pos + 4..pos + 8];
            let header_size = if size == 1 {
                if pos + 16 > data.len() {
                    break;
                }
                16usize
            } else {
                8usize
            };
            let box_size = if size == 1 {
                if pos + 16 > data.len() {
                    break;
                }
                let large = u64::from_be_bytes([
                    data[pos + 8],
                    data[pos + 9],
                    data[pos + 10],
                    data[pos + 11],
                    data[pos + 12],
                    data[pos + 13],
                    data[pos + 14],
                    data[pos + 15],
                ]);
                large.min(data.len() as u64) as usize
            } else if size == 0 {
                data.len() - pos
            } else {
                size
            };
            if box_size < header_size || pos + box_size > data.len() {
                break;
            }
            if typ == target {
                return Some(&data[pos + header_size..pos + box_size]);
            }
            pos += box_size;
        }
        None
    }

    let moof = find_box(fragment, b"moof")?;
    let mut pos = 0usize;
    while pos + 8 <= moof.len() {
        let size =
            u32::from_be_bytes([moof[pos], moof[pos + 1], moof[pos + 2], moof[pos + 3]]) as usize;
        let typ = &moof[pos + 4..pos + 8];
        if size < 8 || pos + size > moof.len() {
            break;
        }
        if typ == b"traf" {
            let traf = &moof[pos + 8..pos + size];
            if let Some(tfhd) = find_box(traf, b"tfhd") {
                if tfhd.len() >= 8 {
                    let track_id = u32::from_be_bytes([tfhd[4], tfhd[5], tfhd[6], tfhd[7]]);
                    return Some(track_id);
                }
            }
        }
        pos += size;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_generate_aac_mss_init_structure() {
        let params = MssMoovParams {
            four_cc: "AACL",
            codec_private_data: "",
            stream_type: "audio",
            timescale: 10_000_000,
            duration: 40_000_000,
            bandwidth: 128_000,
            width: 0,
            height: 0,
            channels: 2,
            sampling_rate: 48_000,
            bits_per_sample: 16,
            nal_unit_length_field: 4,
            track_id: 2,
            language: Some("eng"),
            handler_name: Some("audio"),
        };
        let init = generate_mss_init(&params).expect("生成AAC初始化段");
        assert_eq!(&init[4..8], b"ftyp");
        for marker in [
            b"moov", b"mvhd", b"trak", b"tkhd", b"mdia", b"mdhd", b"hdlr", b"minf", b"smhd",
            b"stbl", b"stsd", b"mp4a", b"esds", b"mvex", b"mehd", b"trex",
        ] {
            assert!(
                init.windows(marker.len()).any(|w| w == marker),
                "缺少 box: {}",
                String::from_utf8_lossy(marker)
            );
        }
    }

    #[test]
    fn test_generate_h264_mss_init_structure() {
        // 最小可解析的 SPS/PPS Annex-B 数据
        let codec_private_data =
            "000000016742001e9a740b5fc904000003000400000300f03c60c6580000000168ce3880";
        let params = MssMoovParams {
            four_cc: "H264",
            codec_private_data,
            stream_type: "video",
            timescale: 10_000_000,
            duration: 40_000_000,
            bandwidth: 1_000_000,
            width: 1280,
            height: 720,
            channels: 0,
            sampling_rate: 0,
            bits_per_sample: 0,
            nal_unit_length_field: 4,
            track_id: 2,
            language: Some("und"),
            handler_name: Some("video"),
        };
        let init = generate_mss_init(&params).expect("生成H264初始化段");
        assert_eq!(&init[4..8], b"ftyp");
        for marker in [b"moov", b"avc1", b"avcC", b"mvex", b"trex"] {
            assert!(init.windows(marker.len()).any(|w| w == marker));
        }
    }

    #[tokio::test]
    async fn test_generated_aac_init_can_be_probed() {
        if which::which("ffprobe").is_err() {
            return;
        }
        let params = MssMoovParams {
            four_cc: "AACL",
            codec_private_data: "",
            stream_type: "audio",
            timescale: 10_000_000,
            duration: 40_000_000,
            bandwidth: 128_000,
            width: 0,
            height: 0,
            channels: 2,
            sampling_rate: 48_000,
            bits_per_sample: 16,
            nal_unit_length_field: 4,
            track_id: 2,
            language: Some("eng"),
            handler_name: Some("audio"),
        };
        let init = generate_mss_init(&params).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("init.mp4");
        std::fs::write(&file, init).unwrap();
        let output = tokio::process::Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                "stream=codec_type,codec_name",
                "-of",
                "csv=p=0",
            ])
            .arg(&file)
            .output()
            .await
            .unwrap();
        assert!(
            output.status.success(),
            "ffprobe 无法识别生成的初始化段: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(text.contains("audio"), "ffprobe 输出: {}", text);
    }

    #[test]
    fn test_extract_track_id_from_moof_tfhd() {
        let make_box = |kind: &[u8; 4], payload: &[u8]| {
            let mut out = Vec::new();
            out.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
            out.extend_from_slice(kind);
            out.extend_from_slice(payload);
            out
        };
        // tfhd fullbox: version(1)+flags(3)+track_id(4)
        let tfhd = make_box(b"tfhd", &[0, 0, 0, 0, 0, 0, 0, 1]);
        let traf = make_box(b"traf", &tfhd);
        let moof = make_box(b"moof", &traf);
        assert_eq!(extract_mss_track_id(&moof), Some(1));
        let tfhd2 = make_box(b"tfhd", &[0, 0, 0, 0, 0, 0, 0, 2]);
        let moof2 = make_box(b"moof", &make_box(b"traf", &tfhd2));
        assert_eq!(extract_mss_track_id(&moof2), Some(2));
        assert_eq!(extract_mss_track_id(b"not a fragment"), None);
    }

    #[test]
    fn test_generate_mss_init_uses_requested_track_id() {
        let params = MssMoovParams {
            four_cc: "AACL",
            codec_private_data: "",
            stream_type: "audio",
            timescale: 10_000_000,
            duration: 40_000_000,
            bandwidth: 128_000,
            width: 0,
            height: 0,
            channels: 2,
            sampling_rate: 48_000,
            bits_per_sample: 16,
            nal_unit_length_field: 4,
            track_id: 1,
            language: Some("eng"),
            handler_name: Some("audio"),
        };
        let init1 = generate_mss_init(&params).unwrap();
        let params2 = MssMoovParams {
            track_id: 2,
            ..params.clone()
        };
        let init2 = generate_mss_init(&params2).unwrap();
        fn tkhd_track_id(init: &[u8]) -> u32 {
            let pos = init
                .windows(4)
                .position(|w| w == b"tkhd")
                .expect("tkhd box");
            let p = pos + 24;
            u32::from_be_bytes([init[p], init[p + 1], init[p + 2], init[p + 3]])
        }
        fn trex_track_id(init: &[u8]) -> u32 {
            let pos = init
                .windows(4)
                .position(|w| w == b"trex")
                .expect("trex box");
            let p = pos + 8;
            u32::from_be_bytes([init[p], init[p + 1], init[p + 2], init[p + 3]])
        }
        assert_eq!(tkhd_track_id(&init1), 1);
        assert_eq!(trex_track_id(&init1), 1);
        assert_eq!(tkhd_track_id(&init2), 2);
        assert_eq!(trex_track_id(&init2), 2);
        assert_ne!(init1, init2);
    }
}
