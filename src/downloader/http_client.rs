use crate::cli::Args;
use crate::util::source_util;
use anyhow::{anyhow, Result};
use bytes::Bytes;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, CONTENT_ENCODING};
use reqwest::{Client, ClientBuilder, Proxy};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::sync::Mutex;
use tracing::debug;

/// 全局令牌/时间片限速器（由同一 HttpClient 克隆共享）
struct RateLimiter {
    bytes_per_sec: f64,
    next_slot: Mutex<Instant>,
}

impl RateLimiter {
    fn new(bytes_per_sec: u64) -> Self {
        Self {
            bytes_per_sec: bytes_per_sec as f64,
            next_slot: Mutex::new(Instant::now()),
        }
    }

    /// 为本次读取的字节预约时间片，保证所有并发请求共享总限速
    /// （包含首块，不允许短请求突发超速）
    async fn consume(&self, bytes: usize) {
        if bytes == 0 {
            return;
        }
        let wait = {
            let mut next = self.next_slot.lock().await;
            let now = Instant::now();
            let start = if *next > now { *next } else { now };
            let duration = Duration::from_secs_f64(bytes as f64 / self.bytes_per_sec);
            let end = start + duration;
            *next = end;
            end.saturating_duration_since(now)
        };
        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }
    }
}

/// 解码内嵌资源 URL（base64:// / hex://），用于 MSS 生成的初始化段等
fn decode_embedded_resource(url: &str) -> Result<Option<Vec<u8>>> {
    if let Some(encoded) = url.strip_prefix("base64://") {
        use base64::Engine;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(encoded.trim())
            .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(encoded.trim()))
            .map_err(|e| anyhow!("解码 base64:// 资源失败: {}", e))?;
        return Ok(Some(bytes));
    }
    if let Some(hex_str) = url.strip_prefix("hex://") {
        let bytes =
            hex::decode(hex_str.trim()).map_err(|e| anyhow!("解码 hex:// 资源失败: {}", e))?;
        return Ok(Some(bytes));
    }
    Ok(None)
}

/// HTTP客户端包装（同时支持本地文件与 file:// URL）
#[derive(Clone)]
pub struct HttpClient {
    client: Client,
    /// 运行期额外添加的请求头（初始请求头已写入 client default_headers）
    headers: Vec<(String, String)>,
    max_speed: Option<u64>,
    limiter: Option<Arc<RateLimiter>>,
}

impl HttpClient {
    /// 创建新的HTTP客户端
    pub async fn new(args: &Args) -> Result<Self> {
        // 先解析请求头，写入 reqwest 默认请求头，使解析器内部请求（如 HLS 密钥）也能继承
        let headers = args.parse_headers()?;
        let mut header_map = HeaderMap::new();
        for (key, value) in &headers {
            let name = HeaderName::from_bytes(key.as_bytes())
                .map_err(|e| anyhow!("无效的请求头名称 '{}': {}", key, e))?;
            let val = HeaderValue::from_str(value)
                .map_err(|e| anyhow!("无效的请求头内容 '{}': {}", key, e))?;
            header_map.insert(name, val);
        }

        let request_timeout = Duration::from_secs(args.http_request_timeout);
        let mut builder = ClientBuilder::new()
            // 超时按连接/单次读取计算，而不是整次请求总时长：
            // 较大的慢速分片只要持续有数据返回就不应被总超时中断
            .connect_timeout(request_timeout)
            .read_timeout(request_timeout)
            .pool_idle_timeout(Duration::from_secs(30))
            .pool_max_idle_per_host(10)
            .default_headers(header_map);

        // 代理配置
        if let Some(ref proxy_url) = args.custom_proxy {
            let proxy = Proxy::all(proxy_url).map_err(|e| anyhow!("无效的代理URL: {}", e))?;
            builder = builder.proxy(proxy);
            debug!("使用自定义代理: {}", proxy_url);
        } else if args.use_system_proxy {
            // 使用系统代理（通过环境变量）
            if let Ok(proxy) = std::env::var("HTTP_PROXY").or_else(|_| std::env::var("http_proxy"))
            {
                if let Ok(p) = Proxy::all(&proxy) {
                    builder = builder.proxy(p);
                    debug!("使用系统代理: {}", proxy);
                }
            } else if let Ok(proxy) =
                std::env::var("HTTPS_PROXY").or_else(|_| std::env::var("https_proxy"))
            {
                if let Ok(p) = Proxy::all(&proxy) {
                    builder = builder.proxy(p);
                    debug!("使用系统代理: {}", proxy);
                }
            } else {
                debug!("未找到系统代理");
            }
        } else {
            builder = builder.no_proxy();
            debug!("禁用代理");
        }

        // 创建客户端
        let client = builder
            .build()
            .map_err(|e| anyhow!("创建HTTP客户端失败: {}", e))?;

        // 解析限速
        let max_speed = args.parse_max_speed();
        let limiter = max_speed
            .filter(|s| *s > 0)
            .map(|s| Arc::new(RateLimiter::new(s)));

        Ok(Self {
            client,
            headers: Vec::new(),
            max_speed,
            limiter,
        })
    }

