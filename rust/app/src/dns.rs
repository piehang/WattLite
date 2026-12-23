use bytes::Bytes;
use http::{Method, Request, StatusCode, header};
use http_body_util::{BodyExt, Full};
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, RootCertStore};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::TcpStream;
use tokio::sync::Mutex;
use tokio_rustls::TlsConnector;

use crate::log;

pub const DEFAULT_DOH_IP: IpAddr = IpAddr::V4(Ipv4Addr::new(223, 5, 5, 5));
pub const DEFAULT_DOH_PORT: u16 = 443;
pub const DEFAULT_DOH_HOST: &str = "223.5.5.5";
pub const DEFAULT_DOH_PATH: &str = "/dns-query";

const MIN_TTL: Duration = Duration::from_secs(30);
const MAX_TTL: Duration = Duration::from_secs(600);
const DOH_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_DOH_RESPONSE_BYTES: usize = 64 * 1024;
const MAX_CACHE_ENTRIES: usize = 1024;

const QTYPE_A: u16 = 1;
const QTYPE_AAAA: u16 = 28;
const QCLASS_IN: u16 = 1;

#[derive(Clone)]
struct CacheEntry {
    ips: Vec<IpAddr>,
    expires_at: Instant,
}

#[derive(Clone)]
pub struct DohEndpoint {
    pub addr: SocketAddr,
    pub host_header: String,
    pub server_name: String,
    pub path: String,
}

impl Default for DohEndpoint {
    fn default() -> Self {
        Self {
            addr: SocketAddr::new(DEFAULT_DOH_IP, DEFAULT_DOH_PORT),
            host_header: DEFAULT_DOH_HOST.to_string(),
            server_name: DEFAULT_DOH_HOST.to_string(),
            path: DEFAULT_DOH_PATH.to_string(),
        }
    }
}

pub struct DohResolver {
    endpoint: DohEndpoint,
    tls_connector: TlsConnector,
    cache: Mutex<HashMap<String, CacheEntry>>,
}

impl DohResolver {
    pub fn new(endpoint: DohEndpoint) -> Result<Self, String> {
        let mut roots = RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let mut config = ClientConfig::builder_with_provider(crate::tls_provider())
            .with_safe_default_protocol_versions()
            .map_err(|e| format!("配置 DoH TLS 协议版本失败: {e}"))?
            .with_root_certificates(roots)
            .with_no_client_auth();
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(Self {
            endpoint,
            tls_connector: TlsConnector::from(Arc::new(config)),
            cache: Mutex::new(HashMap::new()),
        })
    }

    #[cfg(test)]
    pub fn with_tls_config(endpoint: DohEndpoint, tls_config: ClientConfig) -> Self {
        Self {
            endpoint,
            tls_connector: TlsConnector::from(Arc::new(tls_config)),
            cache: Mutex::new(HashMap::new()),
        }
    }

    pub async fn resolve(&self, host: &str) -> Result<Vec<IpAddr>, String> {
        let clean = host.trim().trim_end_matches('.').to_ascii_lowercase();
        if clean.is_empty() {
            return Err("空目标域名".to_string());
        }
        if let Ok(ip) = clean.parse::<IpAddr>() {
            return Ok(vec![ip]);
        }

        if let Some(cached) = self.get_cached(&clean).await {
            return Ok(cached);
        }

        // Prefer IPv4 A records first; fall back to AAAA only when A returns no usable addresses.
        let mut last_err = None;
        let (mut ips, mut ttl) = match self.query_type(&clean, QTYPE_A).await {
            Ok(res) => res,
            Err(e) => {
                last_err = Some(e);
                (Vec::new(), MIN_TTL)
            }
        };

        if ips.is_empty() {
            match self.query_type(&clean, QTYPE_AAAA).await {
                Ok((aaaa_ips, aaaa_ttl)) => {
                    ips = aaaa_ips;
                    ttl = aaaa_ttl;
                }
                Err(e) => {
                    if last_err.is_none() {
                        last_err = Some(e);
                    }
                }
            }
        }

        if ips.is_empty() {
            let reason = last_err.unwrap_or_else(|| "无可用记录".to_string());
            return Err(format!("DoH 解析 {clean} 失败: {reason}"));
        }

        self.put_cached(clean.clone(), ips.clone(), ttl).await;
        log::write_verbose(&format!(
            "DoH 解析 {clean} -> {ips:?} (ttl={}s)",
            ttl.as_secs()
        ));
        Ok(ips)
    }

    async fn get_cached(&self, key: &str) -> Option<Vec<IpAddr>> {
        let cache = self.cache.lock().await;
        let entry = cache.get(key)?;
        if Instant::now() < entry.expires_at {
            Some(entry.ips.clone())
        } else {
            None
        }
    }

