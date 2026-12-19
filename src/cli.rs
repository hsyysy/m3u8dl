use clap::{Parser, ValueEnum};
use std::path::PathBuf;

/// 解密引擎类型
#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum DecryptEngine {
    Ffmpeg,
    Mp4decrypt,
    ShakaPackager,
}

/// 字幕格式
#[derive(Debug, Clone, Copy, ValueEnum, Default)]
pub enum SubtitleFormat {
    #[default]
    Srt,
    Vtt,
}

/// 混流容器格式
#[derive(Debug, Clone, Copy, ValueEnum, Default)]
pub enum ContainerFormat {
    #[default]
    Mp4,
    Mkv,
}

/// 混流器
#[derive(Debug, Clone, Copy, ValueEnum, Default)]
pub enum Muxer {
    #[default]
    FFmpeg,
    Mkvmerge,
}

/// HLS加密方法
#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum HlsEncryptMethod {
    None,
    Aes128,
    Aes128Ecb,
    Cenc,
    ChaCha20,
    SampleAes,
    SampleAesCtr,
    Unknown,
}

/// 日志级别
#[derive(Debug, Clone, Copy, ValueEnum, Default)]
pub enum LogLevel {
    #[default]
    Info,
    Debug,
    Warn,
    Error,
    Off,
}

/// 视频选择方式
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct StreamSelector {
    pub id: Option<String>,
    pub lang: Option<String>,
    pub name: Option<String>,
    pub codecs: Option<String>,
    pub res: Option<String>,
    pub frame: Option<String>,
    pub segs_min: Option<usize>,
    pub segs_max: Option<usize>,
    pub ch: Option<String>,
    pub range: Option<String>,
    pub url: Option<String>,
    pub plist_dur_min: Option<String>,
    pub plist_dur_max: Option<String>,
    pub for_selection: String, // best, worst, all, bestN
}

impl Default for StreamSelector {
    fn default() -> Self {
        Self {
            id: None,
            lang: None,
            name: None,
            codecs: None,
            res: None,
            frame: None,
            segs_min: None,
            segs_max: None,
            ch: None,
            range: None,
            url: None,
            plist_dur_min: None,
            plist_dur_max: None,
            for_selection: "best".to_string(),
        }
    }
}

/// 混流选项
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct MuxOptions {
    pub format: ContainerFormat,
    pub muxer: Muxer,
    pub bin_path: Option<PathBuf>,
    pub skip_sub: bool,
    pub keep: bool,
}

impl Default for MuxOptions {
    fn default() -> Self {
        Self {
            format: ContainerFormat::Mp4,
            muxer: Muxer::FFmpeg,
            bin_path: None,
            skip_sub: false,
            keep: false,
        }
    }
}

/// 外部媒体导入
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct MuxImport {
    pub path: PathBuf,
    pub lang: Option<String>,
    pub name: Option<String>,
}

/// 自定义范围
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct CustomRange {
    pub start: Option<usize>,
    pub end: Option<usize>,
    pub start_time: Option<String>,
    pub end_time: Option<String>,
}

#[derive(Parser, Debug)]
#[command(
    name = "m3u8dl",
    about = "跨平台的DASH/HLS/MSS下载工具",
    version,
    arg_required_else_help = true
)]
pub struct Args {
    /// 链接或文件
    #[arg(required = true)]
    pub input: String,

    /// 设置临时文件存储目录
    #[arg(long, value_name = "DIR")]
    pub tmp_dir: Option<PathBuf>,

    /// 设置输出目录
    #[arg(long, value_name = "DIR")]
    pub save_dir: Option<PathBuf>,

    /// 设置保存文件名
    #[arg(long, value_name = "NAME")]
    pub save_name: Option<String>,

    /// 设置保存文件命名模板
    #[arg(long, value_name = "PATTERN")]
    pub save_pattern: Option<String>,

    /// 设置日志文件路径
    #[arg(long, value_name = "PATH")]
    pub log_file_path: Option<PathBuf>,

    /// 设置BaseURL
    #[arg(long, value_name = "URL")]
    pub base_url: Option<String>,

    /// 设置下载线程数 [default: CPU线程数]
    #[arg(long, value_name = "NUM")]
    pub thread_count: Option<usize>,

    /// 每个分片下载异常时的重试次数
    #[arg(long, value_name = "NUM", default_value_t = 3)]
    pub download_retry_count: u32,

