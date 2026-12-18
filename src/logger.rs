use crate::cli::LogLevel;
use anyhow::Result;
use std::path::PathBuf;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::EnvFilter;

use tracing::{Event, Subscriber};
use tracing_subscriber::fmt::format::{FormatEvent, FormatFields, Writer};
use tracing_subscriber::fmt::FmtContext;
use tracing_subscriber::registry::LookupSpan;

fn level_str_and_color(level: &tracing::Level) -> (&'static str, &'static str) {
    match *level {
        tracing::Level::TRACE => ("TRACE", "35"),
        tracing::Level::DEBUG => ("DEBUG", "34"),
        tracing::Level::INFO => ("INFO", "32"),
        tracing::Level::WARN => ("WARN", "33"),
        tracing::Level::ERROR => ("ERROR", "31"),
    }
}

/// Debug 构建：显示时间戳、线程 ID、模块、文件名与行号
#[cfg(debug_assertions)]
struct VerboseLogFormat;

#[cfg(debug_assertions)]
impl<S, N> FormatEvent<S, N> for VerboseLogFormat
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        ctx: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &Event<'_>,
    ) -> std::fmt::Result {
        let meta = event.metadata();
        let (level_str, color) = level_str_and_color(meta.level());

        write!(
            writer,
            "{} ",
            chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S%.6fZ")
        )?;
        if writer.has_ansi_escapes() {
            write!(writer, "\x1b[{}m{}\x1b[0m ", color, level_str)?;
        } else {
            write!(writer, "{} ", level_str)?;
        }
        write!(
            writer,
            "{:?} {}: {}:{}: ",
            std::thread::current().id(),
            meta.target(),
            meta.file().unwrap_or("unknown"),
            meta.line().unwrap_or(0)
        )?;
        ctx.field_format().format_fields(writer.by_ref(), event)?;
        writeln!(writer)
    }
}

/// Release 构建：仅输出 `LEVEL 模块: 日志信息`
/// （不输出时间戳、线程、文件名与行号，且 LEVEL 前不留空格）
#[cfg(not(debug_assertions))]
struct SimpleLogFormat;

#[cfg(not(debug_assertions))]
impl<S, N> FormatEvent<S, N> for SimpleLogFormat
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        ctx: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &Event<'_>,
    ) -> std::fmt::Result {
        let meta = event.metadata();
        let (level_str, color) = level_str_and_color(meta.level());

        if writer.has_ansi_escapes() {
            write!(
                writer,
                "\x1b[{}m{}\x1b[0m {}: ",
                color,
                level_str,
                meta.target()
            )?;
        } else {
            write!(writer, "{} {}: ", level_str, meta.target())?;
        }

        ctx.field_format().format_fields(writer.by_ref(), event)?;
        writeln!(writer)
    }
}

/// 初始化日志系统（默认 Info 级别）
#[allow(dead_code)]
pub fn init() -> Result<()> {
    init_with_level(LogLevel::Info, None, false)
}

/// 初始化日志系统（带参数）
///
/// - Debug 构建：显示时间戳、线程 ID、文件名与行号，便于定位问题
/// - Release 构建：仅显示 `级别 模块: 信息`
pub fn init_with_level(level: LogLevel, log_file: Option<PathBuf>, no_color: bool) -> Result<()> {
    let env_filter = match level {
        LogLevel::Debug => {
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("debug"))
        }
        LogLevel::Info => {
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"))
        }
        LogLevel::Warn => {
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn"))
        }
        LogLevel::Error => {
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("error"))
        }
        LogLevel::Off => EnvFilter::new("off"),
    };

    let file = match log_file {
        Some(ref file_path) => {
            // 文件输出（自动创建父目录）
            if let Some(parent) = file_path.parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent)?;
                }
            }
            Some(
                std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(file_path)?,
            )
        }
        None => None,
    };

    #[cfg(debug_assertions)]
    {
        let console_layer = tracing_subscriber::fmt::layer()
            .event_format(VerboseLogFormat)
            .with_ansi(!no_color);

        match file {
            Some(file) => {
                let file_layer = tracing_subscriber::fmt::layer()
                    .event_format(VerboseLogFormat)
                    .with_ansi(false)
                    .with_writer(std::sync::Mutex::new(file));

                tracing_subscriber::registry()
                    .with(env_filter)
                    .with(console_layer)
                    .with(file_layer)
                    .init();
            }
            None => {
                tracing_subscriber::registry()
                    .with(env_filter)
                    .with(console_layer)
                    .init();
            }
        }
    }

    #[cfg(not(debug_assertions))]
    {
        let console_layer = tracing_subscriber::fmt::layer()
            .event_format(SimpleLogFormat)
            .with_ansi(!no_color);

        match file {
            Some(file) => {
                let file_layer = tracing_subscriber::fmt::layer()
                    .event_format(SimpleLogFormat)
                    .with_ansi(false)
                    .with_writer(std::sync::Mutex::new(file));

                tracing_subscriber::registry()
                    .with(env_filter)
                    .with(console_layer)
                    .with(file_layer)
                    .init();
            }
            None => {
                tracing_subscriber::registry()
                    .with(env_filter)
                    .with(console_layer)
                    .init();
            }
        }
    }

    Ok(())
}

/// 设置panic处理器
#[allow(dead_code)]
pub fn setup_panic_handler() {
    std::panic::set_hook(Box::new(|panic_info| {
        let location = panic_info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "unknown".to_string());

        let message = if let Some(s) = panic_info.payload().downcast_ref::<&str>() {
            s.to_string()
        } else if let Some(s) = panic_info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "Unknown panic".to_string()
        };

        tracing::error!("PANIC at {}: {}", location, message);
    }));
}