    async fn put_cached(&self, key: String, ips: Vec<IpAddr>, ttl: Duration) {
        let clamped = ttl.clamp(MIN_TTL, MAX_TTL);
        let mut cache = self.cache.lock().await;
        if cache.len() >= MAX_CACHE_ENTRIES {
            let now = Instant::now();
            cache.retain(|_, v| now < v.expires_at);
            if cache.len() >= MAX_CACHE_ENTRIES
                && let Some(oldest_key) = cache
                    .iter()
                    .min_by_key(|(_, v)| v.expires_at)
                    .map(|(k, _)| k.clone())
            {
                cache.remove(&oldest_key);
            }
        }
        cache.insert(
            key,
            CacheEntry {
                ips,
                expires_at: Instant::now() + clamped,
            },
        );
    }

    async fn query_type(
        &self,
        domain: &str,
        qtype: u16,
    ) -> Result<(Vec<IpAddr>, Duration), String> {
        let query_wire = build_dns_query(domain, qtype)?;
        let server_name = ServerName::try_from(self.endpoint.server_name.clone())
            .map_err(|e| format!("DoH SNI 非法 ({}): {e}", self.endpoint.server_name))?;

        let response_bytes = tokio::time::timeout(DOH_TIMEOUT, async {
            let tcp = TcpStream::connect(self.endpoint.addr)
                .await
                .map_err(|e| format!("连接 DoH 服务器失败 ({}): {e}", self.endpoint.addr))?;
            let _ = tcp.set_nodelay(true);
            let tls = self
                .tls_connector
                .connect(server_name, tcp)
                .await
                .map_err(|e| format!("DoH TLS 握手失败: {e}"))?;
            let io = TokioIo::new(tls);
            let (mut sender, conn) = http1::handshake(io)
                .await
                .map_err(|e| format!("DoH HTTP 握手失败: {e}"))?;
            tokio::spawn(async move {
                let _ = conn.await;
            });

            let req = Request::builder()
                .method(Method::POST)
                .uri(&self.endpoint.path)
                .header(header::HOST, &self.endpoint.host_header)
                .header(header::CONTENT_TYPE, "application/dns-message")
                .header(header::ACCEPT, "application/dns-message")
                .header(header::CONTENT_LENGTH, query_wire.len())
                .body(Full::new(Bytes::from(query_wire)))
                .map_err(|e| format!("构造 DoH 请求失败: {e}"))?;

            let resp = sender
                .send_request(req)
                .await
                .map_err(|e| format!("发送 DoH 请求失败: {e}"))?;
            if resp.status() != StatusCode::OK {
                return Err(format!("DoH 返回非 200 状态码: {}", resp.status()));
            }
            if let Some(ct) = resp
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                && !ct
                    .to_ascii_lowercase()
                    .starts_with("application/dns-message")
            {
                return Err(format!("DoH 响应 Content-Type 异常: {ct}"));
            }
            let body = http_body_util::Limited::new(resp.into_body(), MAX_DOH_RESPONSE_BYTES)
                .collect()
                .await
                .map_err(|e| format!("读取 DoH 响应体失败: {e}"))?
                .to_bytes();
            Ok::<_, String>(body)
        })
        .await
        .map_err(|_| "DoH 请求超时".to_string())??;

        parse_dns_response(&response_bytes)
    }
}

pub fn build_dns_query(domain: &str, qtype: u16) -> Result<Vec<u8>, String> {
    let clean = domain.trim().trim_end_matches('.');
    if clean.is_empty() || clean.len() > 253 {
        return Err(format!("域名长度非法: {domain}"));
    }

    let mut buf = Vec::with_capacity(clean.len() + 20);
    // Header: ID=0 (RFC 8484 recommends 0 for HTTP caching), RD=1, QDCOUNT=1.
    buf.extend_from_slice(&[
        0x00, 0x00, 0x01, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ]);
    for label in clean.split('.') {
        if label.is_empty() || label.len() > 63 {
            return Err(format!("域名标签非法: {domain}"));
        }
        buf.push(label.len() as u8);
        buf.extend_from_slice(label.as_bytes());
    }
    buf.push(0x00);
    buf.extend_from_slice(&qtype.to_be_bytes());
    buf.extend_from_slice(&QCLASS_IN.to_be_bytes());
    Ok(buf)
}

