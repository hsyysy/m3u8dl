use anyhow::Result;
use clap::Parser;
use tracing::{error, info};

mod cli;
mod crypto;
mod downloader;
mod entity;
mod enums;
mod logger;
mod merger;
mod parser;
mod subtitle;
mod util;

use cli::Args;
use downloader::Downloader;

#[tokio::main]
async fn main() -> Result<()> {
    // 解析命令行参数
    let args = Args::parse();

    // 初始化日志（遵循日志级别、日志文件与颜色选项）
    let log_file = if args.no_log {
        None
    } else {
        args.log_file_path.clone()
    };
    let no_color =
        args.no_ansi_color || (!args.force_ansi_console && !console::Term::stdout().is_term());
    logger::init_with_level(args.log_level, log_file, no_color)?;

    info!("Starting m3u8dl v{}", env!("CARGO_PKG_VERSION"));
    info!("Input: {}", args.input);

    // 创建下载器并执行下载
    let downloader = Downloader::new(args).await?;

    if let Err(e) = downloader.run().await {
        error!("Download failed: {}", e);
        return Err(e);
    }

    info!("Download completed successfully");
    Ok(())
}