    /// HTTP请求的超时时间(秒)
    #[arg(long, value_name = "SEC", default_value_t = 100)]
    pub http_request_timeout: u64,

    /// 强制认定终端为支持ANSI且可交互的终端
    #[arg(long)]
    pub force_ansi_console: bool,

    /// 去除ANSI颜色
    #[arg(long)]
    pub no_ansi_color: bool,

    /// 自动选择所有类型的最佳轨道
    #[arg(long)]
    pub auto_select: bool,

    /// 跳过合并分片
    #[arg(long)]
    pub skip_merge: bool,

    /// 跳过下载
    #[arg(long)]
    pub skip_download: bool,

    /// 检测实际下载的分片数量和预期数量是否匹配
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    pub check_segments_count: bool,

    /// 二进制合并
    #[arg(long)]
    pub binary_merge: bool,

    /// 显式使用FFmpeg concat demuxer合并（与 --use-ffmpeg-concat-protocol 互斥；注意：连续 TS 分片可能出现时间轴/时长偏差）
    #[arg(long, conflicts_with = "use_ffmpeg_concat_protocol")]
    pub use_ffmpeg_concat_demuxer: bool,

    /// 显式使用FFmpeg concat协议合并（可能受命令行长度限制，与 --use-ffmpeg-concat-demuxer 互斥）
    #[arg(long, conflicts_with = "use_ffmpeg_concat_demuxer")]
    pub use_ffmpeg_concat_protocol: bool,

    /// 完成后删除临时文件
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    pub del_after_done: bool,

    /// 混流时不写入日期信息
    #[arg(long)]
    pub no_date_info: bool,

    /// 关闭日志文件输出
    #[arg(long)]
    pub no_log: bool,

    /// 解析后的信息是否输出json文件
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    pub write_meta_json: bool,

    /// 将输入Url的Params添加至分片
    #[arg(long)]
    pub append_url_params: bool,

    /// 并发下载已选择的音频、视频和字幕
    #[arg(short = 'm', long)]
    pub concurrent_download: bool,

    /// 为HTTP请求设置特定的请求头
    #[arg(short = 'H', long, value_name = "HEADER")]
    pub header: Vec<String>,

    /// 只选取字幕轨道
    #[arg(long)]
    pub sub_only: bool,

    /// 字幕输出类型
    #[arg(long, value_enum, default_value_t = SubtitleFormat::Srt)]
    pub sub_format: SubtitleFormat,

    /// 自动修正字幕
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    pub auto_subtitle_fix: bool,

    /// ffmpeg可执行程序全路径
    #[arg(long, value_name = "PATH")]
    pub ffmpeg_binary_path: Option<PathBuf>,

    /// 设置日志级别
    #[arg(long, value_enum, default_value_t = LogLevel::Info)]
    pub log_level: LogLevel,

    /// 设置UI语言
    #[arg(long, value_name = "LANG")]
    pub ui_language: Option<String>,

    /// 此字符串将直接传递给URL Processor
    #[arg(long, value_name = "ARGS")]
    pub urlprocessor_args: Option<String>,

    /// 设置解密密钥,格式: --key KID1:KEY1 --key KID2:KEY2
    #[arg(long, value_name = "KEY")]
    pub key: Vec<String>,

    /// 设置密钥文件
    #[arg(long, value_name = "FILE")]
    pub key_text_file: Option<PathBuf>,

    /// 设置解密时使用的第三方程序
    #[arg(long, value_enum, default_value_t = DecryptEngine::Mp4decrypt)]
    pub decryption_engine: DecryptEngine,

    /// MP4解密所用工具的全路径
    #[arg(long, value_name = "PATH")]
    pub decryption_binary_path: Option<PathBuf>,

    /// 实时解密MP4分片
    #[arg(long)]
    pub mp4_real_time_decryption: bool,

    /// 设置限速，单位支持 MB/s 或 KB/s，如：15M 100K
    #[arg(short = 'R', long, value_name = "SPEED", allow_hyphen_values = true)]
    pub max_speed: Option<String>,

    /// 所有工作完成时尝试混流分离的音视频
    #[arg(short = 'M', long, value_name = "OPTIONS")]
    pub mux_after_done: bool,

    /// 混流选项
    #[arg(long, value_name = "OPTIONS")]
    pub mux_options: Option<String>,

