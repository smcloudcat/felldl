//! 自定义 DNS 支持
//!
//! 允许用户用自建 / 公共服务（如 1.1.1.1、223.5.5.5）替代系统 DNS，
//! 用于绕开被污染或过慢的运营商解析。解析结果由 reqwest 的
//! `dns_resolver` 接口接管，HTTP / HTTPS / FTP / HLS 全部共用。
//!
//! 除传统 UDP / TCP 服务器外，还支持 DNS over HTTPS（DoH），
//! 直接填写端点地址即可，例如 `https://doh.lwcat.cn/dns-query`。
//! DoH 走 RFC 8484 的 `application/dns-message` 报文，优先 POST，
//! 端点不支持 POST 时自动改用 GET（`?dns=` base64url）。

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use base64::Engine as _;
use hickory_resolver::config::{NameServerConfig, Protocol, ResolverConfig, ResolverOpts};
use hickory_resolver::proto::op::{Message, MessageType, OpCode, Query, ResponseCode};
use hickory_resolver::proto::rr::{Name, RData, RecordType};
use hickory_resolver::TokioAsyncResolver;
use parking_lot::Mutex;

/// DoH 报文的标准媒体类型（RFC 8484）
const DNS_MESSAGE: &str = "application/dns-message";
/// 单个 DoH 查询的连接超时
const DOH_CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
/// 单个 DoH 查询的整体超时
const DOH_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// 解析结果缓存上限（条），超出时整体清空，简单但不会无限增长
const CACHE_CAP: usize = 512;

static QUERY_ID: AtomicU16 = AtomicU16::new(0x5a3c);

/// 一条 DNS 服务器配置
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DnsServer {
    /// 传统 UDP / TCP 服务器
    Addr {
        ip: IpAddr,
        port: u16,
        protocol: Protocol,
    },
    /// DNS over HTTPS 端点（完整 URL）
    Https(String),
}

impl DnsServer {
    fn is_addr(&self) -> bool {
        matches!(self, DnsServer::Addr { .. })
    }

    fn label(&self) -> String {
        match self {
            DnsServer::Addr { ip, port, .. } => {
                if *port == 53 {
                    ip.to_string()
                } else {
                    format!("{ip}:{port}")
                }
            }
            DnsServer::Https(url) => url.clone(),
        }
    }
}

/// 解析用户填写的 DNS 服务器列表。
///
/// 支持格式：
/// - `1.1.1.1`、`8.8.8.8:53`、`2001:4860:4860::8888`
/// - `tcp://1.1.1.1`、`udp://1.1.1.1:5353`
/// - `https://doh.lwcat.cn/dns-query`、`http://127.0.0.1:8053/dns-query`
///
/// 多个服务器用逗号 / 分号 / 空格 / 换行分隔。
pub fn parse_servers(input: &str) -> Result<Vec<DnsServer>> {
    let mut out = Vec::new();
    for raw in input.split([',', ';', ' ', '\n', '\t']) {
        let tok = raw.trim();
        if tok.is_empty() {
            continue;
        }
        out.push(parse_one(tok)?);
    }
    if out.is_empty() {
        anyhow::bail!("没有可用的 DNS 服务器地址");
    }
    Ok(out)
}

fn parse_one(tok: &str) -> Result<DnsServer> {
    let lower = tok.to_ascii_lowercase();
    if lower.starts_with("https://") || lower.starts_with("http://") {
        let url = url::Url::parse(tok).with_context(|| format!("DoH 地址无效: {tok}"))?;
        if url.host_str().is_none() {
            anyhow::bail!("DoH 地址缺少主机名: {tok}");
        }
        // 规整成标准形式（补默认端口、统一 scheme 大小写）
        return Ok(DnsServer::Https(url.to_string()));
    }
    if lower.starts_with("tls://")
        || lower.starts_with("quic://")
        || lower.starts_with("h3://")
        || lower.starts_with("dot://")
    {
        anyhow::bail!("暂不支持 {tok}，请改用 https:// 形式的 DoH 地址或 IP 地址");
    }
    let (proto, rest) = if let Some(r) = tok.strip_prefix("tcp://") {
        (Protocol::Tcp, r)
    } else if let Some(r) = tok.strip_prefix("udp://") {
        (Protocol::Udp, r)
    } else {
        (Protocol::Udp, tok)
    };
    let (ip, port) = if let Ok(sa) = rest.parse::<SocketAddr>() {
        (sa.ip(), sa.port())
    } else {
        let ip: IpAddr = rest
            .parse()
            .with_context(|| format!("DNS 服务器地址无效: {tok}"))?;
        (ip, 53)
    };
    Ok(DnsServer::Addr {
        ip,
        port,
        protocol: proto,
    })
}