    /// 发送GET请求（仅远程）
    pub async fn get(&self, url: &str) -> Result<reqwest::Response> {
        let mut req = self.client.get(url);

        // 添加运行期追加的请求头
        for (key, value) in &self.headers {
            req = req.header(key, value);
        }

        let resp = req.send().await.map_err(|e| anyhow!("请求失败: {}", e))?;

        if !resp.status().is_success() {
            return Err(anyhow!("HTTP错误: {} ({})", resp.status(), url));
        }

        Ok(resp)
    }

    /// 带字节范围的GET请求（仅远程）
    pub async fn get_range(
        &self,
        url: &str,
        start: u64,
        end: Option<u64>,
    ) -> Result<reqwest::Response> {
        let mut req = self.client.get(url);

        // 添加运行期追加的请求头
        for (key, value) in &self.headers {
            req = req.header(key, value);
        }

        // 添加范围头
        let range_value = if let Some(e) = end {
            format!("bytes={}-{}", start, e)
        } else {
            format!("bytes={}-", start)
        };
        req = req.header("Range", range_value);

        let resp = req.send().await.map_err(|e| anyhow!("请求失败: {}", e))?;

        if !resp.status().is_success() {
            return Err(anyhow!("HTTP错误: {} ({})", resp.status(), url));
        }

        Ok(resp)
    }

    /// 读取本地文件，Range 请求只读取所需区间而不加载整个文件
    async fn read_local(
        path: &std::path::Path,
        start: Option<u64>,
        end: Option<u64>,
    ) -> Result<Bytes> {
        match (start, end) {
            (None, None) => {
                let data = tokio::fs::read(path)
                    .await
                    .map_err(|e| anyhow!("读取本地文件失败 {}: {}", path.display(), e))?;
                Ok(Bytes::from(data))
            }
            (start, end) => {
                let mut file = tokio::fs::File::open(path)
                    .await
                    .map_err(|e| anyhow!("打开本地文件失败 {}: {}", path.display(), e))?;
                let len = file
                    .metadata()
                    .await
                    .map_err(|e| anyhow!("读取文件信息失败 {}: {}", path.display(), e))?
                    .len();
                let start = start.unwrap_or(0);
                if start > len {
                    return Err(anyhow!(
                        "字节范围越界: start={} 文件长度={} ({})",
                        start,
                        len,
                        path.display()
                    ));
                }
                let stop = match end {
                    Some(e) => (e.saturating_add(1)).min(len),
                    None => len,
                };
                if stop < start {
                    return Err(anyhow!("无效的字节范围: {}..{}", start, stop));
                }
                let to_read = (stop - start) as usize;
                file.seek(std::io::SeekFrom::Start(start))
                    .await
                    .map_err(|e| anyhow!("定位文件失败 {}: {}", path.display(), e))?;
                let mut buf = vec![0u8; to_read];
                file.read_exact(&mut buf)
                    .await
                    .map_err(|e| anyhow!("读取本地范围失败 {}: {}", path.display(), e))?;
                Ok(Bytes::from(buf))
            }
        }
    }

    /// 读取响应体，应用全局限速并校验 Content-Length 完整性
    async fn read_response(&self, resp: reqwest::Response) -> Result<Bytes> {
        let has_encoding = resp
            .headers()
            .get(CONTENT_ENCODING)
            .and_then(|v| v.to_str().ok())
            .map(|v| !v.is_empty() && !v.eq_ignore_ascii_case("identity"))
            .unwrap_or(false);
        let expected_len = if has_encoding {
            None
        } else {
            resp.content_length()
        };

        let data = if let Some(ref limiter) = self.limiter {
            use futures::StreamExt;
            let mut stream = resp.bytes_stream();
            let mut data = Vec::new();
            while let Some(chunk) = stream.next().await {
                let chunk = chunk.map_err(|e| anyhow!("读取响应体失败: {}", e))?;
                limiter.consume(chunk.len()).await;
                data.extend_from_slice(&chunk);
            }
            Bytes::from(data)
        } else {
            resp.bytes()
                .await
                .map_err(|e| anyhow!("读取响应体失败: {}", e))?
        };

        if let Some(expected) = expected_len {
            if data.len() as u64 != expected {
                return Err(anyhow!(
                    "响应体长度不完整: 预期 {} 字节，实际 {} 字节",
                    expected,
                    data.len()
                ));
            }
        }
        Ok(data)
    }