    /// 指定HLS加密方式
    #[arg(long, value_enum, value_name = "METHOD")]
    pub custom_hls_method: Option<HlsEncryptMethod>,

    /// 指定HLS解密KEY.可以是文件,HEX或Base64
    #[arg(long, value_name = "KEY")]
    pub custom_hls_key: Option<String>,

    /// 指定HLS解密IV.可以是文件,HEX或Base64
    #[arg(long, value_name = "IV")]
    pub custom_hls_iv: Option<String>,

    /// 使用系统默认代理
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    pub use_system_proxy: bool,

    /// 设置请求代理
    #[arg(long, value_name = "URL")]
    pub custom_proxy: Option<String>,

    /// 仅下载部分分片
    #[arg(long, value_name = "RANGE", allow_hyphen_values = true)]
    pub custom_range: Option<String>,

    /// 在此时间之前不会开始执行任务
    #[arg(long, value_name = "TIME")]
    pub task_start_at: Option<String>,

    /// 以点播方式下载直播流
    #[arg(long)]
    pub live_perform_as_vod: bool,

    /// 录制直播时实时合并
    #[arg(long)]
    pub live_real_time_merge: bool,

    /// 录制直播并开启实时合并时依然保留分片
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    pub live_keep_segments: bool,

    /// 录制直播并开启实时合并时通过管道+ffmpeg实时混流到TS文件
    #[arg(long)]
    pub live_pipe_mux: bool,

    /// 通过读取音频文件的起始时间修正VTT字幕
    #[arg(long)]
    pub live_fix_vtt_by_audio: bool,

    /// 录制直播时的录制时长限制
    #[arg(long, value_name = "TIME")]
    pub live_record_limit: Option<String>,

    /// 手动设置直播列表刷新间隔
    #[arg(long, value_name = "SEC")]
    pub live_wait_time: Option<u64>,

    /// 手动设置录制直播时首次获取分片的数量
    #[arg(long, value_name = "NUM", default_value_t = 16)]
    pub live_take_count: usize,

    /// 混流时引入外部媒体文件
    #[arg(long, value_name = "OPTIONS")]
    pub mux_import: Vec<String>,

    /// 通过正则表达式选择符合要求的视频流
    #[arg(short = 'v', long, value_name = "OPTIONS")]
    pub select_video: Option<String>,

    /// 通过正则表达式选择符合要求的音频流
    #[arg(short = 'a', long, value_name = "OPTIONS")]
    pub select_audio: Option<String>,

    /// 通过正则表达式选择符合要求的字幕流
    #[arg(short = 's', long, value_name = "OPTIONS")]
    pub select_subtitle: Option<String>,

    /// 通过正则表达式去除符合要求的视频流
    #[arg(long, value_name = "OPTIONS")]
    pub drop_video: Option<String>,

    /// 通过正则表达式去除符合要求的音频流
    #[arg(long, value_name = "OPTIONS")]
    pub drop_audio: Option<String>,

    /// 通过正则表达式去除符合要求的字幕流
    #[arg(long, value_name = "OPTIONS")]
    pub drop_subtitle: Option<String>,

    /// 设置广告分片的URL关键字(正则表达式)
    #[arg(long, value_name = "REG")]
    pub ad_keyword: Option<String>,

    /// 禁用版本更新检测
    #[arg(long)]
    pub disable_update_check: bool,

    /// 允许HLS中的多个#EXT-X-MAP(实验性)
    #[arg(long)]
    pub allow_hls_multi_ext_map: bool,

    /// 广告分片的URL关键字
    #[arg(long, value_name = "KEYWORDS")]
    pub ad_keywords: Vec<String>,
}

impl Args {
    /// 解析请求头
    pub fn parse_headers(&self) -> anyhow::Result<Vec<(String, String)>> {
        let mut headers = Vec::new();
        for header in &self.header {
            let (key, value) = header
                .split_once(':')
                .ok_or_else(|| anyhow::anyhow!("无效的请求头格式(应为 Key: Value): {}", header))?;
            let key = key.trim();
            let value = value.trim();
            if key.is_empty() {
                return Err(anyhow::anyhow!("请求头名称不能为空: {}", header));
            }
            headers.push((key.to_string(), value.to_string()));
        }
        Ok(headers)
    }