/// 构造只使用指定 nameserver 的解析器（仅含 UDP / TCP 服务器）
pub fn build_resolver(servers: &[DnsServer]) -> Result<TokioAsyncResolver> {
    let mut cfg = ResolverConfig::new();
    let mut count = 0;
    for s in servers {
        if let DnsServer::Addr { ip, port, protocol } = s {
            count += 1;
            cfg.add_name_server(NameServerConfig {
                socket_addr: SocketAddr::new(*ip, *port),
                protocol: *protocol,
                tls_dns_name: None,
                bind_addr: None,
                trust_negative_responses: true,
            });
        }
    }
    if count == 0 {
        anyhow::bail!("没有传统 DNS 服务器");
    }
    let mut opts = ResolverOpts::default();
    // 单服务器失败时快速切下一个，避免下载卡在解析上
    opts.timeout = Duration::from_secs(3);
    opts.attempts = 2;
    opts.validate = false;
    // 先查 A、无记录再查 AAAA：下载站绝大多数有 IPv4，
    // 且能避免「AAAA 无记录」被当作解析失败（部分 DNS 会这样回）
    opts.ip_strategy = hickory_resolver::config::LookupIpStrategy::Ipv4thenIpv6;
    // 进程内缓存，重复域名不再反复查询
    opts.cache_size = 512;
    Ok(TokioAsyncResolver::tokio(cfg, opts))
}

/// reqwest 的自定义解析器包装。
///
/// 同时持有传统解析器与若干 DoH 端点，按用户填写顺序尝试；
/// 任何一路拿到地址就返回，全部失败时汇总各路原因。
#[derive(Clone)]
pub struct HickoryDns {
    inner: Arc<Inner>,
}

struct Inner {
    /// 传统 UDP / TCP 解析器（没有该类型服务器时为 None）
    resolver: Option<Arc<TokioAsyncResolver>>,
    /// 保持用户填写顺序，决定尝试次序
    servers: Vec<DnsServer>,
    /// DoH 端点，按 URL 查找
    doh: Vec<DohEndpoint>,
    /// 解析结果缓存：域名 → 地址 + 过期时间
    cache: Mutex<HashMap<String, CachedAddrs>>,
}

struct DohEndpoint {
    url: String,
    /// 专门用于 DoH 请求的客户端：**不挂自定义 DNS**，避免解析自身递归
    client: reqwest::Client,
}

struct CachedAddrs {
    addrs: Vec<SocketAddr>,
    expires: Instant,
}

impl Inner {
    fn cache_get(&self, host: &str) -> Option<Vec<SocketAddr>> {
        let mut guard = self.cache.lock();
        match guard.get(host) {
            Some(c) if c.expires > Instant::now() => Some(c.addrs.clone()),
            Some(_) => {
                guard.remove(host);
                None
            }
            None => None,
        }
    }

    fn cache_put(&self, host: &str, addrs: Vec<SocketAddr>, ttl: Duration) {
        let mut guard = self.cache.lock();
        if guard.len() >= CACHE_CAP {
            guard.clear();
        }
        guard.insert(
            host.to_string(),
            CachedAddrs {
                addrs,
                expires: Instant::now() + ttl,
            },
        );
    }