pub fn parse_dns_response(pkt: &[u8]) -> Result<(Vec<IpAddr>, Duration), String> {
    if pkt.len() < 12 {
        return Err("DNS 响应过短".to_string());
    }
    let flags = u16::from_be_bytes([pkt[2], pkt[3]]);
    if (flags & 0x8000) == 0 {
        return Err("DNS 响应缺少 QR 标志".to_string());
    }
    if (flags & 0x0200) != 0 {
        return Err("DNS 响应已截断 (TC=1)".to_string());
    }
    let rcode = flags & 0x000F;
    if rcode != 0 {
        return Err(format!("DNS RCODE={rcode}"));
    }
    let qdcount = u16::from_be_bytes([pkt[4], pkt[5]]) as usize;
    let ancount = u16::from_be_bytes([pkt[6], pkt[7]]) as usize;

    let mut offset = 12usize;
    for _ in 0..qdcount {
        offset = skip_dns_name(pkt, offset)?;
        if offset + 4 > pkt.len() {
            return Err("DNS Question 段截断".to_string());
        }
        offset += 4;
    }

    let mut ips = Vec::new();
    let mut min_ttl: Option<u32> = None;

    for _ in 0..ancount {
        offset = skip_dns_name(pkt, offset)?;
        if offset + 10 > pkt.len() {
            return Err("DNS Answer 头截断".to_string());
        }
        let rtype = u16::from_be_bytes([pkt[offset], pkt[offset + 1]]);
        let rclass = u16::from_be_bytes([pkt[offset + 2], pkt[offset + 3]]);
        let ttl = u32::from_be_bytes([
            pkt[offset + 4],
            pkt[offset + 5],
            pkt[offset + 6],
            pkt[offset + 7],
        ]);
        let rdlength = u16::from_be_bytes([pkt[offset + 8], pkt[offset + 9]]) as usize;
        offset += 10;
        if offset + rdlength > pkt.len() {
            return Err("DNS RDATA 截断".to_string());
        }
        let rdata = &pkt[offset..offset + rdlength];
        offset += rdlength;

        if rclass != QCLASS_IN {
            continue;
        }
        let ip = match (rtype, rdlength) {
            (QTYPE_A, 4) => Some(IpAddr::V4(Ipv4Addr::new(
                rdata[0], rdata[1], rdata[2], rdata[3],
            ))),
            (QTYPE_AAAA, 16) => {
                let octets: [u8; 16] = rdata.try_into().map_err(|_| "IPv6 长度非法".to_string())?;
                Some(IpAddr::V6(Ipv6Addr::from(octets)))
            }
            _ => None,
        };
        if let Some(ip) = ip {
            // Never return loopback/unspecified (including IPv4-mapped IPv6) to prevent self-loops.
            if !is_disallowed_ip(ip) {
                ips.push(ip);
                min_ttl = Some(min_ttl.map_or(ttl, |cur| cur.min(ttl)));
            }
        }
    }

    let ttl = Duration::from_secs(u64::from(min_ttl.unwrap_or(60)));
    Ok((ips, ttl))
}

fn is_disallowed_ip(ip: IpAddr) -> bool {
    if ip.is_loopback() || ip.is_unspecified() {
        return true;
    }
    if let IpAddr::V6(v6) = ip
        && let Some(v4) = v6.to_ipv4_mapped()
    {
        return v4.is_loopback() || v4.is_unspecified();
    }
    false
}