    /// 解析限速（支持小数，如 15M / 1.5M / 100K / 1048576）
    pub fn parse_max_speed(&self) -> Option<u64> {
        self.max_speed.as_ref().and_then(|s| {
            let s = s.trim();
            if s.is_empty() {
                return None;
            }

            let lower = s.to_ascii_lowercase();
            let (num_str, multiplier) = if let Some(rest) = lower.strip_suffix('m') {
                (rest, 1024.0 * 1024.0)
            } else if let Some(rest) = lower.strip_suffix('k') {
                (rest, 1024.0)
            } else if let Some(rest) = lower.strip_suffix('g') {
                (rest, 1024.0 * 1024.0 * 1024.0)
            } else {
                (lower.as_str(), 1.0)
            };

            let num: f64 = num_str.trim().parse().ok()?;
            if !num.is_finite() || num <= 0.0 {
                return None;
            }
            let bytes = (num * multiplier).round();
            if bytes <= 0.0 || bytes > u64::MAX as f64 {
                None
            } else {
                Some(bytes as u64)
            }
        })
    }

    /// 解析混流选项
    #[allow(dead_code)]
    pub fn parse_mux_options(&self) -> MuxOptions {
        let mut options = MuxOptions::default();

        if let Some(opts) = &self.mux_options {
            for part in opts.split(':') {
                let kv: Vec<&str> = part.splitn(2, '=').collect();
                if kv.len() != 2 {
                    continue;
                }

                match kv[0] {
                    "format" => {
                        options.format = match kv[1] {
                            "mkv" => ContainerFormat::Mkv,
                            _ => ContainerFormat::Mp4,
                        };
                    }
                    "muxer" => {
                        options.muxer = match kv[1] {
                            "mkvmerge" => Muxer::Mkvmerge,
                            _ => Muxer::FFmpeg,
                        };
                    }
                    "bin_path" => {
                        options.bin_path = Some(PathBuf::from(kv[1]));
                    }
                    "skip_sub" => {
                        options.skip_sub = kv[1] == "true";
                    }
                    "keep" => {
                        options.keep = kv[1] == "true";
                    }
                    _ => {}
                }
            }
        }

        options
    }

    /// 解析流选择器
    #[allow(dead_code)]
    pub fn parse_stream_selector(s: Option<&String>) -> Option<StreamSelector> {
        s.as_ref().map(|s| {
            let mut selector = StreamSelector::default();

            for part in s.split(':') {
                let kv: Vec<&str> = part.splitn(2, '=').collect();
                if kv.len() == 1 && kv[0] == "best" {
                    selector.for_selection = "best".to_string();
                } else if kv.len() == 1 && kv[0] == "all" {
                    selector.for_selection = "all".to_string();
                } else if kv.len() == 1 && kv[0].starts_with("best") {
                    selector.for_selection = kv[0].to_string();
                } else if kv.len() == 2 {
                    match kv[0] {
                        "id" => selector.id = Some(kv[1].to_string()),
                        "lang" => selector.lang = Some(kv[1].to_string()),
                        "name" => selector.name = Some(kv[1].to_string()),
                        "codecs" => selector.codecs = Some(kv[1].to_string()),
                        "res" => selector.res = Some(kv[1].to_string()),
                        "frame" => selector.frame = Some(kv[1].to_string()),
                        "segsMin" => selector.segs_min = kv[1].parse().ok(),
                        "segsMax" => selector.segs_max = kv[1].parse().ok(),
                        "ch" => selector.ch = Some(kv[1].to_string()),
                        "range" => selector.range = Some(kv[1].to_string()),
                        "url" => selector.url = Some(kv[1].to_string()),
                        "plistDurMin" => selector.plist_dur_min = Some(kv[1].to_string()),
                        "plistDurMax" => selector.plist_dur_max = Some(kv[1].to_string()),
                        "for" => selector.for_selection = kv[1].to_string(),
                        _ => {}
                    }
                }
            }

            selector
        })
    }