    /// 按用户填写顺序解析，返回 IP 列表与建议缓存时长
    async fn lookup(&self, host: &str) -> Result<(Vec<IpAddr>, Duration)> {
        let mut errors: Vec<String> = Vec::new();
        // 传统解析器已聚合了全部 UDP / TCP 服务器，只需查一次
        let mut hickory_tried = false;

        for s in &self.servers {
            match s {
                DnsServer::Addr { .. } => {
                    if hickory_tried {
                        continue;
                    }
                    hickory_tried = true;
                    if let Some(r) = &self.resolver {
                        match r.lookup_ip(host).await {
                            Ok(lookup) => {
                                let ips: Vec<IpAddr> = lookup.iter().collect();
                                if !ips.is_empty() {
                                    return Ok((ips, Duration::from_secs(60)));
                                }
                                errors.push("传统 DNS 未返回 A/AAAA 记录".to_string());
                            }
                            Err(e) => errors.push(format!("传统 DNS: {e}")),
                        }
                    }
                }
                DnsServer::Https(url) => {
                    let Some(ep) = self.doh.iter().find(|d| &d.url == url) else {
                        continue;
                    };
                    match ep.lookup(host).await {
                        Ok((ips, ttl)) if !ips.is_empty() => return Ok((ips, ttl)),
                        Ok(_) => errors.push(format!("{url}: 未返回 A/AAAA 记录")),
                        Err(e) => errors.push(format!("{url}: {e:#}")),
                    }
                }
            }
        }

        if errors.is_empty() {
            anyhow::bail!("没有可用的 DNS 服务器");
        }
        anyhow::bail!("所有 DNS 均解析失败 — {}", errors.join("; "))
    }
}

impl DohEndpoint {
    /// 先查 A，再查 AAAA（与 UDP 路径的策略保持一致）
    async fn lookup(&self, host: &str) -> Result<(Vec<IpAddr>, Duration)> {
        let mut errors = Vec::new();
        for rt in [RecordType::A, RecordType::AAAA] {
            match self.query(host, rt).await {
                Ok((ips, ttl)) => {
                    if !ips.is_empty() {
                        return Ok((ips, ttl));
                    }
                }
                Err(e) => errors.push(format!("{rt}: {e:#}")),
            }
        }
        if errors.len() == 2 {
            anyhow::bail!("{}", errors.join("; "));
        }
        Ok((Vec::new(), Duration::from_secs(60)))
    }

    /// 发一次 DoH 查询（POST 优先，必要时 GET 回退）
    async fn query(&self, host: &str, rt: RecordType) -> Result<(Vec<IpAddr>, Duration)> {
        let name = Name::from_utf8(host).with_context(|| format!("域名无效: {host}"))?;
        let mut msg = Message::new();
        msg.set_id(QUERY_ID.fetch_add(1, Ordering::Relaxed))
            .set_message_type(MessageType::Query)
            .set_op_code(OpCode::Query)
            .set_recursion_desired(true);
        msg.add_query(Query::query(name, rt));
        let wire = msg.to_vec().context("构造 DNS 查询报文失败")?;

        let resp = match self
            .client
            .post(&self.url)
            .header(reqwest::header::CONTENT_TYPE, DNS_MESSAGE)
            .header(reqwest::header::ACCEPT, DNS_MESSAGE)
            .body(wire.clone())
            .send()
            .await
        {
            Ok(r) if r.status().is_success() => r,
            Ok(r) if post_not_supported(r.status().as_u16()) => {
                // 少数端点只实现了 GET（RFC 8484 §4.1）
                let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&wire);
                let base = self.url.split('?').next().unwrap_or(&self.url);
                let url = format!("{base}?dns={encoded}");
                let r = self
                    .client
                    .get(url)
                    .header(reqwest::header::ACCEPT, DNS_MESSAGE)
                    .send()
                    .await
                    .with_context(|| format!("DoH 请求失败: {}", self.url))?;
                if !r.status().is_success() {
                    anyhow::bail!("DoH 返回 HTTP {}", r.status());
                }
                r
            }
            Ok(r) => anyhow::bail!("DoH 返回 HTTP {}", r.status()),
            Err(e) => {
                return Err(e).with_context(|| format!("DoH 请求失败: {}", self.url));
            }
        };

        let bytes = resp.bytes().await.context("读取 DoH 响应失败")?;
        let parsed = Message::from_vec(&bytes).context("DoH 响应不是合法的 DNS 报文")?;
        match parsed.response_code() {
            ResponseCode::NoError => {}
            ResponseCode::NXDomain => anyhow::bail!("域名不存在 (NXDOMAIN)"),
            code => anyhow::bail!("DoH 返回错误码 {code}"),
        }

        let mut ips = Vec::new();
        let mut ttl = u32::MAX;
        for rec in parsed.answers() {
            match rec.data() {
                Some(RData::A(a)) => {
                    ips.push(IpAddr::V4(a.0));
                    ttl = ttl.min(rec.ttl());
                }
                Some(RData::AAAA(a)) => {
                    ips.push(IpAddr::V6(a.0));
                    ttl = ttl.min(rec.ttl());
                }
                _ => {}
            }
        }
        // TTL 限幅：太短会反复查询，太长会让换 IP 的站点解析滞后
        let ttl = if ttl == u32::MAX {
            Duration::from_secs(60)
        } else {
            Duration::from_secs(u64::from(ttl.clamp(15, 300)))
        };
        Ok((ips, ttl))
    }
}