    /// 下载完整数据，自动识别内嵌资源 / 本地路径 / file:// / http(s)
    pub async fn fetch_bytes(&self, url: &str) -> Result<Bytes> {
        if let Some(data) = decode_embedded_resource(url)? {
            return Ok(Bytes::from(data));
        }
        if let Some(path) = source_util::local_path(url) {
            return Self::read_local(&path, None, None).await;
        }
        self.download_with_throttle(url).await
    }

    /// 获取字节范围数据，自动识别内嵌资源 / 本地路径 / file:// / http(s)，并校验长度
    pub async fn fetch_range(&self, url: &str, start: u64, end: Option<u64>) -> Result<Bytes> {
        let data = if let Some(bytes) = decode_embedded_resource(url)? {
            let start_usize = start as usize;
            if start_usize > bytes.len() {
                return Err(anyhow!(
                    "字节范围越界: start={} 资源长度={}",
                    start,
                    bytes.len()
                ));
            }
            let stop = match end {
                Some(e) => (e as usize).saturating_add(1).min(bytes.len()),
                None => bytes.len(),
            };
            Bytes::copy_from_slice(&bytes[start_usize..stop])
        } else if let Some(path) = source_util::local_path(url) {
            Self::read_local(&path, Some(start), end).await?
        } else {
            let resp = self.get_range(url, start, end).await?;
            let status = resp.status();
            if status == reqwest::StatusCode::PARTIAL_CONTENT {
                let header = resp
                    .headers()
                    .get(reqwest::header::CONTENT_RANGE)
                    .and_then(|v| v.to_str().ok());
                validate_content_range_header(header, start, end)?;
            }
            let data = self.read_response(resp).await?;

            // 服务器忽略 Range 返回 200 时手动切片
            if status == reqwest::StatusCode::OK {
                let start = start as usize;
                if start > data.len() {
                    return Err(anyhow!(
                        "字节范围越界: start={} 数据长度={}",
                        start,
                        data.len()
                    ));
                }
                let stop = match end {
                    Some(e) => (e as usize).saturating_add(1).min(data.len()),
                    None => data.len(),
                };
                data.slice(start..stop)
            } else {
                data
            }
        };

        if let Some(end) = end {
            let expected = end.saturating_sub(start).saturating_add(1);
            if data.len() as u64 != expected {
                return Err(anyhow!(
                    "范围响应长度不匹配: 请求 {} 字节 ({}..={})，实际 {} 字节",
                    expected,
                    start,
                    end,
                    data.len()
                ));
            }
        }

        Ok(data)
    }

