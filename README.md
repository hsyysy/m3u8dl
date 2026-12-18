# m3u8dl

用 Rust 重写的跨平台 DASH / HLS / MSS 媒体下载工具（`m3u8dl`）。

本项目基于 [nilaoda/N_m3u8DL-RE](https://github.com/nilaoda/N_m3u8DL-RE) 的功能设计与行为进行 Rust 重写，目标是提供更轻量、跨平台且易于扩展的命令行下载体验。

## 致谢

- 原始项目：[N_m3u8DL-RE](https://github.com/nilaoda/N_m3u8DL-RE)
- 原作者：[nilaoda](https://github.com/nilaoda) 及所有贡献者
- 本项目的协议解析、MSS 初始化段生成、时间轴处理、字幕与混流逻辑均参考或移植自原项目的行为与测试用例。

## 功能特性

- **协议支持**：HLS（m3u8）、DASH（MPD）、Smooth Streaming（MSS / ISM）
- **媒体处理**：
  - 音视频轨道选择与自定义分片/时间范围下载
  - 直播录制、断线重连与滑动窗口刷新
  - 广告分片过滤，并同步调整音频与字幕时间轴
  - AES-128、CENC 等加密内容处理
  - FFmpeg 合并、混流与输出校验
  - 独立音频多区间裁剪与拼接
- **字幕支持**：
  - WebVTT、TTML、SRT 解析与格式转换
  - `X-TIMESTAMP-MAP` 时间映射与时间轴修复
  - MP4 内嵌 `wvtt` / `stpp` 字幕提取
  - TTML 帧率、帧单位与 Tick 单位解析
  - 多语言字幕选择与混流
- **其他**：
  - 输出文件原子预留与失败清理
  - 支持元数据 JSON 输出
  - Windows / Linux / macOS 多平台构建

## 构建

需要 Rust 工具链（stable）。混流、媒体探测及部分格式处理需要可用的 `ffmpeg` / `ffprobe`。

```bash
cargo build --release --locked
```

构建完成后可在 Cargo 的输出目录获取 `m3u8dl` 可执行文件（Windows 为 `m3u8dl.exe`）。

## 使用示例

```bash
# 自动选择最佳音视频并下载
m3u8dl "https://example.com/master.m3u8" --auto-select

# 下载并混流音视频与字幕
m3u8dl "https://example.com/master.mpd" --auto-select --mux-after-done

# 仅下载字幕并转换为 SRT
m3u8dl "https://example.com/subtitles.m3u8" --auto-select --sub-only --sub-format srt

# 下载指定时间范围
m3u8dl "https://example.com/master.m3u8" --auto-select --custom-range 00:10-01:00
```

更多参数请查看命令帮助：

```bash
m3u8dl --help
```

## 发布文件

GitHub Actions 会自动执行格式化、Clippy、测试与多平台构建；推送 `v*` 标签后会创建 Release 并附带各平台构建产物。

## 许可证

本项目沿用原项目的 MIT 许可证，详见 [Cargo.toml](Cargo.toml)。