fn skip_dns_name(pkt: &[u8], mut offset: usize) -> Result<usize, String> {
    let mut steps = 0usize;
    loop {
        if offset >= pkt.len() {
            return Err("DNS 名称越界".to_string());
        }
        steps += 1;
        if steps > 128 {
            return Err("DNS 名称指针异常".to_string());
        }
        let len = pkt[offset];
        if len == 0 {
            return Ok(offset + 1);
        }
        if (len & 0xC0) == 0xC0 {
            if offset + 1 >= pkt.len() {
                return Err("DNS 压缩指针截断".to_string());
            }
            return Ok(offset + 2);
        }
        if (len & 0xC0) != 0 {
            return Err("DNS 标签类型不支持".to_string());
        }
        offset += 1 + usize::from(len);
        if offset > pkt.len() {
            return Err("DNS 标签越界".to_string());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_and_parse_dns_a_and_aaaa_response() {
        let query = build_dns_query("steamstore.rmbgame.net", QTYPE_A).unwrap();
        assert_eq!(&query[0..2], &[0x00, 0x00]);
        assert_eq!(&query[query.len() - 4..], &[0x00, 0x01, 0x00, 0x01]);

        // Craft a DNS response with a compressed pointer answer + loopback entry (filtered out).
        let mut resp = query.clone();
        resp[2] = 0x81;
        resp[3] = 0x80;
        resp[6..8].copy_from_slice(&3u16.to_be_bytes());
        // Answer 1: CNAME (ignored)
        resp.extend_from_slice(&[
            0xC0, 0x0C, 0x00, 0x05, 0x00, 0x01, 0x00, 0x00, 0x00, 0x78, 0x00, 0x02, 0xC0, 0x0C,
        ]);
        // Answer 2: loopback A 127.0.0.1 (must be filtered)
        resp.extend_from_slice(&[
            0xC0, 0x0C, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0x00, 0x3C, 0x00, 0x04, 127, 0, 0, 1,
        ]);
        // Answer 3: valid A 23.235.37.133 TTL 120
        resp.extend_from_slice(&[
            0xC0, 0x0C, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0x00, 0x78, 0x00, 0x04, 23, 235, 37,
            133,
        ]);

        let (ips, ttl) = parse_dns_response(&resp).unwrap();
        assert_eq!(ips, vec![IpAddr::V4(Ipv4Addr::new(23, 235, 37, 133))]);
        assert_eq!(ttl, Duration::from_secs(120));
    }

    #[test]
    fn parse_dns_response_rejects_bad_rcode_qr_and_filters_mapped_loopback() {
        let mut resp = build_dns_query("example.com", QTYPE_A).unwrap();
        resp[2] = 0x81;
        resp[3] = 0x83; // NXDOMAIN
        assert!(parse_dns_response(&resp).is_err());

        let mut no_qr = build_dns_query("example.com", QTYPE_A).unwrap();
        no_qr[2] = 0x01; // QR=0
        assert!(parse_dns_response(&no_qr).is_err());

        assert!(is_disallowed_ip("::1".parse().unwrap()));
        assert!(is_disallowed_ip("::ffff:127.0.0.1".parse().unwrap()));
        assert!(is_disallowed_ip("::ffff:0.0.0.0".parse().unwrap()));
        assert!(!is_disallowed_ip("23.235.37.133".parse().unwrap()));
    }

    #[tokio::test]
    async fn doh_post_wire_roundtrip_and_cache() {
        use hyper::server::conn::http1 as srv_h1;
        use hyper::service::service_fn;
        use std::convert::Infallible;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::net::TcpListener;
        use tokio_rustls::TlsAcceptor;

        let _ = crate::tls_provider().as_ref().clone().install_default();
        let (ca, ca_der, _) = crate::cert::CaAuthority::generate_new_ca("DoH Test CA").unwrap();
        let srv_cfg = ca.server_config_for_host("127.0.0.1").unwrap();
        let acceptor = TlsAcceptor::from(srv_cfg);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = Arc::clone(&hits);

        let srv = tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let acceptor = acceptor.clone();
                let hits_req = Arc::clone(&hits_srv);
                tokio::spawn(async move {
                    let Ok(tls) = acceptor.accept(tcp).await else {
                        return;
                    };
                    let io = TokioIo::new(tls);
                    let svc = service_fn(move |req: Request<hyper::body::Incoming>| {
                        let hits_inner = Arc::clone(&hits_req);
                        async move {
                            assert_eq!(req.method(), Method::POST);
                            assert_eq!(req.uri().path(), "/dns-query");
                            let q = req.into_body().collect().await.unwrap().to_bytes();
                            hits_inner.fetch_add(1, Ordering::SeqCst);
                            let mut resp = q.to_vec();
                            resp[2] = 0x81;
                            resp[3] = 0x80;
                            resp[6..8].copy_from_slice(&1u16.to_be_bytes());
                            resp.extend_from_slice(&[
                                0xC0, 0x0C, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0x00, 0x78, 0x00,
                                0x04, 20, 207, 73, 82,
                            ]);
                            Ok::<_, Infallible>(
                                hyper::Response::builder()
                                    .status(StatusCode::OK)
                                    .header(header::CONTENT_TYPE, "application/dns-message")
                                    .body(Full::new(Bytes::from(resp)))
                                    .unwrap(),
                            )
                        }
                    });
                    let _ = srv_h1::Builder::new().serve_connection(io, svc).await;
                });
            }
        });

        let mut roots = RootCertStore::empty();
        roots
            .add(rustls::pki_types::CertificateDer::from(ca_der))
            .unwrap();
        let client_tls = ClientConfig::builder_with_provider(crate::tls_provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let resolver = DohResolver::with_tls_config(
            DohEndpoint {
                addr,
                host_header: "127.0.0.1".into(),
                server_name: "127.0.0.1".into(),
                path: "/dns-query".into(),
            },
            client_tls,
        );

        let first = resolver.resolve("github.com").await.unwrap();
        let second = resolver.resolve("GITHUB.COM.").await.unwrap();
        assert_eq!(first, vec![IpAddr::V4(Ipv4Addr::new(20, 207, 73, 82))]);
        assert_eq!(second, first);
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "second resolve should hit TTL cache"
        );

        srv.abort();
    }
}