    /// 获取文本内容，支持本地清单
    pub async fn fetch_text(&self, url: &str) -> Result<String> {
        let bytes = self.fetch_bytes(url).await?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    /// 下载数据（已有全局 RateLimiter 时自动限速）
    pub async fn download(&self, url: &str) -> Result<Bytes> {
        let resp = self.get(url).await?;
        self.read_response(resp).await
    }

    /// 下载带限速（与 download 行为一致，保留接口兼容）
    pub async fn download_with_throttle(&self, url: &str) -> Result<Bytes> {
        let _ = self.max_speed;
        self.download(url).await
    }

    /// 获取内部客户端
    pub fn inner(&self) -> &Client {
        &self.client
    }

    /// 添加请求头（对之后发出的请求生效）
    #[allow(dead_code)]
    pub fn add_header(&mut self, key: impl Into<String>, value: impl Into<String>) {
        self.headers.push((key.into(), value.into()));
    }
}

/// 校验 HTTP 206 响应的 Content-Range 是否与请求区间一致
fn validate_content_range_header(
    header: Option<&str>,
    requested_start: u64,
    requested_end: Option<u64>,
) -> Result<()> {
    let header = header.ok_or_else(|| anyhow!("206响应缺少Content-Range头"))?;
    let value = header
        .trim()
        .strip_prefix("bytes ")
        .ok_or_else(|| anyhow!("无效的Content-Range: {}", header))?;
    let (range_part, _total) = value
        .split_once('/')
        .ok_or_else(|| anyhow!("无效的Content-Range: {}", header))?;
    let (start_str, end_str) = range_part
        .split_once('-')
        .ok_or_else(|| anyhow!("无效的Content-Range: {}", header))?;
    let actual_start: u64 = start_str
        .trim()
        .parse()
        .map_err(|_| anyhow!("无效的Content-Range: {}", header))?;
    let actual_end: u64 = end_str
        .trim()
        .parse()
        .map_err(|_| anyhow!("无效的Content-Range: {}", header))?;
    if actual_end < actual_start {
        return Err(anyhow!("无效的Content-Range范围: {}", header));
    }
    if actual_start != requested_start {
        return Err(anyhow!(
            "Content-Range起始位置不匹配: 请求 {}，响应 {}",
            requested_start,
            header
        ));
    }
    if let Some(requested_end) = requested_end {
        if actual_end != requested_end {
            return Err(anyhow!(
                "Content-Range结束位置不匹配: 请求 {}，响应 {}",
                requested_end,
                header
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    fn args_with(extra: &[&str]) -> Args {
        let mut args = vec!["m3u8dl", "dummy"];
        args.extend_from_slice(extra);
        Args::parse_from(args)
    }

    #[tokio::test]
    async fn test_local_range_read_and_length_check() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data.bin");
        std::fs::write(&path, b"0123456789").unwrap();
        let client = HttpClient::new(&args_with(&["--use-system-proxy", "false"]))
            .await
            .unwrap();

        let data = client
            .fetch_range(path.to_str().unwrap(), 2, Some(5))
            .await
            .unwrap();
        assert_eq!(data.as_ref(), b"2345");

        // 请求超出文件范围的长度必须报错
        assert!(client
            .fetch_range(path.to_str().unwrap(), 2, Some(20))
            .await
            .is_err());
    }

    #[tokio::test]
    async fn test_default_headers_are_inherited_by_inner_client() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = socket.read(&mut buf).await.unwrap();
            let request = String::from_utf8_lossy(&buf[..n]).to_string();
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                .await
                .unwrap();
            request
        });

        let args = args_with(&[
            "-H",
            "X-Test: secret",
            "-H",
            "Referer: https://example.com/",
            "--use-system-proxy",
            "false",
        ]);
        let client = HttpClient::new(&args).await.unwrap();

        // 模拟解析器直接使用 inner client 请求 HLS 密钥
        let body = client
            .inner()
            .get(format!("http://{}/vidensc.key", addr))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert_eq!(body, "ok");
        let request = server.await.unwrap().to_lowercase();
        assert!(request.contains("x-test: secret"), "{}", request);
        assert!(
            request.contains("referer: https://example.com/"),
            "{}",
            request
        );
    }

    #[tokio::test]
    async fn test_shared_rate_limiter_throttles() {
        let limiter = RateLimiter::new(1000); // 1000 字节/秒
        let started = Instant::now();
        // 两次各 500 字节，总耗时至少约 1 秒
        limiter.consume(500).await;
        limiter.consume(500).await;
        limiter.consume(500).await;
        let elapsed = started.elapsed();
        assert!(
            elapsed >= Duration::from_millis(900),
            "elapsed={:?}",
            elapsed
        );
    }

    #[tokio::test]
    async fn test_embedded_base64_and_hex_resources() {
        let client = HttpClient::new(&args_with(&["--use-system-proxy", "false"]))
            .await
            .unwrap();
        let data = client.fetch_bytes("base64://aGVsbG8=").await.unwrap();
        assert_eq!(data.as_ref(), b"hello");
        let part = client
            .fetch_range("hex://68656c6c6f", 1, Some(3))
            .await
            .unwrap();
        assert_eq!(part.as_ref(), b"ell");
    }

    #[tokio::test]
    async fn test_read_timeout_allows_slow_progressing_body() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let _ = socket.read(&mut buf).await.unwrap();
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
            // 总传输时间超过 1 秒，但每次读取间隔都小于读超时
            for _ in 0..5 {
                socket.write_all(b"ab").await.unwrap();
                tokio::time::sleep(Duration::from_millis(350)).await;
            }
        });

        let args = args_with(&["--http-request-timeout", "1", "--use-system-proxy", "false"]);
        let client = HttpClient::new(&args).await.unwrap();
        let data = client
            .fetch_bytes(&format!("http://{}/slow.ts", addr))
            .await
            .unwrap();
        assert_eq!(data.as_ref(), b"ababababab");
        server.await.unwrap();
    }
}