fn post_not_supported(code: u16) -> bool {
    matches!(code, 400 | 404 | 405 | 415 | 501)
}

impl HickoryDns {
    /// 仅用 DNS 服务器配置构造（DoH 走系统网络 / 默认出口）
    pub fn new(servers: &[DnsServer]) -> Result<Self> {
        Self::with_network(servers, None, None)
    }

    /// 构造解析器，并让 DoH 请求复用代理与绑定接口设置
    pub fn with_network(
        servers: &[DnsServer],
        proxy: Option<String>,
        bind_ip: Option<IpAddr>,
    ) -> Result<Self> {
        if servers.is_empty() {
            anyhow::bail!("没有可用的 DNS 服务器地址");
        }
        if servers.iter().all(|s| s.is_addr()) {
            // 纯传统服务器不必建 DoH 客户端
            return Ok(Self {
                inner: Arc::new(Inner {
                    resolver: Some(Arc::new(build_resolver(servers)?)),
                    servers: servers.to_vec(),
                    doh: Vec::new(),
                    cache: Mutex::new(HashMap::new()),
                }),
            });
        }

        let mut cb = reqwest::Client::builder()
            .connect_timeout(DOH_CONNECT_TIMEOUT)
            .timeout(DOH_REQUEST_TIMEOUT)
            .user_agent(concat!("felldl-doh/", env!("CARGO_PKG_VERSION")))
            .pool_max_idle_per_host(4);
        match proxy.as_deref().map(str::trim).filter(|p| !p.is_empty()) {
            Some(url) => {
                let p =
                    reqwest::Proxy::all(url).with_context(|| format!("DoH 代理地址无效: {url}"))?;
                cb = cb.proxy(p);
            }
            None => cb = cb.no_proxy(),
        }
        if let Some(ip) = bind_ip {
            cb = cb.local_address(ip);
        }
        let client = cb.build().context("DoH 客户端初始化失败")?;

        let mut doh: Vec<DohEndpoint> = Vec::new();
        for s in servers {
            if let DnsServer::Https(url) = s {
                if doh.iter().any(|d| &d.url == url) {
                    continue;
                }
                doh.push(DohEndpoint {
                    url: url.clone(),
                    client: client.clone(),
                });
            }
        }

        let resolver = if servers.iter().any(|s| s.is_addr()) {
            Some(Arc::new(build_resolver(servers)?))
        } else {
            None
        };

        Ok(Self {
            inner: Arc::new(Inner {
                resolver,
                servers: servers.to_vec(),
                doh,
                cache: Mutex::new(HashMap::new()),
            }),
        })
    }

    /// 按配置解析域名（供「测试 DNS」与内部复用）
    pub async fn lookup(&self, host: &str) -> Result<Vec<IpAddr>> {
        if let Some(addrs) = self.inner.cache_get(host) {
            return Ok(addrs.into_iter().map(|a| a.ip()).collect());
        }
        let (ips, ttl) = self.inner.lookup(host).await?;
        if !ips.is_empty() {
            let addrs = ips.iter().map(|ip| SocketAddr::new(*ip, 0)).collect();
            self.inner.cache_put(host, addrs, ttl);
        }
        Ok(ips)
    }

    /// 配置的可读描述，用于错误提示与日志
    pub fn describe(&self) -> String {
        self.inner
            .servers
            .iter()
            .map(DnsServer::label)
            .collect::<Vec<_>>()
            .join(", ")
    }
}

impl reqwest::dns::Resolve for HickoryDns {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let inner = self.inner.clone();
        Box::pin(async move {
            let host = name.as_str().to_string();
            if let Some(addrs) = inner.cache_get(&host) {
                return Ok(Box::new(addrs.into_iter())
                    as Box<dyn Iterator<Item = SocketAddr> + Send + 'static>);
            }
            let (ips, ttl) = inner
                .lookup(&host)
                .await
                // anyhow::Error 不是 std::error::Error，转成 io::Error 再装箱
                .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> {
                    Box::new(std::io::Error::other(format!("{e:#}")))
                })?;
            if ips.is_empty() {
                return Err("DNS 未返回任何地址".into());
            }
            let addrs: Vec<SocketAddr> = ips.iter().map(|ip| SocketAddr::new(*ip, 0)).collect();
            inner.cache_put(&host, addrs.clone(), ttl);
            Ok(Box::new(addrs.into_iter())
                as Box<dyn Iterator<Item = SocketAddr> + Send + 'static>)
        })
    }
}