    /// 解析自定义范围，严格拒绝非法格式、混合格式和起止顺序错误
    pub fn parse_custom_range(&self) -> anyhow::Result<Option<CustomRange>> {
        let Some(raw) = self.custom_range.as_deref() else {
            return Ok(None);
        };
        let input = raw.trim();
        if input.is_empty() {
            return Err(anyhow::anyhow!("自定义范围不能为空"));
        }

        // 支持 0-100; 01:00:00-02:30:00; -300; 300-; 05:00-; -03:00
        let parts: Vec<&str> = input.split('-').collect();
        if parts.len() != 2 {
            return Err(anyhow::anyhow!(
                "无效的自定义范围 '{}'（应为 start-end 格式）",
                raw
            ));
        }
        let left = parts[0].trim();
        let right = parts[1].trim();
        if left.is_empty() && right.is_empty() {
            return Err(anyhow::anyhow!("无效的自定义范围 '{}'", raw));
        }

        let left_has_colon = left.contains(':');
        let right_has_colon = right.contains(':');
        if (left_has_colon && !right.is_empty() && !right_has_colon)
            || (right_has_colon && !left.is_empty() && !left_has_colon)
        {
            return Err(anyhow::anyhow!(
                "无效的自定义范围 '{}'（不能混用时间与分片序号）",
                raw
            ));
        }

        let mut range = CustomRange {
            start: None,
            end: None,
            start_time: None,
            end_time: None,
        };

        if left_has_colon || right_has_colon {
            let start_secs = if left.is_empty() {
                None
            } else {
                let v = parse_range_time(left).ok_or_else(|| {
                    anyhow::anyhow!("无效的时间格式 '{}'（应为 HH:mm:ss 或 mm:ss）", left)
                })?;
                range.start_time = Some(left.to_string());
                Some(v)
            };
            let end_secs = if right.is_empty() {
                None
            } else {
                let v = parse_range_time(right).ok_or_else(|| {
                    anyhow::anyhow!("无效的时间格式 '{}'（应为 HH:mm:ss 或 mm:ss）", right)
                })?;
                range.end_time = Some(right.to_string());
                Some(v)
            };
            if let (Some(start_s), Some(end_s)) = (start_secs, end_secs) {
                if start_s > end_s {
                    return Err(anyhow::anyhow!(
                        "无效的自定义范围 '{}'（结束时间早于开始时间）",
                        raw
                    ));
                }
            }
        } else {
            let start_idx = if left.is_empty() {
                None
            } else {
                let v: usize = left
                    .parse()
                    .map_err(|_| anyhow::anyhow!("无效的分片序号 '{}'", left))?;
                range.start = Some(v);
                Some(v)
            };
            let end_idx = if right.is_empty() {
                None
            } else {
                let v: usize = right
                    .parse()
                    .map_err(|_| anyhow::anyhow!("无效的分片序号 '{}'", right))?;
                range.end = Some(v);
                Some(v)
            };
            if let (Some(start_i), Some(end_i)) = (start_idx, end_idx) {
                if start_i > end_i {
                    return Err(anyhow::anyhow!(
                        "无效的自定义范围 '{}'（结束序号早于开始序号）",
                        raw
                    ));
                }
            }
        }

        Ok(Some(range))
    }

    /// 解析外部导入
    #[allow(dead_code)]
    pub fn parse_mux_imports(&self) -> Vec<MuxImport> {
        self.mux_import
            .iter()
            .filter_map(|s| {
                let mut import = MuxImport {
                    path: PathBuf::new(),
                    lang: None,
                    name: None,
                };

                for part in s.split(':') {
                    let kv: Vec<&str> = part.splitn(2, '=').collect();
                    if kv.len() != 2 {
                        continue;
                    }

                    match kv[0] {
                        "path" => import.path = PathBuf::from(kv[1]),
                        "lang" => import.lang = Some(kv[1].to_string()),
                        "name" => import.name = Some(kv[1].to_string()),
                        _ => {}
                    }
                }

                if import.path.as_os_str().is_empty() {
                    return None;
                }

                Some(import)
            })
            .collect()
    }
}