/// 用指定 DNS 服务器解析域名（供「测试 DNS」用）
pub async fn resolve_with(servers: &[DnsServer], host: &str) -> Result<Vec<IpAddr>> {
    let r = HickoryDns::new(servers)?;
    r.lookup(host)
        .await
        .with_context(|| format!("解析 {host} 失败"))
}

/// 按设置给任意 `ClientBuilder` 挂上自定义 DNS。
///
/// 下载引擎、更新检查、网页嗅探等各自建客户端的路径都走这里，
/// 保证「设置里配了 DoH」不会只有下载生效。`system` 模式原样返回。
pub fn attach(
    builder: reqwest::ClientBuilder,
    settings: &crate::model::Settings,
) -> reqwest::ClientBuilder {
    if settings.dns_mode.trim() != "custom" || settings.dns_servers.trim().is_empty() {
        return builder;
    }
    match parse_servers(&settings.dns_servers) {
        Ok(servers) => {
            // DoH 走 HTTPS：与下载共用代理 / 出口接口，否则代理环境下查不通
            let proxy = settings.proxy.to_url();
            let bind = settings.bind_ip.trim().parse::<IpAddr>().ok();
            match HickoryDns::with_network(&servers, proxy, bind) {
                Ok(r) => builder.dns_resolver(Arc::new(r)),
                Err(e) => {
                    log::warn!("自定义 DNS 初始化失败，回退系统 DNS: {e:#}");
                    builder
                }
            }
        }
        Err(e) => {
            log::warn!("自定义 DNS 地址无效，回退系统 DNS: {e:#}");
            builder
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_mixed_servers() {
        let s =
            parse_servers("1.1.1.1, 8.8.8.8:5353 tcp://223.5.5.5;2001:4860:4860::8888").unwrap();
        assert_eq!(s.len(), 4);
        assert_eq!(
            s[0],
            DnsServer::Addr {
                ip: "1.1.1.1".parse().unwrap(),
                port: 53,
                protocol: Protocol::Udp
            }
        );
        assert_eq!(
            s[1],
            DnsServer::Addr {
                ip: "8.8.8.8".parse().unwrap(),
                port: 5353,
                protocol: Protocol::Udp
            }
        );
        assert_eq!(
            s[2],
            DnsServer::Addr {
                ip: "223.5.5.5".parse().unwrap(),
                port: 53,
                protocol: Protocol::Tcp
            }
        );
        match &s[3] {
            DnsServer::Addr { ip, .. } => assert_eq!(ip.to_string(), "2001:4860:4860::8888"),
            other => panic!("期望 UDP 地址，得到 {other:?}"),
        }
    }

    #[test]
    fn parse_doh_url() {
        let s = parse_servers("https://doh.lwcat.cn/dns-query").unwrap();
        assert_eq!(
            s,
            vec![DnsServer::Https(
                "https://doh.lwcat.cn/dns-query".to_string()
            )]
        );

        // scheme 大小写会被规整
        let s = parse_servers("HTTPS://Dns.Google/dns-query").unwrap();
        match &s[0] {
            DnsServer::Https(u) => assert_eq!(u, "https://dns.google/dns-query"),
            other => panic!("期望 DoH 地址，得到 {other:?}"),
        }
    }

    #[test]
    fn parse_mixed_doh_and_udp() {
        let s = parse_servers("https://doh.lwcat.cn/dns-query, 1.1.1.1").unwrap();
        assert_eq!(s.len(), 2);
        assert!(matches!(s[0], DnsServer::Https(_)));
        assert!(matches!(s[1], DnsServer::Addr { .. }));
    }

    #[test]
    fn reject_unsupported_schemes() {
        assert!(parse_servers("tls://1.1.1.1").is_err());
        assert!(parse_servers("quic://dns.adguard.com").is_err());
        assert!(parse_servers("https://").is_err());
    }

    #[test]
    fn parse_empty_is_error() {
        assert!(parse_servers("  , ; ").is_err());
        assert!(parse_servers("not-an-ip").is_err());
    }
}