/// 严格解析范围中的时间值：mm:ss 或 HH:mm:ss，秒可带小数，秒字段必须 < 60
fn parse_range_time(input: &str) -> Option<f64> {
    let parts: Vec<&str> = input.split(':').collect();
    let parse_uint = |s: &str| s.trim().parse::<u64>().ok();
    let parse_secs = |s: &str| {
        s.trim()
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite() && *v >= 0.0 && *v < 60.0)
    };
    match parts.len() {
        2 => {
            let minutes = parse_uint(parts[0])?;
            let seconds = parse_secs(parts[1])?;
            Some(minutes as f64 * 60.0 + seconds)
        }
        3 => {
            let hours = parse_uint(parts[0])?;
            let minutes = parse_uint(parts[1])?;
            if minutes >= 60 {
                return None;
            }
            let seconds = parse_secs(parts[2])?;
            Some(hours as f64 * 3600.0 + minutes as f64 * 60.0 + seconds)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn test_parse_headers() {
        let args = Args::parse_from([
            "m3u8dl",
            "https://example.com/a.m3u8",
            "-H",
            "User-Agent: Test Agent",
            "-H",
            "Referer: https://example.com/",
        ]);
        let headers = args.parse_headers().unwrap();
        assert_eq!(
            headers,
            vec![
                ("User-Agent".to_string(), "Test Agent".to_string()),
                ("Referer".to_string(), "https://example.com/".to_string()),
            ]
        );

        let bad = Args::parse_from(["m3u8dl", "x", "-H", "InvalidHeader"]);
        assert!(bad.parse_headers().is_err());
    }

    #[test]
    fn test_parse_max_speed() {
        let parse = |value: &str| Args::parse_from(["m3u8dl", "x", "-R", value]).parse_max_speed();
        assert_eq!(parse("15M"), Some(15 * 1024 * 1024));
        assert_eq!(parse("1.5M"), Some(1572864));
        assert_eq!(parse("100k"), Some(100 * 1024));
        assert_eq!(parse("1048576"), Some(1048576));
        assert_eq!(parse("0"), None);
        assert_eq!(parse("-5M"), None);
        assert_eq!(parse("abc"), None);
    }

    #[test]
    fn test_parse_custom_range() {
        let parse = |value: &str| {
            Args::parse_from(["m3u8dl", "x", "--custom-range", value])
                .parse_custom_range()
                .unwrap()
                .unwrap()
        };
        let r = parse("0-100");
        assert_eq!(r.start, Some(0));
        assert_eq!(r.end, Some(100));

        let r = parse("-300");
        assert_eq!(r.start, None);
        assert_eq!(r.end, Some(300));

        let r = parse("01:00:00-02:30:00");
        assert_eq!(r.start_time.as_deref(), Some("01:00:00"));
        assert_eq!(r.end_time.as_deref(), Some("02:30:00"));

        let r = parse("-03:00");
        assert_eq!(r.start_time, None);
        assert_eq!(r.end_time.as_deref(), Some("03:00"));

        let r = parse("300-");
        assert_eq!(r.start, Some(300));
        assert_eq!(r.end, None);
        let r = parse("03:00-");
        assert_eq!(r.start_time.as_deref(), Some("03:00"));
        assert_eq!(r.end_time, None);

        for invalid in [
            "abc", "00:01-1", "1-00:01", "1-0", "-", "5-abc", "99:99", "1:99:00",
        ] {
            let args = Args::parse_from(["m3u8dl", "x", "--custom-range", invalid]);
            assert!(
                args.parse_custom_range().is_err(),
                "非法范围 '{}' 应被拒绝",
                invalid
            );
        }
    }

    #[test]
    fn test_bool_defaults_and_headers_parse_help() {
        let args = Args::parse_from(["m3u8dl", "file.m3u8"]);
        assert!(args.check_segments_count);
        assert!(args.del_after_done);
        assert!(args.write_meta_json);
        assert!(args.auto_subtitle_fix);
        assert!(args.use_system_proxy);
        // 默认使用 concat demuxer，除非显式指定 concat 协议
        assert!(!args.use_ffmpeg_concat_protocol);
        let compat_args = Args::parse_from(["m3u8dl", "file.m3u8", "--use-ffmpeg-concat-demuxer"]);
        assert!(compat_args.use_ffmpeg_concat_demuxer);
        assert!(!compat_args.use_ffmpeg_concat_protocol);
        let protocol_args =
            Args::parse_from(["m3u8dl", "file.m3u8", "--use-ffmpeg-concat-protocol"]);
        assert!(protocol_args.use_ffmpeg_concat_protocol);
        assert!(Args::try_parse_from([
            "m3u8dl",
            "file.m3u8",
            "--use-ffmpeg-concat-demuxer",
            "--use-ffmpeg-concat-protocol"
        ])
        .is_err());
        assert_eq!(args.download_retry_count, 3);
        assert_eq!(args.http_request_timeout, 100);
    }
}
